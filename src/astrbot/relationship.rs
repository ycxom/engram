use super::{
    ApiError, Client, Json, JsonRejection, MemoryTools, Object, PersonalScope, Router, State,
    StatusCode, post,
};
use crate::store::relationship::{RelationshipState, Snapshot, WriteResult};
use serde::Deserialize;

pub(super) fn routes() -> Router<MemoryTools> {
    Router::new()
        .route("/astrbot/relationship/get", post(get))
        .route("/astrbot/relationship/upsert", post(upsert))
}

#[derive(Deserialize)]
struct UpsertRequest {
    #[serde(flatten)]
    personal: PersonalScope,
    expected_revision: i64,
    #[serde(flatten)]
    state: RelationshipState,
}

fn decode<T>(body: Result<Json<Object<T>>, JsonRejection>) -> Result<T, ApiError> {
    let Json(Object(request)) =
        body.map_err(|rejection| ApiError(rejection.status(), "invalid relationship request"))?;
    Ok(request)
}

async fn get(
    State(service): State<MemoryTools>,
    access: Client,
    body: Result<Json<Object<PersonalScope>>, JsonRejection>,
) -> Result<Json<Snapshot>, ApiError> {
    let personal = decode(body)?;
    personal.validate()?;
    service
        .run_read(move |store| {
            let (owner, _) = personal.resolve(store, &access)?;
            store.relationship_get(&owner)
        })
        .await?
        .map(Json)
        .ok_or(ApiError(StatusCode::NOT_FOUND, "relationship_not_found"))
}

async fn upsert(
    State(service): State<MemoryTools>,
    access: Client,
    body: Result<Json<Object<UpsertRequest>>, JsonRejection>,
) -> Result<Json<Snapshot>, ApiError> {
    let UpsertRequest {
        personal,
        expected_revision,
        state,
    } = decode(body)?;
    personal.validate()?;
    let result = service
        .run_store(move |store| {
            let (owner, _) = personal.resolve(store, &access)?;
            store.relationship_upsert(&owner, expected_revision, state)
        })
        .await?;
    match result {
        WriteResult::Saved(snapshot) => Ok(Json(snapshot)),
        WriteResult::Conflict => Err(ApiError(StatusCode::CONFLICT, "revision_conflict")),
        WriteResult::Invalid => Err(ApiError(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid relationship state or expected_revision",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Extension, body::Body, http::Request};
    use serde_json::{Value, json};
    use std::path::Path;
    use tower::ServiceExt;

    fn router(service: &MemoryTools, client: &str) -> Router {
        crate::astrbot::routes(service.clone(), 16 * 1024).layer(Extension(crate::HistoryGrant {
            client: client.into(),
            unique_client: true,
            sources: Default::default(),
            all: false,
            linked_only: false,
            history_semantic: false,
            retired: Default::default(),
            recognition_providers: ["demo".to_owned(), "other".to_owned()].into(),
            group_recognition_adapters: Default::default(),
            identity_inference: false,
        }))
    }

    async fn call(router: &Router, op: &str, body: &Value) -> (StatusCode, Value) {
        let request = Request::post(format!("/astrbot/relationship/{op}"))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    fn request() -> Value {
        json!({
            "scope": {"adapter":"bot-a", "persona":"main", "conversation":"room-a", "sender":"7"},
            "actor": {"provider":"demo", "account":"7"},
            "expected_revision": 0,
            "familiarity": 20.5, "affinity": -10.25, "trust": 50.0, "recent_mood": 8.5,
            "interaction_count": 3, "last_interaction_at": 1700000000,
        })
    }

    #[tokio::test]
    async fn get_and_upsert_return_only_the_state_and_revision() {
        let store = crate::Store::open(Path::new(":memory:"), "base".into()).unwrap();
        let app = router(&MemoryTools::new(store), "one");
        let mut write = request();
        let read = json!({"scope": write["scope"], "actor": write["actor"]});
        assert_eq!(call(&app, "get", &read).await.0, StatusCode::NOT_FOUND);
        let (status, mut saved) = call(&app, "upsert", &write).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            saved,
            json!({"revision":1, "familiarity":20.5, "affinity":-10.25, "trust":50.0,
            "recent_mood":8.5, "interaction_count":3, "last_interaction_at":1700000000})
        );
        assert_eq!(
            call(&app, "upsert", &write).await,
            (StatusCode::CONFLICT, json!({"error":"revision_conflict"}))
        );
        write["expected_revision"] = json!(1);
        for bad in [json!(-1), json!(100.1), json!("private-value"), Value::Null] {
            write["trust"] = bad;
            let (status, error) = call(&app, "upsert", &write).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            assert!(!error.to_string().contains("private-value"));
        }
        assert_eq!(call(&app, "get", &read).await.1, saved);
        write["trust"] = json!(80.5);
        saved["trust"] = json!(80.5);
        saved["revision"] = json!(2);
        assert_eq!(call(&app, "upsert", &write).await.1, saved);
        assert_eq!(call(&app, "get", &read).await.1, saved);
    }

    #[tokio::test]
    async fn matching_display_names_do_not_merge_personal_scopes() {
        let store = crate::Store::open(Path::new(":memory:"), "base".into()).unwrap();
        let service = MemoryTools::new(store);
        let app = router(&service, "one");
        let mut write = request();
        write["actor"]["display_name"] = json!("Lin");
        assert_eq!(call(&app, "upsert", &write).await.0, StatusCode::OK);
        let mut read = json!({"scope": write["scope"], "actor": write["actor"]});
        assert_eq!(
            call(&router(&service, "two"), "get", &read).await.0,
            StatusCode::NOT_FOUND
        );
        for field in ["adapter", "conversation", "persona", "sender"] {
            let mut other = read.clone();
            other["scope"][field] = json!("8");
            if field == "sender" {
                other["actor"]["account"] = json!("8");
            }
            assert_eq!(
                call(&app, "get", &other).await.0,
                StatusCode::NOT_FOUND,
                "{field}"
            );
        }
        // Same resolved namespace, different raw scope or actor provider.
        let mut other = read.clone();
        other["scope"]["bot"] = json!("bot-a");
        assert_eq!(call(&app, "get", &other).await.0, StatusCode::NOT_FOUND);
        let mut other = read.clone();
        other["actor"]["provider"] = json!("other");
        assert_eq!(call(&app, "get", &other).await.0, StatusCode::NOT_FOUND);
        read["actor"]["display_name"] = json!("Kai");
        assert_eq!(call(&app, "get", &read).await.0, StatusCode::OK);
        let no_client = crate::astrbot::routes(service, 16 * 1024);
        assert_eq!(
            call(&no_client, "get", &read).await.0,
            StatusCode::FORBIDDEN
        );
        write["channel"] = json!(true);
        assert_eq!(
            call(&app, "upsert", &write).await.0,
            StatusCode::BAD_REQUEST
        );
        read["actor"]["account"] = json!("8");
        assert_eq!(call(&app, "get", &read).await.0, StatusCode::BAD_REQUEST);
    }
}
