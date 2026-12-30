//! The queue is populated only by writes made in semantic mode. Never scan old memories.
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Result;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

use crate::{
    rerank::{SEMANTIC_CHARS, semantic_names},
    settings::EntityMode,
    store::{ALL_SCOPES, Store},
    tools::MemoryTools,
};

const MAX_ATTEMPTS: i64 = 3;
type Cursor = (i64, i64); // next_at, memory_id
const START: Cursor = (0, 0);

struct Job {
    id: i64,
    revision: i64,
    namespace: String,
    text: String,
    attempt: i64,
    lease: i64,
}

fn excerpt(store: &Store, id: i64, revision: i64, namespace: &str) -> Result<Option<String>> {
    let active = store.typed_active_on("m", "NULL", false);
    Ok(store
        .db
        .prepare_cached(&format!(
            "SELECT substr(m.content,1,?4) FROM memories m
         WHERE m.id=?1 AND m.revision=?2 AND m.namespace=?3
           AND coalesce(m.logical_key,'') NOT GLOB 'livingmemory/*' AND {active}"
        ))?
        .query_row(
            params![id, revision, namespace, SEMANTIC_CHARS as i64],
            |row| row.get(0),
        )
        .optional()?)
}

fn claim(store: &Store, after: Cursor) -> Result<(Cursor, Option<Job>)> {
    let tx = store.db.unchecked_transaction()?;
    let (low, high) = store.conversation_bounds()?;
    // A shared file can contain a long run of jobs belonging to another base. Keep those
    // rows in the page (NULL namespace) so the limit also bounds unsuccessful lookups.
    let mut stmt = tx.prepare_cached(&format!(
        "SELECT q.next_at,q.memory_id,q.revision,q.attempts,m.namespace
         FROM graph_entity_queue q LEFT JOIN memories m ON m.id=q.memory_id AND {ALL_SCOPES}
         WHERE (q.next_at,q.memory_id)>(?4,?5) AND q.next_at<=unixepoch()
         ORDER BY q.next_at,q.memory_id LIMIT 64"
    ))?;
    let mut rows = stmt.query(params![store.namespace(), low, high, after.0, after.1])?;
    let mut cursor = START;
    let (revision, attempts, namespace) = loop {
        let Some(row) = rows.next()? else {
            return Ok((cursor, None));
        };
        cursor = (row.get(0)?, row.get(1)?);
        if let Some(namespace) = row.get::<_, Option<String>>(4)? {
            break (row.get(2)?, row.get::<_, i64>(3)?, namespace);
        }
    };
    drop(rows);
    drop(stmt);

    let id = cursor.1;
    let job = if attempts < MAX_ATTEMPTS
        && let Some(text) = excerpt(store, id, revision, &namespace)?
    {
        // Reserve the attempt before releasing the writer. Another process or a restart
        // may take it over only after the request timeout plus a short grace period.
        let lease = tx.query_row(
            "UPDATE graph_entity_queue SET attempts=attempts+1,next_at=unixepoch()+?2+30
             WHERE memory_id=?1 RETURNING next_at",
            params![id, i64::try_from(store.settings().rerank.timeout_seconds)?],
            |row| row.get(0),
        )?;
        Some(Job {
            id,
            revision,
            namespace,
            text,
            attempt: attempts + 1,
            lease,
        })
    } else {
        tx.execute("DELETE FROM graph_entity_queue WHERE memory_id=?1", [id])?;
        None
    };
    tx.commit()?;
    Ok((cursor, job))
}

fn finish(store: &Store, job: Job, names: Option<Vec<String>>) -> Result<()> {
    let tx = Transaction::new_unchecked(&store.db, TransactionBehavior::Immediate)?;
    // A new revision or another worker's lease must keep its own queue entry.
    let claimed = params![job.id, job.revision, job.attempt, job.lease];
    if names.is_none() && job.attempt < MAX_ATTEMPTS {
        tx.execute(
            "UPDATE graph_entity_queue SET next_at=unixepoch()+CASE attempts WHEN 1 THEN 30 ELSE 120 END
             WHERE memory_id=?1 AND revision=?2 AND attempts=?3 AND next_at=?4",
            claimed,
        )?;
    } else if tx.execute(
        "DELETE FROM graph_entity_queue
         WHERE memory_id=?1 AND revision=?2 AND attempts=?3 AND next_at=?4",
        claimed,
    )? == 1
        && let Some(names) = names
        && !names.is_empty()
        && excerpt(store, job.id, job.revision, &job.namespace)?.as_ref() == Some(&job.text)
    {
        super::index_semantic(&tx, &job.namespace, job.id, job.revision, &job.text, &names)?;
    }
    tx.commit()?;
    Ok(())
}

async fn step(service: &MemoryTools, after: Cursor) -> Result<(Cursor, Option<&'static str>)> {
    if service.settings().entity_mode != EntityMode::Semantic {
        return Ok((START, None));
    }
    let current = service.clone();
    let (settings, (cursor, job)) = service
        .run_store(move |store| {
            let settings = current.settings();
            let page = if settings.entity_mode == EntityMode::Semantic {
                claim(store, after)?
            } else {
                (START, None)
            };
            Ok((settings, page))
        })
        .await?;
    let Some(job) = job else {
        return Ok((cursor, None));
    };

    // The blocking pool may have queued this request during a settings change.
    let current = service.clone();
    let snapshot = settings.clone();
    let result = tokio::task::spawn_blocking(move || {
        if !Arc::ptr_eq(&snapshot, &current.settings()) {
            return None;
        }
        let answer = semantic_names(&snapshot.rerank, &job.text);
        Some((job, answer))
    })
    .await?;
    let Some((job, answer)) = result else {
        return Ok((cursor, None));
    };
    let (names, warning) = match answer {
        Ok(names) => (Some(names), None),
        Err(_) => (
            None,
            Some("聊天模型请求失败或人名格式无效，请检查模型配置。"),
        ),
    };

    let current = service.clone();
    service
        .run_store(move |store| {
            // update_settings holds the same writer lock, even when toggling off then back on.
            if Arc::ptr_eq(&settings, &current.settings()) {
                finish(store, job, names)?;
            }
            Ok(())
        })
        .await?;
    Ok((cursor, warning))
}

pub(crate) async fn run(service: MemoryTools) {
    let mut cursor = START;
    let mut next_warning = Instant::now();
    loop {
        // Never log memory text, candidates, upstream diagnostics or credentials.
        let (next, warning) = step(&service, cursor)
            .await
            .unwrap_or((START, Some("人名抽取队列处理失败，稍后重试。")));
        if let Some(message) = warning
            && Instant::now() >= next_warning
        {
            crate::diagnostics::record("WARN", "人名抽取", message.into());
            next_warning = Instant::now() + Duration::from_secs(60);
        }
        cursor = next;
        tokio::time::sleep(if cursor == START {
            Duration::from_secs(3)
        } else {
            Duration::from_millis(100)
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::conversation_namespace;
    use std::path::Path;

    fn store() -> Result<Store> {
        let mut store = Store::open(Path::new(":memory:"), "main".into())?;
        store.write("启用前的张三", "fact", 0.5)?;
        let mut settings = store.settings().clone();
        settings.entity_mode = EntityMode::Semantic;
        settings.rerank.model = "test".into();
        settings.rerank.base_url = "http://127.0.0.1:1".into();
        store.apply_settings(settings);
        Ok(store)
    }

    fn edges(store: &Store) -> Result<i64> {
        Ok(store.db.query_row(
            "SELECT count(*) FROM graph_edges WHERE method='semantic'",
            [],
            |row| row.get(0),
        )?)
    }

    #[test]
    fn bounded_pages_leave_other_bases_untouched_and_process_child_sessions() -> Result<()> {
        let store = store()?;
        let foreign = conversation_namespace("main2", "chat", Some("room"), "bot", None);
        let local = conversation_namespace("main", "chat", Some("room"), "bot", None);
        for i in 0..64 {
            store.remember(&foreign, &i.to_string(), &format!("其他人的记忆 {i}"), &[])?;
        }
        let (id, _) = store.remember(&local, "b", "张三和李四见面了", &[])?;
        let (cursor, first) = claim(&store, START)?;
        assert!(first.is_none());
        let (_, job) = claim(&store, cursor)?;
        let job = job.unwrap();
        assert_eq!(job.id, id);
        assert_eq!(job.namespace, local);
        finish(&store, job, Some(vec!["张三".into(), "李四".into()]))?;
        assert_eq!(edges(&store)?, 2);
        let untouched: i64 = store.db.query_row(
            "SELECT count(*) FROM graph_entity_queue WHERE attempts=0",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(untouched, 64);
        Ok(())
    }

    #[test]
    fn recheck_revision_and_visibility_before_indexing() -> Result<()> {
        let store = store()?;
        store.write("今天张三来访", "fact", 0.5)?;
        let old = claim(&store, START)?.1.unwrap();
        let new = store.write("今天张三来访", "fact", 0.9)?;
        finish(&store, old, Some(vec!["张三".into()]))?;
        let job = claim(&store, START)?.1.unwrap();
        assert_eq!(job.revision, new.revision);
        store.db.execute(
            "UPDATE memories SET valid_until='2000-01-01' WHERE id=?1",
            [new.id],
        )?;
        finish(&store, job, Some(vec!["张三".into()]))?;
        assert_eq!(edges(&store)?, 0);

        let import = store.write("李四的导入记录", "fact", 0.5)?;
        store.db.execute(
            "UPDATE memories SET logical_key='livingmemory/import' WHERE id=?1",
            [import.id],
        )?;
        assert!(claim(&store, START)?.1.is_none());
        assert!(
            !store
                .db
                .prepare("SELECT 1 FROM graph_entity_queue")?
                .exists([])?
        );
        Ok(())
    }

    #[test]
    fn retries_are_delayed_bounded_and_do_not_block_other_jobs() -> Result<()> {
        let store = store()?;
        let first = store.write("张三来访", "fact", 0.5)?;
        let second = store.write("李四来访", "fact", 0.5)?;
        let pending = claim(&store, START)?.1.unwrap();
        let other = claim(&store, START)?.1.unwrap();
        assert_eq!(other.id, second.id);
        finish(&store, other, Some(vec![]))?;
        finish(&store, pending, None)?;
        for attempt in 2..=MAX_ATTEMPTS {
            assert!(claim(&store, START)?.1.is_none());
            store
                .db
                .execute("UPDATE graph_entity_queue SET next_at=0", [])?;
            let job = claim(&store, START)?.1.unwrap();
            assert_eq!((job.id, job.attempt), (first.id, attempt));
            finish(&store, job, None)?;
        }
        assert!(
            !store
                .db
                .prepare("SELECT 1 FROM graph_entity_queue")?
                .exists([])?
        );
        Ok(())
    }

    #[tokio::test]
    async fn model_call_releases_writer_and_rejects_results_after_reconfiguration() -> Result<()> {
        use axum::{Json, Router, routing::post};
        use tokio::{sync::Notify, time::timeout};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let mut store = store()?;
        let mut settings = store.settings().clone();
        settings.rerank.base_url = format!("http://{}", listener.local_addr()?);
        settings.rerank.timeout_seconds = 10;
        store.apply_settings(settings.clone());
        store.write("张三来访", "fact", 0.5)?;
        let service = MemoryTools::new(store);
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (ready, done) = (started.clone(), release.clone());
        let app = Router::new().route(
            "/chat/completions",
            post(move || async move {
                ready.notify_one();
                done.notified().await;
                Json(serde_json::json!({"choices":[{"message":{"content":"[\"张三\"]"}}]}))
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let worker = service.clone();
        let pending = tokio::spawn(async move { step(&worker, START).await });
        timeout(Duration::from_secs(5), started.notified()).await?;
        assert_eq!(
            timeout(Duration::from_secs(3), service.run_store(edges)).await??,
            0
        );
        let mut disabled = settings.clone();
        disabled.entity_mode = EntityMode::Strict;
        service.update_settings(disabled, || Ok::<_, anyhow::Error>(()))?;
        service.update_settings(settings, || Ok::<_, anyhow::Error>(()))?;
        release.notify_one();
        pending.await??;
        assert_eq!(service.run_store(edges).await?, 0);
        server.abort();
        Ok(())
    }
}
