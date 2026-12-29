use super::{
    ApiError, Client, Json, JsonRejection, MemoryTools, Object, PersonalScope, Router, State,
    StatusCode, post,
};
use crate::store::relationship::{MAX_DAYS, RelationshipState, Snapshot, Trend, WriteResult};
use serde::Deserialize;

pub(super) fn routes() -> Router<MemoryTools> {
    Router::new()
        .route("/astrbot/relationship/get", post(get))
        .route("/astrbot/relationship/upsert", post(upsert))
        .route("/astrbot/relationship/trend", post(trend))
}

#[derive(Deserialize)]
struct TrendRequest {
    #[serde(flatten)]
    personal: PersonalScope,
    #[serde(default = "default_days")]
    days: u8,
}

fn default_days() -> u8 {
    14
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
            anyhow::ensure!(
                store.settings().features.relationship,
                crate::social::Forbidden
            );
            let (owner, _) = personal.resolve(store, &access)?;
            store.relationship_get(&owner)
        })
        .await?
        .map(Json)
        .ok_or(ApiError(StatusCode::NOT_FOUND, "relationship_not_found"))
}

async fn trend(
    State(service): State<MemoryTools>,
    access: Client,
    body: Result<Json<Object<TrendRequest>>, JsonRejection>,
) -> Result<Json<Trend>, ApiError> {
    let TrendRequest { personal, days } = decode(body)?;
    personal.validate()?;
    if !(1..=MAX_DAYS).contains(&days) {
        return Err(ApiError(
            StatusCode::UNPROCESSABLE_ENTITY,
            "days must be 1–90",
        ));
    }
    Ok(Json(
        service
            .run_read(move |store| {
                let (owner, _) = personal.resolve(store, &access)?;
                store.relationship_trend(&owner, days)
            })
            .await?,
    ))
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
            anyhow::ensure!(
                store.settings().features.relationship,
                crate::social::Forbidden
            );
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

    fn switches(service: &MemoryTools, relationship: bool, trends: bool) {
        let mut settings = (*service.settings()).clone();
        settings.features.relationship = relationship;
        settings.features.relationship_trends = trends;
        service
            .update_settings(settings, || Ok::<_, ()>(()))
            .unwrap();
    }

    #[tokio::test]
    async fn trend_is_scoped_validates_days_and_counts_only_successful_observations() {
        let store = crate::Store::open(Path::new(":memory:"), "base".into()).unwrap();
        let service = MemoryTools::new(store);
        switches(&service, true, true);
        let app = router(&service, "one");
        let mut write = request();
        let mut query = json!({"scope":write["scope"], "actor":write["actor"]});
        let empty = json!({"days":14, "observed_days":0, "samples":0, "first_at":null,
            "last_at":null, "change":null, "negative_mood_days":0,
            "longest_negative_mood_streak":0, "daily":[]});
        assert_eq!(
            call(&app, "trend", &query).await,
            (StatusCode::OK, empty.clone())
        );

        // Neither a client timestamp in year 9999 nor cumulative interaction count
        // determines the observation day or the number of samples.
        write["last_interaction_at"] = json!(253_402_300_799_i64);
        assert_eq!(call(&app, "upsert", &write).await.0, StatusCode::OK);
        assert_eq!(call(&app, "upsert", &write).await.0, StatusCode::CONFLICT);
        write["expected_revision"] = json!(1);
        write["trust"] = json!(-1);
        assert_eq!(
            call(&app, "upsert", &write).await.0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        let (status, result) = call(&app, "trend", &query).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(result["observed_days"], 1);
        assert_eq!(result["samples"], 1);
        assert_eq!(result["first_at"], result["last_at"]);
        assert!(result["change"].is_null());
        assert_eq!(
            result["daily"][0]["mean"],
            json!({
                "familiarity":20.5, "affinity":-10.25, "trust":50.0, "recent_mood":8.5
            })
        );
        assert_eq!(
            call(&router(&service, "two"), "trend", &query).await.1,
            empty
        );
        let mut other = query.clone();
        other["scope"]["conversation"] = json!("room-b");
        assert_eq!(call(&app, "trend", &other).await.1, empty);
        other["channel"] = json!(true);
        assert_eq!(call(&app, "trend", &other).await.0, StatusCode::BAD_REQUEST);
        let no_client = crate::astrbot::routes(service, 16 * 1024);
        assert_eq!(
            call(&no_client, "trend", &query).await.0,
            StatusCode::FORBIDDEN
        );

        for days in [1, 90] {
            query["days"] = json!(days);
            assert_eq!(call(&app, "trend", &query).await.1["days"], days);
        }
        for days in [
            json!(-1),
            json!(0),
            json!(91),
            json!(1.5),
            json!("7"),
            Value::Null,
        ] {
            query["days"] = days;
            assert_eq!(
                call(&app, "trend", &query).await.0,
                StatusCode::UNPROCESSABLE_ENTITY
            );
        }
    }

    #[tokio::test]
    async fn both_switches_gate_trends_and_reenabling_does_not_backfill() {
        let store = crate::Store::open(Path::new(":memory:"), "base".into()).unwrap();
        let service = MemoryTools::new(store);
        let app = router(&service, "one");
        let mut write = request();
        let query = json!({"scope":write["scope"], "actor":write["actor"]});
        switches(&service, true, false);
        let (status, saved) = call(&app, "upsert", &write).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(call(&app, "get", &query).await.1, saved);
        assert_eq!(call(&app, "trend", &query).await.0, StatusCode::FORBIDDEN);
        switches(&service, true, true);
        assert_eq!(call(&app, "trend", &query).await.1["samples"], 0);
        write["expected_revision"] = json!(1);
        assert_eq!(call(&app, "upsert", &write).await.0, StatusCode::OK);
        write["expected_revision"] = json!(2);
        switches(&service, false, true);
        assert_eq!(call(&app, "upsert", &write).await.0, StatusCode::FORBIDDEN);
        assert_eq!(call(&app, "trend", &query).await.0, StatusCode::FORBIDDEN);
        switches(&service, true, false);
        assert_eq!(call(&app, "trend", &query).await.0, StatusCode::FORBIDDEN);
        assert_eq!(call(&app, "upsert", &write).await.0, StatusCode::OK);
        switches(&service, true, true);
        assert_eq!(call(&app, "trend", &query).await.1["samples"], 1);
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
