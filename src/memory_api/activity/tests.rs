use super::*;
use crate::{HttpRoutes, Store};
use axum::{body::Body, http::Request};
use serde_json::{Value, json};
use std::path::Path;
use tower::ServiceExt;

const RECORD: &str = "/engram/activity/record";
const DAILY: &str = "/engram/activity/daily";

fn app() -> Router {
    let social = serde_json::from_value(json!({"bindings":[
        {"id":"home","client":"pet","label":"桌宠","adapter":"desktop","conversation":"home","persona":"p","sender":"owner","related_adapters":["related"]},
        {"id":"room","client":"pet","label":"群聊","adapter":"desktop","conversation":"group:123","persona":"p","sender":"owner"}
    ]})).unwrap();
    let settings = Settings {
        social,
        ..Settings::default()
    };
    settings.social.validate().unwrap();
    let service =
        MemoryTools::new(Store::open_with(Path::new(":memory:"), "base".into(), settings).unwrap());
    let config = crate::parse_config(&json!({"http":{"adapter_tokens":[
        {"name":"bot", "token":"first"}, {"name":"other", "token":"second"}, {"name":"pet", "token":"desktop"}
    ]}})).unwrap();
    let http = HttpRoutes::new(&service, &config.http, &service.settings().body).unwrap();
    http.active.read().unwrap().router.clone()
}

async fn send(app: &Router, token: &str, path: &str, body: &Value) -> (StatusCode, Value) {
    let request = Request::post(path)
        .header("host", "localhost")
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 65536)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

fn event(id: &str, time: i64) -> Value {
    json!({"scope":{"adapter":"chat","conversation":"group:10","sender":"bot-id","persona":"secret"},
        "event_id":id,"occurred_at":time})
}

fn query() -> Value {
    json!({"scope":{"adapter":"desktop","conversation":"home","persona":"p","sender":"owner"},
        "sources":[{"client":"bot","adapter":"chat","conversation_prefix":"group:"}],
        "start":1000,"end":87400})
}

#[tokio::test]
async fn documented_requests_return_the_documented_group_list() {
    let app = app();
    let mut examples = include_str!("../../../docs/会话活动.md")
        .split("```json")
        .skip(1)
        .map(|block| serde_json::from_str::<Value>(block.split_once("```").unwrap().0).unwrap());
    let event = examples.next().unwrap();
    let query = examples.next().unwrap();
    let expected = examples.next().unwrap();
    assert_eq!(send(&app, "first", RECORD, &event).await.0, StatusCode::OK);
    assert_eq!(
        send(&app, "desktop", DAILY, &query).await,
        (StatusCode::OK, expected)
    );
}

#[tokio::test]
async fn counts_only_explicit_group_replies_in_exact_pairs_and_half_open_window() {
    let app = app();
    let mut first = event("opaque-id", 1000);
    first["label"] = json!("旧名");
    assert_eq!(
        send(&app, "first", RECORD, &first).await,
        (StatusCode::OK, json!({"created":true}))
    );
    first["occurred_at"] = json!(2400);
    first["scope"]["sender"] = json!("different");
    first["label"] = json!("重试");
    assert_eq!(
        send(&app, "first", "/astrbot/activity/record", &first).await,
        (StatusCode::OK, json!({"created":false}))
    );

    for (token, adapter, conversation, time, label) in [
        ("first", "chat", "group:10", 999, Some("昨天")),
        ("first", "chat", "group:10", 1100, Some("读书会")),
        ("first", "chat", "group:10", 1500, None),
        ("first", "chat", "group:10", 87400, Some("明天")),
        ("first", "chat", "private:12", 1200, Some("私聊")),
        ("first", "chat", "Group:13", 1200, Some("前缀不同")),
        ("second", "chat", "group:10", 1200, Some("错误客户端")),
        ("first", "other-chat", "group:10", 1200, Some("错误适配器")),
        ("second", "other-chat", "group:11", 87399, None),
    ] {
        let mut item = event(&time.to_string(), time);
        item["scope"]["adapter"] = json!(adapter);
        item["scope"]["conversation"] = json!(conversation);
        item["label"] = json!(label);
        assert_eq!(
            send(&app, token, RECORD, &item).await,
            (StatusCode::OK, json!({"created":true}))
        );
    }
    let mut body = query();
    body["sources"]
        .as_array_mut()
        .unwrap()
        .push(json!({"client":"other","adapter":"other-chat","conversation_prefix":"group:"}));
    let expected = json!({"items":[
        {"adapter":"other-chat","conversation":"group:11","label":null,"count":1,"last_at":87399},
        {"adapter":"chat","conversation":"group:10","label":"读书会","count":3,"last_at":1500}
    ],"truncated":false});
    for path in [DAILY, "/astrbot/activity/daily"] {
        assert_eq!(
            send(&app, "desktop", path, &body).await,
            (StatusCode::OK, expected.clone())
        );
    }
}

#[tokio::test]
async fn requires_authenticated_exact_personal_binding_and_explicit_sources() {
    let app = app();
    for path in [
        RECORD,
        DAILY,
        "/astrbot/activity/record",
        "/astrbot/activity/daily",
    ] {
        assert_eq!(
            send(&app, "unknown", path, &query()).await.0,
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(
        send(&app, "first", DAILY, &query()).await.0,
        StatusCode::FORBIDDEN
    );
    for (field, value) in [
        ("adapter", "related"),
        ("sender", "other"),
        ("persona", "other"),
        ("conversation", "group:123"),
    ] {
        let mut body = query();
        body["scope"][field] = json!(value);
        assert_eq!(
            send(&app, "desktop", DAILY, &body).await.0,
            StatusCode::FORBIDDEN
        );
    }
    for (field, value) in [
        ("sender_account", json!("alias")),
        ("bot", json!("alias")),
        ("shared", json!(true)),
    ] {
        let mut body = query();
        body["scope"][field] = value;
        assert_eq!(
            send(&app, "desktop", DAILY, &body).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    let source = query()["sources"][0].clone();
    for (field, value) in [
        ("start", json!(-1)),
        ("end", json!(1000)),
        ("end", json!(91001)),
        ("end", json!(i64::MAX)),
        ("sources", json!([])),
        ("sources", json!([source, source])),
        (
            "sources",
            json!([{"client":"*","adapter":"chat","conversation_prefix":"group:"}]),
        ),
        (
            "sources",
            json!([{"client":"bot","adapter":"chat","conversation_prefix":"private:"}]),
        ),
    ] {
        let mut body = query();
        body[field] = value;
        assert_eq!(
            send(&app, "desktop", DAILY, &body).await.0,
            StatusCode::BAD_REQUEST
        );
    }
}

#[tokio::test]
async fn rejects_shared_scopes_invalid_metadata_and_message_payloads() {
    let app = app();
    for (field, value) in [
        ("content", json!("聊天正文")),
        ("client", json!("other")),
        ("label", json!("a\nb")),
        ("event_id", json!("")),
        ("occurred_at", json!(0)),
        ("occurred_at", json!(i64::MAX)),
    ] {
        let mut body = event("a", 1000);
        body[field] = value;
        assert_eq!(
            send(&app, "first", RECORD, &body).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    for (field, value) in [
        ("shared", json!(true)),
        ("conversation", json!("group:")),
        ("adapter", json!("*")),
    ] {
        let mut body = event("a", 1000);
        body["scope"][field] = value;
        assert_eq!(
            send(&app, "first", RECORD, &body).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(
        send(&app, "desktop", DAILY, &query()).await,
        (StatusCode::OK, json!({"items":[],"truncated":false}))
    );
}
