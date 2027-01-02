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
        {"name":"trusted", "token":"trusted"},
        {"name":"second", "token":"second"},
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
        "observe",
        "forget_observation",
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
async fn observations_are_personal_idempotent_and_independent_of_replies() {
    let service = MemoryTools::new(Store::open(Path::new(":memory:"), "test".into()).unwrap());
    let mut settings = (*service.settings()).clone();
    settings.profiles.auto_create = true;
    settings.profiles.min_messages = 12;
    service
        .update_settings(settings, || Ok::<_, ()>(()))
        .unwrap();
    let app = app(&service);
    let mut args = json!({"scope":scope(),"actor":{"provider":"chat","account":"123","display_name":"A"},
        "message_id":"0", "content":"今天打算参加读书会 0", "occurred_at":1732000000});
    for patch in [
        json!({"sender":"456"}),
        json!({"shared":true}),
        json!({"bot":"chat:123"}),
        json!({"sender_account":"g:x"}),
    ] {
        let mut bad = args.clone();
        bad["scope"]
            .as_object_mut()
            .unwrap()
            .extend(patch.as_object().unwrap().clone());
        assert_eq!(
            post(&app, "trusted", "observe", &bad).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    for n in 0..12 {
        args["message_id"] = json!(n.to_string());
        args["content"] = json!(format!("今天打算参加读书会 {n}"));
        for created in [true, false] {
            let (status, reply) = post(&app, "trusted", "observe", &args).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(reply, json!({"created":created}));
        }
    }
    args["content"] = json!("一条冲突消息");
    assert_eq!(
        post(&app, "trusted", "observe", &args).await.0,
        StatusCode::CONFLICT
    );
    let mut other = args.clone();
    other["actor"]["provider"] = json!("other");
    assert_eq!(
        post(&app, "trusted", "observe", &other).await.0,
        StatusCode::FORBIDDEN
    );
    args["message_id"] = json!("repeat");
    args["content"] = json!("  今天打算参加读书会  １１");
    assert_eq!(
        post(&app, "trusted", "observe", &args).await.1,
        json!({"created":false})
    );
    let stats = post(&app, "trusted", "stats", &json!({"scope":scope()}))
        .await
        .1;
    for key in ["messages", "memories", "batches"] {
        assert_eq!(stats[key], 0);
    }
    service
        .run_store(|s| {
            assert_eq!(s.profile_progress()?["pending"], 1);
            let job = crate::store::people::profile::Discovery::default()
                .next(s)?
                .unwrap();
            assert_eq!(job.samples.len(), 12);
            let draft =
                crate::store::people::profile::Draft::Impression("喜欢看书".into(), "简洁".into());
            assert!(s.finish_profile_learning(job, Some(draft))?);
            assert_eq!(s.profile_progress()?["learned"], 1);
            Ok(())
        })
        .await
        .unwrap();
    let key = json!({"scope":scope(),"actor":args["actor"],"message_id":"11"});
    let query =
        json!({"scope":scope(),"actor":args["actor"],"include_profile":true,"query":"读书会"});
    let response = post(&app, "trusted", "recall", &query).await.1;
    assert!(
        response["profile_prompt"]
            .as_str()
            .unwrap()
            .contains("喜欢看书")
    );
    assert_eq!(response["hits"], json!([]));
    let mut settings = (*service.settings()).clone();
    settings.social = serde_json::from_value(json!({"bindings":[
        {"id":"desk","client":"local","adapter":"desktop","conversation":"install","sender":"local","persona":"pet","person":"p","label":"Desk"},
        {"id":"phone","client":"trusted","adapter":"tyxo:qq:11","conversation":"private:123","sender":"123","persona":"test","person":"p","label":"Phone"}
    ]})).unwrap();
    service
        .update_settings(settings.clone(), || Ok::<_, ()>(()))
        .unwrap();
    let desk = json!({"scope":{"adapter":"desktop","conversation":"install","sender":"local","persona":"pet"},
        "include_profile":true,"query":"no hits","mode":"fast","profile_source":{"binding":"phone","provider":"chat"}});
    for path in ["search", "recall"] {
        let (status, r) = post(&app, "local", path, &desk).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            r["profile_prompt"]
                .as_str()
                .is_some_and(|s| s.contains("喜欢看书"))
        );
        assert!(post(&app, "second", path, &desk).await.1["profile_prompt"].is_null());
    }
    for patch in [
        json!({"profile_source":null}),
        json!({"channel":true}),
        json!({"include_profile":false}),
        json!({"profile_source":{"binding":"phone","provider":"other"}}),
    ] {
        let mut x = desk.clone();
        x.as_object_mut()
            .unwrap()
            .extend(patch.as_object().unwrap().clone());
        assert!(post(&app, "local", "search", &x).await.1["profile_prompt"].is_null());
    }
    settings.social.bindings[1].person = "other".into();
    service
        .update_settings(settings.clone(), || Ok::<_, ()>(()))
        .unwrap();
    assert!(post(&app, "local", "search", &desk).await.1["profile_prompt"].is_null());
    settings.social.bindings[1].person = "p".into();
    settings.social.bindings[1].client = "second".into();
    service
        .update_settings(settings.clone(), || Ok::<_, ()>(()))
        .unwrap();
    assert!(post(&app, "local", "search", &desk).await.1["profile_prompt"].is_null());
    settings.social.bindings[1].client = "trusted".into();
    service
        .update_settings(settings, || Ok::<_, ()>(()))
        .unwrap();
    for (token, deleted) in [("second", false), ("trusted", true), ("trusted", false)] {
        assert_eq!(
            post(&app, token, "forget_observation", &key).await.1,
            json!({"deleted":deleted})
        );
    }
    assert!(post(&app, "local", "search", &desk).await.1["profile_prompt"].is_null());
    assert!(
        post(&app, "trusted", "recall", &query)
            .await
            .1
            .get("profile_prompt")
            .is_none()
    );
    let mut settings = (*service.settings()).clone();
    settings.social.bindings.clear();
    service
        .update_settings(settings, || Ok::<_, ()>(()))
        .unwrap();
    service
        .run_store(|s| {
            assert_eq!(s.profile_progress()?["learned"], 0);
            assert_eq!(s.profile_progress()?["waiting"], 1);
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn identity_and_encounters_are_instance_capabilities_for_all_adapters() {
    let service = MemoryTools::new(Store::open(Path::new(":memory:"), "test".into()).unwrap());
    let app = app(&service);
    let identity = json!({"scope":scope(), "actor":{"provider":"qq", "account":"123"}, "action":"list", "providers":["other"]});
    let encounters =
        json!({"scope":scope(), "provider":"qq", "bot_account":"11", "accounts":["456"]});
    for (path, args) in [("identity", &identity), ("encounters", &encounters)] {
        assert_eq!(post(&app, "trusted", path, args).await.0, StatusCode::OK);
        assert_eq!(post(&app, "second", path, args).await.0, StatusCode::OK);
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
    let service = MemoryTools::new(Store::open(Path::new(":memory:"), "test".into()).unwrap());
    let app = app(&service);
    let personal = json!({"scope":scope(),"actor":{"provider":"qq","account":"123"}});
    let mut grouped = personal.clone();
    grouped["scope"]["bot"] = json!("g:shared");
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
    let mut body =
        json!({"scope":scope(), "actor":{"provider":"qq", "account":"123"}, "query":"violet"});
    assert!(
        post(&app, "trusted", "recall", &body)
            .await
            .1
            .get("known")
            .is_none()
    );
    for (enabled, token, requested) in [
        (true, "trusted", true),
        (false, "trusted", true),
        (true, "second", true),
        (true, "second", false),
    ] {
        body["recognition"] = json!(requested);
        let visible = enabled && requested;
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
async fn historical_semantics_require_an_explicit_source_option_and_mode() {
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
        (true, "second", "deep", false),
        (false, "trusted", "semantic", false),
        (false, "trusted", "deep", false),
        (false, "local", "semantic", true),
        (true, "trusted", "deep", true),
    ] {
        configure(&service, |f| f.history_semantic = enabled);
        let mut body = json!({"scope":scope(), "query":"violet"});
        if token != "local" {
            body["history"] = json!({"sources":["shared"],"semantic":token == "trusted"});
        }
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
