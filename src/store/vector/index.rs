//! One index per effective visibility filter. A query uses a single WAL snapshot from
//! vector_changes through hydration. A later update cannot change an in-flight view.
use super::{
    Runtime, SearchQuery, SearchScope, Store,
    hnsw::Hnsw,
    matrix::{self, Key, Matrix},
    snapshot,
};
use crate::{
    settings::VectorSettings,
    store::{Date, IMPORTED_KEY_PATTERN, MemType, SELECTED_HISTORY},
};
use anyhow::Result;
use rusqlite::{ToSql, params};
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::Ordering::{Acquire, Relaxed, Release},
    },
};

type DigestKey = [u8; 32];

#[derive(serde::Serialize)]
pub(super) struct Filter<'a> {
    local: &'a str,
    base: &'a str,
    kind: Option<&'a str>,
    kinds: Option<String>,
    mem_type: Option<&'static str>,
    sources: Option<String>,
    all: bool,
    linked: Option<&'a str>,
    collections: Option<String>,
    sessions: Option<String>,
    day: String,
    active: String,
    model: &'a str,
    dims: usize,
}

impl Filter<'_> {
    pub fn predicate(&self) -> String {
        format!(
            "{} AND ((namespace=:local AND (:kind IS NULL OR kind=:kind)) OR {SELECTED_HISTORY})
            AND (:kinds IS NULL OR kind IN (SELECT value FROM json_each(:kinds)))
            AND (:mem_type IS NULL OR memories.mem_type=:mem_type)",
            self.active
        )
    }
    pub fn params(&self) -> Vec<(&'static str, &dyn ToSql)> {
        vec![
            (":local", &self.local),
            (":base", &self.base),
            (":day", &self.day),
            (":kind", &self.kind),
            (":kinds", &self.kinds),
            (":mem_type", &self.mem_type),
            (":all_sources", &self.all),
            (":sources", &self.sources),
            (":linked", &self.linked),
            (":collections", &self.collections),
            (":sessions", &self.sessions),
            (":pattern", &IMPORTED_KEY_PATTERN),
        ]
    }
}

struct Base {
    rows: Matrix,
    graph: OnceLock<Hnsw>,
    reserve: usize,
}

// Never mutate rows visible to other readers. Ignore removed/replaced base ordinals
// and compare new rows exactly until the change set warrants compaction.
struct View {
    generation: i64,
    base: Arc<Base>,
    removed: Vec<usize>,
    delta: Arc<Matrix>,
}

impl View {
    fn bytes(&self) -> usize {
        let graph = self.base.graph.get().map_or(0, Hnsw::bytes);
        self.base.rows.bytes()
            + self.base.reserve.max(graph)
            + self.delta.bytes()
            + self.removed.capacity() * size_of::<usize>()
            + size_of::<Self>()
            + size_of::<Base>()
    }
    fn visible(&self, i: usize) -> bool {
        self.removed.is_empty() || self.removed.binary_search(&i).is_err()
    }
    fn rank(
        &self,
        store: &Store,
        filter: &Filter<'_>,
        query: &[f32],
        budget: usize,
    ) -> Result<Vec<i64>> {
        let metrics = &store.vectors.metrics;
        let config = &store.settings.vector;
        let rows = &self.base.rows;
        let exact = || {
            if rows.packed.is_some() {
                return store.stream_vectors(filter, query, budget);
            }
            let mut top = Top::new(config);
            for i in 0..rows.keys.len() {
                if self.visible(i) {
                    top.add(rows, i, query);
                }
            }
            top.scan(&self.delta, query);
            Ok(top.finish())
        };
        let Some(graph) = self.base.graph.get().filter(|_| {
            wants_graph(
                config,
                rows.keys.len() - self.removed.len() + self.delta.keys.len(),
            )
        }) else {
            metrics.flat.fetch_add(1, Relaxed);
            return exact();
        };
        let ef =
            (config.hnsw_ef.max(config.top_k) as usize + self.removed.len()).min(rows.keys.len());
        let mut top = Top::new(config);
        if let Some(q) = &rows.packed {
            // Keep just i8 in RAM. Read original f32 candidates in primary-key order,
            // within the same SQLite snapshot used to build this view.
            let mut candidates = graph.search(ef, q.scorer(query));
            candidates.sort_unstable();
            let keys = candidates
                .into_iter()
                .filter(|&i| self.visible(i))
                .map(|i| rows.keys[i])
                .collect::<Vec<_>>();
            top.scan(&store.load_matrix(filter, &keys, false)?, query);
        } else {
            for i in graph.search(ef, |i| rows.score(i, query)) {
                if self.visible(i) {
                    top.add(rows, i, query);
                }
            }
        }
        top.scan(&self.delta, query);
        let ranked = top.finish();
        // First request and one in 128 thereafter: compare against f32 for this same scope.
        if metrics.hnsw.fetch_add(1, Relaxed).is_multiple_of(128) {
            let truth = exact()?;
            let hits = truth.iter().filter(|id| ranked.contains(id)).count();
            metrics.expected.fetch_add(truth.len() as u64, Relaxed);
            metrics.overlap.fetch_add(hits as u64, Relaxed);
            metrics.samples.fetch_add(1, Relaxed);
        }
        Ok(ranked)
    }
}

fn wants_graph(config: &VectorSettings, n: usize) -> bool {
    config.hnsw_threshold > 0 && n >= config.hnsw_threshold as usize && n <= u32::MAX as usize
}

// The hot path only clones an Arc under the LRU lock. A separate gate bounds cold
// matrix construction across many concurrent requests without serializing searches.
#[derive(Default)]
pub(super) struct Cache {
    items: Mutex<VecDeque<(DigestKey, Arc<View>)>>,
    loading: Mutex<()>,
}

impl Cache {
    pub fn clear(&self) {
        self.items.lock().unwrap().clear();
    }
    pub fn bytes(&self) -> usize {
        self.items
            .lock()
            .unwrap()
            .iter()
            .map(|(_, v)| v.bytes())
            .sum()
    }
    fn get(&self, key: DigestKey) -> Option<Arc<View>> {
        let mut items = self.items.lock().unwrap();
        let pos = items.iter().position(|(id, _)| *id == key)?;
        let (_, view) = items.remove(pos)?;
        items.push_front((key, view.clone()));
        Some(view)
    }
    fn put(&self, key: DigestKey, view: Arc<View>, budget: usize) {
        let mut items = self.items.lock().unwrap();
        if items
            .iter()
            .any(|(id, v)| *id == key && v.generation > view.generation)
        {
            return;
        }
        items.retain(|(id, _)| *id != key);
        items.push_front((key, view));
        let mut bytes = 0;
        items.truncate(32);
        items.retain(|(_, v)| {
            bytes += v.bytes();
            bytes <= budget
        });
    }
}

impl Runtime {
    fn schedule(&self, base: &Arc<Base>, path: Option<PathBuf>) {
        if base.reserve == 0 || base.graph.get().is_some() || self.building.swap(true, Acquire) {
            return;
        }
        let target = base.clone();
        let building = self.building.clone();
        let metrics = self.metrics.clone();
        let worker = std::thread::Builder::new()
            .name("vector-index".into())
            .spawn(move || {
                let links = snapshot::build(&target.rows, path.as_deref(), &metrics);
                let _ = target.graph.set(links);
                building.store(false, Release);
            });
        if worker.is_err() {
            self.building.store(false, Release);
        }
    }
}

struct Top {
    rows: Vec<(f32, i64)>,
    k: usize,
    min: f32,
}

fn best(a: &(f32, i64), b: &(f32, i64)) -> std::cmp::Ordering {
    b.0.total_cmp(&a.0).then_with(|| b.1.cmp(&a.1))
}

impl Top {
    fn new(config: &VectorSettings) -> Self {
        Self {
            rows: Vec::new(),
            k: config.top_k as usize,
            min: config.min_cosine as f32,
        }
    }
    fn add(&mut self, rows: &Matrix, i: usize, query: &[f32]) {
        let score = rows.score(i, query);
        if score >= self.min {
            self.rows.push((score, rows.keys[i].id));
            if self.rows.len() >= self.k + 1024 {
                self.rows.select_nth_unstable_by(self.k, best);
                self.rows.truncate(self.k);
            }
        }
    }
    fn scan(&mut self, rows: &Matrix, query: &[f32]) {
        for i in 0..rows.keys.len() {
            self.add(rows, i, query);
        }
    }
    fn finish(mut self) -> Vec<i64> {
        if self.rows.len() > self.k {
            self.rows.select_nth_unstable_by(self.k, best);
            self.rows.truncate(self.k);
        }
        self.rows.sort_unstable_by(best);
        self.rows.into_iter().map(|(_, id)| id).collect()
    }
}

impl Store {
    pub(super) fn vector_filter<'a>(
        &'a self,
        scope: SearchScope<'a>,
        kind: Option<&'a str>,
        query: &SearchQuery<'_>,
        dims: usize,
    ) -> Result<Filter<'a>> {
        let day = match query.options.as_of.as_ref().map(Date::as_str) {
            Some(day) => day.to_string(),
            None => self
                .db
                .query_row("SELECT date('now')", [], |row| row.get(0))?,
        };
        Ok(Filter {
            local: scope.namespace,
            base: self.namespace(),
            kind,
            day,
            dims,
            kinds: query.kinds.map(serde_json::to_string).transpose()?,
            mem_type: query.mem_type.map(MemType::as_str),
            sources: scope.sources_json()?,
            all: scope.all_history_sources,
            linked: scope.linked_scope,
            collections: scope.collections_json()?,
            sessions: scope.sessions_json()?,
            active: self.typed_active_on("memories", ":day", query.options.include_expired),
            model: &self.settings.vector.model,
        })
    }

    fn load_matrix(&self, filter: &Filter<'_>, keys: &[Key], compact: bool) -> Result<Matrix> {
        let mut matrix = if compact {
            Matrix::compact(filter.dims, keys.len())
        } else {
            Matrix::new(filter.dims, keys.len())
        };
        let mut stmt = self.db.prepare_cached(
            "SELECT vector FROM memory_vectors WHERE memory_id=?1 AND model=?2 AND dimensions=?3",
        )?;
        for &key in keys {
            let mut result = stmt.query(params![key.id, filter.model, filter.dims as i64])?;
            let row = result.next()?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
            matrix.push(key, row.get_ref(0)?.as_blob()?)?;
        }
        Ok(matrix)
    }

    // Replay only a complete forward range. Older snapshots and gaps need a fresh scan.
    fn changed_ids(&self, view: &View, generation: i64) -> Result<Option<Vec<i64>>> {
        if generation <= view.generation {
            return Ok(None);
        }
        let mut stmt = self.db.prepare_cached(
            "SELECT generation,memory_id FROM vector_changes WHERE generation>?1 ORDER BY generation"
        )?;
        let mut rows = stmt.query([view.generation])?;
        let mut cursor = view.generation;
        let mut ids = Vec::new();
        while let Some(row) = rows.next()? {
            cursor += 1;
            let Some(id) = row.get::<_, Option<i64>>(1)? else {
                return Ok(None);
            };
            if row.get::<_, i64>(0)? != cursor {
                return Ok(None);
            }
            ids.push(id);
        }
        if cursor != generation {
            return Ok(None);
        }
        // Recheck previous deltas as well, so visibility changes can be reversed.
        ids.extend(view.removed.iter().map(|&i| view.base.rows.keys[i].id));
        ids.extend(view.delta.keys.iter().map(|k| k.id));
        ids.sort_unstable();
        ids.dedup();
        Ok(Some(ids))
    }

    fn visible_keys(
        &self,
        filter: &Filter<'_>,
        changed: Option<&[i64]>,
        limit: i64,
    ) -> Result<Vec<Key>> {
        let ids = changed.map(serde_json::to_string).transpose()?;
        let source = if ids.is_some() {
            "(SELECT value AS changed_id FROM json_each(:ids)) CROSS JOIN memories ON memories.id=changed_id"
        } else {
            "memories"
        };
        let sql = format!(
            "SELECT memories.id,k.stamp FROM {source} CROSS JOIN vector_keys k
            ON k.memory_id=memories.id AND k.model=:model AND k.dimensions=:dims
            WHERE {} ORDER BY memories.id LIMIT :limit",
            filter.predicate()
        );
        let mut stmt = self.db.prepare_cached(&sql)?;
        let dims = filter.dims as i64;
        let mut values = filter.params();
        if let Some(ids) = &ids {
            values.push((":ids", ids));
        }
        values.extend_from_slice(&[
            (":model", &filter.model),
            (":dims", &dims),
            (":limit", &limit),
        ]);
        let keys = stmt
            .query_map(values.as_slice(), |r| {
                Ok(Key {
                    id: r.get(0)?,
                    stamp: r.get(1)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(keys)
    }

    fn refresh(
        &self,
        filter: &Filter<'_>,
        generation: i64,
        old: Option<&View>,
        budget: usize,
    ) -> Result<Option<View>> {
        let config = &self.settings.vector;
        let full_limit = budget / (filter.dims * 4 + size_of::<Key>());
        let graph_row = 176
            + size_of::<Key>()
            + if config.quantize {
                filter.dims + 4
            } else {
                filter.dims * 4
            };
        let graph_limit = budget.saturating_sub(1024 + filter.dims * 4) / graph_row;
        let use_graph = |count| wants_graph(config, count) && count <= graph_limit;
        if let Some(view) = old
            && let Some(ids) = self.changed_ids(view, generation)?
        {
            let base = &view.base.rows.keys;
            let mut removed = Vec::new();
            let mut added = Vec::new();
            let mut visible = self
                .visible_keys(filter, Some(&ids), ids.len() as i64)?
                .into_iter()
                .peekable();
            for id in ids {
                let current = visible.next_if(|k| k.id == id);
                if let Ok(i) = base.binary_search_by_key(&id, |k| k.id) {
                    if current == Some(base[i]) {
                        continue;
                    }
                    removed.push(i);
                }
                added.extend(current);
            }
            let count = base.len() - removed.len() + added.len();
            if (view.base.reserve != 0) == use_graph(count)
                && added.len() + removed.len() <= (base.len() / 32).clamp(4, 2048)
                && added.len() <= full_limit
            {
                let updated = View {
                    generation,
                    base: view.base.clone(),
                    removed,
                    delta: if added == view.delta.keys {
                        view.delta.clone()
                    } else {
                        Arc::new(self.load_matrix(filter, &added, false)?)
                    },
                };
                if updated.bytes() <= budget {
                    return Ok(Some(updated));
                }
            }
        }
        let max = if use_graph(graph_limit) {
            full_limit.max(graph_limit)
        } else {
            full_limit
        };
        let keys = self.visible_keys(filter, None, (max + 1) as i64)?;
        let graph = use_graph(keys.len());
        if !graph && keys.len() > full_limit {
            return Ok(None);
        }
        let rows = self.load_matrix(filter, &keys, graph && config.quantize)?;
        let reserve = if graph { keys.len() * 176 + 512 } else { 0 };
        Ok(Some(View {
            generation,
            base: Arc::new(Base {
                rows,
                reserve,
                graph: OnceLock::new(),
            }),
            removed: vec![],
            delta: Arc::new(Matrix::new(filter.dims, 0)),
        }))
    }

    pub(super) fn stream_vectors(
        &self,
        filter: &Filter<'_>,
        query: &[f32],
        budget: usize,
    ) -> Result<Vec<i64>> {
        let config = &self.settings.vector;
        let batch = (config.candidate_limit as usize)
            .min(budget / (filter.dims * 4 + size_of::<Key>()))
            .max(1);
        let mut matrix = Matrix::new(filter.dims, batch);
        let sql = format!(
            "SELECT memories.id,v.vector FROM memories CROSS JOIN memory_vectors v
            ON v.memory_id=memories.id AND v.model=:model AND v.dimensions=:dims WHERE {}",
            filter.predicate()
        );
        let mut stmt = self.db.prepare_cached(&sql)?;
        let mut values = filter.params();
        let dims = filter.dims as i64;
        values.extend_from_slice(&[(":model", &filter.model), (":dims", &dims)]);
        let mut rows = stmt.query(values.as_slice())?;
        let mut top = Top::new(config);
        while let Some(row) = rows.next()? {
            matrix.push(
                Key {
                    id: row.get(0)?,
                    stamp: 0,
                },
                row.get_ref(1)?.as_blob()?,
            )?;
            if matrix.keys.len() == batch {
                top.scan(&matrix, query);
                matrix.clear();
            }
        }
        top.scan(&matrix, query);
        Ok(top.finish())
    }

    pub(super) fn rank_vectors(&self, filter: &Filter<'_>, vector: &[f32]) -> Result<Vec<i64>> {
        let config = &self.settings.vector;
        let cache = &self.vectors.cache;
        let mut query = vector.to_vec();
        matrix::normalize(&mut query);
        let budget = (config.cache_mb as usize).saturating_mul(1024 * 1024);
        let key: DigestKey = Sha256::digest(serde_json::to_vec(&(
            filter,
            config.hnsw_threshold,
            config.quantize,
            config.cache_mb,
        ))?)
        .into();
        let generation: i64 =
            self.db
                .query_row("SELECT max(generation) FROM vector_changes", [], |row| {
                    row.get(0)
                })?;
        let hit = || cache.get(key).filter(|view| view.generation == generation);
        let view = if let Some(view) = hit() {
            Some(view)
        } else {
            let _guard = cache.loading.lock().unwrap();
            if let Some(view) = hit() {
                Some(view)
            } else {
                let old = cache.get(key);
                if old.is_some() {
                    self.vectors.metrics.invalidations.fetch_add(1, Relaxed);
                }
                let loaded = self
                    .refresh(filter, generation, old.as_deref(), budget)?
                    .map(Arc::new);
                if let Some(view) = &loaded {
                    cache.put(key, view.clone(), budget);
                }
                loaded
            }
        };
        let Some(view) = view else {
            self.vectors.metrics.stream.fetch_add(1, Relaxed);
            return self.stream_vectors(filter, &query, budget);
        };
        if view.base.reserve > 0 && view.base.graph.get().is_none() {
            self.vectors
                .schedule(&view.base, snapshot::path(self.db.path(), &key));
        }
        view.rank(self, filter, &query, budget)
    }
}
