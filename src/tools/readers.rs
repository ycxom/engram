use std::sync::Arc;

use anyhow::{Context, Result};
use tokio::sync::{Mutex, OwnedMutexGuard};

use super::{MemoryTools, Store};

type Reader = Arc<Mutex<Store>>;

pub(super) struct Readers {
    fast: [Reader; 2],
    slow: [Reader; 4],
}

impl Readers {
    pub(super) fn open(writer: &Store) -> Result<Option<Self>> {
        let Some(first) = writer.open_report_reader()? else {
            return Ok(None);
        };
        let open = || {
            writer
                .open_report_reader()?
                .map(|store| Arc::new(Mutex::new(store)))
                .context("missing database file for read pool")
        };
        Ok(Some(Self {
            fast: [Arc::new(Mutex::new(first)), open()?],
            slow: [open()?, open()?, open()?, open()?],
        }))
    }

    // Wait for any free connection in this lane, without occupying a blocking thread.
    async fn acquire(&self, slow: bool) -> OwnedMutexGuard<Store> {
        if slow {
            tokio::select! {
                reader = self.slow[0].clone().lock_owned() => reader,
                reader = self.slow[1].clone().lock_owned() => reader,
                reader = self.slow[2].clone().lock_owned() => reader,
                reader = self.slow[3].clone().lock_owned() => reader,
            }
        } else {
            tokio::select! {
                reader = self.fast[0].clone().lock_owned() => reader,
                reader = self.fast[1].clone().lock_owned() => reader,
            }
        }
    }
}

impl MemoryTools {
    pub(crate) async fn run_read<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&Store) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.run_search(false, operation).await
    }

    pub(crate) async fn run_search<T: Send + 'static>(
        &self,
        slow: bool,
        operation: impl FnOnce(&Store) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let readers = match self.readers.as_ref() {
            Ok(Some(readers)) => readers,
            Ok(None) => return self.run_store(operation).await,
            Err(error) => anyhow::bail!("opening database read pool: {error:#}"),
        };
        let mut reader = readers.acquire(slow).await;
        let settings = self.settings.clone();
        // The blocking task owns the guard even if its caller is cancelled mid-query.
        tokio::task::spawn_blocking(move || {
            let current = settings.read().unwrap().clone();
            if reader.settings() != current.as_ref() {
                reader.apply_settings((*current).clone());
            }
            operation(&reader)
        })
        .await?
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rmcp::handler::server::wrapper::Parameters;
    use serde_json::{from_value, json};
    use tokio::{sync::oneshot, time::timeout};

    use super::*;

    const WAIT: Duration = Duration::from_secs(5);

    fn file_tools() -> Result<(tempfile::TempDir, MemoryTools)> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(&dir.path().join("test.db"), "tools".into())?;
        Ok((dir, MemoryTools::new(store)))
    }

    #[tokio::test]
    async fn busy_model_reads_leave_the_writer_and_fast_readers_available() -> Result<()> {
        let (_dir, tools) = file_tools()?;
        let mut held = Vec::new();
        for slow in [true, true, true, true, false] {
            let (started, ready) = oneshot::channel();
            let (release, resume) = oneshot::channel();
            let service = tools.clone();
            let task = tokio::spawn(async move {
                service
                    .run_search(slow, move |store| {
                        store.stats()?;
                        started.send(()).unwrap();
                        resume.blocking_recv()?;
                        Ok(())
                    })
                    .await
            });
            timeout(WAIT, ready).await??;
            held.push((task, release));
        }

        // Dropping an in-flight request must not release its still-running SQLite connection.
        let (cancelled, release) = held.remove(0);
        cancelled.abort();
        assert!(cancelled.await.unwrap_err().is_cancelled());
        // Poll a queued request once, then cancel it. Its closure should be dropped without running.
        let (called, check) = oneshot::channel();
        tokio::select! {
            biased;
            _ = tools.run_search(true, move |_| Ok(called.send(()))) => panic!("slow lane was not full"),
            _ = std::future::ready(()) => {}
        }
        assert!(timeout(WAIT, check).await?.is_err());

        let (committed, id) = oneshot::channel();
        let (unlock, resume) = oneshot::channel();
        let writer = tools.run_store(move |store| {
            let memory = store.write("needle", "fact", 0.5)?;
            committed.send(memory.id).unwrap();
            resume.blocking_recv()?;
            Ok(())
        });
        // While the writer and one fast reader are occupied, the second fast reader sees the commit.
        let reads = async {
            let id = id.await?;
            let get = tools
                .memory_get(Parameters(from_value(json!({"id":id}))?))
                .await?;
            assert_eq!(get.structured_content.unwrap()["content"], "needle");
            let search = tools
                .memory_search(Parameters(from_value(
                    json!({"query":"needle","mode":"fast"}),
                )?))
                .await?;
            assert_eq!(
                search.structured_content.unwrap()["hits"][0]["memory"]["id"],
                id
            );
            unlock.send(()).unwrap();
            Ok::<_, anyhow::Error>(())
        };
        timeout(WAIT, async { tokio::try_join!(writer, reads) }).await??;

        release.send(()).unwrap();
        assert_eq!(
            timeout(WAIT, tools.run_search(true, Store::stats))
                .await??
                .memories,
            1
        );
        for (task, release) in held {
            release.send(()).unwrap();
            task.await??;
        }
        Ok(())
    }

    #[tokio::test]
    async fn both_lanes_are_read_only_and_pick_up_published_settings() -> Result<()> {
        let (_dir, tools) = file_tools()?;
        let service = tools.clone();
        let id = tools
            .run_store(|store| Ok(store.write("keep", "fact", 0.5)?.id))
            .await?;
        let mut settings = (*tools.settings()).clone();
        settings.limits.content_chars = 456;
        tools.update_settings(settings, || Ok::<_, anyhow::Error>(()))?;
        for slow in [false, true] {
            let error = service
                .run_search(slow, move |store| {
                    assert_eq!(store.settings().limits.content_chars, 456);
                    store.delete(id)
                })
                .await
                .unwrap_err();
            assert_eq!(
                error
                    .downcast_ref::<rusqlite::Error>()
                    .and_then(rusqlite::Error::sqlite_error_code),
                Some(rusqlite::ErrorCode::ReadOnly)
            );
        }
        assert_eq!(tools.run_read(Store::stats).await?.memories, 1);
        Ok(())
    }

    #[tokio::test]
    async fn explicit_reads_still_create_relationships_on_the_writer() -> Result<()> {
        let (_dir, tools) = file_tools()?;
        let mut ids = Vec::new();
        for content in ["alpha", "beta"] {
            let id = tools
                .run_store(move |store| Ok(store.write(content, "fact", 0.5)?.id))
                .await?;
            tools
                .memory_get(Parameters(from_value(json!({"id":id,"session_id":"s"}))?))
                .await?;
            ids.push(id);
        }
        let related = tools
            .memory_related(Parameters(from_value(json!({"id":ids[0]}))?))
            .await?;
        assert_eq!(
            related.structured_content.unwrap()["items"][0]["id"],
            ids[1]
        );
        Ok(())
    }

    #[tokio::test]
    async fn memory_database_reads_use_the_original_connection() -> Result<()> {
        let tools = MemoryTools::new(Store::open(":memory:".as_ref(), "tools".into())?);
        tools
            .run_store(|store| store.write("visible", "fact", 0.5))
            .await?;
        assert_eq!(tools.run_read(Store::stats).await?.memories, 1);
        assert_eq!(tools.run_search(true, Store::stats).await?.memories, 1);
        Ok(())
    }
}
