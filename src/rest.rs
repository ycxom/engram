use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, Path, Query, State,
        rejection::{JsonRejection, PathRejection, QueryRejection},
    },
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use rmcp::{
    ErrorData,
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ErrorCode},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::{
    store::Date,
    tools::{GetArgs, IdArgs, ListArgs, MemoryTools, SearchArgs, Target, UpdateArgs, WriteArgs},
};

pub fn routes(service: MemoryTools, body_limit: usize) -> Router {
    Router::new()
        .route("/api/v1/memories", get(list).post(write))
        .route("/api/v1/memories/search", post(search))
        .route(
            "/api/v1/memories/{id}",
            get(fetch).patch(update).delete(delete),
        )
        .layer(DefaultBodyLimit::max(body_limit))
        .with_state(service)
}

struct ApiError(StatusCode, Value);

type ApiResult = Result<Json<Value>, ApiError>;

impl ApiError {
    fn new(status: StatusCode, detail: &str) -> Self {
        Self(status, json!({"detail":detail}))
    }

    fn missing() -> Self {
        Self(
            StatusCode::NOT_FOUND,
            json!({"code":"not_found", "detail":"Memory not found"}),
        )
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(self.1)).into_response()
    }
}

impl From<JsonRejection> for ApiError {
    fn from(error: JsonRejection) -> Self {
        let status = match error.status() {
            status @ (StatusCode::PAYLOAD_TOO_LARGE | StatusCode::UNSUPPORTED_MEDIA_TYPE) => status,
            _ => StatusCode::UNPROCESSABLE_ENTITY,
        };
        Self::new(status, &error.body_text())
    }
}

impl From<QueryRejection> for ApiError {
    fn from(error: QueryRejection) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, &error.body_text())
    }
}

impl From<PathRejection> for ApiError {
    fn from(error: PathRejection) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, &error.body_text())
    }
}

impl From<ErrorData> for ApiError {
    fn from(error: ErrorData) -> Self {
        let status = if error.code == ErrorCode::INVALID_PARAMS {
            StatusCode::UNPROCESSABLE_ENTITY
        } else {
            StatusCode::INTERNAL_SERVER_ERROR
        };
        Self::new(status, &error.message)
    }
}

fn payload(result: CallToolResult) -> ApiResult {
    if result.is_error == Some(true) {
        // A missing fetch has only MCP text. Mutations return structured error codes.
        let Some(mut body) = result.structured_content else {
            return Err(ApiError::missing());
        };
        let detail = match body["code"].as_str() {
            Some("not_found") => return Err(ApiError::missing()),
            Some("revision_conflict") => "Memory revision conflict",
            Some("key_exists") => "Memory key already exists",
            Some("content_conflict") => "Memory content conflict",
            _ => {
                return Err(ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Unexpected memory error",
                ));
            }
        };
        body["detail"] = json!(detail);
        return Err(ApiError(StatusCode::CONFLICT, body));
    }
    result
        .structured_content
        .map(Json)
        .ok_or_else(|| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "Missing memory result"))
}

async fn write(
    State(service): State<MemoryTools>,
    args: Result<Json<WriteArgs>, JsonRejection>,
) -> ApiResult {
    payload(service.memory_write(Parameters(args?.0)).await?)
}

async fn search(
    State(service): State<MemoryTools>,
    args: Result<Json<SearchArgs>, JsonRejection>,
) -> ApiResult {
    payload(service.memory_search(Parameters(args?.0)).await?)
}

async fn list(
    State(service): State<MemoryTools>,
    args: Result<Query<ListArgs>, QueryRejection>,
) -> ApiResult {
    payload(service.memory_list(Parameters(args?.0)).await?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetQuery {
    as_of: Option<Date>,
    session_id: Option<String>,
}

async fn fetch(
    State(service): State<MemoryTools>,
    id: Result<Path<i64>, PathRejection>,
    params: Result<Query<GetQuery>, QueryRejection>,
) -> ApiResult {
    let query = params?.0;
    let args = GetArgs {
        target: Target {
            id: Some(id?.0),
            key: None,
        },
        as_of: query.as_of,
        session_id: query.session_id,
    };
    payload(service.memory_get(Parameters(args)).await?)
}

async fn update(
    State(service): State<MemoryTools>,
    id: Result<Path<i64>, PathRejection>,
    params: Result<Json<Map<String, Value>>, JsonRejection>,
) -> ApiResult {
    let mut body = params?.0;
    if body.keys().any(|key| {
        !matches!(
            key.as_str(),
            "expected_revision" | "content" | "when_to_read" | "mem_type"
        )
    }) {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "PATCH accepts only expected_revision, content, when_to_read and mem_type",
        ));
    }
    body.insert("id".into(), json!(id?.0));
    let args: UpdateArgs = serde_json::from_value(Value::Object(body))
        .map_err(|error| ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, &error.to_string()))?;
    payload(service.memory_update(Parameters(args)).await?)
}

async fn delete(
    State(service): State<MemoryTools>,
    id: Result<Path<i64>, PathRejection>,
) -> ApiResult {
    let result = payload(
        service
            .memory_delete(Parameters(IdArgs { id: id?.0 }))
            .await?,
    )?;
    if result["deleted"] == false {
        return Err(ApiError::missing());
    }
    Ok(result)
}
