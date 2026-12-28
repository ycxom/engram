use super::*;
use crate::{
    HttpRoutes,
    store::{MemType, SourceMessage, Validity, actors::Actor},
    tools::MemoryTools,
};
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use std::path::Path;
use tower::ServiceExt;

const ENDPOINT: &str = "/astrbot/encounters";

fn request() -> Value {
    json!({"scope":{"adapter":"tyxo:qq:11", "conversation":"group:777", "persona":"test", "sender":"123"},
           "accounts":["456", "789"]})
}

// Exercise the real HTTP access layer, including the token-to-extension mapping.
fn app() -> Result<Router> {
    let config = crate::parse_config(&json!({
        "http":{"adapter_tokens":[
            {"name":"client", "token":"unit-a", "recognition_providers":["qq"],
             "identity_inference":true, "group_recognition_adapters":["tyxo:qq:11"]},
            {"name":"other", "token":"unit-b", "recognition_providers":["qq"],
             "group_recognition_adapters":["tyxo:qq:11"]},
            {"name":"legacy", "token":"unit-c", "recognition_providers":["qq"], "identity_inference":true},
            {"name":"other-provider", "token":"unit-d", "recognition_providers":["telegram"],
             "group_recognition_adapters":["tyxo:qq:11"]}
        ]},
        "settings":{"social":{"enabled":false, "bindings":[
            {"id":"protected", "label":"Protected", "client":"other", "adapter":"companion",
             "related_adapters":["tyxo:qq:11"], "conversation":"group:888", "persona":"test", "sender":"321"}
        ]}}
    }))?;
    let service = MemoryTools::new(Store::open_with(
        Path::new(":memory:"),
        config.namespace,
        config.settings,
    )?);
    let http = HttpRoutes::new(&service, &config.http, &service.settings().body)?;
    Ok(http.active.read().unwrap().router.clone())
}

async fn post(app: &Router, token: &str, path: &str, body: &Value) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::post(path)
                .header("host", "localhost")
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 65536)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

#[tokio::test]
async fn exact_adapter_and_provider_are_both_required() -> Result<()> {
    let app = app()?;
    let mut args = request();
    assert_eq!(
        post(&app, "unknown", ENDPOINT, &args).await.0,
        StatusCode::UNAUTHORIZED
    );
    for token in ["unit-c", "unit-d"] {
        assert_eq!(
            post(&app, token, ENDPOINT, &args).await.0,
            StatusCode::FORBIDDEN
        );
    }
    args["scope"]["adapter"] = json!("tyxo:qq:111");
    assert_eq!(
        post(&app, "unit-a", ENDPOINT, &args).await.0,
        StatusCode::FORBIDDEN
    );
    for adapter in [
        "*",
        "tyxo:qq:*",
        "tyxo:qq:0",
        "tyxo:qq:01",
        "tyxo:qq:+11",
        "qq:11",
    ] {
        assert!(
            crate::parse_config(&json!({"http":{"adapter_tokens":[{
                "name":"test", "token":"unit-invalid", "group_recognition_adapters":[adapter]
            }]}}))
            .is_err()
        );
    }
    // The new grant never permits asking about someone else through a sender-only API.
    for path in ["/astrbot/recall", "/astrbot/identity"] {
        let mut args =
            json!({"scope":request()["scope"], "actor":{"provider":"qq", "account":"456"}});
        if path.ends_with("identity") {
            args["action"] = json!("list");
        } else {
            args["query"] = json!("hello");
        }
        assert_eq!(
            post(&app, "unit-a", path, &args).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    Ok(())
}

#[tokio::test]
async fn unaliased_qq_groups_and_distinct_real_accounts_only() -> Result<()> {
    let app = app()?;
    for accounts in [
        json!([]),
        json!(["456", "456"]),
        json!(["11"]),
        json!([456]),
        json!(["0"]),
        json!(["0456"]),
        json!(["+456"]),
        json!(["-1"]),
        json!(["４５６"]),
        json!(["123 "]),
        json!(["18446744073709551616"]),
        json!(["1", "2", "3", "4", "5", "6", "7", "8", "9"]),
    ] {
        let mut args = request();
        args["accounts"] = accounts;
        assert_eq!(
            post(&app, "unit-a", ENDPOINT, &args).await.0,
            StatusCode::BAD_REQUEST,
            "{args}"
        );
    }
    for (field, value) in [
        ("adapter", json!("tyxo:qq:011")),
        ("conversation", json!("private:777")),
        ("conversation", json!("group:0")),
        ("conversation", json!("group:777:1")),
        ("sender", json!("123x")),
        ("sender", json!("11")),
        ("persona", json!(" \n")),
        ("bot", json!(null)),
        ("sender_account", json!("qq:123")),
        ("channel", json!(false)),
        ("extra", json!(true)),
    ] {
        let mut args = request();
        args["scope"][field] = value;
        assert_eq!(
            post(&app, "unit-a", ENDPOINT, &args).await.0,
            StatusCode::BAD_REQUEST,
            "{args}"
        );
    }
    for field in ["channel", "actor", "extra"] {
        let mut args = request();
        args[field] = json!(false);
        assert_eq!(
            post(&app, "unit-a", ENDPOINT, &args).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    for args in [
        json!([request()["scope"], ["123"]]),
        json!({"scope":["tyxo:qq:11","group:777","test","123"], "accounts":["123"]}),
    ] {
        assert_eq!(
            post(&app, "unit-a", ENDPOINT, &args).await.0,
            StatusCode::BAD_REQUEST,
            "{args}"
        );
    }
    let mut args = request();
    args["accounts"] = json!(["1", "2", "3", "4", "5", "6", "123", "18446744073709551615"]);
    let empty = json!({"here":false,"elsewhere":false,"mentioned":false});
    assert_eq!(
        post(&app, "unit-a", ENDPOINT, &args).await,
        (StatusCode::OK, json!({"encounters":vec![empty;8]}))
    );
    Ok(())
}

#[tokio::test]
async fn ordered_flags_follow_accounts_across_personas_and_respect_bindings() -> Result<()> {
    let app = app()?;
    for (bot, chat, persona, account, name) in [
        ("11", "group:777", "a", "456", "小蓝"),
        ("11", "group:888", "b", "456", "改过名"),
        ("11", "group:777", "a", "789", "小蓝"),
        ("11", "group:777", "b", "789", "小蓝"),
        ("11", "group:999", "a", "123", "发问者"),
        ("11", "private:900", "test", "900", "小蓝"),
        ("111", "group:777", "test", "900", "小蓝"),
        ("11", "group:0888", "test", "900", "小蓝"),
        ("11", "group:888", "test", "321", "受保护"),
    ] {
        let body = json!({
            "scope":{"adapter":format!("tyxo:qq:{bot}"),"conversation":chat,"persona":persona,"sender":account},
            "batch_id":"test", "summary":"不能泄露的群聊原文 @小蓝", "messages":[{"id":"1","role":"user","content":"你好"}],
            "actor":{"provider":"qq","account":account,"display_name":name}
        });
        assert_eq!(
            post(&app, "unit-b", "/astrbot/remember", &body).await.0,
            StatusCode::OK
        );
    }
    let mut args = request();
    args["accounts"] = json!(["789", "123", "456", "900", "321"]);
    let none = json!({"here":false,"elsewhere":false,"mentioned":false});
    let here = json!({"here":true,"elsewhere":false,"mentioned":false});
    let there = json!({"here":false,"elsewhere":true,"mentioned":false});
    let both = json!({"here":true,"elsewhere":true,"mentioned":false});
    assert_eq!(
        post(&app, "unit-a", ENDPOINT, &args).await,
        (
            StatusCode::OK,
            json!({"encounters":[here,there,both,none,none]})
        )
    );
    args["scope"]["sender"] = json!("321");
    args["scope"]["conversation"] = json!("group:888");
    assert_eq!(
        post(&app, "unit-a", ENDPOINT, &args).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(&app, "unit-b", ENDPOINT, &args).await,
        (
            StatusCode::OK,
            json!({"encounters":[there,there,both,none,here]})
        )
    );
    Ok(())
}

fn remember(store: &Store, ns: &str, provider: &str) -> Result<i64> {
    let actor = Actor {
        provider: provider.into(),
        account: "456".into(),
        display_name: "小蓝".into(),
        alias: "小羽".into(),
    };
    Ok(store
        .remember_with_context(
            ns,
            "user",
            "周末野餐",
            &[SourceMessage {
                occurred_at: None,
                id: "1".into(),
                role: "user".into(),
                content: "一起去野餐".into(),
            }],
            None,
            Validity::default(),
            MemType::Factual,
            Some(&actor),
        )?
        .0)
}

fn flags(store: &Store, account: &str) -> Result<(bool, bool, bool)> {
    let rows = store.group_encounters("tyxo:qq:11", "group:777", &[account.into()], "client")?;
    Ok((rows[0].here, rows[0].elsewhere, rows[0].mentioned))
}

const NONE: (bool, bool, bool) = (false, false, false);

#[test]
fn neither_inferred_nor_confirmed_person_links_prove_a_qq_encounter() -> Result<()> {
    let store = Store::open(Path::new(":memory:"), "base".into())?;
    for (chat, provider) in [("group:777", "qq"), ("group:888", "other")] {
        let ns = format!(
            "\0astrbot:{}",
            json!(["base", "tyxo:qq:11", chat, "a", "456"])
        );
        remember(&store, &ns, provider)?;
    }
    let actor = serde_json::from_value(json!({"provider":"qq","account":"456","alias":"小羽"}))?;
    let providers = ["qq".into(), "other".into()];
    let candidates = json!(store.identity_candidates(&actor, &providers)?);
    let id = candidates[0]["id"].as_str().unwrap();
    assert!(store.identity_decide(&actor, &providers, id, "link")?);
    assert_eq!(flags(&store, "456")?, (true, false, false));
    assert!(store.identity_decide(&actor, &providers, "", "deny")?);
    let qq = store.account_person("qq", "456")?.unwrap();
    let other = store.account_person("other", "456")?.unwrap();
    store.people_link(&qq, &other)?;
    assert_eq!(flags(&store, "456")?, (true, false, false));
    Ok(())
}

#[test]
fn exact_namespace_sender_provider_and_live_batch_are_required() -> Result<()> {
    let store = Store::open(Path::new(":memory:"), "base".into())?;
    for scope in [
        json!(["other", "tyxo:qq:11", "group:777", "a", "456"]),
        json!(["base", "tyxo:qq:11", "group:777", "a", "789"]),
        json!(["base", "tyxo:qq:11", "group:777", "a", null]),
        json!(["base", "tyxo:qq:11", null, "a", null]),
        json!(["base", "tyxo:qq:11", "group:777", "a", "456", "extra"]),
        json!(["base", "tyxo:qq:11", "group:777", "a", "g:merged"]),
    ] {
        remember(&store, &format!("\0astrbot:{scope}"), "qq")?;
    }
    let scope = json!(["base", "tyxo:qq:11", "group:777", "a", "456"]);
    remember(&store, &scope.to_string(), "qq")?;
    remember(&store, &format!("\0astrbot:{scope}"), "other")?;
    assert_eq!(flags(&store, "456")?, NONE);
    let ns = format!(
        "\0astrbot:{}",
        json!(["base", "tyxo:qq:11", "group:777", "b", "456"])
    );
    let id = remember(&store, &ns, "qq")?;
    let (duplicate, _) = store.remember(
        &ns,
        "assistant",
        "周末野餐",
        &[SourceMessage {
            occurred_at: None,
            id: "2".into(),
            role: "assistant".into(),
            content: "好的".into(),
        }],
    )?;
    assert_eq!(id, duplicate);
    assert_eq!(flags(&store, "456")?, (true, false, false));
    assert!(!store.forget_batch(&ns, "user")?.summary_deleted);
    assert_eq!(flags(&store, "456")?, NONE);
    Ok(())
}

#[test]
fn expired_superseded_and_removed_speech_is_not_recognized() -> Result<()> {
    let store = Store::open(Path::new(":memory:"), "base".into())?;
    let ns = format!(
        "\0astrbot:{}",
        json!(["base", "tyxo:qq:11", "group:888", "a", "456"])
    );
    let id = remember(&store, &ns, "qq")?;
    for sql in [
        "UPDATE graph_edges SET expires_at=unixepoch()",
        "UPDATE memories SET valid_from='2999-01-01'",
        "UPDATE memories SET valid_until='2000-01-01'",
        "UPDATE memories SET superseded_at='2000-01-01'",
    ] {
        assert_eq!(flags(&store, "456")?, (false, true, false));
        store.db.execute(sql, [])?;
        assert_eq!(flags(&store, "456")?, NONE);
        store
            .db
            .execute("UPDATE graph_edges SET expires_at=NULL", [])?;
        store.db.execute(
            "UPDATE memories SET valid_from=NULL,valid_until=NULL,superseded_at=NULL",
            [],
        )?;
    }
    assert_eq!(flags(&store, "456")?, (false, true, false));
    assert!(store.delete_in(&ns, id)?);
    assert_eq!(flags(&store, "456")?, NONE);
    Ok(())
}

#[test]
fn mentions_need_verified_accounts_and_current_group_provenance() -> Result<()> {
    let mut store = Store::open(Path::new(":memory:"), "base".into())?;
    let memory = store
        .write_keyed(
            "livingmemory/Old/atom/1",
            None,
            "小蓝在场",
            "fact",
            0.9,
            None,
        )?
        .unwrap();
    store.db.execute("INSERT INTO graph_nodes(namespace,node_key,kind,label) VALUES ('base','old:1','person','小蓝')",[])?;
    store.db.execute(
        "INSERT INTO graph_edges(source_id,target_id,relation,origin,memory_id,revision,weight,confidence)
         SELECT a.id,b.id,'mentioned_in','livingmemory',?1,?2,1,0.9 FROM graph_nodes a,graph_nodes b
         WHERE a.node_key='old:1' AND b.memory_id=?1",params![memory.id,memory.revision]
    )?;
    let key = json!(["base", "tyxo:qq:11", "group:888", "a", "123"]).to_string();
    let link = "INSERT INTO history_scope_links VALUES ('import',?1,?2,?3)";
    store
        .db
        .execute(link, params![memory.id, memory.revision, key])?;
    assert_eq!(flags(&store, "456")?, NONE);
    store.db.execute("DELETE FROM history_scope_links", [])?;
    store.bind_actors(serde_json::from_value(json!({"authors":[],"mentions":[{
        "node_key":"old:1","actor":{"provider":"qq","account":"456","alias":"小蓝"}
    }]}))?)?;
    assert_eq!(flags(&store, "456")?, NONE);
    for scope in [
        json!(["other", "tyxo:qq:11", "group:888", "a", "123"]),
        json!(["base", "tyxo:qq:111", "group:888", "a", "123"]),
        json!(["base", "tyxo:qq:11", "private:123", "a", "123"]),
        json!(["base", "tyxo:qq:11", "group:888", "a", null]),
    ] {
        store
            .db
            .execute(link, params![memory.id, memory.revision, scope.to_string()])?;
    }
    store
        .db
        .execute(link, params![memory.id, memory.revision - 1, key])?;
    assert_eq!(flags(&store, "456")?, NONE);
    store.db.execute(
        "UPDATE history_scope_links SET memory_revision=?1",
        [memory.revision],
    )?;
    assert_eq!(flags(&store, "456")?, (false, false, true));
    assert_eq!(flags(&store, "123")?, NONE);
    store
        .settings
        .social
        .bindings
        .push(serde_json::from_value(json!({
            "id":"b", "client":"other", "label":"受保护", "adapter":"tyxo:qq:11",
            "conversation":"group:888", "persona":"a", "sender":"123"
        }))?);
    assert_eq!(flags(&store, "456")?, NONE);
    store.settings.social.bindings.clear();
    store
        .db
        .execute("UPDATE graph_edges SET expires_at=0", [])?;
    assert_eq!(flags(&store, "456")?, NONE);
    store
        .db
        .execute("UPDATE graph_edges SET expires_at=NULL", [])?;
    let ns = format!(
        "\0astrbot:{}",
        json!(["base", "tyxo:qq:11", "group:777", "b", "456"])
    );
    remember(&store, &ns, "qq")?;
    assert_eq!(flags(&store, "456")?, (true, false, true));
    store.update(memory.id, "周末休息")?;
    assert_eq!(flags(&store, "456")?, (true, false, false));
    Ok(())
}
