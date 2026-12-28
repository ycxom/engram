//! Write the memory first. Model I/O runs without a SQLite transaction or writer lock.
use super::{Memory, Metrics, Store};
use crate::{
    embedding::{EmbeddingProvider, encode_vector},
    settings::VectorSettings,
};
use rusqlite::params;
use serde::{Serialize, Serializer};
use std::sync::{Arc, Mutex, OnceLock, atomic::Ordering::Relaxed, mpsc};

type Outcome = Result<(), String>;

#[derive(Clone, Default)]
pub(in crate::store) struct WriteStatus(Arc<OnceLock<Outcome>>);

impl Serialize for WriteStatus {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        if let Some(result) = self.0.get() {
            map.serialize_entry("vector_embedded", &result.is_ok())?;
            if let Err(error) = result {
                map.serialize_entry("vector_error", error)?;
            }
        } else {
            map.serialize_entry("vector_pending", &true)?;
        }
        map.end()
    }
}

pub(super) fn embed(
    provider: &dyn EmbeddingProvider,
    text: &str,
    dimensions: Option<usize>,
) -> Result<Vec<f32>, String> {
    let mut response = provider
        .embed(&[text.to_string()])
        .map_err(|e| crate::diagnostics::provider_error(&e))?;
    if response.len() != 1 {
        return Err("expected one embedding".into());
    }
    let v = response.pop().unwrap();
    if !(1..=8192).contains(&v.len())
        || dimensions.is_some_and(|n| n != v.len())
        || !v.iter().all(|x| x.is_finite())
    {
        return Err("invalid embedding values or dimensions".into());
    }
    Ok(v)
}

pub(crate) struct VectorJob {
    memory: Memory,
    config: VectorSettings,
    provider: Arc<dyn EmbeddingProvider>,
    metrics: Arc<Metrics>,
}

impl Drop for VectorJob {
    fn drop(&mut self) {
        self.metrics.pending.fetch_sub(1, Relaxed);
    }
}

impl VectorJob {
    fn stale(&self) -> String {
        self.metrics.stale.fetch_add(1, Relaxed);
        "memory or embedding settings changed".into()
    }

    fn current(&self, store: &Store) -> bool {
        store.settings.vector == self.config && store.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM memories WHERE id=?1 AND revision=?2 AND content=?3)",
            params![self.memory.id,self.memory.revision,self.memory.content],|r| r.get(0)).unwrap_or(false)
    }

    fn complete(&self, result: Outcome) {
        if let Err(reason) = &result {
            crate::diagnostics::record("WARN", "向量写入", format!("未写入向量：{reason}"));
        }
        let _ = self.memory.vector_write.as_ref().unwrap().0.set(result);
    }

    fn persist(&self, store: &Store, vector: &[f32]) -> Outcome {
        if store.settings.vector != self.config {
            return Err(self.stale());
        }
        let m = &self.memory;
        let changed = store
            .db
            .execute(
                "INSERT INTO memory_vectors(memory_id,model,dimensions,vector,updated_at)
             SELECT id,?4,?5,?6,unixepoch() FROM memories WHERE id=?1 AND revision=?2 AND content=?3
             ON CONFLICT(memory_id,model) DO UPDATE SET dimensions=excluded.dimensions,
               vector=excluded.vector,updated_at=excluded.updated_at",
                params![
                    m.id,
                    m.revision,
                    m.content,
                    self.config.model,
                    vector.len() as i64,
                    encode_vector(vector)
                ],
            )
            .map_err(|_| "cannot store embedding".to_owned())?;
        if changed == 0 {
            return Err(self.stale());
        }
        if let Err(error) = store.index_similarity(m, vector) {
            crate::diagnostics::record(
                "WARN",
                "知识图谱",
                format!("向量已保存，相似关系生成失败：{error}"),
            );
        }
        Ok(())
    }

    fn run(&self, writer: &Mutex<Store>) {
        if !self.current(&writer.lock().unwrap()) {
            self.complete(Err(self.stale()));
            return;
        }
        let result = embed(
            self.provider.as_ref(),
            &self.memory.content,
            self.config.dimensions,
        )
        .and_then(|vector| self.persist(&writer.lock().unwrap(), &vector));
        self.complete(result);
    }
}

impl Store {
    pub(crate) fn enable_deferred_vectors(&mut self) {
        self.vector_jobs = Some(Default::default());
    }

    pub(crate) fn take_vector_jobs(&self) -> Vec<VectorJob> {
        self.vector_jobs
            .as_ref()
            .map(|queue| queue.take())
            .unwrap_or_default()
    }

    pub(in crate::store) fn vectorize(&self, mut memory: Memory) -> Memory {
        let config = &self.settings.vector;
        if !config.enabled || !config.embed_on_write {
            return memory;
        }
        let status = WriteStatus::default();
        memory.vector_write = Some(status.clone());
        let Some(provider) = &self.embedder else {
            let _ = status
                .0
                .set(Err("embedding provider unavailable".to_owned()));
            return memory;
        };
        self.vectors.metrics.pending.fetch_add(1, Relaxed);
        let job = VectorJob {
            memory: memory.clone(),
            config: config.clone(),
            provider: provider.clone(),
            metrics: self.vectors.metrics.clone(),
        };
        if let Some(queue) = &self.vector_jobs {
            queue.borrow_mut().push(job);
        } else {
            // Direct Store callers have no service worker or shared lock.
            job.complete(
                embed(provider.as_ref(), &memory.content, config.dimensions)
                    .and_then(|vector| job.persist(self, &vector)),
            );
        }
        memory
    }
}

pub(crate) fn finish_vector_jobs(writer: &Arc<Mutex<Store>>, jobs: Vec<VectorJob>) {
    for job in jobs {
        if !job.config.async_write {
            job.run(writer);
            continue;
        }
        // One bounded background worker per service. A saturated queue applies
        // backpressure to the caller without blocking readers or holding the writer.
        let runtime = writer.lock().unwrap().vectors.clone();
        let queue = runtime.worker.get_or_init(|| {
            let (tx, rx) = mpsc::sync_channel::<VectorJob>(64);
            let target = Arc::downgrade(writer);
            let _ = std::thread::Builder::new()
                .name("vector-write".into())
                .spawn(move || {
                    while let Ok(job) = rx.recv() {
                        let Some(writer) = target.upgrade() else {
                            break;
                        };
                        job.run(&writer);
                    }
                });
            tx
        });
        if let Err(mpsc::SendError(job)) = queue.send(job) {
            job.run(writer);
        }
    }
}
