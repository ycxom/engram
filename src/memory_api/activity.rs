//! Only trusted adapters select sources and confirm successful outbound replies.
use super::*;
use crate::{AdapterIdentity, social::Forbidden, store::activity::Daily};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(test)]
mod tests;

pub(super) fn routes() -> Router<MemoryTools> {
    Router::new()
        .route("/activity/record", post(record))
        .route("/activity/daily", post(daily))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    scope: Object<Scope>,
    event_id: String,
    occurred_at: i64,
    label: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Query {
    scope: Object<Scope>,
    sources: Vec<Object<Source>>,
    start: i64,
    end: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Source {
    client: String,
    adapter: String,
    conversation_prefix: String,
}

fn invalid_request(error: JsonRejection) -> ApiError {
    match error {
        JsonRejection::BytesRejection(_) => {
            ApiError(StatusCode::PAYLOAD_TOO_LARGE, "request body too large")
        }
        _ => ApiError(StatusCode::BAD_REQUEST, "invalid activity request"),
    }
}

fn exact(value: &str, limit: usize) -> bool {
    valid_identifier(value, limit) && !value.contains('*')
}

async fn record(
    State(service): State<MemoryTools>,
    Extension(access): Extension<AdapterIdentity>,
    body: Result<Json<Object<Record>>, JsonRejection>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let Json(Object(args)) = body.map_err(invalid_request)?;
    let Object(scope) = args.scope;
    scope.validate()?;
    require(
        !scope.shared
            && exact(&scope.adapter, 512)
            && exact(&scope.conversation, 512)
            && scope
                .conversation
                .strip_prefix("group:")
                .is_none_or(|id| valid_identifier(id, 506)),
        "activity requires an exact non-shared conversation",
    )?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    require(
        valid_identifier(&args.event_id, 256)
            && (1..=now + 300).contains(&args.occurred_at)
            && args
                .label
                .as_deref()
                .is_none_or(|s| valid_identifier(s, 64)),
        "invalid event_id, occurred_at or label",
    )?;
    let created = service
        .run_store(move |store| {
            access.check_active()?;
            store.record_reply(
                &access.client,
                &scope.adapter,
                &scope.conversation,
                &args.event_id,
                args.occurred_at,
                args.label.as_deref(),
            )
        })
        .await?;
    Ok(Json(serde_json::json!({"created":created})))
}

async fn daily(
    State(service): State<MemoryTools>,
    Extension(access): Extension<AdapterIdentity>,
    body: Result<Json<Object<Query>>, JsonRejection>,
) -> Result<Json<Daily>, ApiError> {
    let Json(Object(args)) = body.map_err(invalid_request)?;
    let Object(scope) = args.scope;
    scope.validate()?;
    require(
        !scope.shared && scope.bot.is_none() && scope.sender_account.is_none(),
        "activity requires an unaliased personal scope",
    )?;
    require(
        args.start >= 0
            && args.start < args.end
            && args.end <= 253402300800
            && args.end - args.start <= 25 * 3600,
        "expected a Unix second interval of at most 25 hours",
    )?;
    require(
        (1..=16).contains(&args.sources.len()),
        "expected 1–16 activity sources",
    )?;
    let mut sources = Vec::new();
    for Object(source) in args.sources {
        let pair = (source.client, source.adapter);
        require(
            source.conversation_prefix == "group:"
                && exact(&pair.0, 128)
                && exact(&pair.1, 512)
                && !sources.contains(&pair),
            "expected distinct exact client and adapter pairs with group: prefix",
        )?;
        sources.push(pair);
    }
    let identity = crate::social::Identity {
        adapter: scope.adapter,
        conversation: scope.conversation,
        persona: scope.persona,
        sender: scope.sender,
    };
    let result = service
        .run_read(move |store| {
            access.check_active()?;
            store
                .settings()
                .social
                .identify(&access.client, &identity)
                .filter(|binding| !binding.group())
                .ok_or(Forbidden)?;
            store.daily_replies(&sources, args.start, args.end)
        })
        .await?;
    Ok(Json(result))
}
