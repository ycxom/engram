use super::*;
use crate::{HttpRoutes, Store, settings::FeatureSettings};
use axum::{body::Body, http::Request};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use tower::ServiceExt;

fn app(service: &MemoryTools) -> Router {
    let config = crate::parse_config(&json!({"http":{"adapter_tokens":[
        {"name":"trusted", "token":"trusted", "recognition_providers":["qq"],
         "identity_inference":true, "group_recognition_adapters":["tyxo:qq:11"],
         "history_sources":["shared"], "history_semantic":true},
        {"name":"limited", "token":"limited", "history_sources":["shared"]},
        {"name":"local", "token":"local"}
    ]}}))
    .unwrap();
    let http = HttpRoutes::new(service, &config.http, &service.settings().body).unwrap();
    http.active.read().unwrap().router.clone()
}

fn configure(service: &MemoryTools, edit: impl FnOnce(&mut FeatureSettings)) {
    let mut settings = (*service.settings()).clone();
    edit(&mut settings.features);
    service
        .update_settings(settings, || Ok::<_, ()>(()))
        .unwrap();
}

async fn post(app: &Router, token: &str, path: &str, body: &Value) -> (StatusCode, Value) {
    let request = Request::post(format!("/engram/{path}"))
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

fn scope() -> Value {
    json!({"adapter":"tyxo:qq:11", "conversation":"group:777", "persona":"test", "sender":"123"})
}

#[tokio::test]
async fn bot_api_mounts_both_prefixes_behind_the_same_auth_guard() {
    let service = MemoryTools::new(Store::open(Path::new(":memory:"), "test".into()).unwrap());
    let app = app(&service);
    for operation in [
        "evidence",
        "recent",
        "timeline",
        "graph/search",
        "describe-image",
    ] {
        for (prefix, expected) in [
            ("/engram", StatusCode::UNAUTHORIZED),
            ("/astrbot", StatusCode::UNAUTHORIZED),
            ("", StatusCode::NOT_FOUND),
        ] {
            let path = format!("{prefix}/{operation}");
            let request = Request::post(&path)
                .header("host", "localhost")
                .body(Body::empty())
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), expected, "{path}");
        }
    }
}

async fn remember(app: &Router) -> Value {
    let body = json!({"scope":scope(), "actor":{"provider":"qq", "account":"123"},
        "batch_id":"one", "summary":"violet", "messages":[{"id":"1", "role":"user", "content":"violet"}]});
    let (status, response) = post(app, "trusted", "remember", &body).await;
    assert_eq!(status, StatusCode::OK);
    response["id"].clone()
}

#[tokio::test]
async fn identity_and_encounters_require_both_their_own_switch_and_token_grants() {
    let service = MemoryTools::new(Store::open(Path::new(":memory:"), "test".into()).unwrap());
    let app = app(&service);
    let identity =
        json!({"scope":scope(), "actor":{"provider":"qq", "account":"123"}, "action":"list"});
    let encounters = json!({"scope":scope(), "accounts":["456"]});
    for (path, args) in [("identity", &identity), ("encounters", &encounters)] {
        assert_eq!(post(&app, "trusted", path, args).await.0, StatusCode::OK);
        assert_eq!(
            post(&app, "limited", path, args).await.0,
            StatusCode::FORBIDDEN
        );
    }
    configure(&service, |f| f.identity_inference = false);
    for action in ["list", "link", "unlink", "deny"] {
        let mut body = identity.clone();
        body["action"] = json!(action);
        if matches!(action, "link" | "unlink") {
            body["id"] = json!("candidate");
        }
        assert_eq!(
            post(&app, "trusted", "identity", &body).await.0,
            StatusCode::FORBIDDEN
        );
    }
    assert_eq!(
        post(&app, "trusted", "encounters", &encounters).await.0,
        StatusCode::OK
    );
    configure(&service, |f| {
        f.identity_inference = true;
        f.encounters = false;
    });
    assert_eq!(
        post(&app, "trusted", "identity", &identity).await.0,
        StatusCode::OK
    );
    assert_eq!(
        post(&app, "trusted", "encounters", &encounters).await.0,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn feedback_switch_blocks_reads_and_writes_without_removing_existing_feedback() {
    let service = MemoryTools::new(Store::open(Path::new(":memory:"), "test".into()).unwrap());
    let app = app(&service);
    let id = remember(&app).await;
    let read = json!({"scope":scope(), "actor":{"provider":"qq", "account":"123"}, "memory_id":id});
    let mut write = read.clone();
    write["action"] = json!("helpful");
    write["expected_revision"] = json!(1);
    assert_eq!(
        post(&app, "trusted", "feedback", &write).await.0,
        StatusCode::OK
    );
    configure(&service, |f| f.feedback = false);
    for (path, args) in [("feedback", &write), ("feedback/history", &read)] {
        assert_eq!(
            post(&app, "trusted", path, args).await.0,
            StatusCode::FORBIDDEN
        );
    }
    configure(&service, |f| f.feedback = true);
    let (status, result) = post(&app, "trusted", "feedback/history", &read).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(result["items"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn independent_record_and_search_switches_gate_only_their_own_endpoints() {
    let service = MemoryTools::new(Store::open(Path::new(":memory:"), "test".into()).unwrap());
    let app = app(&service);
    remember(&app).await;
    let person = json!({"scope":scope(),"actor":{"provider":"qq","account":"123"}});
    let search = json!({"scope":scope(),"query":"violet"});
    let mut state = json!({
        "scope":scope(), "actor":person["actor"],
        "expected_revision":0,"familiarity":20.5,"affinity":-10.25,"trust":50.0,
        "recent_mood":8.5,"interaction_count":3,"last_interaction_at":1700000000
    });
    let (status, saved) = post(&app, "trusted", "relationship/upsert", &state).await;
    assert_eq!(status, StatusCode::OK);
    let reads = [
        ("person_facts", &person),
        ("episodes/search", &person),
        ("relationship/get", &person),
        ("timeline", &search),
        ("graph/search", &search),
    ];
    for off in 0..reads.len() {
        configure(&service, |f| {
            f.person_facts = off != 0;
            f.episodes = off != 1;
            f.relationship = off != 2;
            f.timeline = off != 3;
            f.graph_search = off != 4;
        });
        for (i, (path, args)) in reads.iter().enumerate() {
            let expected = if i == off {
                StatusCode::FORBIDDEN
            } else {
                StatusCode::OK
            };
            assert_eq!(
                post(&app, "trusted", path, args).await.0,
                expected,
                "{path}"
            );
        }
        if off == 2 {
            state["expected_revision"] = json!(1);
            assert_eq!(
                post(&app, "trusted", "relationship/upsert", &state).await.0,
                StatusCode::FORBIDDEN
            );
        }
    }
    assert_eq!(
        post(&app, "trusted", "relationship/get", &person).await.1,
        saved
    );
    assert_eq!(
        post(&app, "trusted", "recall", &search).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn context_checks_groups_and_parent_switches_even_after_policy_is_saved() {
    let mut settings = Settings::default();
    settings.accounts = AccountsSettings {
        enabled: true,
        groups: vec![crate::settings::AccountGroup {
            name: "g".into(),
            members: vec!["qq:11".into(), "qq:22".into()],
            share_across_chats: true,
        }],
    };
    let service =
        MemoryTools::new(Store::open_with(Path::new(":memory:"), "test".into(), settings).unwrap());
    let app = app(&service);
    let personal = json!({"scope":scope(),"actor":{"provider":"qq","account":"123"}});
    let mut grouped = personal.clone();
    grouped["scope"]["bot"] = json!("qq:11");
    assert_eq!(
        post(&app, "trusted", "persona/get", &grouped).await.0,
        StatusCode::FORBIDDEN
    );
    let shared = json!({"scope":grouped["scope"],"channel":true,"query":"test"});
    assert_eq!(
        post(&app, "trusted", "room_terms/search", &shared).await.0,
        StatusCode::FORBIDDEN
    );

    let mut policy = personal.clone();
    policy.as_object_mut().unwrap().extend(json!({"allow_proactive":true,"allow_interjections":true,"expected_revision":0,"quiet_until":0,"cooldown_seconds":60}).as_object().unwrap().clone());
    assert_eq!(
        post(&app, "trusted", "conversation/upsert", &policy)
            .await
            .0,
        StatusCode::OK
    );
    configure(&service, |f| {
        f.conversation_policy = false;
        f.persona_state = false;
    });
    for path in ["conversation/get", "followups/due", "persona/get"] {
        assert_eq!(
            post(&app, "trusted", path, &personal).await.0,
            StatusCode::FORBIDDEN
        );
    }
    configure(&service, |f| {
        f.conversation_policy = true;
        f.episodes = false;
    });
    assert_eq!(
        post(&app, "trusted", "followups/due", &personal).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(&app, "trusted", "conversation/get", &personal).await.1["revision"],
        1
    );
}

#[tokio::test]
async fn recognition_switch_omits_both_flags_without_affecting_recall() {
    let service = MemoryTools::new(Store::open(Path::new(":memory:"), "test".into()).unwrap());
    let app = app(&service);
    let id = remember(&app).await;
    let body =
        json!({"scope":scope(), "actor":{"provider":"qq", "account":"123"}, "query":"violet"});
    for (enabled, token, visible) in [
        (true, "trusted", true),
        (false, "trusted", false),
        (true, "limited", false),
    ] {
        configure(&service, |f| f.recognition = enabled);
        let (status, result) = post(&app, token, "recall", &body).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(result["hits"][0]["memory"]["id"], id);
        for flag in ["known", "familiar"] {
            assert_eq!(result.get(flag), visible.then_some(&Value::Bool(true)));
        }
    }
}

#[tokio::test]
async fn historical_semantics_require_both_grants_and_explicit_mode() {
    struct Calls(AtomicUsize);
    impl crate::embedding::EmbeddingProvider for Calls {
        fn embed(&self, _: &[String]) -> Result<Vec<Vec<f32>>, String> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(vec![vec![1.0, 0.0]])
        }
    }
    let calls = Arc::new(Calls(AtomicUsize::new(0)));
    let mut settings = Settings::default();
    settings.vector.enabled = true;
    settings.vector.embed_on_write = false;
    let mut store = Store::open_with(Path::new(":memory:"), "test".into(), settings).unwrap();
    store.set_providers(Some(calls.clone()), None);
    for source in ["shared", "private"] {
        store
            .write_keyed(
                &format!("livingmemory/{source}/1"),
                None,
                &format!("violet {source}"),
                "summary",
                0.5,
                None,
            )
            .unwrap()
            .unwrap();
    }
    let service = MemoryTools::new(store);
    let app = app(&service);
    for (enabled, token, mode, embeds) in [
        (true, "trusted", "", false),
        (true, "trusted", "fast", false),
        (true, "trusted", "semantic", true),
        (true, "limited", "deep", false),
        (false, "trusted", "semantic", false),
        (false, "trusted", "deep", false),
        (false, "local", "semantic", true),
        (true, "trusted", "deep", true),
    ] {
        configure(&service, |f| f.history_semantic = enabled);
        let mut body = json!({"scope":scope(), "query":"violet"});
        if !mode.is_empty() {
            body["mode"] = json!(mode);
        }
        let (status, result) = post(&app, token, "recall", &body).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(calls.0.swap(0, Ordering::Relaxed), usize::from(embeds));
        assert_eq!(result["vector_used"], embeds);
        if token == "local" {
            assert_eq!(result["hits"], json!([]));
        } else {
            assert_eq!(result["hits"].as_array().unwrap().len(), 1);
            assert_eq!(result["hits"][0]["memory"]["content"], "violet shared");
        }
    }
}
