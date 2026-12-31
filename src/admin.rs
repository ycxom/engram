//! Built-in login, management page and authenticated JSON API.

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, Path, Query, Request, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{HeaderMap, Method, StatusCode, Uri, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    HttpRoutes, StartupConfig,
    admin_auth::{AdminLogin, Credentials, Sessions},
    allowed_request_host, diagnostics,
    store::{
        BatchRemoval, EvidenceMessage, Memory, MutationError, NebulaGraph, RelatedPage,
        SearchResult, Stats, Store, VersionPage, graph::quality, people::profile,
    },
    tools::{
        MemoryTools, SESSION_ID_ERROR, WHEN_TO_READ_ERROR, valid_session_id, valid_when_to_read,
    },
};

mod learning;
pub(crate) use learning::Learning;

const PAGE: &str = include_str!("admin.html");
const LOGIN_PAGE: &str = include_str!("login.html");

#[derive(Clone)]
struct AdminState {
    service: MemoryTools,
    reader: Option<Arc<tokio::sync::Mutex<Store>>>,
    config_path: Arc<PathBuf>,
    config_write: Arc<Mutex<()>>,
    sessions: Arc<Sessions>,
    http: Arc<HttpRoutes>,
    startup: Arc<StartupConfig>,
    learning: Arc<Learning>,
}

impl AdminState {
    /// 图谱、人物和统计等共用一个只读连接，排队等待时不占用阻塞线程或机器人服务的锁。
    async fn report<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&Store) -> anyhow::Result<T> + Send + 'static,
    ) -> anyhow::Result<T> {
        let Some(reader) = &self.reader else {
            return self.service.run_store(operation).await;
        };
        let mut reader = reader.clone().lock_owned().await;
        let settings = self.service.settings();
        tokio::task::spawn_blocking(move || {
            if reader.settings() != settings.as_ref() {
                reader.apply_settings((*settings).clone());
            }
            operation(&reader)
        })
        .await?
    }
}

pub async fn routes(
    service: MemoryTools,
    config_path: PathBuf,
    login_config: AdminLogin,
    http: Arc<HttpRoutes>,
    startup: StartupConfig,
    learning: Arc<Learning>,
) -> anyhow::Result<Router> {
    let reader = service
        .run_store(Store::open_report_reader)
        .await?
        .map(|store| Arc::new(tokio::sync::Mutex::new(store)));
    let state = AdminState {
        service,
        reader,
        config_path: Arc::new(config_path),
        config_write: Arc::new(Mutex::new(())),
        sessions: Arc::new(Sessions::new(login_config)),
        http,
        startup: Arc::new(startup),
        learning,
    };
    let api = Router::new()
        .route("/api/stats", get(stats))
        .route("/api/dashboard", get(dashboard))
        .route("/api/vector/stats", get(vector_stats))
        .route("/api/reflection", get(reflection))
        .route("/api/memories", get(list).post(create))
        .route("/api/memories/{id}", get(show).put(update).delete(remove))
        .route("/api/memories/{id}/sources", get(sources))
        .route("/api/memories/{id}/versions", get(versions))
        .route("/api/memories/{id}/restore", post(restore))
        .route("/api/memories/{id}/related", get(related))
        .route(
            "/api/memories/{id}/related/{target_id}",
            axum::routing::put(set_related).delete(set_related),
        )
        .route("/api/memories/{id}/read", post(record_read))
        .route("/api/search", get(search))
        .route("/api/batches", get(batches))
        .route("/api/nebula", get(nebula))
        .route("/api/graph", get(graph))
        .route("/api/graph/quality", get(scan_graph).post(review_graph))
        .route("/api/graph/activity", get(graph_activity))
        .route("/api/batches/{id}", axum::routing::delete(revoke_batch))
        .route(
            "/api/batches/{id}/summary",
            axum::routing::delete(delete_summary),
        )
        .route("/api/people", get(people))
        .route("/api/people/confirm", post(confirm_mentions))
        .route(
            "/api/people/profile",
            axum::routing::put(save_profile).delete(delete_profile),
        )
        .route("/api/people/profile/draft", post(draft_profile))
        .route(
            "/api/people/profile/learning",
            get(learning::status).post(learning::start),
        )
        .route(
            "/api/people/profile/exclusion",
            axum::routing::put(exclude_profile),
        )
        .route("/api/people/link", post(link_people))
        .route("/api/people/unlink", post(unlink_people))
        .route("/api/config", get(config).put(update_config))
        .route("/api/admin/history-sources", get(history_sources))
        .route("/api/admin/logs", get(logs))
        .route("/api/admin/check/{check}", post(check_service))
        .layer(DefaultBodyLimit::max(1024 * 1024))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_session,
        ));
    Ok(Router::new()
        .route("/", get(page))
        .route("/login", post(login).layer(DefaultBodyLimit::max(8192)))
        .route("/logout", post(logout))
        .merge(api)
        .layer(middleware::from_fn_with_state(state.clone(), guard_browser))
        .with_state(state))
}

async fn page(State(state): State<AdminState>, headers: HeaderMap) -> Html<&'static str> {
    Html(if state.sessions.authorized(&headers) {
        PAGE
    } else {
        LOGIN_PAGE
    })
}

async fn logs() -> Json<Vec<diagnostics::Event>> {
    Json(diagnostics::events())
}

async fn check_service(
    State(state): State<AdminState>,
    Path(check): Path<diagnostics::Check>,
) -> Result<Json<diagnostics::CheckResult>, StatusCode> {
    let permit = state
        .learning
        .diagnostic_slot
        .clone()
        .try_acquire_owned()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    // Keep the test and its permit alive even if the browser disconnects.
    tokio::spawn(async move {
        let _permit = permit;
        Json(diagnostics::run(check, &state.service).await)
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

async fn login(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Json(credentials): Json<Credentials>,
) -> Response {
    match state.sessions.login(credentials, &headers) {
        Some(cookie) => (StatusCode::NO_CONTENT, [(header::SET_COOKIE, cookie)]).into_response(),
        None => {
            tokio::time::sleep(std::time::Duration::from_millis(350)).await;
            StatusCode::UNAUTHORIZED.into_response()
        }
    }
}

async fn logout(State(state): State<AdminState>, headers: HeaderMap) -> impl IntoResponse {
    (
        StatusCode::NO_CONTENT,
        [(header::SET_COOKIE, state.sessions.logout(&headers))],
    )
}

async fn require_session(
    State(state): State<AdminState>,
    request: Request,
    next: Next,
) -> Response {
    if !state.sessions.authorized(request.headers()) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    next.run(request).await
}

async fn guard_browser(State(state): State<AdminState>, request: Request, next: Next) -> Response {
    let Some(host) = allowed_request_host(&request, &state.http.allowed_hosts()) else {
        return (StatusCode::FORBIDDEN, "Host is not allowed").into_response();
    };
    let unsafe_method = !matches!(*request.method(), Method::GET | Method::HEAD);
    let mut origins = request.headers().get_all(header::ORIGIN).iter();
    let origin_allowed = match origins.next() {
        None => !unsafe_method,
        Some(origin) => {
            origins.next().is_none()
                && origin
                    .to_str()
                    .ok()
                    .and_then(|value| value.parse::<Uri>().ok())
                    .is_some_and(|origin| {
                        let scheme = state.sessions.scheme();
                        let default_port = if scheme == "https" { 443 } else { 80 };
                        origin.scheme_str() == Some(scheme)
                            && origin.path() == "/"
                            && origin.query().is_none()
                            && origin.authority().is_some_and(|authority| {
                                !authority.as_str().contains('@')
                                    && authority.host().eq_ignore_ascii_case(host.host())
                                    && authority.port_u16().unwrap_or(default_port)
                                        == host.port_u16().unwrap_or(default_port)
                            })
                    })
        }
    };
    if !origin_allowed {
        return (StatusCode::FORBIDDEN, "Origin is not allowed").into_response();
    }
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    response
        .headers_mut()
        .insert(header::X_FRAME_OPTIONS, "DENY".parse().unwrap());
    response
}

#[derive(Deserialize)]
struct ListArgs {
    page: Option<u32>,
    page_size: Option<usize>,
    kind: Option<String>,
    before_id: Option<i64>,
    limit: Option<usize>,
    /// 显式列出已过期的 Planned 记忆（默认排除）。
    #[serde(default)]
    include_expired: bool,
}

#[derive(Deserialize)]
struct SearchArgs {
    q: String,
    kind: Option<String>,
    /// 显式搜索已过期的 Planned 记忆（默认排除）。
    #[serde(default)]
    include_expired: bool,
}

#[derive(Deserialize)]
struct CreateArgs {
    content: String,
    kind: String,
    #[serde(default)]
    importance: f64,
    when_to_read: Option<String>,
    /// 记忆类型（episodic/planned/factual/relational/preference），缺省 factual。
    #[serde(default)]
    mem_type: crate::store::MemType,
}

#[derive(Deserialize)]
struct UpdateArgs {
    content: String,
    expected_revision: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_context_update")]
    when_to_read: Option<Option<String>>,
    /// 省略则保留原记忆类型。
    mem_type: Option<crate::store::MemType>,
}

// An omitted field retains the trigger. An explicit null clears it.
fn deserialize_context_update<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
struct VersionsArgs {
    limit: Option<usize>,
    before_id: Option<i64>,
}

#[derive(Deserialize)]
struct RestoreArgs {
    version_id: i64,
    expected_revision: Option<i64>,
}

#[derive(Deserialize)]
struct RelatedArgs {
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct ReadArgs {
    session_id: String,
}

#[derive(Serialize)]
struct MemoryView {
    #[serde(flatten)]
    memory: Memory,
    batch_count: i64,
    /// 当前（或任意）模型是否已为这条记忆保存向量。
    vectorized: bool,
}

async fn stats(State(state): State<AdminState>) -> Result<Json<Stats>, ApiError> {
    Ok(Json(state.report(Store::stats).await?))
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct DashboardQuery {
    offset_minutes: i32,
}

async fn dashboard(
    State(state): State<AdminState>,
    Query(query): Query<DashboardQuery>,
) -> Result<Json<Value>, ApiError> {
    require(
        (-720..=840).contains(&query.offset_minutes),
        "时区偏移超出范围。",
    )?;
    Ok(Json(
        state
            .report(move |store| store.dashboard(query.offset_minutes))
            .await?,
    ))
}

async fn list(
    State(state): State<AdminState>,
    Query(args): Query<ListArgs>,
) -> Result<Response, ApiError> {
    let kind = validated_kind(args.kind)?;
    let list_limit = state.service.settings().limits.list_limit as usize;
    if args.page.is_some() || args.page_size.is_some() {
        require(
            args.before_id.is_none(),
            "page cannot be used with before_id",
        )?;
        let (page, size) = pagination(args.page, args.page_size.or(args.limit))?;
        let result = state
            .report(move |store| {
                store.list_page(
                    page,
                    size.min(list_limit),
                    kind.as_deref(),
                    args.include_expired,
                )
            })
            .await?;
        return Ok(Json(result).into_response());
    }
    let limit = args.limit.unwrap_or(50).min(list_limit);
    require(
        limit >= 1,
        "limit must be between 1 and the configured limit",
    )?;
    require(
        args.before_id.is_none_or(|id| id > 0),
        "before_id must be positive",
    )?;
    Ok(Json(
        state
            .report(move |store| {
                store.list_filtered(
                    limit,
                    args.before_id,
                    kind.as_deref(),
                    None,
                    false,
                    args.include_expired,
                )
            })
            .await?,
    )
    .into_response())
}

async fn create(
    State(state): State<AdminState>,
    body: Result<Json<CreateArgs>, JsonRejection>,
) -> Result<Json<Memory>, ApiError> {
    let args = body?;
    require(
        kind_allowed(&args.kind),
        "kind must be one of fact, summary, message",
    )?;
    let content_chars = state.service.settings().limits.content_chars;
    require(
        !args.content.trim().is_empty() && args.content.chars().count() <= content_chars,
        "content must contain 1–configured limit characters",
    )?;
    require(
        (0.0..=1.0).contains(&args.importance),
        "importance must be between 0 and 1",
    )?;
    require(
        args.when_to_read.as_deref().is_none_or(valid_when_to_read),
        WHEN_TO_READ_ERROR,
    )?;
    let memory = state
        .service
        .run_store(move |store| {
            store.write_with_context(
                &args.content,
                &args.kind,
                args.importance,
                args.when_to_read.as_deref().map(str::trim),
                args.mem_type,
            )
        })
        .await?;
    Ok(Json(memory))
}

async fn show(
    State(state): State<AdminState>,
    Path(id): Path<i64>,
) -> Result<Json<MemoryView>, ApiError> {
    require(id > 0, "id must be positive")?;
    let view = state
        .service
        .run_read(move |store| {
            let Some(memory) = store.get(id)? else {
                return Ok(None);
            };
            Ok(Some(MemoryView {
                vectorized: store.vector_status(memory.id)?,
                memory,
                batch_count: store.batch_count(id)?,
            }))
        })
        .await?
        .ok_or_else(not_found)?;
    Ok(Json(view))
}

async fn update(
    State(state): State<AdminState>,
    Path(id): Path<i64>,
    body: Result<Json<UpdateArgs>, JsonRejection>,
) -> Result<Json<Memory>, ApiError> {
    let args = body?;
    require(id > 0, "id must be positive")?;
    let content_chars = state.service.settings().limits.content_chars;
    require(
        !args.content.trim().is_empty() && args.content.chars().count() <= content_chars,
        "content must contain 1–configured limit characters",
    )?;
    require(
        args.when_to_read
            .as_ref()
            .and_then(|trigger| trigger.as_deref())
            .is_none_or(valid_when_to_read),
        WHEN_TO_READ_ERROR,
    )?;
    require(
        args.expected_revision.is_none_or(|v| v > 0),
        "expected_revision must be positive",
    )?;
    let memory = state
        .service
        .run_store(move |store| {
            let context = args
                .when_to_read
                .as_ref()
                .map(|trigger| trigger.as_deref().map(str::trim));
            if let Some(revision) = args.expected_revision {
                return store.update_checked(id, revision, &args.content, context, args.mem_type);
            }
            Ok(store
                .update_with_context(id, &args.content, context, args.mem_type)?
                .ok_or(MutationError::ContentConflict))
        })
        .await??;
    Ok(Json(memory))
}

async fn remove(
    State(state): State<AdminState>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    require(id > 0, "id must be positive")?;
    let deleted = state
        .service
        .run_store(move |store| store.delete(id))
        .await?;
    if !deleted {
        return Err(not_found());
    }
    Ok(Json(json!({"deleted": true})))
}

async fn sources(
    State(state): State<AdminState>,
    Path(id): Path<i64>,
    Query(filter): Query<SourceFilter>,
) -> Result<Json<Vec<EvidenceMessage>>, ApiError> {
    require(id > 0, "id must be positive")?;
    let messages = state
        .service
        .run_read(move |store| store.sources(id, filter.batch_id.as_deref()))
        .await?;
    if messages.is_empty() {
        let exists = state
            .service
            .run_read(move |store| store.get(id).map(|memory| memory.is_some()))
            .await?;
        if !exists {
            return Err(not_found());
        }
    }
    Ok(Json(messages))
}

async fn versions(
    State(state): State<AdminState>,
    Path(id): Path<i64>,
    query: Result<Query<VersionsArgs>, QueryRejection>,
) -> Result<Json<VersionPage>, ApiError> {
    let Query(args) = query?;
    require(id > 0, "id must be positive")?;
    require(
        args.before_id.is_none_or(|id| id > 0),
        "before_id must be positive",
    )?;
    let limit = args.limit.unwrap_or(20);
    require(
        (1..=100).contains(&limit),
        "limit must be between 1 and 100",
    )?;
    state
        .service
        .run_read(move |store| store.list_versions(id, limit, args.before_id))
        .await?
        .map(Json)
        .ok_or_else(not_found)
}

async fn restore(
    State(state): State<AdminState>,
    Path(id): Path<i64>,
    body: Result<Json<RestoreArgs>, JsonRejection>,
) -> Result<Json<Memory>, ApiError> {
    let Json(args) = body?;
    require(id > 0, "id must be positive")?;
    require(args.version_id > 0, "version_id must be positive")?;
    require(
        args.expected_revision.is_none_or(|v| v > 0),
        "expected_revision must be positive",
    )?;
    if let Some(revision) = args.expected_revision {
        return Ok(Json(
            state
                .service
                .run_store(move |store| store.restore_checked(id, args.version_id, revision))
                .await??,
        ));
    }
    state
        .service
        .run_store(move |store| store.restore_version(id, args.version_id))
        .await?
        .map(Json)
        .ok_or_else(|| {
            conflict(
                "Version or memory no longer exists, or its content already exists in this kind",
            )
        })
}

async fn related(
    State(state): State<AdminState>,
    Path(id): Path<i64>,
    query: Result<Query<RelatedArgs>, QueryRejection>,
) -> Result<Json<RelatedPage>, ApiError> {
    let Query(args) = query?;
    require(id > 0, "id must be positive")?;
    let limit = args.limit.unwrap_or(8);
    require(
        (1..=100).contains(&limit),
        "limit must be between 1 and 100",
    )?;
    state
        .service
        .run_read(move |store| store.related(id, limit))
        .await?
        .map(Json)
        .ok_or_else(not_found)
}

async fn set_related(
    State(state): State<AdminState>,
    Path((id, target_id)): Path<(i64, i64)>,
    method: Method,
) -> Result<Json<Value>, ApiError> {
    require(id > 0 && target_id > 0, "id and target_id must be positive")?;
    require(id != target_id, "A memory cannot be related to itself")?;
    let manual = method == Method::PUT;
    let exists = state
        .service
        .run_store(move |store| store.set_related(id, target_id, manual))
        .await?;
    if !exists {
        return Err(not_found());
    }
    Ok(Json(json!({"manual": manual})))
}

async fn record_read(
    State(state): State<AdminState>,
    Path(id): Path<i64>,
    body: Result<Json<ReadArgs>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let Json(args) = body?;
    require(id > 0, "id must be positive")?;
    require(valid_session_id(&args.session_id), SESSION_ID_ERROR)?;
    let recorded = state
        .service
        .run_store(move |store| store.record_read(id, &args.session_id))
        .await?;
    if !recorded {
        return Err(not_found());
    }
    Ok(Json(json!({"recorded": true})))
}

async fn search(
    State(state): State<AdminState>,
    Query(args): Query<SearchArgs>,
) -> Result<Json<SearchResult>, ApiError> {
    let kind = validated_kind(args.kind)?;
    let limits = state.service.settings().limits.clone();
    require(
        !args.q.trim().is_empty() && args.q.chars().count() <= limits.query_chars,
        "q must contain 1–configured limit characters",
    )?;
    Ok(Json(
        state
            .service
            .run_search(true, move |store| {
                store.search_in_mode(
                    store.namespace(),
                    args.q.trim(),
                    kind.as_deref(),
                    limits.search_limit as usize,
                    limits.search_max_chars,
                    crate::store::SearchOptions {
                        include_expired: args.include_expired,
                        ..crate::store::SearchOptions::default()
                    },
                )
            })
            .await?,
    ))
}

fn pagination(page: Option<u32>, size: Option<usize>) -> Result<(usize, usize), ApiError> {
    let page = page.unwrap_or(1) as usize;
    let size = size.unwrap_or(20);
    require(
        page > 0 && (1..=200).contains(&size),
        "page must be positive and page_size must be 1–200",
    )?;
    Ok((page, size))
}

#[derive(Deserialize)]
struct BatchQuery {
    memory_id: Option<i64>,
    page: Option<u32>,
    page_size: Option<usize>,
    q: Option<String>,
}

async fn batches(
    State(state): State<AdminState>,
    Query(args): Query<BatchQuery>,
) -> Result<Response, ApiError> {
    if args.page.is_none()
        && args.page_size.is_none()
        && args.q.is_none()
        && args.memory_id.is_none()
    {
        return Ok(Json(state.report(Store::batches).await?).into_response());
    }
    let (page, size) = pagination(args.page, args.page_size)?;
    let q = args.q.unwrap_or_default();
    let result = state
        .report(move |store| store.batches_page(page, size, q.trim(), args.memory_id))
        .await?;
    Ok(Json(result).into_response())
}

#[derive(Deserialize)]
struct ActivityQuery {
    after: Option<u64>,
}

async fn graph_activity(
    State(state): State<AdminState>,
    Query(args): Query<ActivityQuery>,
) -> Json<crate::activity::ActivityPage> {
    Json(state.service.activity.page(args.after))
}

#[derive(Deserialize)]
struct GraphQuery {
    actor: Option<i64>,
    kind: Option<String>,
    limit: Option<usize>,
    q: Option<String>,
}

async fn graph(
    State(state): State<AdminState>,
    Query(args): Query<GraphQuery>,
) -> Result<Json<Value>, ApiError> {
    let limit = args.limit.unwrap_or(700);
    let q = args.q.unwrap_or_default();
    require((1..=2000).contains(&limit), "limit must be 1–2000")?;
    require(
        q.chars().count() <= 256 && !q.contains('\0'),
        "invalid graph query",
    )?;
    require(
        matches!(
            args.kind.as_deref(),
            None | Some("person" | "topic" | "summary" | "fact" | "message")
        ),
        "invalid node kind",
    )?;
    Ok(Json(
        state
            .report(move |store| {
                store.admin_graph(args.actor, q.trim(), args.kind.as_deref(), limit)
            })
            .await?,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QualityQuery {
    #[serde(default)]
    scope: quality::Scope,
    before_id: Option<i64>,
}

async fn scan_graph(
    State(state): State<AdminState>,
    Query(query): Query<QualityQuery>,
) -> Result<Json<Value>, ApiError> {
    require(query.before_id.is_none_or(|id| id > 0), "记忆编号无效")?;
    Ok(Json(
        state
            .report(move |store| store.graph_quality(query.scope, query.before_id))
            .await?,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GraphReview {
    action: quality::Action,
    items: Vec<quality::Selection>,
}

async fn review_graph(
    State(state): State<AdminState>,
    Json(review): Json<GraphReview>,
) -> Result<Json<Value>, ApiError> {
    require(
        (1..=32).contains(&review.items.len())
            && review
                .items
                .iter()
                .all(|item| item.id > 0 && item.stamp.len() == 64),
        "每次请选择 1 至 32 条已预览的记忆",
    )?;
    Ok(Json(
        state
            .service
            .run_store(move |store| store.review_graph(review.action, review.items))
            .await?,
    ))
}

async fn nebula(
    State(state): State<AdminState>,
    Query(args): Query<GraphQuery>,
) -> Result<Json<NebulaGraph>, ApiError> {
    let kind = validated_kind(args.kind)?;
    let limit = args.limit.unwrap_or(1000);
    require((1..=4000).contains(&limit), "limit must be 1–4000")?;
    Ok(Json(
        state
            .report(move |store| store.nebula_graph(kind.as_deref(), limit))
            .await?,
    ))
}

#[derive(Deserialize)]
struct SourceFilter {
    batch_id: Option<String>,
}

#[derive(Deserialize)]
struct BatchArgs {
    batch_id: String,
}

#[derive(Deserialize)]
struct DeleteSummaryArgs {
    expected_batches: i64,
}

async fn delete_summary(
    State(state): State<AdminState>,
    Path(id): Path<i64>,
    Query(args): Query<DeleteSummaryArgs>,
) -> Result<Json<Value>, ApiError> {
    require(
        id > 0 && args.expected_batches > 0,
        "id and expected_batches must be positive",
    )?;
    let deleted = state
        .service
        .run_store(move |store| store.admin_delete_summary(id, args.expected_batches))
        .await?;
    if !deleted {
        return Err(conflict("摘要已删除或来源批次数已变更，请刷新后重新确认。"));
    }
    Ok(Json(json!({"deleted": true})))
}

async fn revoke_batch(
    State(state): State<AdminState>,
    Path(id): Path<i64>,
    Query(args): Query<BatchArgs>,
) -> Result<Json<BatchRemoval>, ApiError> {
    require(id > 0, "id must be positive")?;
    Ok(Json(
        state
            .service
            .run_store(move |store| store.admin_forget_batch(id, &args.batch_id))
            .await?,
    ))
}

async fn history_sources(State(state): State<AdminState>) -> Result<Json<Vec<String>>, ApiError> {
    Ok(Json(state.report(Store::history_sources).await?))
}

async fn vector_stats(State(state): State<AdminState>) -> Result<Json<Value>, ApiError> {
    Ok(Json(
        state.service.run_read(|s| Ok(s.vector_stats())).await?,
    ))
}

async fn people(State(state): State<AdminState>) -> Result<Json<Value>, ApiError> {
    Ok(Json(state.report(Store::people_with_profiles).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Confirmation {
    ids: Vec<String>,
    confirmed: bool,
}

async fn confirm_mentions(
    State(state): State<AdminState>,
    Json(selection): Json<Confirmation>,
) -> Result<Json<Value>, ApiError> {
    require(
        (1..=100).contains(&selection.ids.len())
            && selection
                .ids
                .iter()
                .all(|id| id.starts_with("n_") && id.len() == 34),
        "每次请选择 1 至 100 个独立提及",
    )?;
    Ok(Json(
        state
            .service
            .run_store(move |store| store.confirm_mentions(&selection.ids, selection.confirmed))
            .await?,
    ))
}

async fn reflection(State(state): State<AdminState>) -> Result<Json<Value>, ApiError> {
    Ok(Json(state.report(Store::reflection).await?))
}

fn profile_changed(changed: bool) -> Result<Json<Value>, ApiError> {
    if !changed {
        return Err(conflict("画像已被修改或删除，请刷新后核对。"));
    }
    Ok(Json(json!({"ok":true})))
}

async fn save_profile(
    State(state): State<AdminState>,
    Json(edit): Json<profile::Edit>,
) -> Result<Json<Value>, ApiError> {
    require(
        edit.valid(),
        "请填写画像或启用自动学习，每项限 2000 字，不能含非法控制字符。",
    )?;
    profile_changed(
        state
            .service
            .run_store(move |store| store.save_profile(edit))
            .await?,
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileExclusion {
    #[serde(flatten)]
    target: profile::Target,
    excluded: bool,
}

async fn exclude_profile(
    State(state): State<AdminState>,
    Json(args): Json<ProfileExclusion>,
) -> Result<Json<Value>, ApiError> {
    profile_changed(
        state
            .service
            .run_store(move |store| store.exclude_profile(args.target, args.excluded))
            .await?,
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileDeletion {
    #[serde(flatten)]
    target: profile::Target,
    revision: String,
}

async fn delete_profile(
    State(state): State<AdminState>,
    Json(args): Json<ProfileDeletion>,
) -> Result<Json<Value>, ApiError> {
    profile_changed(
        state
            .service
            .run_store(move |store| store.delete_profile(args.target, &args.revision))
            .await?,
    )
}

async fn draft_profile(
    State(state): State<AdminState>,
    Json(target): Json<profile::Target>,
) -> Result<Json<Value>, ApiError> {
    let permit = state
        .learning
        .diagnostic_slot
        .clone()
        .try_acquire_owned()
        .map_err(|_| {
            ApiError::Static(
                StatusCode::TOO_MANY_REQUESTS,
                "模型正在处理其他测试或草稿，请稍后重试。",
            )
        })?;
    let settings = state.service.settings();
    require(
        settings.profile_model_enabled(),
        "请在服务配置的「人物画像」中允许使用聊天模型，或手动填写画像。",
    )?;
    let samples = state
        .report(move |store| store.profile_samples(target))
        .await?;
    require(
        !samples.is_empty(),
        "没有可用的本人原话样本，请手动填写画像。",
    )?;
    let count = samples.len();
    require(
        Arc::ptr_eq(&settings, &state.service.settings()),
        "设置已更新，请重新草拟。",
    )?;
    let snapshot = settings.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        crate::rerank::profile_draft(&settings.rerank, &samples)
    })
    .await
    .map_err(|_| ApiError::Static(StatusCode::INTERNAL_SERVER_ERROR, "生成画像失败。"))?
    .map_err(|message| ApiError::Static(StatusCode::BAD_GATEWAY, message))?;
    require(
        Arc::ptr_eq(&snapshot, &state.service.settings()),
        "设置已更新，请重新草拟。",
    )?;
    match result {
        profile::Draft::Insufficient => Err(ApiError::Static(
            StatusCode::BAD_REQUEST,
            "现有发言不足以推测交流偏好，请等更多发言后再草拟。",
        )),
        profile::Draft::Impression(personality, tone) => Ok(Json(
            json!({"personality":personality,"tone":tone,"count":count,"stage":profile::stage(count)}),
        )),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PersonPair {
    left: String,
    right: String,
}

async fn link_people(
    State(state): State<AdminState>,
    Json(pair): Json<PersonPair>,
) -> Result<Json<Value>, ApiError> {
    require(
        pair.left != pair.right
            && [&pair.left, &pair.right]
                .iter()
                .all(|id| !id.is_empty() && id.len() <= 128),
        "请选择两个不同的人物",
    )?;
    Ok(Json(
        state
            .service
            .run_store(move |store| store.people_link(&pair.left, &pair.right))
            .await?,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PersonLinkId {
    id: i64,
}

async fn unlink_people(
    State(state): State<AdminState>,
    Json(link): Json<PersonLinkId>,
) -> Result<Json<Value>, ApiError> {
    require(link.id != 0 && link.id != i64::MIN, "关联编号无效")?;
    Ok(Json(
        state
            .service
            .run_store(move |store| store.people_unlink(link.id))
            .await?,
    ))
}

async fn config(State(state): State<AdminState>) -> Result<impl IntoResponse, ApiError> {
    tokio::task::spawn_blocking(move || {
        let _guard = state.config_write.lock().unwrap();
        let value = read_config(&state.config_path).map_err(|error| {
            ApiError::with_message(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Configuration file is unreadable: {error}"),
            )
        })?;
        let config = crate::parse_config(&value)?;
        Ok(config_response(&state, &config, value))
    })
    .await
    .map_err(|_| {
        ApiError::with_message(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Configuration task failed",
        )
    })?
}

async fn update_config(
    State(state): State<AdminState>,
    body: Result<Json<Value>, JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Json(value) = body?;
    tokio::task::spawn_blocking(move || {
        let _guard = state.config_write.lock().unwrap();
        let (mut value, config) = prepare_config(&state.config_path, value)?;
        let active = state
            .http
            .prepare(state.service.clone(), &config.http, &config.settings.body)
            .map_err(|error| ConfigError::Invalid(error.to_string()))?;
        state.service.update_settings(config.settings.clone(), || {
            persist_config(&state.config_path, &value)
        })?;
        state.http.activate(active);
        hide_login(&mut value);
        Ok(config_response(&state, &config, value))
    })
    .await
    .map_err(|_| {
        ApiError::with_message(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Configuration task failed",
        )
    })?
}

fn config_response(state: &AdminState, config: &crate::Config, value: Value) -> Response {
    let pending = state.startup.pending(config, &state.config_path).join(",");
    ([("x-engram-restart-required", pending)], Json(value)).into_response()
}

enum ConfigError {
    Io(String),
    Invalid(String),
}

impl From<ConfigError> for ApiError {
    fn from(error: ConfigError) -> Self {
        match error {
            ConfigError::Io(message) => {
                Self::with_message(StatusCode::INTERNAL_SERVER_ERROR, message)
            }
            ConfigError::Invalid(message) => Self::with_message(StatusCode::BAD_REQUEST, message),
        }
    }
}

fn read_config(path: &std::path::Path) -> anyhow::Result<Value> {
    let bytes = std::fs::read(path)?;
    let mut value: Value = serde_json::from_slice(&bytes)?;
    let settings = value.get("settings").cloned().unwrap_or_else(|| json!({}));
    let settings: crate::settings::Settings = serde_json::from_value(settings)?;
    value["settings"] = serde_json::to_value(settings)?;
    hide_login(&mut value);
    Ok(value)
}

fn hide_login(value: &mut Value) {
    if let Some(http) = value.get_mut("http").and_then(Value::as_object_mut) {
        http.remove("admin_login");
        http.remove("ui_token");
    }
}

fn prepare_config(
    path: &std::path::Path,
    mut value: Value,
) -> Result<(Value, crate::Config), ConfigError> {
    if value.pointer("/http/admin_login").is_some() || value.pointer("/http/ui_token").is_some() {
        return Err(ConfigError::Invalid(
            "Admin credentials can only be changed in the configuration file".into(),
        ));
    }
    // Validate before indexing: `http` might be an invalid non-object value.
    crate::validate_config(&value).map_err(|error| ConfigError::Invalid(error.to_string()))?;
    let bytes = std::fs::read(path).map_err(|error| ConfigError::Io(error.to_string()))?;
    let current: Value =
        serde_json::from_slice(&bytes).map_err(|error| ConfigError::Io(error.to_string()))?;
    if let Some(login) = current.pointer("/http/admin_login") {
        value["http"]["admin_login"] = login.clone();
    }
    let config =
        crate::parse_config(&value).map_err(|error| ConfigError::Invalid(error.to_string()))?;
    // Keep sparse configuration documents sparse, including submissions from an older UI.
    for (path, old, current) in [
        ("/settings", "astrbot", "conversation"),
        ("/settings/body", "astrbot_bytes", "conversation_bytes"),
    ] {
        if let Some(fields) = value.pointer_mut(path).and_then(Value::as_object_mut)
            && let Some(field) = fields.remove(old)
        {
            fields.insert(current.into(), field);
        }
    }
    Ok((value, config))
}

fn persist_config(path: &std::path::Path, value: &Value) -> Result<(), ConfigError> {
    use std::io::Write;
    let text =
        serde_json::to_string_pretty(value).map_err(|error| ConfigError::Io(error.to_string()))?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let mut temp = tempfile::NamedTempFile::new_in(parent)
        .map_err(|error| ConfigError::Io(error.to_string()))?;
    writeln!(temp, "{text}").map_err(|error| ConfigError::Io(error.to_string()))?;
    temp.as_file()
        .sync_all()
        .map_err(|error| ConfigError::Io(error.to_string()))?;
    temp.persist(path)
        .map_err(|error| ConfigError::Io(error.to_string()))?;
    Ok(())
}

fn validated_kind(kind: Option<String>) -> Result<Option<String>, ApiError> {
    kind.map(|kind| {
        require(
            kind_allowed(&kind),
            "kind must be one of fact, summary, message",
        )
        .map(|()| kind)
    })
    .transpose()
}

fn kind_allowed(kind: &str) -> bool {
    matches!(kind, "fact" | "summary" | "message")
}

const fn not_found() -> ApiError {
    ApiError::not_found("Memory not found")
}

fn conflict(message: &'static str) -> ApiError {
    ApiError::with_message(StatusCode::CONFLICT, message)
}

#[derive(Debug)]
enum ApiError {
    Static(StatusCode, &'static str),
    Owned(StatusCode, String),
    Mutation(MutationError),
}

impl From<MutationError> for ApiError {
    fn from(error: MutationError) -> Self {
        Self::Mutation(error)
    }
}

impl ApiError {
    const fn not_found(message: &'static str) -> Self {
        Self::Static(StatusCode::NOT_FOUND, message)
    }

    fn with_message(status: StatusCode, message: impl Into<String>) -> Self {
        Self::Owned(status, message.into())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        match self {
            ApiError::Mutation(error) => {
                let (status, message) = match &error {
                    MutationError::RevisionConflict { current_revision } => (
                        StatusCode::CONFLICT,
                        format!("记忆已更新至第 {current_revision} 版，请重新打开后核对修改。"),
                    ),
                    MutationError::NotFound => {
                        (StatusCode::NOT_FOUND, "记忆或历史版本不存在。".to_owned())
                    }
                    _ => (
                        StatusCode::CONFLICT,
                        "该内容已存在，或原记忆已删除。".to_owned(),
                    ),
                };
                let mut body = json!(error);
                body["error"] = json!(message);
                (status, Json(body)).into_response()
            }
            ApiError::Static(status, message) => {
                (status, Json(json!({"error": message}))).into_response()
            }
            ApiError::Owned(status, message) => {
                (status, Json(json!({"error": message}))).into_response()
            }
        }
    }
}

impl From<JsonRejection> for ApiError {
    fn from(_: JsonRejection) -> Self {
        Self::Static(StatusCode::BAD_REQUEST, "Invalid JSON body")
    }
}

impl From<QueryRejection> for ApiError {
    fn from(_: QueryRejection) -> Self {
        Self::Static(StatusCode::BAD_REQUEST, "Invalid query string")
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(error: anyhow::Error) -> Self {
        if error.is::<crate::social::Forbidden>() {
            return Self::Static(StatusCode::FORBIDDEN, "请核对身份数据和功能运行状态。");
        }
        if error.is::<crate::store::people::PersonConflict>() {
            return conflict("人物或关联已变化，请刷新后核对。");
        }
        eprintln!("Engram admin request failed: {error}");
        Self::Static(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Memory database operation failed",
        )
    }
}

fn require(condition: bool, message: &'static str) -> Result<(), ApiError> {
    if condition {
        Ok(())
    } else {
        Err(ApiError::Static(StatusCode::BAD_REQUEST, message))
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;

    /// 测试用临时目录。Windows 的 %TEMP% 在当前运行环境里可能拒绝访问，
    /// 统一放在工作区 target 下，Drop 时清理。
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = Path::new("target")
                .join("w3")
                .join("test-tmp")
                .join(format!("{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create test dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn test_state(dir: &TempDir) -> AdminState {
        let config_path = dir.path.join("engram.json");
        std::fs::write(&config_path, include_str!("../examples/engram.json"))
            .expect("write example config");
        let config = crate::Config::load(&config_path).expect("parse config");
        let settings = config.settings.clone();
        let service = MemoryTools::new(
            Store::open_with(Path::new(":memory:"), "probe".into(), settings).expect("open store"),
        );
        let http = HttpRoutes::new(&service, &config.http, &config.settings.body)
            .expect("create HTTP router");
        AdminState {
            service,
            reader: None,
            config_path: Arc::new(config_path),
            config_write: Arc::new(Mutex::new(())),
            sessions: Arc::new(Sessions::new(
                serde_json::from_value(json!({
                    "username": "admin",
                    "password": "0123456789ab",
                }))
                .expect("login config"),
            )),
            http,
            startup: Arc::new(StartupConfig {
                db: config.db,
                namespace: config.namespace,
                transport: config.transport,
                bind: config.http.bind,
            }),
            learning: Arc::new(Learning::new()),
        }
    }

    #[tokio::test]
    async fn adapter_identity_and_binding_survive_config_updates() {
        let dir = TempDir::new("admin-encounters");
        let state = test_state(&dir);
        let mut value = read_config(&state.config_path).unwrap();
        let entry = json!({"name":"client", "token":"unit-encounters"});
        value["http"]["adapter_tokens"] = json!([entry]);
        value["settings"]["social"] = json!({"bindings":[{
            "id":"a", "label":"test", "client":"client", "adapter":"tyxo:qq:11",
            "conversation":"group:777", "persona":"test", "sender":"123"
        }]});
        update_config(State(state.clone()), Ok(Json(value)))
            .await
            .expect("save configuration");
        let saved = read_config(&state.config_path).unwrap();
        assert_eq!(saved["http"]["adapter_tokens"], json!([entry]));
        assert_eq!(
            saved["settings"]["social"]["bindings"][0]["client"],
            "client"
        );
        let mut offline = saved.clone();
        offline["http"]["adapter_tokens"] = json!([]);
        update_config(State(state.clone()), Ok(Json(offline)))
            .await
            .expect("remove the last credential without erasing identity data");
        let after = read_config(&state.config_path).unwrap();
        assert_eq!(after["http"]["adapter_tokens"], json!([]));
        assert_eq!(after["settings"]["social"], saved["settings"]["social"]);
    }

    #[tokio::test]
    async fn retired_policy_settings_never_silently_change_configuration() {
        let dir = TempDir::new("retired-config");
        let state = test_state(&dir);
        let path = state.config_path.as_path();
        let before = std::fs::read(path).unwrap();
        for (pointer, invalid) in [
            ("/settings/profiles", json!({"scene_rules":[]})),
            ("/settings/social", json!({"grants":[]})),
            ("/settings", json!({"accounts":{"groups":[]}})),
            (
                "/http/adapter_tokens/0",
                json!({"name":"test","token":"abc","all_history_sources":true}),
            ),
        ] {
            let mut value = read_config(path).unwrap();
            *value.pointer_mut(pointer).unwrap() = invalid;
            let result = update_config(State(state.clone()), Ok(Json(value))).await;
            assert!(matches!(
                result,
                Err(ApiError::Owned(StatusCode::BAD_REQUEST, _))
            ));
            assert_eq!(std::fs::read(path).unwrap(), before);
        }
    }
}
