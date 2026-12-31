use super::*;
use crate::{AdapterIdentity, memory_api, tools::MemoryTools};
use axum::{Extension, Router, body::Body, http::Request};
use serde_json::{Value, json};
use tower::ServiceExt;

fn service() -> MemoryTools {
    MemoryTools::new(Store::open(std::path::Path::new(":memory:"), "base".into()).unwrap())
}
fn app(service: &MemoryTools, client: &str) -> Router {
    memory_api::routes(service.clone(), 16384).layer(Extension(AdapterIdentity {
        client: client.into(),
        retired: Default::default(),
    }))
}
async fn request(router: &Router, path: &str, mut body: Value, status: u16) -> Value {
    if body.get("scope").is_none() {
        body["scope"] = json!({"adapter":"bot","persona":"p","conversation":"room","sender":"x"});
    }
    if body.get("actor").is_none() {
        body["actor"] = json!({"provider":"demo","account":"x"});
    }
    let response = router
        .clone()
        .oneshot(
            Request::post(format!("/{path}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let code = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    assert_eq!(
        code.as_u16(),
        status,
        "{path}: {}",
        String::from_utf8_lossy(&bytes)
    );
    serde_json::from_slice(&bytes).unwrap()
}
async fn call(router: &Router, path: &str, body: Value) -> Value {
    request(router, path, body, 200).await
}
fn message(id: &str, text: &str) -> Value {
    json!({"batch_id":id,"summary":text,"cognition":true,"mem_type":"episodic","messages":[{"id":id,"role":"user","content":text},{"id":"bot","role":"assistant","content":"我喜欢吃巧克力"}]})
}
async fn recall(router: &Router, q: &str) -> Value {
    call(
        router,
        "recall",
        json!({"query":q,"cognition":true,"mode":"fast"}),
    )
    .await["cognition"]
        .take()
}
async fn timeline(router: &Router) -> Value {
    call(router, "cognition/timeline", json!({})).await["items"].take()
}

#[tokio::test]
async fn resumes_across_days_asks_when_ambiguous_and_never_crosses_owner() {
    let s = service();
    let a = app(&s, "one");
    let mut data = message("m1", "手机服务器部署卡在向量模型");
    data["messages"][0]["occurred_at"] = json!(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            - 3 * 86400
    );
    call(&a, "remember", data.clone()).await;
    assert_eq!(call(&a, "remember", data).await["created"], false);
    let result = recall(&a, "我终于弄好了").await;
    assert_eq!(result["state"], "tentative", "{result}");
    assert_eq!(result["items"][0]["evidence_count"], 1);
    assert!(!result.to_string().contains("巧克力"));
    assert_eq!(
        recall(&app(&s, "other"), "我终于弄好了").await["state"],
        "unknown"
    );
    let mut scope = json!({"adapter":"bot","persona":"p","conversation":"other","sender":"x"});
    assert_eq!(
        call(
            &a,
            "recall",
            json!({"scope":scope,"query":"我终于弄好了","cognition":true})
        )
        .await["cognition"]["state"],
        "unknown"
    );
    scope["shared"] = json!(true);
    assert!(
        call(
            &a,
            "recall",
            json!({"scope":scope,"query":"我终于弄好了","cognition":true})
        )
        .await
        .get("cognition")
        .is_none()
    );
    assert!(
        call(
            &a,
            "recall",
            json!({"query":"我终于弄好了","strict":true,"cognition":true})
        )
        .await
        .get("cognition")
        .is_none()
    );
    call(&a, "remember", message("m2", "电脑又蓝屏了")).await;
    assert_eq!(recall(&a, "我终于弄好了").await["state"], "ambiguous");
    let hint=call(&a,"search",json!({"query":"手机服务器","cognition":true,"cognition_hint":"手机服务器","cognition_query":"我终于弄好了"})).await;
    assert_eq!(
        hint["cognition"]["items"].as_array().unwrap().len(),
        1,
        "{hint}"
    );
    assert!(
        hint["cognition"]["items"][0]["title"]
            .as_str()
            .unwrap()
            .contains("服务器")
    );
    call(&a, "remember", message("m3", "我终于弄好了")).await;
    assert!(
        timeline(&a)
            .await
            .as_array()
            .unwrap()
            .iter()
            .all(|v| v["status"] == "ongoing")
    );
}

#[tokio::test]
async fn separates_recurring_incidents_and_withdraws_dependent_summary() {
    let a = app(&service(), "one");
    for (id, text) in [
        ("a", "电脑又蓝屏了"),
        ("b", "换了内存条，好像正常了"),
        ("c", "又蓝屏了"),
    ] {
        call(&a, "remember", message(id, text)).await;
    }
    let stats = call(&a, "cognition/consolidate", json!({})).await;
    assert_eq!(stats["processed"], 2, "{stats}");
    assert_eq!(
        call(&a, "cognition/consolidate", json!({})).await["processed"],
        0
    );
    let page = timeline(&a).await;
    assert_eq!(page[0]["status"], "ongoing");
    assert_eq!(page[1]["status"], "resolved");
    assert_eq!(page[1]["inferred_link"], true);
    assert_eq!(page[1]["consolidated"], true);
    assert_eq!(page[1]["confidence"], 0.4);
    call(&a, "forget_batch", json!({"batch_id":"a"})).await;
    let page = timeline(&a).await;
    assert_eq!(page.as_array().unwrap().len(), 1, "{page}");
    assert!(!page.to_string().contains("内存条"));
}

#[tokio::test]
async fn preference_changes_follow_current_evidence_and_used_does_not_prove_truth() {
    let a = app(&service(), "one");
    call(&a, "remember", message("a", "我喜欢喝咖啡")).await;
    let old = timeline(&a).await[0].clone();
    let mut feedback =
        json!({"request_id":"r","action":"used","id":old["id"],"revision":old["revision"]});
    assert_eq!(
        call(&a, "cognition/feedback", feedback.clone()).await["created"],
        true
    );
    assert_eq!(
        call(&a, "cognition/feedback", feedback.clone()).await["created"],
        false
    );
    let used = timeline(&a).await[0].clone();
    assert_eq!(used["uses"], 1);
    assert!(used["strength"].as_f64().unwrap() > old["strength"].as_f64().unwrap());
    assert_eq!(used["confidence"], old["confidence"]);
    feedback["action"] = json!("confirmed");
    request(&a, "cognition/feedback", feedback.clone(), 400).await;
    feedback["request_id"] = json!("new");
    feedback["source_seq"] = old["evidence"][0]["source_seq"].clone();
    request(&a, "cognition/feedback", feedback.clone(), 409).await;
    call(&a, "remember", message("b", "我现在不喝咖啡了")).await;
    let current = recall(&a, "咖啡").await;
    assert_eq!(current["items"][0]["changed"], true, "{current}");
    assert_eq!(current["items"][0]["summary"], "我现在不喝咖啡了");
    assert_eq!(current["items"][0]["conflicting"], false);
    call(&a, "forget_batch", json!({"batch_id":"b"})).await;
    assert_eq!(timeline(&a).await[0]["summary"], "我喜欢喝咖啡");
}

#[tokio::test]
async fn optional_recall_excludes_superseded_and_disputed_quotes_but_preserves_the_archive() {
    let a = app(&service(), "one");
    call(&a, "remember", message("before", "我喜欢喝咖啡")).await;
    call(&a, "remember", message("after", "我现在不喝咖啡了")).await;
    let query = json!({"query":"咖啡", "cognition":true, "mode":"fast"});
    for path in ["recall", "search"] {
        let result = call(&a, path, query.clone()).await;
        assert!(!result.to_string().contains("我喜欢喝咖啡"), "{result}");
        assert!(result.to_string().contains("我现在不喝咖啡了"));
    }
    let pref = timeline(&a).await[0].clone();
    call(
        &a,
        "remember",
        message("clarify", "刚才说错了，都不是我的偏好"),
    )
    .await;
    let proof = call(
        &a,
        "source/resolve",
        json!({"batch_id":"clarify","message_id":"clarify"}),
    )
    .await;
    call(&a,"cognition/feedback",json!({"action":"contradicted","id":pref["id"],"revision":pref["revision"],"request_id":"reject","source_seq":proof["evidence"]["source_seq"]})).await;
    for path in ["recall", "search"] {
        let result = call(&a, path, query.clone()).await;
        assert!(!result.to_string().contains("咖啡"), "{result}");
    }
    assert_eq!(
        call(&a, "recall", json!({"query":"咖啡"})).await["hits"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn history_is_ephemeral_and_never_claimed_as_a_personal_milestone() {
    let a = app(&service(), "one");
    let old = json!({"adapter":"old","persona":"past","conversation":"group:a","sender":"x"});
    for i in 0..9 {
        let mut body = message(&format!("m{i}"), "我们一起完成了服务器部署");
        body["summary"] = json!(format!("旧平台的群组经历 {i}"));
        body["scope"] = old.clone();
        call(&a, "remember", body).await;
    }
    let history =
        json!({"sessions":[{"adapter":"old","conversation_prefix":"group:","sender":"x"}]});
    let page = call(&a, "cognition/timeline", json!({"history":history})).await;
    assert_eq!(page["items"], json!([]));
    assert_eq!(page["history"]["items"].as_array().unwrap().len(), 8);
    assert!(!page.to_string().contains("服务器部署"));
    let last = call(
        &a,
        "cognition/timeline",
        json!({"history":history,"history_before":page["history"]["next"]}),
    )
    .await;
    assert_eq!(last["history"]["items"].as_array().unwrap().len(), 1);
    assert_eq!(
        last["history"]["items"][0]["attribution"],
        "session_summary"
    );
    assert!(
        call(&a, "cognition/timeline", json!({}))
            .await
            .get("history")
            .is_none()
    );
    assert_eq!(recall(&a, "服务器部署").await["state"], "unknown");
}

#[tokio::test]
async fn temporary_choice_is_not_a_permanent_preference() {
    let a = app(&service(), "one");
    call(&a, "remember", message("usual", "我喜欢喝咖啡")).await;
    let mut change = message("once", "今天不喝咖啡");
    change["messages"][0]["occurred_at"] = json!(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            - 2 * 86400
    );
    call(&a, "remember", change).await;
    let result = call(&a, "recall", json!({"query":"咖啡","cognition":true})).await;
    assert!(!result.to_string().contains("今天不喝咖啡"), "{result}");
    assert_eq!(result["cognition"]["items"][0]["kind"], "preference");
    assert_eq!(timeline(&a).await.as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn experience_mood_and_negative_feedback_are_scope_bound() {
    let s = service();
    let a = app(&s, "one");
    call(&a, "remember", message("a", "生产部署应该自己编译")).await;
    let lesson = timeline(&a).await[0].clone();
    assert_eq!(lesson["kind"], "experience");
    call(&a, "remember", message("b", "这次服务器坏了，我很烦")).await;
    let item = timeline(&a).await[0].clone();
    assert_eq!(item["emotion"], "frustration");
    let f = json!({"action":"contradicted","id":lesson["id"],"revision":lesson["revision"],"request_id":"neg","source_seq":item["evidence"][0]["source_seq"]});
    request(&app(&s, "different"), "cognition/feedback", f.clone(), 409).await;
    call(&a, "cognition/feedback", f).await;
    call(&a, "cognition/feedback",json!({"action":"helpful","id":lesson["id"],"revision":lesson["revision"],"request_id":"later"})).await;
    assert_eq!(timeline(&a).await.as_array().unwrap().len(), 1);
    call(&a, "forget_batch", json!({"batch_id":"b"})).await;
    assert_eq!(timeline(&a).await[0]["kind"], "experience");
}

#[tokio::test]
async fn different_causes_and_an_unrelated_completion_are_not_one_incident() {
    let a = app(&service(), "one");
    for (id, text) in [
        ("a", "上个月服务器部署失败，原因是网络错误"),
        ("b", "昨天服务器部署失败，原因是磁盘空间不足"),
        ("c", "今天服务器部署失败，原因是配置错误"),
        ("d", "咖啡机修好了"),
    ] {
        call(&a, "remember", message(id, text)).await;
    }
    let items = timeline(&a).await;
    let rows = items.as_array().unwrap();
    assert_eq!(rows.len(), 4, "{items}");
    assert_eq!(rows.iter().filter(|r| r["status"] == "ongoing").count(), 3);
    let r = recall(&a, "服务器部署配置错误").await;
    assert!(
        r["items"][0]["summary"]
            .as_str()
            .unwrap()
            .contains("配置错误"),
        "{r}"
    );
}

#[tokio::test]
async fn confirmation_needs_new_evidence_and_does_not_survive_its_withdrawal() {
    let a = app(&service(), "one");
    call(&a, "remember", message("a", "我喜欢喝茶")).await;
    let preference = timeline(&a).await[0].clone();
    call(
        &a,
        "remember",
        message("b", "上次我们一起解决了部署问题，喝茶的偏好也没变"),
    )
    .await;
    let milestone = timeline(&a).await[0].clone();
    assert_eq!(milestone["shared_milestone"], true, "{milestone}");
    let feedback = json!({"action":"confirmed","source_seq":milestone["evidence"][0]["source_seq"],"id":preference["id"],"revision":preference["revision"],"request_id":"confirmation"});
    call(&a, "cognition/feedback", feedback).await;
    let item = timeline(&a).await[1].clone();
    assert_eq!(item["tier"], "core");
    assert_eq!(item["last_confirmed_days"], 0);
    call(&a, "forget_batch", json!({"batch_id":"b"})).await;
    assert_eq!(timeline(&a).await[0]["tier"], "tentative");
}

#[tokio::test]
async fn contradictory_home_addresses_need_clarification_and_correction() {
    let a = app(&service(), "one");
    for (id, text) in [("a", "我住在上海"), ("b", "我住在北京")] {
        call(&a, "remember", message(id, text)).await;
    }
    assert_eq!(recall(&a, "住在").await["state"], "ambiguous");
    call(&a, "remember", message("c", "更正一下，我现在住在深圳")).await;
    let items = timeline(&a).await;
    assert_eq!(items[0]["conflicting"], false, "{items}");
    assert_eq!(items[0]["changed"], true);
    assert!(!items[0]["summary"].as_str().unwrap().contains("上海"));
}

#[tokio::test]
async fn association_requires_consolidated_evidence_and_cold_items_need_a_direct_query() {
    let a = app(&service(), "one");
    call(&a, "remember", message("phone", "手机服务器又报错了")).await;
    call(&a, "remember", message("disk", "磁盘服务器又报错了")).await;
    assert_eq!(
        recall(&a, "手机").await["items"].as_array().unwrap().len(),
        1
    );
    call(&a, "cognition/consolidate", json!({})).await;
    let r = recall(&a, "手机").await;
    assert_eq!(r["items"][1]["reason"], "association", "{r}");
    assert_eq!(r["items"][1]["confidence"], 0.4);
    call(&a, "forget_batch", json!({"batch_id":"disk"})).await;
    assert_eq!(
        recall(&a, "手机").await["items"].as_array().unwrap().len(),
        1
    );
    let mut old = message("old", "我终于修好了键盘");
    old["messages"][0]["occurred_at"] = json!(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            - 90 * 86400
    );
    call(&a, "remember", old).await;
    assert_eq!(recall(&a, "键盘").await["items"][0]["tier"], "cold");
    assert_eq!(
        recall(&a, "我终于弄好了").await["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn automatic_sleep_and_expiry_recheck_live_sources() {
    let s = service();
    let a = app(&s, "one");
    call(&a, "remember", message("a", "我打算开发手机应用")).await;
    s.run_store(|store| {
        assert_eq!(store.consolidate(None)?, 0);
        store
            .db
            .execute("UPDATE cognition_events SET dirty_at=unixepoch()-1900", [])?;
        assert_eq!(store.consolidate(None)?, 1);
        Ok(())
    })
    .await
    .unwrap();
    let page = timeline(&a).await;
    assert_eq!(page[0]["consolidated"], true);
    assert_eq!(page[0]["status"], "planned");
    s.run_store(|store| {
        store
            .db
            .execute("UPDATE memories SET valid_until=date('now')", [])?;
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(timeline(&a).await, json!([]));
    assert_eq!(recall(&a, "手机应用").await["state"], "unknown");
}

#[test]
fn failure_to_project_rolls_back_mcp_record() {
    let s = Store::open(std::path::Path::new(":memory:"), "base".into()).unwrap();
    s.db.execute_batch("CREATE TRIGGER fail_trace BEFORE INSERT ON cognition_traces BEGIN SELECT raise(ABORT,'projection failed'); END;").unwrap();
    let input = || crate::store::MemoryInput {
        content: "我喜欢喝咖啡",
        kind: "fact",
        importance: 0.5,
        when_to_read: None,
        validity: Default::default(),
        mem_type: crate::store::MemType::Factual,
    };
    assert!(s.write_local(input(), true).is_err());
    assert!(
        s.write_keyed_record("base", "coffee", Some(0), input(), true)
            .is_err()
    );
    assert_eq!(
        s.db.query_row("SELECT count(*) FROM memories", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
}
