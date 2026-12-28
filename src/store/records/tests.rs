use super::*;
use crate::{
    store::{MemType, SourceMessage, Validity},
    tools::MemoryTools,
};
use axum::{
    Extension, Router,
    body::Body,
    http::{Request, StatusCode},
};
use serde_json::from_value;
use std::path::Path;
use tower::ServiceExt;

fn store() -> Result<Store> {
    Store::open(Path::new(":memory:"), "local".into())
}

fn demo_actor() -> Actor {
    from_value(json!({"provider":"demo", "account":"7"})).unwrap()
}

fn archive(
    store: &Store,
    namespace: &str,
    batch: &str,
    summary: &str,
    author: Option<&Actor>,
) -> Result<Value> {
    let messages = ["user", "assistant"].map(|role| SourceMessage {
        id: role.into(),
        role: role.into(),
        content: format!("{role} said {summary}"),
        occurred_at: None,
    });
    let id = store
        .remember_with_context(
            namespace,
            batch,
            summary,
            &messages,
            None,
            Validity::default(),
            MemType::Factual,
            author,
        )?
        .0;
    let seq: i64 = store.db.query_row(
        "SELECT seq FROM astrbot_sources WHERE namespace=?1 AND batch_id=?2 AND role='user'",
        params![namespace, batch],
        |r| r.get(0),
    )?;
    Ok(json!({"memory_id":id,"source_seq":seq}))
}

fn fact(reference: &Value) -> Value {
    json!({"fact_key":"drink", "category":"preference", "value":"绿茶", "confidence":0.9,
        "attribution":"self_report", "status":"confirmed", "expected_version":0, "evidence":[reference]})
}

fn episode(reference: &Value) -> Value {
    json!({"episode_id":"drink", "title":"约喝茶", "topics":["饮料","周末"], "participants":["我","阿宁"],
        "started_at":100, "ended_at":200, "process":"一起选茶", "summary":"周末见面喝茶", "outcome":"选了绿茶",
        "status":"completed", "memory_ids":[reference["memory_id"]], "evidence":[reference], "expected_version":0})
}

fn missing(error: anyhow::Error) {
    assert_eq!(
        error.downcast_ref::<RecordError>(),
        Some(&RecordError::Missing)
    );
}

fn invalid(error: anyhow::Error) {
    assert!(
        matches!(
            error.downcast_ref::<RecordError>(),
            Some(RecordError::Invalid(_))
        ),
        "{error}"
    );
}

#[test]
fn only_local_attributed_originals_can_support_facts() -> Result<()> {
    let store = store()?;
    let actor = demo_actor();
    let original = archive(&store, "local", "a", "绿茶", Some(&actor))?;
    let unmarked = archive(&store, "local", "b", "绿茶", None)?;
    let other = archive(&store, "local", "c", "红茶", Some(&actor))?;
    let foreign = archive(&store, "other", "d", "红茶", Some(&actor))?;
    let records = store.records("owner", "local", &actor);
    let mut assistant = original.clone();
    assistant["source_seq"] = json!(original["source_seq"].as_i64().unwrap() + 1);
    let mut stale = original.clone();
    stale["revision"] = json!(42);
    let mut mismatch = original.clone();
    mismatch["memory_id"] = other["memory_id"].clone();
    for bad in [unmarked, assistant, stale, mismatch, foreign] {
        let mut request = fact(&other);
        request["evidence"] = json!([other, bad]);
        invalid(records.upsert_fact(from_value(request)?).unwrap_err());
    }
    let mut wrong = demo_actor();
    wrong.provider = "different".into();
    invalid(
        store
            .records("owner", "local", &wrong)
            .upsert_fact(from_value(fact(&original))?)
            .unwrap_err(),
    );
    assert!(
        !store
            .db
            .prepare("SELECT 1 FROM personal_record_versions")?
            .exists([])?
    );
    for (field, value) in [
        ("attribution", json!("hearsay")),
        ("attribution", json!("inference")),
        ("category", json!("uncertain")),
        ("confidence", json!(1.01)),
        ("category", json!("other")),
        ("evidence", json!([])),
        ("evidence", json!([original, original])),
    ] {
        let mut request = fact(&original);
        request[field] = value;
        invalid(records.upsert_fact(from_value(request)?).unwrap_err());
    }
    let mut tentative = fact(&original);
    tentative["attribution"] = json!("inference");
    tentative["status"] = json!("tentative");
    let saved = records.upsert_fact(from_value(tentative)?)?;
    assert_eq!(saved["fact"]["version"], 1);
    assert_eq!(saved["fact"]["evidence"][0]["revision"], 1);
    assert_eq!(
        store
            .records("owner2", "local", &actor)
            .facts(Default::default())?,
        json!({"facts":[]})
    );
    assert_eq!(
        store
            .records("owner", "other", &actor)
            .facts(Default::default())?,
        json!({"facts":[]})
    );
    Ok(())
}

#[test]
fn fact_correction_invalidation_dates_and_history_use_latest_version() -> Result<()> {
    let store = store()?;
    let actor = demo_actor();
    let records = store.records("owner", "local", &actor);
    let reference = archive(&store, "local", "a", "绿茶", Some(&actor))?;
    let mut input = fact(&reference);
    input["valid_from"] = json!("2021-01-01");
    input["valid_until"] = json!("2021-01-01");
    invalid(records.upsert_fact(from_value(input.clone())?).unwrap_err());
    input["valid_until"] = json!("2099-01-01");
    let saved = records.upsert_fact(from_value(input.clone())?)?;
    assert_eq!(
        records.facts(from_value(json!({"query":"绿", "category":"preference"}))?)?["facts"][0],
        saved["fact"]
    );
    let err = records.upsert_fact(from_value(input.clone())?).unwrap_err();
    assert_eq!(
        err.downcast_ref::<RecordError>(),
        Some(&RecordError::Conflict)
    );
    input["expected_version"] = json!(1);
    input["value"] = json!("乌龙茶");
    input["valid_until"] = json!("2021-02-01");
    assert_eq!(
        records.correct_fact(from_value(input)?)?["fact"]["version"],
        2
    );
    assert_eq!(records.facts(Default::default())?, json!({"facts":[]}));
    let withdraw = json!({"fact_key":"drink","expected_version":2,"invalidate":true});
    assert_eq!(
        records.correct_fact(from_value(withdraw)?)?["fact"]["status"],
        "invalidated"
    );
    let page = records.facts(from_value(
        json!({"fact_key":"drink","include_history":true,"before_version":3}),
    )?)?;
    assert_eq!(page["facts"][0]["version"], 2);
    assert_eq!(page["facts"][1], saved["fact"]);
    assert_eq!(records.facts(Default::default())?, json!({"facts":[]}));
    Ok(())
}

#[test]
fn concurrent_corrections_cannot_both_replace_the_same_version() -> Result<()> {
    use std::sync::{Arc, Barrier};
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("records.db");
    let store = Store::open(&db, "local".into())?;
    let actor = demo_actor();
    let reference = archive(&store, "local", "a", "绿茶", Some(&actor))?;
    let records = store.records("owner", "local", &actor);
    records.upsert_fact(from_value(fact(&reference))?)?;
    let barrier = Arc::new(Barrier::new(2));
    let mut writers = Vec::new();
    for value in ["乌龙茶", "红茶"] {
        let writer = Store::open(&db, "local".into())?;
        let start = barrier.clone();
        let mut input = fact(&reference);
        input["value"] = json!(value);
        input["expected_version"] = json!(1);
        let correction = from_value(input)?;
        writers.push(std::thread::spawn(move || {
            start.wait();
            writer
                .records("owner", "local", &demo_actor())
                .correct_fact(correction)
        }));
    }
    let mut saved = Vec::new();
    for writer in writers {
        match writer.join().unwrap() {
            Ok(record) => saved.push(record),
            Err(err) => assert_eq!(
                err.downcast_ref::<RecordError>(),
                Some(&RecordError::Conflict)
            ),
        }
    }
    assert_eq!(saved.len(), 1);
    let result = records.facts(Default::default())?;
    assert_eq!(result["facts"][0], saved[0]["fact"]);
    assert_eq!(result["facts"][0]["version"], 2);
    Ok(())
}

#[test]
fn episodes_require_exact_memory_coverage_and_search_only_current_fields() -> Result<()> {
    let store = store()?;
    let actor = demo_actor();
    let records = store.records("owner", "local", &actor);
    let first = archive(&store, "local", "a", "选茶", Some(&actor))?;
    let second = archive(&store, "local", "b", "喝茶", Some(&actor))?;
    let mut input = episode(&first);
    for (k, v) in [
        ("memory_ids", json!([])),
        (
            "memory_ids",
            json!([first["memory_id"], second["memory_id"]]),
        ),
        ("ended_at", json!(99)),
        ("topics", json!([])),
        ("participants", json!(["我", "我"])),
    ] {
        let mut bad = input.clone();
        bad[k] = v;
        invalid(records.upsert_episode(from_value(bad)?).unwrap_err());
    }
    let first_version = records.upsert_episode(from_value(input.clone())?)?;
    input["memory_ids"] = json!([first["memory_id"], second["memory_id"]]);
    input["evidence"] = json!([first, second]);
    input["status"] = json!("resolved");
    input["expected_version"] = json!(1);
    let updated = records.upsert_episode(from_value(input)?)?;
    assert_eq!(
        records.episodes(from_value(json!({"status":"completed"}))?)?,
        json!({"episodes":[]})
    );
    assert_eq!(
        records.episodes(from_value(
            json!({"participant":"阿宁","topic":"周末","query":"选了"})
        )?)?["episodes"][0],
        updated["episode"]
    );
    let get = json!({"episode_id":"drink","include_history":true});
    let got = records.episode(from_value(get.clone())?)?;
    assert_eq!(got["episode"]["version"], 2);
    assert_eq!(got["history"], json!([first_version["episode"]]));
    missing(
        store
            .records("another", "local", &actor)
            .episode(from_value(get.clone())?)
            .unwrap_err(),
    );
    store.delete(second["memory_id"].as_i64().unwrap())?;
    assert_eq!(
        records.episodes(Default::default())?,
        json!({"episodes":[]})
    );
    missing(records.episode(from_value(get)?).unwrap_err());
    assert!(!store.db.prepare("PRAGMA foreign_key_check")?.exists([])?);
    Ok(())
}

#[test]
fn withdrawing_one_of_two_batches_cannot_revive_a_previous_version() -> Result<()> {
    let store = store()?;
    let actor = demo_actor();
    let records = store.records("owner", "local", &actor);
    let a = archive(&store, "local", "a", "同一摘要", Some(&actor))?;
    let b = archive(&store, "local", "b", "同一摘要", Some(&actor))?;
    assert_eq!(a["memory_id"], b["memory_id"]);
    records.upsert_fact(from_value(fact(&a))?)?;
    let mut edit = fact(&b);
    edit["expected_version"] = json!(1);
    edit["evidence"] = json!([a, b]);
    records.correct_fact(from_value(edit)?)?;
    store.forget_batch("local", "b")?;
    let replacement = archive(&store, "local", "b", "同一摘要", Some(&actor))?;
    assert_ne!(replacement["source_seq"], b["source_seq"]);
    assert_eq!(records.facts(Default::default())?, json!({"facts":[]}));
    missing(
        records
            .facts(from_value(
                json!({"fact_key":"drink","include_history":true}),
            )?)
            .unwrap_err(),
    );
    let mut request = fact(&replacement);
    let stale = records
        .upsert_fact(from_value(request.clone())?)
        .unwrap_err();
    assert_eq!(
        stale.downcast_ref::<RecordError>(),
        Some(&RecordError::Conflict)
    );
    request["expected_version"] = json!(2);
    request["value"] = json!("新的绿茶偏好");
    let fresh = records.upsert_fact(from_value(request)?)?;
    assert_eq!(fresh["fact"]["version"], 3);
    assert_eq!(
        records.facts(Default::default())?["facts"],
        json!([fresh["fact"]])
    );
    let history = records.facts(from_value(
        json!({"fact_key":"drink","include_history":true}),
    )?)?;
    let versions: Vec<_> = history["facts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| &f["version"])
        .collect();
    assert_eq!(versions, [&json!(3), &json!(1)]);
    assert!(
        store
            .db
            .prepare("SELECT 1 FROM personal_record_versions WHERE version=2 AND body IS NULL")?
            .exists([])?
    );
    Ok(())
}

#[test]
fn evidence_expiry_revision_and_author_are_rechecked_on_reads() -> Result<()> {
    for mutation in [
        "valid_until='2000-01-01'",
        "valid_from='2099-01-01'",
        "superseded_at='2000-01-01'",
        "revision=revision+1",
        "author",
    ] {
        let store = store()?;
        let actor = demo_actor();
        let records = store.records("owner", "local", &actor);
        let reference = archive(&store, "local", "a", "绿茶", Some(&actor))?;
        records.upsert_fact(from_value(fact(&reference))?)?;
        records.upsert_episode(from_value(episode(&reference))?)?;
        if mutation == "author" {
            store
                .db
                .execute("UPDATE astrbot_sources SET actor_node_id=NULL", [])?;
        } else {
            store
                .db
                .execute(&format!("UPDATE memories SET {mutation}"), [])?;
        }
        assert_eq!(
            records.episodes(Default::default())?,
            json!({"episodes":[]})
        );
        assert_eq!(records.facts(Default::default())?, json!({"facts":[]}));
        if !mutation.starts_with("revision") {
            invalid(
                store
                    .records("other", "local", &actor)
                    .upsert_fact(from_value(fact(&reference))?)
                    .unwrap_err(),
            );
        }
    }
    Ok(())
}

fn router(service: &MemoryTools, client: &str) -> Router {
    crate::astrbot::routes(service.clone(), 16 * 1024).layer(Extension(crate::HistoryGrant {
        client: client.into(),
        unique_client: true,
        sources: Default::default(),
        all: true,
        linked_only: false,
        history_semantic: false,
        retired: Default::default(),
        recognition_providers: Default::default(),
        group_recognition_adapters: Default::default(),
        identity_inference: false,
    }))
}

async fn call(router: &Router, op: &str, mut payload: Value, expected: StatusCode) -> Value {
    payload["scope"] = json!({"adapter":"bot","conversation":"room","persona":"main","sender":"7"});
    payload["actor"] = json!({"provider":"demo","account":"7"});
    let request = Request::post(format!("/astrbot/{op}"))
        .header("content-type", "application/json")
        .body(Body::from(payload.to_string()))
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let code = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 65536)
        .await
        .unwrap();
    assert_eq!(code, expected, "{op}: {bytes:?}");
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn routes_share_the_personal_scope_and_do_not_leak_database_errors() -> Result<()> {
    let service = MemoryTools::new(store()?);
    let app = router(&service, "one");
    let other = router(&service, "two");
    let batch = json!({"batch_id":"a", "summary":"绿茶",
        "messages":[{"id":"m1","role":"user","content":"喜欢绿茶"}]});
    let saved = call(&app, "remember", batch, StatusCode::OK).await;
    let reference = json!({"memory_id":saved["id"],"source_seq":1});
    let request = fact(&reference);
    let saved = call(&app, "person_fact_upsert", request.clone(), StatusCode::OK).await;
    assert_eq!(saved["fact"]["version"], 1);
    call(
        &app,
        "person_fact_upsert",
        request.clone(),
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(
        call(&other, "person_facts", json!({}), StatusCode::OK).await,
        json!({"facts":[]})
    );
    let mut replacement = request;
    replacement["expected_version"] = json!(1);
    replacement["value"] = json!("奶茶");
    call(&app, "person_fact_correct", replacement, StatusCode::OK).await;
    call(
        &app,
        "person_fact_correct",
        json!({"fact_key":"drink","expected_version":2,"invalidate":true}),
        StatusCode::OK,
    )
    .await;
    assert_eq!(
        call(&app, "person_facts", json!({}), StatusCode::OK).await,
        json!({"facts":[]})
    );
    let episode = call(&app, "episodes/upsert", episode(&reference), StatusCode::OK).await;
    assert_eq!(
        call(
            &app,
            "episodes/search",
            json!({"topic":"周末"}),
            StatusCode::OK
        )
        .await["episodes"][0],
        episode["episode"]
    );
    let get = json!({"episode_id":"drink"});
    assert_eq!(
        call(&app, "episodes/get", get.clone(), StatusCode::OK).await,
        episode
    );
    call(&other, "episodes/get", get, StatusCode::NOT_FOUND).await;
    call(
        &app,
        "person_facts",
        json!({"channel":true}),
        StatusCode::BAD_REQUEST,
    )
    .await;
    let error = call(
        &app,
        "person_fact_upsert",
        json!({"value":"secret"}),
        StatusCode::UNPROCESSABLE_ENTITY,
    )
    .await;
    assert_eq!(error, json!({"error":"invalid personal record request"}));
    Ok(())
}

#[tokio::test]
async fn feedback_retiring_a_summary_blocks_both_record_types_and_history() -> Result<()> {
    let app = router(&MemoryTools::new(store()?), "one");
    let mut references = Vec::new();
    for (seq, text) in [(1, "爱喝绿茶"), (2, "现在不喝茶了")] {
        let batch = json!({"batch_id":format!("b{seq}"),"summary":text,
            "messages":[{"id":format!("m{seq}"),"role":"user","content":text}]});
        let saved = call(&app, "remember", batch, StatusCode::OK).await;
        references.push(json!({"memory_id":saved["id"], "source_seq":seq}));
    }
    call(
        &app,
        "person_fact_upsert",
        fact(&references[0]),
        StatusCode::OK,
    )
    .await;
    call(
        &app,
        "episodes/upsert",
        episode(&references[0]),
        StatusCode::OK,
    )
    .await;
    let feedback = json!({"memory_id":references[0]["memory_id"], "expected_revision":1,
        "action":"contradicted", "evidence":references[1]});
    call(&app, "feedback", feedback, StatusCode::OK).await;
    assert_eq!(
        call(&app, "person_facts", json!({}), StatusCode::OK).await,
        json!({"facts":[]})
    );
    call(
        &app,
        "person_facts",
        json!({"fact_key":"drink", "include_history":true}),
        StatusCode::NOT_FOUND,
    )
    .await;
    call(
        &app,
        "episodes/get",
        json!({"episode_id":"drink", "include_history":true}),
        StatusCode::NOT_FOUND,
    )
    .await;
    Ok(())
}
