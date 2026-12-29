mod activity;
mod admin;
mod admin_auth;
mod astrbot;
mod backup;
mod database;
mod diagnostics;
mod embedding;
mod legacy;
mod rerank;
mod rest;
mod settings;
mod social;
mod store;
mod tools;
mod vision;

use std::{
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Context, Result, ensure};
use axum::{
    Router,
    extract::{Request, State},
    http::{HeaderValue, StatusCode, header, uri::Authority},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use clap::Parser;
use rmcp::{
    ServiceExt,
    transport::{
        StreamableHttpService, io,
        streamable_http_server::{StreamableHttpServerConfig, session::local::LocalSessionManager},
    },
};
use serde::Deserialize;
use subtle::ConstantTimeEq;
use tower::ServiceExt as _;

use crate::{settings::Settings, store::Store, tools::MemoryTools};

#[derive(Parser)]
#[command(version, about = "Persistent MCP memory service")]
struct Cli {
    /// Path to the JSON configuration file.
    #[arg(long, global = true, default_value = "engram.json")]
    config: PathBuf,
    #[command(subcommand)]
    command: Option<Maintenance>,
}

#[derive(clap::Subcommand)]
enum Maintenance {
    /// Upgrade the configured database without opening an HTTP or MCP listener.
    Migrate,
    /// Explicitly associate an existing account with a configured private identity.
    LinkPerson {
        #[arg(long)]
        provider: String,
        #[arg(long)]
        account: String,
        #[arg(long)]
        binding: String,
    },
    /// Attach verified author identities to existing individual chat batches.
    BindActors {
        #[arg(long)]
        input: PathBuf,
    },
    /// Save an online snapshot of all namespaces to a new SQLite file.
    Backup {
        #[arg(long)]
        output: PathBuf,
    },
    /// Restore a validated snapshot as engram.sqlite3 in a new or empty directory.
    Restore {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        to: PathBuf,
    },
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Config {
    db: PathBuf,
    namespace: String,
    transport: Transport,
    http: HttpConfig,
    settings: Settings,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            db: "engram.sqlite3".into(),
            namespace: "default".into(),
            transport: Transport::Stdio,
            http: HttpConfig::default(),
            settings: Settings::default(),
        }
    }
}

impl Config {
    fn load(path: &Path) -> Result<Self> {
        let bytes =
            fs::read(path).with_context(|| format!("read configuration {}", path.display()))?;
        let mut config: Self = match serde_json::from_slice(&bytes) {
            Ok(config) => config,
            Err(error) => {
                let location = || {
                    anyhow::anyhow!(
                        "invalid configuration {} at line {}, column {}",
                        path.display(),
                        error.line(),
                        error.column()
                    )
                };
                let mut value = serde_json::from_slice(&bytes).map_err(|_| location())?;
                ensure!(normalize_adapter_tokens(&mut value)?, "{}", location());
                serde_json::from_value(value).map_err(|_| location())?
            }
        };
        config.validate()?;
        if let Some(parent) = path.parent() {
            config.db = parent.join(config.db);
        }
        Ok(config)
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            !self.db.as_os_str().is_empty(),
            "db must be a nonempty path"
        );
        ensure!(
            (1..=128).contains(&self.namespace.chars().count())
                && self.namespace.trim() == self.namespace
                && !self.namespace.chars().any(char::is_control),
            "namespace must contain 1–128 characters with no surrounding whitespace or control characters"
        );
        ensure!(
            !self.namespace.starts_with('\0'),
            "namespace must not start with a NUL character"
        );
        self.settings
            .validate()
            .map_err(|error| anyhow::anyhow!("settings.{error}"))?;
        for client in &self.settings.profiles.auto_clients {
            ensure!(
                self.http
                    .adapter_tokens
                    .iter()
                    .filter(|entry| &entry.name == client)
                    .count()
                    == 1,
                "settings.profiles.auto_clients 中的机器人名称必须存在且唯一，请检查画像读取授权"
            );
        }
        for binding in &self.settings.social.bindings {
            ensure!(
                self.http
                    .adapter_tokens
                    .iter()
                    .filter(|entry| entry.name == binding.client)
                    .count()
                    == 1,
                "settings.social 绑定 {} 的接入令牌名称必须存在且唯一",
                binding.id
            );
        }
        ensure!(
            self.transport != Transport::Http
                || self.http.bind.ip().is_loopback()
                || self.http.mcp_token.is_some(),
            "http.mcp_token is required when listening on a non-loopback address"
        );
        self.http.validate()
    }
}

/// Validate a configuration document the admin page wants to save. The file is
/// written only when this returns `Ok`.
pub(crate) fn validate_config(value: &serde_json::Value) -> Result<()> {
    parse_config(value).map(|_| ())
}

fn parse_config(value: &serde_json::Value) -> Result<Config> {
    let mut value = value.clone();
    normalize_adapter_tokens(&mut value)?;
    let config: Config = serde_json::from_value(value)
        .map_err(|error| anyhow::anyhow!("invalid configuration: {error}"))?;
    config.validate()?;
    Ok(config)
}

fn normalize_adapter_tokens(value: &mut serde_json::Value) -> Result<bool> {
    #[derive(Default, Deserialize)]
    #[serde(default, deny_unknown_fields)]
    struct LegacyHistory {
        astrbot_current: bool,
        napcat_legacy: bool,
    }
    let Some(http) = value
        .get_mut("http")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return Ok(false);
    };
    if !["astrbot_token", "tyxo_token", "tyxo_history"]
        .into_iter()
        .any(|key| http.contains_key(key))
    {
        return Ok(false);
    }
    let history: LegacyHistory = http
        .remove("tyxo_history")
        .map(serde_json::from_value)
        .transpose()
        .context("invalid legacy history permissions")?
        .unwrap_or_default();
    let tyxo: Option<String> = http
        .remove("tyxo_token")
        .map(serde_json::from_value)
        .transpose()
        .context("invalid legacy bot token")?
        .flatten();
    let standard: Option<String> = http
        .remove("astrbot_token")
        .map(serde_json::from_value)
        .transpose()
        .context("invalid legacy bot token")?
        .flatten();
    ensure!(
        tyxo.is_some() || (!history.astrbot_current && !history.napcat_legacy),
        "legacy history permissions require a bot token"
    );
    if standard.is_none() && tyxo.is_none() {
        return Ok(true);
    }
    let tokens = http
        .entry("adapter_tokens")
        .or_insert_with(|| serde_json::json!([]));
    let tokens = tokens
        .as_array_mut()
        .context("http.adapter_tokens must be an array")?;
    if let Some(token) = standard {
        tokens.push(serde_json::json!({"name":"机器人接入", "token":token}));
    }
    if let Some(token) = tyxo {
        let history_sources: Vec<_> = [
            history.astrbot_current.then_some("AstrBot-current"),
            history.napcat_legacy.then_some("NapCat-legacy"),
        ]
        .into_iter()
        .flatten()
        .collect();
        tokens.push(serde_json::json!({"name":"历史记忆接入", "token":token, "history_sources":history_sources}));
    }
    Ok(true)
}

#[derive(Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Transport {
    Stdio,
    Http,
}

/// The `http` section, serialised back to the configuration file by the admin page.
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct HttpConfig {
    bind: SocketAddr,
    allowed_hosts: Vec<String>,
    mcp_token: Option<String>,
    adapter_tokens: Vec<AdapterToken>,
    admin_login: Option<admin_auth::AdminLogin>,
    #[serde(rename = "ui_token")]
    _legacy_ui_token: Option<serde::de::IgnoredAny>,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            bind: SocketAddr::from(([127, 0, 0, 1], 8765)),
            allowed_hosts: Vec::new(),
            mcp_token: None,
            adapter_tokens: Vec::new(),
            admin_login: None,
            _legacy_ui_token: None,
        }
    }
}

impl HttpConfig {
    fn validate(&self) -> Result<()> {
        bearer(self.mcp_token.as_deref(), "http.mcp_token")?;
        let mut tokens = std::collections::HashSet::new();
        tokens.extend(self.mcp_token.as_deref());
        for entry in &self.adapter_tokens {
            ensure!(
                !entry.name.trim().is_empty()
                    && entry.name.chars().count() <= 128
                    && !entry.name.chars().any(char::is_control),
                "http.adapter_tokens name must contain 1–128 characters and no control characters"
            );
            bearer(Some(&entry.token), "http.adapter_tokens token")?;
            ensure!(
                entry
                    .history_sources
                    .iter()
                    .all(|source| store::valid_history_source(source)),
                "http.adapter_tokens history_sources must contain nonempty names without slashes or control characters"
            );
            ensure!(
                entry
                    .group_recognition_adapters
                    .iter()
                    .all(|adapter| store::encounters::qq_bot(adapter).is_some()),
                "http.adapter_tokens group_recognition_adapters must contain exact tyxo:qq:<bot> adapters"
            );
            ensure!(
                tokens.insert(entry.token.as_str()),
                "MCP and bot access tokens must differ from each other"
            );
        }
        if let Some(login) = &self.admin_login {
            login.validate()?;
        }
        for host in &self.allowed_hosts {
            parse_host(host).context("invalid http.allowed_hosts")?;
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AdapterToken {
    name: String,
    token: String,
    #[serde(default)]
    history_sources: Vec<String>,
    #[serde(default)]
    all_history_sources: bool,
    #[serde(default)]
    linked_history_only: bool,
    #[serde(default)]
    history_semantic: bool,
    #[serde(default)]
    recognition_providers: Vec<String>,
    #[serde(default)]
    group_recognition_adapters: Vec<String>,
    #[serde(default)]
    identity_inference: bool,
}

#[derive(Clone)]
struct HistoryGrant {
    client: Arc<str>,
    unique_client: bool,
    sources: Arc<[String]>,
    all: bool,
    linked_only: bool,
    history_semantic: bool,
    retired: Arc<AtomicBool>,
    recognition_providers: Arc<[String]>,
    group_recognition_adapters: Arc<[String]>,
    identity_inference: bool,
}

struct StartupConfig {
    db: PathBuf,
    namespace: String,
    transport: Transport,
    bind: SocketAddr,
}

impl StartupConfig {
    fn pending(&self, draft: &Config, path: &Path) -> Vec<&'static str> {
        let db = path
            .parent()
            .unwrap_or_else(|| Path::new(""))
            .join(&draft.db);
        let mut fields = Vec::new();
        if self.db != db {
            fields.push("db");
        }
        if self.namespace != draft.namespace {
            fields.push("namespace");
        }
        if self.transport != draft.transport {
            fields.push("transport");
        }
        if self.bind != draft.http.bind {
            fields.push("http.bind");
        }
        fields
    }
}

pub(crate) type ExpectedAuthorization = Option<HeaderValue>;

#[derive(Clone)]
pub(crate) struct HttpAccess {
    pub(crate) authorization: ExpectedAuthorization,
    pub(crate) allowed_hosts: Vec<Authority>,
}

pub(crate) async fn guard_http(
    State(access): State<HttpAccess>,
    request: Request,
    next: Next,
) -> Response {
    check_http(access, request, next, false).await
}

async fn guard_rest(State(access): State<HttpAccess>, request: Request, next: Next) -> Response {
    check_http(access, request, next, true).await
}

#[derive(Clone)]
struct AdapterAccess {
    tokens: Arc<Vec<(HeaderValue, HistoryGrant)>>,
    hosts: Vec<Authority>,
    service: Arc<MemoryTools>,
}

async fn guard_adapter(
    State(access): State<AdapterAccess>,
    mut request: Request,
    next: Next,
) -> Response {
    let Some((token, history)) = access
        .tokens
        .iter()
        .find(|(token, _)| matches_bearer(&request, token))
    else {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
        )
            .into_response();
    };
    let recall = matches!(
        astrbot::operation(request.uri().path()),
        Some("/recall" | "/search")
    );
    let settings = recall.then(|| access.service.settings());
    request.extensions_mut().insert(history.clone());
    let response = check_http(
        HttpAccess {
            authorization: Some(token.clone()),
            allowed_hosts: access.hosts,
        },
        request,
        next,
        false,
    )
    .await;
    // Saving account groups swaps settings without retiring the HTTP router. Compare
    // snapshot identity so even a revoke and regrant during model I/O is detected.
    if let Some(snapshot) = settings
        && (history.retired.load(Ordering::Acquire)
            || !Arc::ptr_eq(&snapshot, &access.service.settings()))
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    response
}

fn matches_bearer(request: &Request, expected: &HeaderValue) -> bool {
    let mut values = request.headers().get_all(header::AUTHORIZATION).iter();
    values
        .next()
        .is_some_and(|value| bool::from(value.as_bytes().ct_eq(expected.as_bytes())))
        && values.next().is_none()
}

async fn check_http(
    access: HttpAccess,
    request: Request,
    next: Next,
    browser_docs: bool,
) -> Response {
    if let Some(expected) = &access.authorization
        && !matches_bearer(&request, expected)
    {
        if browser_docs {
            return (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, "Bearer")],
                axum::Json(serde_json::json!({"detail":"Bearer authentication required"})),
            )
                .into_response();
        }
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
        )
            .into_response();
    }
    let Some(host) = allowed_request_host(&request, &access.allowed_hosts) else {
        if browser_docs {
            return (
                StatusCode::FORBIDDEN,
                axum::Json(serde_json::json!({"detail":"Host is not allowed"})),
            )
                .into_response();
        }
        return (StatusCode::FORBIDDEN, "Host is not allowed").into_response();
    };
    let mut origins = request.headers().get_all(header::ORIGIN).iter();
    if let Some(origin) = origins.next() {
        let same_origin = browser_docs
            && origins.next().is_none()
            && request
                .headers()
                .get("sec-fetch-site")
                .is_none_or(|v| v == "same-origin")
            && origin
                .to_str()
                .ok()
                .and_then(|s| s.parse::<axum::http::Uri>().ok())
                .is_some_and(|u| {
                    (u.scheme_str() == Some("http")
                        || (u.scheme_str() == Some("https")
                            && request.headers().contains_key("sec-fetch-site")))
                        && u.authority() == Some(&host)
                        && u.path() == "/"
                        && u.query().is_none()
                });
        if !same_origin {
            if browser_docs {
                return (
                    StatusCode::FORBIDDEN,
                    axum::Json(serde_json::json!({"detail":"Origin is not allowed"})),
                )
                    .into_response();
            }
            return (StatusCode::FORBIDDEN, "Origin is not allowed").into_response();
        }
    }
    next.run(request).await
}

pub(crate) fn allowed_request_host(
    request: &Request,
    allowed_hosts: &[Authority],
) -> Option<Authority> {
    let mut hosts = request.headers().get_all(header::HOST).iter();
    let authority = match hosts.next() {
        Some(host) if hosts.next().is_none() => {
            host.to_str().ok().and_then(|host| parse_host(host).ok())
        }
        None => request.uri().authority().cloned(),
        _ => None,
    }?;
    allowed_hosts
        .iter()
        .any(|entry| {
            entry.host().eq_ignore_ascii_case(authority.host())
                && entry
                    .port_u16()
                    .is_none_or(|port| authority.port_u16() == Some(port))
        })
        .then_some(authority)
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let config_path = cli.config;
    if let Some(Maintenance::Restore { input, to }) = &cli.command {
        return backup::restore(input, to);
    }
    let config = Config::load(&config_path)
        .with_context(|| format!("invalid configuration {}", config_path.display()))?;
    if let Some(Maintenance::Backup { output }) = cli.command {
        return backup::snapshot(&config.db, &output);
    }
    let mut database = Store::open_with(
        &config.db,
        config.namespace.clone(),
        config.settings.clone(),
    )
    .with_context(|| format!("open SQLite database {}", config.db.display()))?;
    if matches!(cli.command, Some(Maintenance::Migrate)) {
        println!("Engram schema v{}", database::SCHEMA_VERSION);
        return Ok(());
    }
    if let Some(Maintenance::LinkPerson {
        provider,
        account,
        binding,
    }) = cli.command
    {
        let left = database
            .account_person(&provider, &account)?
            .context("unknown account")?;
        let right = database
            .binding_person(&binding)?
            .context("unknown private binding")?;
        if left != right {
            database.people_link(&left, &right)?;
        }
        ensure!(
            database.account_person(&provider, &account)? == database.binding_person(&binding)?,
            "identity did not resolve"
        );
        println!("Verified identity association");
        return Ok(());
    }
    if let Some(Maintenance::BindActors { input }) = cli.command {
        let entries = serde_json::from_slice(&std::fs::read(input)?)?;
        println!("Attached {} identities", database.bind_actors(entries)?);
        return Ok(());
    }
    database.set_providers(
        embedding_provider(&config.settings.vector),
        rerank_provider(&config.settings.rerank),
    );
    let service = MemoryTools::new(database);
    match config.transport {
        Transport::Stdio => {
            service.serve(io::stdio()).await?.waiting().await?;
            Ok(())
        }
        Transport::Http => {
            let startup = StartupConfig {
                db: config.db,
                namespace: config.namespace,
                transport: config.transport,
                bind: config.http.bind,
            };
            serve_http(
                service,
                config.http,
                config.settings.body.clone(),
                &config_path,
                startup,
            )
            .await
        }
    }
}

/// 按配置装配 embeddings 提供者；未启用时返回 `None`，检索保持纯词法。
fn embedding_provider(
    settings: &crate::settings::VectorSettings,
) -> Option<Arc<dyn crate::embedding::EmbeddingProvider>> {
    if !settings.enabled {
        return None;
    }
    let mut config = crate::embedding::EmbedderConfig::new(
        settings.base_url.clone(),
        settings.api_key.clone(),
        settings.model.clone(),
    );
    config.api_format = settings.api_format;
    config.dimensions = settings.dimensions;
    config.timeout_seconds = settings.timeout_seconds;
    config.batch_size = settings.batch_size as usize;
    Some(Arc::new(config))
}

/// 按配置装配精排提供者；未启用时返回 `None`，检索跳过精排。
fn rerank_provider(
    settings: &crate::settings::RerankSettings,
) -> Option<Arc<dyn crate::rerank::RerankProvider>> {
    if !settings.enabled {
        return None;
    }
    let mut config = crate::rerank::RerankConfig::new(
        settings.base_url.clone(),
        settings.api_key.clone(),
        settings.model.clone(),
    );
    config.api_format = settings.api_format;
    config.top_n = settings.top_n as usize;
    config.timeout_seconds = settings.timeout_seconds;
    Some(Arc::new(config))
}

async fn serve_http(
    service: MemoryTools,
    mut http: HttpConfig,
    body: crate::settings::BodySettings,
    config_path: &Path,
    startup: StartupConfig,
) -> Result<()> {
    let bind = http.bind;
    let login = http.admin_login.take();
    // Headless servers only start the worker on explicit opt-in. Legacy configurations
    // without an admin page may use the reranker without enabling profile generation.
    let run_learning = {
        let settings = service.settings();
        login.is_some()
            || settings.profiles.auto_create
            || settings.profiles.model_enabled == Some(true)
    };
    let learning = Arc::new(admin::Learning::new());
    let http_routes = HttpRoutes::new(&service, &http, &body)?;
    let app = match login {
        Some(login) => admin::routes(
            service.clone(),
            config_path.to_path_buf(),
            login,
            http_routes.clone(),
            startup,
            learning.clone(),
        )
        .await?
        .layer(middleware::from_fn(diagnostics::log_request)),
        None => Router::new().route("/", get(|| async { StatusCode::NOT_FOUND })),
    }
    .fallback(move |request: Request| async move {
        let router = http_routes.active.read().unwrap().router.clone();
        router
            .oneshot(request)
            .await
            .unwrap_or_else(|never| match never {})
    });
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("listen on {bind}"))?;
    let worker = run_learning.then(|| tokio::spawn(learning.run(service)));
    diagnostics::record(
        "INFO",
        "服务",
        format!(
            "Engram listening on {} (/mcp, /sse)",
            listener.local_addr()?
        ),
    );
    // MCP/SSE 长连接可能永不结束，给普通请求留出排空时间后关闭剩余连接。
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let server = axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = stopped.await;
        })
        .into_future();
    tokio::pin!(server);
    tokio::select! {
        result = &mut server => result?,
        _ = shutdown_signal() => {
            let _ = stop.send(());
            match tokio::time::timeout(std::time::Duration::from_secs(5), server).await {
                Ok(result) => result?,
                Err(_) => diagnostics::record("WARN", "服务", "等待请求结束超时，关闭剩余连接".into()),
            }
        }
    }
    if let Some(worker) = worker {
        worker.abort();
    }
    Ok(())
}

/// 等待停止信号，任一到达即触发优雅退出。
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        let mut interrupt = signal(SignalKind::interrupt()).expect("install SIGINT handler");
        tokio::select! {
            _ = term.recv() => diagnostics::record("INFO", "服务", "收到 SIGTERM，开始优雅退出".into()),
            _ = interrupt.recv() => diagnostics::record("INFO", "服务", "收到 SIGINT，开始优雅退出".into()),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

struct ActiveHttp {
    router: Router,
    retired: Arc<AtomicBool>,
    allowed_hosts: Arc<Vec<Authority>>,
    profile_clients: Vec<String>,
}

struct HttpRoutes {
    bind: SocketAddr,
    active: RwLock<ActiveHttp>,
    stream_sessions: Arc<LocalSessionManager>,
    legacy_sessions: legacy::Sessions,
    vision: Router,
}

impl HttpRoutes {
    fn new(
        service: &MemoryTools,
        http: &HttpConfig,
        body: &crate::settings::BodySettings,
    ) -> Result<Arc<Self>> {
        let routes = Self {
            bind: http.bind,
            active: RwLock::new(ActiveHttp {
                router: Router::new(),
                retired: Arc::default(),
                allowed_hosts: Arc::default(),
                profile_clients: Vec::new(),
            }),
            stream_sessions: Arc::new(LocalSessionManager::default()),
            legacy_sessions: legacy::Sessions::default(),
            vision: vision::routes(service.clone()),
        };
        let active = routes.prepare(service.clone(), http, body)?;
        routes.activate(active);
        Ok(Arc::new(routes))
    }

    fn allowed_hosts(&self) -> Arc<Vec<Authority>> {
        self.active.read().unwrap().allowed_hosts.clone()
    }

    fn activate(&self, active: ActiveHttp) {
        let mut current = self.active.write().unwrap();
        current.retired.store(true, Ordering::Release);
        *current = active;
    }

    fn prepare(
        &self,
        service: MemoryTools,
        http: &HttpConfig,
        body: &crate::settings::BodySettings,
    ) -> Result<ActiveHttp> {
        let bind = self.bind;
        let mut allowed_hosts = http
            .allowed_hosts
            .iter()
            .map(|host| parse_host(host))
            .collect::<Result<Vec<_>>>()?;
        let authorization = bearer(http.mcp_token.as_deref(), "http.mcp_token")?;
        // A client name is an ACL principal only while exactly one token owns it.
        let mut counts = std::collections::BTreeMap::new();
        for entry in &http.adapter_tokens {
            *counts.entry(entry.name.clone()).or_insert(0) += 1;
        }
        let retired = Arc::<AtomicBool>::default();
        let adapter_tokens = http
            .adapter_tokens
            .iter()
            .map(|entry| {
                let header = bearer(Some(&entry.token), "http.adapter_tokens token")?
                    .context("missing bot access token")?;
                Ok((
                    header,
                    HistoryGrant {
                        client: entry.name.as_str().into(),
                        unique_client: counts[&entry.name] == 1,
                        sources: entry.history_sources.clone().into(),
                        all: entry.all_history_sources,
                        linked_only: entry.linked_history_only,
                        history_semantic: entry.history_semantic,
                        retired: retired.clone(),
                        recognition_providers: entry.recognition_providers.clone().into(),
                        group_recognition_adapters: entry.group_recognition_adapters.clone().into(),
                        identity_inference: entry.identity_inference,
                    },
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        ensure!(
            bind.ip().is_loopback() || authorization.is_some(),
            "http.mcp_token is required when listening on a non-loopback address"
        );
        for host in ["localhost", "127.0.0.1", "[::1]"] {
            allowed_hosts.push(parse_host(host)?);
        }
        if !bind.ip().is_unspecified() {
            let host = match bind.ip() {
                std::net::IpAddr::V4(ip) => ip.to_string(),
                std::net::IpAddr::V6(ip) => format!("[{ip}]"),
            };
            allowed_hosts.push(parse_host(&host)?);
        }
        let config = StreamableHttpServerConfig::default()
            .with_allowed_hosts(allowed_hosts.iter().map(Authority::as_str))
            .enforce_origin_validation()
            .with_legacy_session_mode(false)
            .with_json_response(true)
            .with_max_request_body_bytes(body.mcp_bytes);
        let legacy = legacy::routes(
            service.clone(),
            body.mcp_bytes,
            self.legacy_sessions.clone(),
        );
        let rest_api =
            rest::routes(service.clone(), body.mcp_bytes).layer(middleware::from_fn_with_state(
                HttpAccess {
                    authorization: authorization.clone(),
                    allowed_hosts: allowed_hosts.clone(),
                },
                guard_rest,
            ));
        let docs = Router::new()
            .route(
                "/openapi.json",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "application/json")],
                        include_str!("openapi.json"),
                    )
                }),
            )
            .route(
                "/docs",
                get(|| async { axum::response::Html(include_str!("rest_docs.html")) }),
            )
            .layer(middleware::from_fn_with_state(
                HttpAccess {
                    authorization: None,
                    allowed_hosts: allowed_hosts.clone(),
                },
                guard_rest,
            ));
        let adapter = (!adapter_tokens.is_empty()).then(|| {
            let routes =
                astrbot::routes(service.clone(), body.astrbot_bytes).merge(self.vision.clone());
            astrbot::mount(routes).route_layer(middleware::from_fn_with_state(
                AdapterAccess {
                    tokens: Arc::new(adapter_tokens),
                    hosts: allowed_hosts.clone(),
                    service: Arc::new(service.clone()),
                },
                guard_adapter,
            ))
        });
        let streamable = StreamableHttpService::new(
            move || Ok(service.clone()),
            self.stream_sessions.clone(),
            config,
        );
        let mut app = Router::new()
            .route_service("/mcp", streamable)
            .merge(legacy)
            .layer(middleware::from_fn_with_state(
                HttpAccess {
                    authorization,
                    allowed_hosts: allowed_hosts.clone(),
                },
                guard_http,
            ))
            .route("/health", get(|| async { "ok" }))
            .merge(rest_api)
            .merge(docs);
        if let Some(adapter) = adapter {
            app = app.merge(adapter);
        }
        Ok(ActiveHttp {
            retired,
            router: app.layer(middleware::from_fn(diagnostics::log_request)),
            allowed_hosts: Arc::new(allowed_hosts),
            profile_clients: counts
                .into_iter()
                .filter_map(|(name, n)| (n == 1).then_some(name))
                .collect(),
        })
    }
}

fn bearer(token: Option<&str>, field: &str) -> Result<ExpectedAuthorization> {
    let Some(token) = token else { return Ok(None) };
    ensure!(
        !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_graphic()),
        "{field} must contain visible ASCII characters without spaces"
    );
    let mut header = HeaderValue::from_str(&format!("Bearer {token}"))?;
    header.set_sensitive(true);
    Ok(Some(header))
}

fn parse_host(value: &str) -> Result<Authority> {
    let authority: Authority = value.parse().context("expected a Host or Host:port")?;
    ensure!(
        !value.contains(['@', '*']) && authority.port().is_none_or(|port| port.as_u16() != 0),
        "expected a concrete Host with an optional nonzero port"
    );
    Ok(authority)
}
