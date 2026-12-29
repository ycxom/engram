use super::{ApiError, Client, Object, Scope, require, search_budget};
use crate::{
    store::{
        Date, MemType, SearchOptions, SearchQuery,
        timeline::{Cursor, END, Order, Timeline, Window},
    },
    tools::MemoryTools,
};
use axum::{
    Json, Router,
    extract::{State, rejection::JsonRejection},
    http::StatusCode,
    routing::post,
};
use serde::Deserialize;

pub(super) fn routes() -> Router<MemoryTools> {
    Router::new().route("/astrbot/timeline", post(timeline))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    scope: Object<Scope>,
    #[serde(default)]
    channel: bool,
    query: Option<String>,
    occurred_from: Option<i64>,
    occurred_until: Option<i64>,
    #[serde(default)]
    order: Order,
    cursor: Option<Object<Cursor>>,
    limit: Option<usize>,
    max_chars: Option<usize>,
    #[serde(default)]
    strict: bool,
    as_of: Option<Date>,
    mem_type: Option<MemType>,
}

async fn timeline(
    State(service): State<MemoryTools>,
    access: Client,
    body: Result<Json<Object<Request>>, JsonRejection>,
) -> Result<Json<Timeline>, ApiError> {
    let Json(Object(args)) = body.map_err(|error| match error {
        JsonRejection::BytesRejection(_) => {
            ApiError(StatusCode::PAYLOAD_TOO_LARGE, "request body too large")
        }
        _ => ApiError(StatusCode::BAD_REQUEST, "invalid timeline request"),
    })?;
    let Object(scope) = args.scope;
    scope.validate()?;
    let settings = service.settings();
    let query = args.query.unwrap_or_default();
    require(
        query.chars().count() <= settings.limits.query_chars && !query.contains('\0'),
        "query exceeds the configured limit or contains NUL",
    )?;
    let from = args.occurred_from.unwrap_or(0);
    let until = args.occurred_until.unwrap_or(END);
    require(
        0 <= from && from < until && until <= END,
        "expected Unix seconds with 0 <= occurred_from < occurred_until <= 253402300800",
    )?;
    let cursor = args.cursor.map(|Object(cursor)| cursor);
    require(
        cursor.is_none_or(|c| (0..END).contains(&c.occurred_at) && c.source_seq > 0),
        "invalid timeline cursor",
    )?;
    let (limit, max_chars) = search_budget(args.limit, args.max_chars, &settings)?;
    let page = service
        .run_read(move |store| {
            anyhow::ensure!(store.settings().features.timeline, crate::social::Forbidden);
            let namespace = scope.checked_namespace(store, args.channel, &access)?;
            let options = SearchOptions {
                strict: args.strict,
                as_of: args.as_of,
                ..Default::default()
            };
            store.timeline(
                &namespace,
                &SearchQuery::new(query.trim(), options),
                Window {
                    occurred_from: from,
                    occurred_until: until,
                    order: args.order,
                    cursor,
                    mem_type: args.mem_type,
                },
                limit,
                max_chars,
            )
        })
        .await?;
    service
        .activity
        .record(page.hits.iter().map(|h| h.memory_id));
    Ok(Json(page))
}
