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
    settings::AccountsSettings,
    store::{
        BatchRemoval, EvidenceMessage, Memory, MutationError, NebulaGraph, RelatedPage,
        SearchResult, Stats, Store, VersionPage, people::profile,
    },
    tools::{
        MemoryTools, SESSION_ID_ERROR, WHEN_TO_READ_ERROR, valid_session_id, valid_when_to_read,
    },
};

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
    diagnostic_slot: Arc<tokio::sync::Semaphore>,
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
        diagnostic_slot: Arc::new(tokio::sync::Semaphore::new(1)),
    };
    tokio::spawn(learn_profiles(
        state.service.clone(),
        Arc::downgrade(&state.diagnostic_slot),
    ));
    let api = Router::new()
        .route("/api/stats", get(stats))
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
        .route("/api/graph/activity", get(graph_activity))
        .route("/api/batches/{id}", axum::routing::delete(revoke_batch))
        .route(
            "/api/batches/{id}/summary",
            axum::routing::delete(delete_summary),
        )
        .route("/api/admin/accounts", get(accounts).put(update_accounts))
        .route("/api/admin/social/scopes", get(social_scopes))
        .route("/api/admin/social/preview", post(social_preview))
        .route("/api/people", get(people))
        .route(
            "/api/people/profile",
            axum::routing::put(save_profile).delete(delete_profile),
        )
        .route("/api/people/profile/draft", post(draft_profile))
        .route("/api/people/link", post(link_people))
        .route("/api/people/unlink", post(unlink_people))
        .route("/api/admin/social/reset", post(social_reset))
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
    let clients = state.http.active.read().unwrap().profile_clients.clone();
    Ok(Json(
        state
            .report(move |store| store.people_with_profiles(&clients))
            .await?,
    ))
}

async fn reflection(State(state): State<AdminState>) -> Result<Json<Value>, ApiError> {
    Ok(Json(state.report(Store::reflection).await?))
}

// One worker per HTTP admin service. A slow model never holds the database lock,
// and missed ticks don't build up a queue behind a busy provider.
async fn learn_profiles(service: MemoryTools, slot: std::sync::Weak<tokio::sync::Semaphore>) {
    use tokio::time::{Duration, sleep};
    sleep(Duration::from_secs(8)).await;
    while let Some(slot) = slot.upgrade() {
        if service.settings().rerank.enabled
            && let Ok(_permit) = slot.try_acquire_owned()
            && learn_one_profile(&service).await.is_err()
        {
            diagnostics::record(
                "WARN",
                "画像学习",
                "后台任务失败，将在后续轮次重试。".into(),
            );
        }
        sleep(Duration::from_secs(60)).await;
    }
}

async fn learn_one_profile(service: &MemoryTools) -> anyhow::Result<()> {
    let pending = service
        .run_store(|store| {
            let model = &store.settings().rerank;
            if !model.enabled {
                return Ok(None);
            }
            Ok(store
                .next_profile_learning()?
                .map(|job| (job, model.clone())))
        })
        .await?;
    let Some((job, model)) = pending else {
        return Ok(());
    };
    // The model may take up to ten minutes. Keep that HTTP call outside the
    // runtime's blocking pool so shutdown never waits for a background draft.
    // Only the async task owns the store. A stopped job's lease expires by itself.
    let (send, receive) = tokio::sync::oneshot::channel();
    std::thread::Builder::new().spawn(move || {
        let response = crate::rerank::profile_draft(&model, &job.samples);
        let _ = send.send((job, model, response));
    })?;
    let (job, model, response) = receive.await?;
    let failure = response.as_ref().err().copied();
    let updated = service
        .run_store(move |store| {
            let draft = response.ok().filter(|_| store.settings().rerank == model);
            store.finish_profile_learning(job, draft)
        })
        .await?;
    if updated {
        diagnostics::record("INFO", "画像学习", "已更新一份画像补充。".into());
    } else if let Some(reason) = failure {
        diagnostics::record("WARN", "画像学习", reason.into());
    }
    Ok(())
}

fn profile_changed(changed: bool) -> Result<Json<Value>, ApiError> {
    if !changed {
        return Err(conflict("画像已被修改或删除，请刷新后核对。"));
    }
    Ok(Json(json!({"ok":true})))
}

async fn save_profile(
    State(state): State<AdminState>,
    Json(mut edit): Json<profile::Edit>,
) -> Result<Json<Value>, ApiError> {
    require(
        profile::valid_text(&edit.personality, &edit.tone),
        "请至少填写一项，每项限 300 字，不能含非法控制字符。",
    )?;
    edit.clients.sort();
    edit.clients.dedup();
    profile_changed(
        state
            .service
            .run_store(move |store| {
                let clients = state.http.active.read().unwrap().profile_clients.clone();
                store.save_profile(edit, &clients)
            })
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
        .diagnostic_slot
        .clone()
        .try_acquire_owned()
        .map_err(|_| {
            ApiError::Static(
                StatusCode::TOO_MANY_REQUESTS,
                "模型正在处理其他测试或草稿，请稍后重试。",
            )
        })?;
    let model = state.service.settings().rerank.clone();
    require(
        model.enabled,
        "请先在服务设置中配置并启用重排聊天模型，或手动填写画像。",
    )?;
    let samples = state
        .report(move |store| store.profile_samples(target))
        .await?;
    require(
        !samples.is_empty(),
        "没有可用的本人发言，不能根据他人的提及推断性格，请手动填写。",
    )?;
    let count = samples.len();
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        crate::rerank::profile_draft(&model, &samples)
    })
    .await
    .map_err(|_| ApiError::Static(StatusCode::INTERNAL_SERVER_ERROR, "生成画像失败。"))?
    .map_err(|message| ApiError::Static(StatusCode::BAD_GATEWAY, message))?;
    Ok(Json(
        json!({"personality":result.0,"tone":result.1,"count":count}),
    ))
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

async fn social_scopes(State(state): State<AdminState>) -> Result<Json<Value>, ApiError> {
    let scopes = state.service.run_store(Store::social_scopes).await?;
    Ok(Json(json!({"scopes":scopes})))
}

async fn social_preview(
    State(state): State<AdminState>,
    Json(args): Json<crate::social::Preview>,
) -> Result<Json<crate::social::Reply>, ApiError> {
    require(
        crate::social::valid_query(&args.query),
        "试查内容需为 1–1024 字",
    )?;
    Ok(Json(
        state
            .service
            .run_store(move |store| store.social_preview(&args))
            .await?,
    ))
}

async fn social_reset(
    State(state): State<AdminState>,
    Json(args): Json<crate::social::Reset>,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(
        state
            .service
            .run_store(move |store| store.reset_social(&args.binding))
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

/// 当前生效的账号共享组（运行时热值，保存后立即反映）。
async fn accounts(State(state): State<AdminState>) -> Json<AccountsSettings> {
    Json(state.service.accounts())
}

/// 保存账号共享组：校验 → 写配置文件（原子替换）→ 运行时热更新。
async fn update_accounts(
    State(state): State<AdminState>,
    body: Result<Json<AccountsSettings>, JsonRejection>,
) -> Result<Json<AccountsSettings>, ApiError> {
    let Json(accounts) = body?;
    accounts.validate().map_err(|error| {
        ApiError::with_message(
            StatusCode::BAD_REQUEST,
            format!("账号共享组配置无效：{error}"),
        )
    })?;
    let saved = tokio::task::spawn_blocking(move || {
        let _guard = state.config_write.lock().unwrap();
        let mut settings = (*state.service.settings()).clone();
        settings.accounts = accounts.clone();
        state
            .service
            .update_settings(settings, || write_accounts(&state.config_path, &accounts))?;
        Ok::<_, ConfigError>(accounts)
    })
    .await
    .map_err(|_| {
        ApiError::with_message(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Configuration task failed",
        )
    })??;
    Ok(Json(saved))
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
    crate::normalize_adapter_tokens(&mut value)?;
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

/// 只写回 `settings.accounts`，其余配置原样保留；先校验再原子替换，
/// 任何一步失败都不会污染磁盘上的现有配置。
fn write_accounts(path: &std::path::Path, accounts: &AccountsSettings) -> Result<(), ConfigError> {
    accounts
        .validate()
        .map_err(|error| ConfigError::Invalid(format!("账号共享组配置无效：{error}")))?;
    let bytes = std::fs::read(path).map_err(|error| ConfigError::Io(error.to_string()))?;
    let mut value: Value =
        serde_json::from_slice(&bytes).map_err(|error| ConfigError::Io(error.to_string()))?;
    if !value.get("settings").is_some_and(Value::is_object) {
        value["settings"] = json!({});
    }
    value["settings"]["accounts"] =
        serde_json::to_value(accounts).map_err(|error| ConfigError::Io(error.to_string()))?;
    crate::validate_config(&value).map_err(|error| ConfigError::Invalid(error.to_string()))?;
    persist_config(path, &value)
}

fn prepare_config(
    path: &std::path::Path,
    mut value: Value,
) -> Result<(Value, crate::Config), ConfigError> {
    crate::normalize_adapter_tokens(&mut value)
        .map_err(|error| ConfigError::Invalid(error.to_string()))?;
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
            return Self::Static(
                StatusCode::FORBIDDEN,
                "请核对社交共享开关、已保存的身份和本次试查的授权",
            );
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
    use crate::settings::AccountGroup;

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
        // 与真实启动一致：示例配置里的账号共享组进入运行时。
        let example: Value =
            serde_json::from_str(include_str!("../examples/engram.json")).expect("parse config");
        let accounts: AccountsSettings =
            serde_json::from_value(example["settings"]["accounts"].clone())
                .expect("parse accounts");
        let config = crate::Config::load(&config_path).expect("parse config");
        let settings = crate::Settings {
            accounts,
            ..crate::Settings::default()
        };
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
            diagnostic_slot: Arc::new(tokio::sync::Semaphore::new(1)),
        }
    }

    #[tokio::test]
    async fn accounts_round_trip_to_disk_and_hot_reload() {
        let dir = TempDir::new("admin-accounts-roundtrip");
        let state = test_state(&dir);
        let Json(initial) = accounts(State(state.clone())).await;
        assert!(initial.enabled);
        assert_eq!(initial.groups.len(), 2);

        let mut updated = initial.clone();
        updated.enabled = false;
        updated.groups = vec![AccountGroup {
            name: "owner".to_owned(),
            members: vec!["qq:10001".to_owned(), "telegram:owner_tg".to_owned()],
            share_across_chats: true,
        }];
        let Json(saved) = update_accounts(State(state.clone()), Ok(Json(updated.clone())))
            .await
            .expect("save accounts");
        assert_eq!(saved, updated);
        // 运行时热值立即生效，无需重启。
        assert_eq!(state.service.accounts(), updated);

        // 磁盘只改写 settings.accounts，其他字段保持原样。
        let value: Value = serde_json::from_str(
            &std::fs::read_to_string(state.config_path.as_path()).expect("read config"),
        )
        .expect("parse config");
        assert_eq!(value["settings"]["accounts"]["enabled"], json!(false));
        assert_eq!(
            value["settings"]["accounts"]["groups"][0]["name"],
            json!("owner")
        );
        assert_eq!(
            value["settings"]["accounts"]["groups"][0]["share_across_chats"],
            json!(true)
        );
        assert_eq!(value["namespace"], json!("default"));

        // GET 读到的是刚保存的值。
        let Json(reloaded) = accounts(State(state.clone())).await;
        assert_eq!(reloaded, updated);
    }

    #[tokio::test]
    async fn encounters_grants_survive_config_and_account_updates() {
        let dir = TempDir::new("admin-encounters");
        let state = test_state(&dir);
        let mut value = read_config(&state.config_path).unwrap();
        let entry = json!({
            "name":"client", "token":"unit-encounters", "recognition_providers":["qq"],
            "group_recognition_adapters":["tyxo:qq:11", "tyxo:qq:22"]
        });
        value["http"]["adapter_tokens"] = json!([entry]);
        value["settings"]["social"] = json!({"enabled":false,"bindings":[{
            "id":"a", "label":"test", "client":"client", "adapter":"tyxo:qq:11",
            "conversation":"group:777", "persona":"test", "sender":"123"
        }]});
        update_config(State(state.clone()), Ok(Json(value)))
            .await
            .expect("save configuration");
        let _ = update_accounts(State(state.clone()), Ok(Json(AccountsSettings::default())))
            .await
            .expect("save accounts");
        let saved = read_config(&state.config_path).unwrap();
        assert_eq!(saved["http"]["adapter_tokens"], json!([entry]));
        assert_eq!(
            saved["settings"]["social"]["bindings"][0]["client"],
            "client"
        );
    }

    #[tokio::test]
    async fn invalid_account_groups_are_rejected_without_touching_disk() {
        let dir = TempDir::new("admin-accounts-invalid");
        let state = test_state(&dir);
        let before = std::fs::read(state.config_path.as_path()).expect("read config");

        let conflicting = AccountsSettings {
            enabled: true,
            groups: vec![
                AccountGroup {
                    name: "left".to_owned(),
                    members: vec!["qq:10001".to_owned()],
                    share_across_chats: false,
                },
                AccountGroup {
                    name: "right".to_owned(),
                    members: vec!["qq:10001".to_owned()],
                    share_across_chats: false,
                },
            ],
        };
        let error = update_accounts(State(state.clone()), Ok(Json(conflicting)))
            .await
            .expect_err("conflicting member must be rejected");
        match error {
            ApiError::Owned(status, message) => {
                assert_eq!(status, StatusCode::BAD_REQUEST);
                assert!(message.contains("账号共享组配置无效"));
                assert!(message.contains("qq:10001"));
                assert!(message.contains("left") && message.contains("right"));
            }
            _ => panic!("expected a 400 configuration error"),
        }
        assert_eq!(
            std::fs::read(state.config_path.as_path()).expect("read config"),
            before,
            "拒绝的配置不得改动磁盘"
        );

        // 非法组名同样在写盘前被拒绝。
        let bad_name = AccountsSettings {
            enabled: true,
            groups: vec![AccountGroup {
                name: "bad name".to_owned(),
                members: vec!["qq:1".to_owned()],
                share_across_chats: false,
            }],
        };
        let error = update_accounts(State(state.clone()), Ok(Json(bad_name)))
            .await
            .expect_err("bad group name must be rejected");
        assert!(matches!(error, ApiError::Owned(StatusCode::BAD_REQUEST, _)));
        assert_eq!(
            std::fs::read(state.config_path.as_path()).expect("read config"),
            before
        );
    }
}
