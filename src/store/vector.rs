//! SQLite owns the vectors. Readers share derived indexes and in-flight query embeddings only.
mod hnsw;
mod index;
mod matrix;
mod snapshot;
#[cfg(test)]
mod tests;
mod write;

use super::{FIELDS, Memory, SearchQuery, SearchScope, Store};
use anyhow::Result;
use rusqlite::params;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
        mpsc::SyncSender,
    },
};
pub(super) use write::WriteStatus;
pub(crate) use write::{VectorJob, finish_vector_jobs};

#[derive(Default)]
struct Metrics {
    flat: AtomicU64,
    hnsw: AtomicU64,
    stream: AtomicU64,
    builds: AtomicU64,
    restores: AtomicU64,
    invalidations: AtomicU64,
    pending: AtomicU64,
    stale: AtomicU64,
    samples: AtomicU64,
    overlap: AtomicU64,
    expected: AtomicU64,
}

type Flight = Arc<OnceLock<Option<Vec<f32>>>>;

#[derive(Default)]
pub(super) struct Runtime {
    cache: index::Cache,
    building: Arc<AtomicBool>,
    metrics: Arc<Metrics>,
    queries: Mutex<HashMap<[u8; 32], Flight>>,
    worker: OnceLock<SyncSender<VectorJob>>,
}

impl Runtime {
    pub(super) fn clear(&self) {
        self.cache.clear();
    }
}

pub(super) struct VectorCandidate {
    pub(super) memory: Memory,
    pub(super) age_seconds: f64,
    pub(super) terms: String,
    pub(super) context_terms: String,
}

pub(super) enum VectorRoute {
    Unavailable,
    Ranked(Vec<VectorCandidate>),
}

impl Store {
    pub(crate) fn vector_stats(&self) -> serde_json::Value {
        let m = &self.vectors.metrics;
        let expected = m.expected.load(Relaxed);
        serde_json::json!({
            "flat_queries":m.flat.load(Relaxed), "hnsw_queries":m.hnsw.load(Relaxed),
            "stream_queries":m.stream.load(Relaxed), "cache_bytes":self.vectors.cache.bytes(),
            "builds":m.builds.load(Relaxed), "restores":m.restores.load(Relaxed),
            "invalidations":m.invalidations.load(Relaxed), "pending_writes":m.pending.load(Relaxed),
            "stale_writes":m.stale.load(Relaxed), "sampled_queries":m.samples.load(Relaxed),
            "recall_at_k":(expected>0).then(|| m.overlap.load(Relaxed) as f64 / expected as f64),
        })
    }

    pub fn vector_status(&self, memory_id: i64) -> Result<bool> {
        let v = &self.settings.vector;
        let model = (v.enabled && !v.model.is_empty()).then_some(&v.model);
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM memory_vectors WHERE memory_id=?1 AND (?2 IS NULL OR model=?2))",
            params![memory_id,model], |row| row.get(0))?)
    }

    /// Coalesce simultaneous requests only. Never cache user text or authorization decisions.
    pub(super) fn prepare_embedding(&self, query: &SearchQuery<'_>) {
        query.embedding.get_or_init(|| {
            let provider = self.embedder.as_ref()?;
            let config = &self.settings.vector;
            let mut digest = Sha256::new();
            for field in [&config.base_url, &config.model, &config.api_key, query.text] {
                digest.update(field.len().to_le_bytes());
                digest.update(field);
            }
            digest.update(config.dimensions.unwrap_or(0).to_le_bytes());
            let key: [u8; 32] = digest.finalize().into();
            let requests = &self.vectors.queries;
            let flight = requests.lock().unwrap().entry(key).or_default().clone();
            let result = flight
                .get_or_init(|| {
                    write::embed(provider.as_ref(), query.text, config.dimensions)
                        .inspect_err(|error| {
                            crate::diagnostics::record(
                                "WARN",
                                "向量召回",
                                format!("已使用全文检索：{error}"),
                            )
                        })
                        .ok()
                })
                .clone();
            let mut active = requests.lock().unwrap();
            if active
                .get(&key)
                .is_some_and(|other| Arc::ptr_eq(other, &flight))
            {
                active.remove(&key);
            }
            result
        });
    }

    pub(super) fn vector_route(
        &self,
        scope: SearchScope<'_>,
        kind: Option<&str>,
        query: &SearchQuery<'_>,
    ) -> Result<VectorRoute> {
        self.prepare_embedding(query);
        let Some(vector) = query.embedding.get().and_then(Option::as_ref) else {
            return Ok(VectorRoute::Unavailable);
        };
        let _snapshot = self
            .db
            .is_autocommit()
            .then(|| self.db.unchecked_transaction())
            .transpose()?;
        let filter = self.vector_filter(scope, kind, query, vector.len())?;
        let ranked = self.rank_vectors(&filter, vector)?;
        if ranked.is_empty() {
            return Ok(VectorRoute::Ranked(vec![]));
        }
        // Keep the final hydration under the same snapshot and ACL as candidate selection.
        let predicate = filter.predicate();
        let sql = format!(
            "SELECT {FIELDS},memories.terms,memories.context_terms,max(0,unixepoch()-last_seen_at)
            FROM (SELECT value AS wanted,key AS position FROM json_each(:ids))
            CROSS JOIN memories ON memories.id=wanted
            WHERE {predicate} ORDER BY position"
        );
        let mut stmt = self.db.prepare_cached(&sql)?;
        let mut values = filter.params();
        let ids = serde_json::to_string(&ranked)?;
        values.push((":ids", &ids));
        let rows = stmt.query_map(values.as_slice(), |row| {
            Ok(VectorCandidate {
                memory: Memory::from_row(row)?,
                terms: row.get(15)?,
                context_terms: row.get(16)?,
                age_seconds: row.get(17)?,
            })
        })?;
        Ok(VectorRoute::Ranked(rows.collect::<rusqlite::Result<_>>()?))
    }
}
