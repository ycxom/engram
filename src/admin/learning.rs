//! A manual trigger wakes the existing worker. There is only one discovery
//! cursor and the same model permit is used for diagnostics and drafts.
use std::{
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};

use super::{
    AdminState, ApiError, MemoryTools, conflict, diagnostics, pagination, profile, require,
};
use crate::{settings::Settings, store::Store};

pub(crate) struct Learning {
    pub(super) diagnostic_slot: Arc<Semaphore>,
    wake: Notify,
    schedule: Mutex<Schedule>,
    cache: Mutex<Option<Progress>>,
}

struct Schedule {
    manual: Option<OwnedSemaphorePermit>,
    next: Instant,
    current: Option<Round>,
    last: Option<Round>,
}

#[derive(Serialize)]
struct Round {
    manual: bool,
    started_at: u64,
    finished_at: Option<u64>,
    phase: &'static str,
    message: &'static str,
}

struct Progress {
    settings: Weak<Settings>,
    version: i64,
    since: Instant,
    query: ProgressQuery,
    counts: Value,
}

#[derive(Default, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub(super) struct ProgressQuery {
    details: bool,
    page: Option<u32>,
    page_size: Option<usize>,
    q: String,
    status: String,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn paused(s: &Settings) -> Option<&'static str> {
    if !s.profiles.learning_enabled {
        Some("全局画像学习已暂停，请在画像设置中开启。")
    } else if !s.profile_model_enabled() {
        Some("画像模型未启用，请在画像设置中启用聊天模型。")
    } else {
        None
    }
}

pub(super) async fn status(
    State(state): State<AdminState>,
    Query(query): Query<ProgressQuery>,
) -> Result<Json<Value>, ApiError> {
    let (page, size) = pagination(query.page, query.page_size)?;
    require(query.q.chars().count() <= 512, "搜索词过长。")?;
    require(
        matches!(
            query.status.as_str(),
            "" | "pending"
                | "running"
                | "failed"
                | "waiting"
                | "empty"
                | "learned"
                | "invalidated"
                | "paused"
                | "excluded"
        ),
        "未知的学习状态。",
    )?;
    let learning = state.learning.clone();
    let settings = state.service.settings();
    let config = Arc::downgrade(&settings);
    let file = state.reader.is_some();
    let counts = state
        .report(move |store| {
            let read = |store: &Store| {
                if query.details {
                    store.profile_progress_details(page, size, &query.q, &query.status)
                } else {
                    store.profile_progress()
                }
            };
            // data_version is only comparable on the same connection. For :memory:
            // the writer is also the reader and its own writes do not bump it.
            if !file {
                return read(store);
            }
            let version = store.profile_data_version()?;
            let mut cache = learning.cache.lock().unwrap();
            if let Some(entry) = cache.as_ref()
                && entry.version == version
                && entry.query == query
                && entry.settings.ptr_eq(&config)
                && entry.since.elapsed() < Duration::from_secs(10)
            {
                return Ok(entry.counts.clone());
            }
            let counts = read(store)?;
            *cache = Some(Progress {
                settings: config,
                version,
                query,
                since: Instant::now(),
                counts: counts.clone(),
            });
            Ok(counts)
        })
        .await?;
    if !Arc::ptr_eq(&settings, &state.service.settings()) {
        return Err(conflict("配置已更新，请刷新学习状态。"));
    }
    let schedule = state.learning.schedule.lock().unwrap();
    let reason = paused(&settings);
    let time = now();
    let next = (reason.is_none() && schedule.current.is_none()).then(|| {
        time + schedule
            .next
            .saturating_duration_since(Instant::now())
            .as_millis()
            .div_ceil(1000) as u64
    });
    Ok(Json(json!({
        "progress":counts,"server_time":time,"paused":reason,"next_at":next,
        "current":schedule.current,"last":schedule.last,
        "auto_create":settings.profiles.auto_create,"min_messages":settings.profiles.min_messages,
        "max_messages":settings.profiles.max_messages,
        "interval_seconds":settings.profiles.interval_seconds,"refresh_minutes":settings.profiles.refresh_minutes
    })))
}

pub(super) async fn start(
    State(state): State<AdminState>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    if let Some(reason) = paused(&state.service.settings()) {
        return Err(conflict(reason));
    }
    let learning = &state.learning;
    let mut schedule = learning.schedule.lock().unwrap();
    if schedule.current.is_some() {
        return Err(conflict("画像学习正在运行，请等待本轮结束。"));
    }
    schedule.manual = Some(
        learning
            .diagnostic_slot
            .clone()
            .try_acquire_owned()
            .map_err(|_| conflict("模型正在处理诊断或草稿，请稍后重试。"))?,
    );
    schedule.current = Some(Round {
        manual: true,
        started_at: now(),
        finished_at: None,
        phase: "queued",
        message: "准备开始检查",
    });
    learning.wake.notify_one();
    Ok((StatusCode::ACCEPTED, Json(json!({"accepted":true}))))
}

impl Learning {
    pub(crate) fn new() -> Self {
        Self {
            diagnostic_slot: Arc::new(Semaphore::new(1)),
            wake: Notify::new(),
            schedule: Mutex::new(Schedule {
                manual: None,
                next: Instant::now() + Duration::from_secs(8),
                current: None,
                last: None,
            }),
            cache: Mutex::new(None),
        }
    }

    pub(crate) async fn run(self: Arc<Self>, service: MemoryTools) {
        let mut cursor = profile::Discovery::default();
        let mut previous = service.settings();
        loop {
            let settings = service.settings();
            let delay = {
                let mut schedule = self.schedule.lock().unwrap();
                if schedule.manual.is_some()
                    || previous.profiles != settings.profiles
                    || previous.rerank != settings.rerank
                {
                    schedule.next = Instant::now();
                }
                schedule.next.saturating_duration_since(Instant::now())
            };
            if !delay.is_zero() {
                tokio::select! {
                    _ = self.wake.notified() => (),
                    _ = tokio::time::sleep(delay.min(Duration::from_secs(5))) => (),
                }
                continue;
            }
            previous = settings;
            let interval = Duration::from_secs(previous.profiles.interval_seconds);
            let permit = {
                let mut schedule = self.schedule.lock().unwrap();
                let manual = schedule.manual.take();
                if manual.is_none() && paused(&previous).is_some() {
                    schedule.next = Instant::now() + interval;
                    continue;
                }
                schedule.current = Some(Round {
                    manual: manual.is_some(),
                    started_at: now(),
                    finished_at: None,
                    phase: "checking",
                    message: "正在检查账号和本人发言",
                });
                manual.or_else(|| self.diagnostic_slot.clone().try_acquire_owned().ok())
            };
            let (phase, message) = if let Some(reason) = paused(&previous) {
                ("cancelled", reason)
            } else if permit.is_none() {
                ("busy", "诊断或草稿正在使用模型，本轮跳过。")
            } else {
                self.learn_one(&service, &mut cursor)
                    .await
                    .unwrap_or(("error", "学习任务失败，将在后续轮次重试。"))
            };
            if phase == "updated" || phase == "error" {
                diagnostics::record(
                    if phase == "error" { "WARN" } else { "INFO" },
                    "画像学习",
                    message.into(),
                );
            }
            let mut schedule = self.schedule.lock().unwrap();
            drop(permit);
            let mut last = schedule.current.take().unwrap();
            last.phase = phase;
            last.message = message;
            last.finished_at = Some(now());
            schedule.last = Some(last);
            schedule.next = Instant::now() + interval;
        }
    }

    async fn learn_one(
        &self,
        service: &MemoryTools,
        cursor: &mut profile::Discovery,
    ) -> anyhow::Result<(&'static str, &'static str)> {
        let mut next = std::mem::take(cursor);
        let reader = service.clone();
        let (updated_cursor, snapshot, pending) = service
            .run_store(move |store| {
                let snapshot = reader.settings();
                let job = if paused(&snapshot).is_none() {
                    next.next(store)?
                } else {
                    None
                };
                Ok((next, snapshot, job))
            })
            .await?;
        *cursor = updated_cursor;
        let Some(job) = pending else {
            return Ok(("idle", "本轮未找到到期且有新发言的学习任务。"));
        };
        {
            let mut schedule = self.schedule.lock().unwrap();
            let round = schedule.current.as_mut().unwrap();
            round.phase = "generating";
            round.message = "模型正在生成画像";
        }
        // Model calls may take ten minutes. Do not hold the writer lock or a
        // Tokio blocking thread during shutdown. An abandoned lease expires.
        let (send, receive) = tokio::sync::oneshot::channel();
        let reader = service.clone();
        std::thread::Builder::new().spawn(move || {
            let response = Arc::ptr_eq(&snapshot, &reader.settings())
                .then(|| crate::rerank::profile_draft(&snapshot.rerank, &job.samples));
            let _ = send.send((job, snapshot, response));
        })?;
        let (job, snapshot, response) = receive.await?;
        let insufficient = matches!(response, Some(Ok(profile::Draft::Insufficient)));
        let failure = response.as_ref().and_then(|r| r.as_ref().err().copied());
        let reader = service.clone();
        service
            .run_store(move |store| {
                if !Arc::ptr_eq(&snapshot, &reader.settings()) {
                    store.cancel_profile_learning(job)?;
                    return Ok(("cancelled", "设置已变更，本轮结果未写入。"));
                }
                Ok(
                    if store.finish_profile_learning(job, response.and_then(Result::ok))? {
                        if insufficient {
                            ("waiting", "现有线索不足，等待更多本人发言。")
                        } else {
                            ("updated", "已更新一份画像。")
                        }
                    } else if let Some(reason) = failure {
                        ("error", reason)
                    } else {
                        ("cancelled", "画像或发言依据已变更，本轮结果未写入。")
                    },
                )
            })
            .await
    }
}
