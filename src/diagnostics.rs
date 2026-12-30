use std::{
    collections::VecDeque,
    sync::{LazyLock, Mutex},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use axum::{
    extract::{MatchedPath, Request},
    middleware::Next,
    response::Response,
};
use serde::{Deserialize, Serialize};

use crate::{memory_api, tools::MemoryTools};

const LIMIT: usize = 300;
static LOG: LazyLock<Mutex<VecDeque<Event>>> = LazyLock::new(|| Mutex::new(VecDeque::new()));

#[derive(Clone, Serialize)]
pub(crate) struct Event {
    timestamp: u64,
    level: &'static str,
    area: &'static str,
    message: String,
}

pub(crate) fn events() -> Vec<Event> {
    LOG.lock().unwrap().iter().rev().cloned().collect()
}

// Callers supply structural metadata or fixed messages, never payloads or upstream bodies.
pub(crate) fn record(level: &'static str, area: &'static str, message: String) {
    let event = Event {
        timestamp: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
        level,
        area,
        message,
    };
    eprintln!("[{}] [{}] {}", event.level, event.area, event.message);
    let mut log = LOG.lock().unwrap();
    if log.len() == LIMIT {
        log.pop_front();
    }
    log.push_back(event);
}

pub(crate) async fn log_request(request: Request, next: Next) -> Response {
    let Some(route) = request
        .extensions()
        .get::<MatchedPath>()
        .map(MatchedPath::as_str)
    else {
        return next.run(request).await;
    };
    let (area, route) = if let Some(op) = memory_api::operation(route) {
        ("机器人接入", format!("{}{op}", memory_api::PREFIX))
    } else {
        let area = match route {
            "/mcp" | "/sse" | "/messages" => "MCP",
            path if path.starts_with("/api/v1/") => "REST",
            "/login" | "/logout" | "/api/config" | "/api/search" => "管理后台",
            _ => return next.run(request).await,
        };
        (area, route.to_owned())
    };
    let start = Instant::now();
    let response = next.run(request).await;
    let status = response.status();
    let level = if status.is_server_error() {
        "ERROR"
    } else if status.is_client_error() {
        "WARN"
    } else {
        "INFO"
    };
    record(
        level,
        area,
        format!(
            "{route} · HTTP {} · {} ms",
            status.as_u16(),
            start.elapsed().as_millis()
        ),
    );
    response
}

pub(crate) fn provider_error(error: &str) -> String {
    if let Some(status) = error
        .strip_prefix("HTTP ")
        .and_then(|text| text.split_once(':'))
        .and_then(|(code, _)| code.parse::<u16>().ok())
    {
        return format!("上游返回 HTTP {status}");
    }
    if error.starts_with("HTTP request failed:") {
        return "无法连接上游或请求超时，请检查服务地址和网络".into();
    }
    "上游响应无法读取或格式不符合预期".into()
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Check {
    Database,
    Embedding,
    Rerank,
    Vision,
}

#[derive(Serialize)]
pub(crate) struct CheckResult {
    status: &'static str,
    detail: String,
    elapsed_ms: u128,
}

pub(crate) async fn run(check: Check, service: &MemoryTools) -> CheckResult {
    let started = Instant::now();
    let settings = service.settings();
    let (label, result) = match check {
        Check::Database => (
            "数据库读取",
            Some(
                service.run_read(crate::store::Store::stats).await
                    .map(|stats| format!("SQLite 可读取，当前记忆库有 {} 条记忆", stats.memories))
                    .map_err(|_| "无法读取 SQLite".into()),
            ),
        ),
        Check::Embedding => (
            "向量模型",
            network_check(crate::embedding_provider(&settings.vector), |provider| {
                let vectors = provider.embed(&["Engram 向量测试".into()])
                    .map_err(|error| provider_error(&error))?;
                let vector = vectors.first().filter(|v| {
                    v.iter().any(|&x| x != 0.0) && v.iter().all(|x| x.is_finite())
                });
                vector.map(|v| format!("模型返回 {} 维向量", v.len()))
                    .ok_or_else(|| "模型未返回有效向量".into())
            }).await,
        ),
        Check::Rerank => (
            "精排模型",
            network_check(crate::rerank_provider(&settings.rerank), |provider| {
                provider.rerank("火车", &["一杯咖啡".into(), "火车时刻表".into()])
                    .map(|order| {
                        let positions: Vec<_> = order.iter().map(|i| (i + 1).to_string()).collect();
                        format!("候选顺序：{}", positions.join(" → "))
                    })
                    .map_err(|error| provider_error(&error))
            }).await,
        ),
        Check::Vision => (
            "图片补描述",
            network_check(settings.vision.enabled.then(|| settings.vision.clone()), |config| {
                const IMAGE: &str = "iVBORw0KGgoAAAANSUhEUgAAAEAAAABACAIAAAAlC+aJAAAAb0lEQVR4nO3PAQkAAAyEwO9feoshgnABdLep8QUNyPEFDcjxBQ3I8QUNyPEFDcjxBQ3I8QUNyPEFDcjxBQ3I8QUNyPEFDcjxBQ3I8QUNyPEFDcjxBQ3I8QUNyPEFDcjxBQ3I8QUNyPEFDcjxBQ3IPanc8OLDQitxAAAAAElFTkSuQmCC";
                crate::vision::caption(&config, IMAGE.into())
                    .map(|_| "模型返回了测试图片的描述".into())
                    .map_err(|status| format!("图片描述请求失败（HTTP {}）", status.as_u16()))
            }).await,
        ),
    };
    let (status, level, detail) = match result {
        Some(Ok(detail)) => ("passed", "INFO", detail),
        Some(Err(detail)) => ("failed", "WARN", detail),
        None => ("skipped", "INFO", "该功能未启用".into()),
    };
    let elapsed_ms = started.elapsed().as_millis();
    record(
        level,
        "功能测试",
        format!("{label} · {detail} · {elapsed_ms} ms"),
    );
    CheckResult {
        status,
        detail,
        elapsed_ms,
    }
}

async fn network_check<T: Send + 'static>(
    config: Option<T>,
    check: impl FnOnce(T) -> Result<String, String> + Send + 'static,
) -> Option<Result<String, String>> {
    let config = config?;
    Some(
        tokio::task::spawn_blocking(move || check(config))
            .await
            .unwrap_or_else(|_| Err("测试任务异常结束".into())),
    )
}
