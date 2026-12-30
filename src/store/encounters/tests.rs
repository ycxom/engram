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

const ENDPOINT: &str = "/engram/encounters";

fn request() -> Value {
    json!({"scope":{"adapter":"tyxo:qq:11", "conversation":"group:777", "persona":"test", "sender":"123"},
           "provider":"qq", "bot_account":"11", "accounts":["456", "789"]})
}

// Exercise the real HTTP identity mapping with no per-client feature settings.
fn app_with_encounters(enabled: bool) -> Result<Router> {
    let config = crate::parse_config(&json!({
        "http":{"adapter_tokens":[
            {"name":"client", "token":"unit-a"},
            {"name":"other", "token":"unit-b"}
        ]},
        "settings":{"features":{"encounters":enabled},"social":{"bindings":[
            {"id":"companion", "label":"别名", "client":"other", "adapter":"companion",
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

fn app() -> Result<Router> {
    app_with_encounters(true)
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
async fn authenticated_clients_share_the_operational_switch_and_validate_sender() -> Result<()> {
    let app = app()?;
    let mut args = request();
    assert_eq!(
        post(&app, "unknown", ENDPOINT, &args).await.0,
        StatusCode::UNAUTHORIZED
    );
    let disabled = app_with_encounters(false)?;
    for token in ["unit-a", "unit-b"] {
        assert_eq!(
            post(&disabled, token, ENDPOINT, &args).await.0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(post(&app, token, ENDPOINT, &args).await.0, StatusCode::OK);
    }
    args["scope"]["adapter"] = json!("tyxo:qq:111");
    assert_eq!(
        post(&app, "unit-a", ENDPOINT, &args).await.0,
        StatusCode::OK
    );
    for adapter in ["*", "adapter:*", "g:shared", "", " desk", "a\nb"] {
        args["scope"]["adapter"] = json!(adapter);
        assert_eq!(
            post(&app, "unit-a", ENDPOINT, &args).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    // The sender of a recall or identity request must still match its actor.
    for path in ["/engram/recall", "/engram/identity"] {
        let mut args =
            json!({"scope":request()["scope"], "actor":{"provider":"qq", "account":"456"}});
        if path.ends_with("identity") {
            args["action"] = json!("list");
            args["providers"] = json!(["qq", "other"]);
        } else {
            args["query"] = json!("hello");
            args["recognition"] = json!(true);
        }
        assert_eq!(
            post(&app, "unit-a", path, &args).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    Ok(())
}

#[tokio::test]
async fn only_unaliased_groups_and_distinct_individual_accounts() -> Result<()> {
    let app = app()?;
    for accounts in [
        json!([]),
        json!(["456", "456"]),
        json!(["11"]),
        json!([456]),
        json!([""]),
        json!(["g:merged"]),
        json!(["user:*"]),
        json!(["user\0X"]),
        json!(["123 "]),
        json!(["a".repeat(513)]),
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
        ("adapter", json!("a".repeat(513))),
        ("conversation", json!("private:777")),
        ("conversation", json!("group:")),
        ("conversation", json!("group: ")),
        ("conversation", json!("group: room")),
        ("conversation", json!("group:*")),
        ("conversation", json!("unknown:777")),
        ("sender", json!("g:123")),
        ("sender", json!("123\t")),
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
    for field in ["channel", "actor", "extra", "shared", "sender_account"] {
        let mut args = request();
        args[field] = json!(false);
        assert_eq!(
            post(&app, "unit-a", ENDPOINT, &args).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    for field in ["provider", "bot_account"] {
        let mut args = request();
        args.as_object_mut().unwrap().remove(field);
        assert_eq!(
            post(&app, "unit-a", ENDPOINT, &args).await.0,
            StatusCode::BAD_REQUEST
        );
        let limit = if field == "provider" { 64 } else { 512 };
        for invalid in [
            json!(null),
            json!(1),
            json!(""),
            json!("*"),
            json!(" a"),
            json!("a\nb"),
            json!("a".repeat(limit + 1)),
        ] {
            args[field] = invalid;
            assert_eq!(
                post(&app, "unit-a", ENDPOINT, &args).await.0,
                StatusCode::BAD_REQUEST,
                "{args}"
            );
        }
    }
    let mut positional = request();
    positional["scope"] = json!(["tyxo:qq:11", "group:777", "test", "123"]);
    for args in [
        json!([request()["scope"], "qq", "11", ["123"]]),
        positional,
        json!({"scope":request()["scope"], "accounts":["123"]}),
    ] {
        assert_eq!(
            post(&app, "unit-a", ENDPOINT, &args).await.0,
            StatusCode::BAD_REQUEST,
            "{args}"
        );
    }
    let mut args = request();
    args["accounts"] = json!([
        "01",
        "1",
        "0",
        "Alex",
        "alex",
        "成员:６",
        "123",
        "18446744073709551616"
    ]);
    let empty = json!({"here":false,"elsewhere":false,"mentioned":false});
    assert_eq!(
        post(&app, "unit-a", ENDPOINT, &args).await,
        (StatusCode::OK, json!({"encounters":vec![empty;8]}))
    );
    Ok(())
}

#[tokio::test]
async fn flags_follow_accounts_across_personas_and_ignore_unrelated_bindings() -> Result<()> {
    let app = app()?;
    for (bot, chat, persona, account, name) in [
        ("11", "group:777", "a", "456", "小蓝"),
        ("11", "group:888", "b", "456", "改过名"),
        ("11", "group:777", "a", "789", "小蓝"),
        ("11", "group:777", "b", "789", "小蓝"),
        ("11", "group:999", "a", "123", "发问者"),
        ("11", "private:900", "test", "900", "小蓝"),
        ("111", "group:777", "test", "900", "小蓝"),
        ("11", "group:", "test", "900", "小蓝"),
        ("11", "group:888", "test", "321", "有绑定"),
    ] {
        let body = json!({
            "scope":{"adapter":format!("tyxo:qq:{bot}"),"conversation":chat,"persona":persona,"sender":account},
            "batch_id":"test", "summary":"不能泄露的群聊原文 @小蓝", "messages":[{"id":"1","role":"user","content":"你好"}],
            "actor":{"provider":"qq","account":account,"display_name":name}
        });
        assert_eq!(
            post(&app, "unit-b", "/engram/remember", &body).await.0,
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
            json!({"encounters":[here,there,both,none,there]})
        )
    );
    args["scope"]["sender"] = json!("321");
    args["scope"]["conversation"] = json!("group:888");
    for token in ["unit-a", "unit-b"] {
        assert_eq!(
            post(&app, token, ENDPOINT, &args).await,
            (
                StatusCode::OK,
                json!({"encounters":[there,there,both,none,here]})
            )
        );
    }
    Ok(())
}

#[tokio::test]
async fn opaque_ids_are_exact_and_never_derived_from_adapter_or_display_name() -> Result<()> {
    let app = app()?;
    let mut args = json!({
        "scope":{"adapter":"desk-α", "conversation":"group:space:音乐", "persona":"p", "sender":"user@home"},
        "provider":"chat:app-A", "bot_account":"robot-A", "accounts":["User-01", "user-01", "01", "1"]
    });
    for (provider, adapter, chat, account) in [
        ("chat:app-A", "desk-α", "group:space:音乐", "User-01"),
        ("chat:app-A", "desk-α", "group:space:电影", "01"),
        ("chat:app-B", "desk-α", "group:space:电影", "User-01"),
        ("chat:app-A", "desk-β", "group:space:音乐", "user-01"),
        ("chat:app-A", "desk-α", "private:space:音乐", "1"),
    ] {
        let body = json!({
            "scope":{"adapter":adapter,"conversation":chat,"persona":"old","sender":account},
            "actor":{"provider":provider,"account":account,"display_name":"小蓝"},
            "batch_id":"test", "summary":"User-01 和 user-01", "messages":[{"id":"1","role":"user","content":"你好"}]
        });
        assert_eq!(
            post(&app, "unit-a", "/engram/remember", &body).await.0,
            StatusCode::OK
        );
    }
    let none = json!({"here":false,"elsewhere":false,"mentioned":false});
    let here = json!({"here":true,"elsewhere":false,"mentioned":false});
    let there = json!({"here":false,"elsewhere":true,"mentioned":false});
    for path in [ENDPOINT, "/astrbot/encounters"] {
        assert_eq!(
            post(&app, "unit-a", path, &args).await,
            (StatusCode::OK, json!({"encounters":[here,none,there,none]}))
        );
    }
    args["provider"] = json!("chat:app-B");
    assert_eq!(
        post(&app, "unit-a", ENDPOINT, &args).await,
        (StatusCode::OK, json!({"encounters":[there,none,none,none]}))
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
    let rows = store.group_encounters("tyxo:qq:11", "group:777", "qq", "11", &[account.into()])?;
    Ok((rows[0].here, rows[0].elsewhere, rows[0].mentioned))
}

const NONE: (bool, bool, bool) = (false, false, false);

#[test]
fn neither_inferred_nor_confirmed_person_links_prove_an_encounter() -> Result<()> {
    let store = Store::open(Path::new(":memory:"), "base".into())?;
    for (chat, provider) in [("group:777", "qq"), ("group:888", "other")] {
        let ns = format!(
            "\0engram:{}",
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
        remember(&store, &format!("\0engram:{scope}"), "qq")?;
    }
    let scope = json!(["base", "tyxo:qq:11", "group:777", "a", "456"]);
    remember(&store, &scope.to_string(), "qq")?;
    remember(&store, &format!("\0engram:{scope}"), "other")?;
    assert_eq!(flags(&store, "456")?, NONE);
    let ns = format!(
        "\0engram:{}",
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
    for sql in [
        "UPDATE memory_batches SET multi_author=1",
        "UPDATE memory_batches SET multi_author=0,profile_adapter='tyxo:qq:12'",
    ] {
        store.db.execute(sql, [])?;
        assert_eq!(flags(&store, "456")?, NONE);
    }
    store
        .db
        .execute("UPDATE memory_batches SET profile_adapter='tyxo:qq:11'", [])?;
    assert_eq!(flags(&store, "456")?, (true, false, false));
    assert!(!store.forget_batch(&ns, "user")?.summary_deleted);
    assert_eq!(flags(&store, "456")?, NONE);
    Ok(())
}

#[test]
fn expired_superseded_and_removed_speech_is_not_recognized() -> Result<()> {
    let store = Store::open(Path::new(":memory:"), "base".into())?;
    let ns = format!(
        "\0engram:{}",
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
        json!(["base", "tyxo:qq:11", "group:888", "a", "11"]),
        json!(["base", "tyxo:qq:11", "group:888", "a", "g:merged"]),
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
    let other =
        store.group_encounters("tyxo:qq:11", "group:777", "other", "11", &["456".into()])?;
    assert!(!other[0].mentioned);
    store.db.execute(
        "UPDATE person_links SET provider='other',account='user-01'",
        [],
    )?;
    let alternate = store.group_encounters(
        "tyxo:qq:11",
        "group:777",
        "other",
        "11",
        &["user-01".into()],
    )?;
    assert!(alternate[0].mentioned && !alternate[0].here && !alternate[0].elsewhere);
    assert_eq!(flags(&store, "456")?, NONE);
    store
        .db
        .execute("UPDATE person_links SET provider='qq',account='456'", [])?;
    store
        .settings
        .social
        .bindings
        .push(serde_json::from_value(json!({
            "id":"b", "client":"other", "label":"已绑定", "adapter":"tyxo:qq:11",
            "conversation":"group:888", "persona":"a", "sender":"123"
        }))?);
    assert_eq!(flags(&store, "456")?, (false, false, true));
    store.settings.social.bindings.clear();
    store
        .db
        .execute("UPDATE graph_edges SET expires_at=0", [])?;
    assert_eq!(flags(&store, "456")?, NONE);
    store
        .db
        .execute("UPDATE graph_edges SET expires_at=NULL", [])?;
    let ns = format!(
        "\0engram:{}",
        json!(["base", "tyxo:qq:11", "group:777", "b", "456"])
    );
    remember(&store, &ns, "qq")?;
    assert_eq!(flags(&store, "456")?, (true, false, true));
    store.update(memory.id, "周末休息")?;
    assert_eq!(flags(&store, "456")?, (true, false, false));
    Ok(())
}
