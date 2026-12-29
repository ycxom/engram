use super::{
    ApiError, Client, Json, JsonRejection, MemoryTools, Object, PersonalScope, Router, State,
    StatusCode, post,
};
use crate::settings::FeatureSettings;
use crate::store::records::{
    EpisodeGet, EpisodeSearch, EpisodeWrite, FactCorrection, FactSearch, FactWrite, RecordError,
    Records,
};
use axum::routing::MethodRouter;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::Value;

pub(super) fn routes() -> Router<MemoryTools> {
    let facts = |f: &FeatureSettings| f.person_facts;
    let episodes = |f: &FeatureSettings| f.episodes;
    Router::new()
        .route(
            "/astrbot/person_facts",
            endpoint::<FactSearch>(facts, true, |db, args| db.facts(args)),
        )
        .route(
            "/astrbot/person_fact_upsert",
            endpoint::<FactWrite>(facts, false, |db, args| db.upsert_fact(args)),
        )
        .route(
            "/astrbot/person_fact_correct",
            endpoint::<FactCorrection>(facts, false, |db, args| db.correct_fact(args)),
        )
        .route(
            "/astrbot/episodes/search",
            endpoint::<EpisodeSearch>(episodes, true, |db, args| db.episodes(args)),
        )
        .route(
            "/astrbot/episodes/get",
            endpoint::<EpisodeGet>(episodes, true, |db, args| db.episode(args)),
        )
        .route(
            "/astrbot/episodes/upsert",
            endpoint::<EpisodeWrite>(episodes, false, |db, args| db.upsert_episode(args)),
        )
}

#[derive(Deserialize)]
struct Scoped<T> {
    #[serde(flatten)]
    personal: PersonalScope,
    #[serde(flatten)]
    args: T,
}

pub(super) fn record_error(error: anyhow::Error) -> ApiError {
    match error.downcast_ref::<RecordError>() {
        Some(RecordError::Missing) => ApiError(StatusCode::NOT_FOUND, "record_not_found"),
        Some(RecordError::Conflict) => ApiError(StatusCode::CONFLICT, "version_conflict"),
        Some(RecordError::Invalid(message)) => ApiError(StatusCode::UNPROCESSABLE_ENTITY, message),
        None => error.into(),
    }
}

fn endpoint<T: DeserializeOwned + Send + 'static>(
    enabled: fn(&FeatureSettings) -> bool,
    read_only: bool,
    operation: fn(&Records<'_>, T) -> anyhow::Result<Value>,
) -> MethodRouter<MemoryTools> {
    post(
        move |State(service): State<MemoryTools>,
              access: Client,
              body: Result<Json<Object<Scoped<T>>>, JsonRejection>| async move {
            let Json(Object(Scoped { personal, args })) =
                body.map_err(|err| ApiError(err.status(), "invalid personal record request"))?;
            personal.validate()?;
            let execute = move |store: &crate::Store| {
                anyhow::ensure!(
                    enabled(&store.settings().features),
                    crate::social::Forbidden
                );
                let (owner, namespace) = personal.resolve(store, &access)?;
                operation(&store.records(&owner, &namespace, &personal.actor), args)
            };
            if read_only {
                service.run_read(execute).await
            } else {
                service.run_store(execute).await
            }
            .map(Json)
            .map_err(record_error)
        },
    )
}
