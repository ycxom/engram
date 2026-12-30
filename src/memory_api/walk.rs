use super::{
    ApiError, Client, History, Json, JsonRejection, MemoryTools, Object, Router, Scope, State,
    StatusCode, post, require, search_budget, valid_text,
};
use crate::store::walk::GraphResult;
use serde::Deserialize;

pub(super) fn routes() -> Router<MemoryTools> {
    Router::new().route("/graph/search", post(search))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    scope: Object<Scope>,
    #[serde(default)]
    history: History,
    #[serde(default)]
    channel: bool,
    query: String,
    max_depth: Option<usize>,
    limit: Option<usize>,
    max_chars: Option<usize>,
}

async fn search(
    State(service): State<MemoryTools>,
    access: Client,
    body: Result<Json<Object<Args>>, JsonRejection>,
) -> Result<Json<GraphResult>, ApiError> {
    let Json(Object(args)) = body.map_err(|error| match error {
        JsonRejection::BytesRejection(_) => {
            ApiError(StatusCode::PAYLOAD_TOO_LARGE, "request body too large")
        }
        _ => ApiError(StatusCode::BAD_REQUEST, "invalid graph search request"),
    })?;
    let Object(scope) = args.scope;
    scope.validate()?;
    args.history.validate()?;
    let settings = service.settings();
    require(
        valid_text(args.query.trim(), settings.limits.query_chars),
        "query must contain 1–configured limit characters and no NUL",
    )?;
    let depth = args.max_depth.unwrap_or(2);
    require(
        (1..=3).contains(&depth),
        "max_depth must be between 1 and 3",
    )?;
    let (limit, chars) = search_budget(args.limit, args.max_chars, &settings)?;
    let result = service
        .run_read(move |store| {
            anyhow::ensure!(
                store.settings().features.graph_search,
                crate::social::Forbidden
            );
            let namespace = scope.checked_namespace(store, args.channel, &access)?;
            let linked = scope.linked_scope(store, &args.history);
            store.graph_search(
                args.history.read_scope(&namespace, linked.as_deref()),
                args.query.trim(),
                depth,
                limit,
                chars,
            )
        })
        .await?;
    service
        .activity
        .record(result.hits.iter().map(|h| h.memory_id));
    Ok(Json(result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use serde_json::{Value, json};
    use std::path::Path;
    use tower::ServiceExt;

    async fn call(service: &MemoryTools, data: Value) -> (StatusCode, Value) {
        let response = crate::memory_api::routes(service.clone(), 16384)
            .oneshot(
                Request::post("/graph/search")
                    .header("content-type", "application/json")
                    .body(Body::from(data.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 16384)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    #[tokio::test]
    async fn checks_request_and_records_only_returned_ids() -> anyhow::Result<()> {
        let scope = json!({"adapter":"chat","conversation":"test","persona":"bot","sender":"user"});
        let store = crate::Store::open(Path::new(":memory:"), "test".into())?;
        let namespace = serde_json::from_value::<Scope>(scope.clone())?
            .checked_namespace(&store, false, &None)?;
        let seed = store.remember(&namespace, "a", "lighthouse #Orion", &[])?.0;
        store.remember(&namespace, "b", "another #Orion", &[])?;
        let service = MemoryTools::new(store);
        let mut query = json!({"scope":scope,"query":"lighthouse","limit":1});
        for bad in [json!(-1), json!(0), json!(4), json!("3")] {
            query["max_depth"] = bad;
            assert_eq!(
                call(&service, query.clone()).await.0,
                StatusCode::BAD_REQUEST
            );
        }
        query["max_depth"] = json!(2);
        let (status, body) = call(&service, query.clone()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["hits"][0]["memory_id"], seed);
        assert_eq!(body["hits"][0]["path"], json!([]));
        query["channel"] = json!(true);
        assert_eq!(call(&service, query).await.1["hits"], json!([]));
        assert_eq!(
            serde_json::to_value(service.activity.page(Some(0)))?["events"],
            json!([{"ids":[seed]}])
        );
        Ok(())
    }
}
