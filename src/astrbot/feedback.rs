use super::{
    ApiError, Client, Json, MemoryTools, Object, PersonalScope, Router, State, StatusCode, post,
    require, valid_text,
};
use crate::store::feedback::{Change, Outcome};
use serde::Deserialize;
use serde_json::{Value, json};

pub(super) fn routes() -> Router<MemoryTools> {
    Router::new()
        .route("/astrbot/feedback", post(apply))
        .route("/astrbot/feedback/history", post(history))
}

#[derive(Deserialize)]
struct Request {
    #[serde(flatten)]
    personal: PersonalScope,
    #[serde(flatten)]
    change: Change,
}

async fn apply(
    State(service): State<MemoryTools>,
    access: Client,
    Json(Object(args)): Json<Object<Request>>,
) -> Result<Json<Value>, ApiError> {
    let Request { personal, change } = args;
    personal.validate()?;
    require(
        change.memory_id > 0 && change.expected_revision > 0,
        "positive memory_id and expected_revision required",
    )?;
    require(
        change.reason.as_deref().is_none_or(|s| valid_text(s, 512)),
        "invalid reason",
    )?;
    require(
        change.valid_evidence(),
        "expected local user evidence for confirmation or correction and a replacement_id only for superseded",
    )?;
    let outcome = service
        .run_store(move |store| {
            anyhow::ensure!(store.settings().features.feedback, crate::social::Forbidden);
            let (owner, namespace) = personal.resolve(store, &access)?;
            store.feedback(&namespace, &owner, &personal.actor, change)
        })
        .await?;
    match outcome {
        Outcome::Saved(result) => Ok(Json(result)),
        Outcome::Missing => Err(ApiError(
            StatusCode::NOT_FOUND,
            "Memory or evidence not found",
        )),
        Outcome::Conflict => Err(ApiError(StatusCode::CONFLICT, "revision_conflict")),
    }
}

#[derive(Deserialize)]
struct History {
    #[serde(flatten)]
    personal: PersonalScope,
    memory_id: i64,
    before: Option<i64>,
    limit: Option<usize>,
}

async fn history(
    State(service): State<MemoryTools>,
    access: Client,
    Json(Object(args)): Json<Object<History>>,
) -> Result<Json<Value>, ApiError> {
    args.personal.validate()?;
    let limit = args.limit.unwrap_or(10);
    require(
        args.memory_id > 0 && args.before.is_none_or(|v| v > 0) && (1..=50).contains(&limit),
        "invalid memory_id, before or limit",
    )?;
    let mut items = service
        .run_read(move |store| {
            anyhow::ensure!(store.settings().features.feedback, crate::social::Forbidden);
            let (owner, namespace) = args.personal.resolve(store, &access)?;
            store.feedback_history(&namespace, &owner, args.memory_id, args.before, limit + 1)
        })
        .await?;
    let next_before = (items.len() > limit).then(|| items[limit - 1]["id"].clone());
    items.truncate(limit);
    Ok(Json(json!({"items":items,"next_before":next_before})))
}
