//! 向量写入与向量召回路由（schema v8）。
//!
//! 向量是**附加**信息：向量化失败只影响语义召回与写入结果上的状态字段，
//! 记忆本体永远照常落库。检索引擎在向量不可用时降级为现有词法逻辑。

use anyhow::Result;
use rusqlite::params;
use std::sync::Arc;

use super::{Date, FIELDS, Memory, Store};
use crate::embedding::{cosine, decode_vector, encode_vector};

/// 内存缓存的条目上限；超出时整体清空，避免无界增长（删除的记忆只会留下
/// 不会被查询命中的死条目，不影响正确性）。
const CACHE_LIMIT: usize = 20_000;

/// 按 id 批量取向量/记忆行时的分块大小，避开 SQLite 的参数个数上限。
const FETCH_CHUNK: usize = 400;

/// 向量路由的一个候选。
pub(super) struct VectorCandidate {
    pub(super) memory: Memory,
    pub(super) age_seconds: f64,
    /// 正文与阅读时机索引，用于融合时计算覆盖度（词法路由之外的候选也有）。
    pub(super) terms: String,
    pub(super) context_terms: String,
}

/// 向量路由结果：要么按余弦排好序，要么说明为什么不可用（检索降级）。
pub(super) enum VectorRoute {
    Unavailable,
    Ranked(Vec<VectorCandidate>),
}

impl Store {
    /// 向量化一条刚写入/更新完成的记忆。失败时删除旧向量避免陈旧，并在
    /// 返回的记忆上标注 `vector_embedded`/`vector_error`。
    pub(super) fn vectorize(&self, mut memory: Memory) -> Memory {
        if !self.settings.vector.enabled || !self.settings.vector.embed_on_write {
            return memory;
        }
        let result = self.embed_text(&memory.content).and_then(|vector| {
            self.store_vector(memory.id, &vector)?;
            if let Err(error) = self.index_similarity(&memory, &vector) {
                crate::diagnostics::record(
                    "WARN",
                    "知识图谱",
                    format!("向量已保存，相似关系生成失败：{error}"),
                );
            }
            Ok(())
        });
        match result {
            Ok(()) => memory.vector_embedded = Some(true),
            Err(reason) => {
                memory.vector_embedded = Some(false);
                // 更新正文后向量化失败：删除旧向量，避免用旧正文的语义召回。
                let cleanup = self.delete_vectors(memory.id, true);
                memory.vector_error = Some(match cleanup {
                    Ok(()) => reason,
                    Err(error) => format!("{reason}; clearing stale vector failed: {error}"),
                });
            }
        }
        memory
    }

    /// 调用提供者嵌入单条文本。
    fn embed_text(&self, text: &str) -> std::result::Result<Vec<f32>, String> {
        let provider = self
            .embedder
            .as_ref()
            .ok_or_else(|| "embedding provider unavailable".to_string())?;
        let mut vectors = provider.embed(&[text.to_owned()])?;
        match vectors.len() {
            1 => Ok(vectors.remove(0)),
            other => Err(format!(
                "embedding provider returned {other} vectors for 1 text"
            )),
        }
    }

    /// 写入（或更新）当前模型下的一条向量并刷新缓存。
    fn store_vector(&self, memory_id: i64, vector: &[f32]) -> std::result::Result<(), String> {
        let model = &self.settings.vector.model;
        self.db
            .execute(
                "INSERT INTO memory_vectors (memory_id, model, dimensions, vector, updated_at)
                 VALUES (?1, ?2, ?3, ?4, unixepoch())
                 ON CONFLICT(memory_id, model) DO UPDATE SET
                     dimensions = excluded.dimensions,
                     vector = excluded.vector,
                     updated_at = excluded.updated_at",
                params![memory_id, model, vector.len() as i64, encode_vector(vector)],
            )
            .map_err(|error| format!("store vector: {error}"))?;
        let version: i64 = self
            .db
            .query_row(
                "SELECT updated_at FROM memory_vectors WHERE memory_id = ?1 AND model = ?2",
                params![memory_id, model],
                |row| row.get(0),
            )
            .map_err(|error| format!("read vector version: {error}"))?;
        self.remember_vector(model, memory_id, version, &Arc::new(vector.to_vec()));
        Ok(())
    }

    /// 删除一条记忆的向量（`all_models` 为真时删除所有模型，否则只删当前模型）。
    pub(super) fn delete_vectors(
        &self,
        memory_id: i64,
        all_models: bool,
    ) -> std::result::Result<(), String> {
        let outcome = if all_models {
            self.db.execute(
                "DELETE FROM memory_vectors WHERE memory_id = ?1",
                params![memory_id],
            )
        } else {
            self.db.execute(
                "DELETE FROM memory_vectors WHERE memory_id = ?1 AND model = ?2",
                params![memory_id, self.settings.vector.model],
            )
        };
        outcome.map_err(|error| format!("delete vector: {error}"))?;
        let current = self.settings.vector.model.as_str();
        self.vector_cache.borrow_mut().retain(|(model, id), _| {
            *id != memory_id || (!all_models && model.as_str() != current)
        });
        Ok(())
    }

    /// 管理页详情：当前模型是否已有向量（未启用向量时看任意模型）。
    pub fn vector_status(&self, memory_id: i64) -> Result<bool> {
        let model = self.settings.vector.model.as_str();
        let exists: bool = if self.settings.vector.enabled && !model.is_empty() {
            self.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM memory_vectors WHERE memory_id = ?1 AND model = ?2)",
                params![memory_id, model],
                |row| row.get(0),
            )?
        } else {
            self.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM memory_vectors WHERE memory_id = ?1)",
                params![memory_id],
                |row| row.get(0),
            )?
        };
        Ok(exists)
    }

    /// 计算 query 向量并召回同 namespace/kind 的候选，按余弦降序取 top_k。
    ///
    /// 分三步，避免把整表向量 BLOB 卷进 SQLite 排序临时表（2048×384 的向量
    /// 若参与 ORDER BY，sorter 会先物化 3MB 以上数据）：
    /// 1. 只取候选 `(id, updated_at)` 小键，在 Rust 里排序并截断到 candidate_limit；
    /// 2. 缓存命中直接复用，未命中才按块取 BLOB 解码（updated_at 作版本号）；
    /// 3. 只为 top_k 取正文与索引，供融合阶段计算覆盖度。
    pub(super) fn vector_route(
        &self,
        namespace: &str,
        kind: Option<&str>,
        query: &str,
        options: super::SearchOptions,
    ) -> Result<VectorRoute> {
        if self.embedder.is_none() {
            return Ok(VectorRoute::Unavailable);
        }
        let query_vector = match self.embed_text(query) {
            Ok(vector) => vector,
            Err(error) => {
                crate::diagnostics::record(
                    "WARN",
                    "向量召回",
                    format!(
                        "已使用全文检索：{}",
                        crate::diagnostics::provider_error(&error.to_string())
                    ),
                );
                return Ok(VectorRoute::Unavailable);
            }
        };
        let model = self.settings.vector.model.clone();
        let now: i64 = self
            .db
            .query_row("SELECT unixepoch()", [], |row| row.get(0))?;
        let active = self.typed_active_on("memories", "?4", options.include_expired);
        let sql = format!(
            "SELECT vectors.memory_id, vectors.updated_at
             FROM memory_vectors AS vectors JOIN memories ON memories.id = vectors.memory_id
             WHERE vectors.model = ?1 AND namespace = ?2 AND (?3 IS NULL OR kind = ?3) AND {active}"
        );
        let mut statement = self
            .db
            .prepare(&sql)
            .map_err(|error| anyhow::anyhow!("prepare vector candidates: {error}"))?;
        let mut rows = statement
            .query(params![
                model,
                namespace,
                kind,
                options.as_of.as_ref().map(Date::as_str)
            ])
            .map_err(|error| anyhow::anyhow!("query vector candidates: {error}"))?;
        let mut ordered = Vec::new();
        while let Some(row) = rows
            .next()
            .map_err(|error| anyhow::anyhow!("step vector candidates: {error}"))?
        {
            ordered.push((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?));
        }
        drop(rows);
        drop(statement);
        // 等价于原来的 ORDER BY updated_at DESC, id DESC LIMIT candidate_limit，
        // 但排序发生在 Rust 侧，SQLite 不再把候选键写进临时表。
        ordered.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
        ordered.truncate(self.settings.vector.candidate_limit as usize);
        if ordered.is_empty() {
            return Ok(VectorRoute::Ranked(Vec::new()));
        }
        // 第二步：缓存命中直接用，未命中才按块取 BLOB 并解码。
        let mut vectors: std::collections::HashMap<i64, Arc<Vec<f32>>> =
            std::collections::HashMap::with_capacity(ordered.len());
        let mut missing = Vec::new();
        for &(memory_id, version) in &ordered {
            match self.cached_vector(&model, memory_id, version) {
                Some(vector) => {
                    vectors.insert(memory_id, vector);
                }
                None => missing.push(memory_id),
            }
        }
        for chunk in missing.chunks(FETCH_CHUNK) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT memory_id, updated_at, vector FROM memory_vectors WHERE model = ? AND memory_id IN ({placeholders})"
            );
            let mut statement = self
                .db
                .prepare(&sql)
                .map_err(|error| anyhow::anyhow!("prepare vector cache fill: {error}"))?;
            let parameters = std::iter::once(&model as &dyn rusqlite::ToSql).chain(
                chunk
                    .iter()
                    .map(|memory_id| memory_id as &dyn rusqlite::ToSql),
            );
            let mut rows = statement
                .query(rusqlite::params_from_iter(parameters))
                .map_err(|error| anyhow::anyhow!("query vector cache fill: {error}"))?;
            while let Some(row) = rows
                .next()
                .map_err(|error| anyhow::anyhow!("step vector cache fill: {error}"))?
            {
                let memory_id: i64 = row.get(0)?;
                let version: i64 = row.get(1)?;
                let raw: Vec<u8> = row.get(2)?;
                let vector = Arc::new(decode_vector(&raw));
                self.remember_vector(&model, memory_id, version, &vector);
                vectors.insert(memory_id, vector);
            }
        }
        let mut ranked = Vec::with_capacity(ordered.len());
        for &(memory_id, _) in &ordered {
            let Some(vector) = vectors.get(&memory_id) else {
                continue;
            };
            let similarity = cosine(&query_vector, vector);
            if similarity < self.settings.vector.min_cosine as f32 {
                continue;
            }
            ranked.push((memory_id, similarity));
        }
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
        ranked.truncate(self.settings.vector.top_k as usize);
        // 第三步只为 top_k 取记忆正文与索引，避免把 5000 条正文都读出来。
        let mut loaded: std::collections::HashMap<i64, (Memory, String, String)> =
            std::collections::HashMap::with_capacity(ranked.len());
        for chunk in ranked.chunks(FETCH_CHUNK) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT {FIELDS}, memories.terms, memories.context_terms FROM memories WHERE memories.id IN ({placeholders})"
            );
            let mut statement = self
                .db
                .prepare(&sql)
                .map_err(|error| anyhow::anyhow!("prepare vector memories: {error}"))?;
            let parameters = chunk.iter().map(|entry| &entry.0 as &dyn rusqlite::ToSql);
            let mut rows = statement
                .query(rusqlite::params_from_iter(parameters))
                .map_err(|error| anyhow::anyhow!("query vector memories: {error}"))?;
            while let Some(row) = rows
                .next()
                .map_err(|error| anyhow::anyhow!("step vector memories: {error}"))?
            {
                let memory = Memory::from_row(row)?;
                loaded.insert(memory.id, (memory, row.get(15)?, row.get(16)?));
            }
        }
        let mut candidates = Vec::with_capacity(ranked.len());
        for (memory_id, _) in ranked {
            if let Some((memory, terms, context_terms)) = loaded.remove(&memory_id) {
                let age_seconds = (now - memory.last_seen_at).max(0) as f64;
                candidates.push(VectorCandidate {
                    memory,
                    age_seconds,
                    terms,
                    context_terms,
                });
            }
        }
        Ok(VectorRoute::Ranked(candidates))
    }

    /// 取缓存的向量；版本（updated_at 秒）不一致视为过期，重新解码。
    fn cached_vector(&self, model: &str, memory_id: i64, version: i64) -> Option<Arc<Vec<f32>>> {
        let cache = self.vector_cache.borrow();
        let (cached_version, vector) = cache.get(&(model.to_owned(), memory_id))?;
        (*cached_version == version).then(|| Arc::clone(vector))
    }

    /// 记入内存缓存；超过上限时整体清空，避免无界增长。
    fn remember_vector(&self, model: &str, memory_id: i64, version: i64, vector: &Arc<Vec<f32>>) {
        let mut cache = self.vector_cache.borrow_mut();
        if cache.len() >= CACHE_LIMIT {
            cache.clear();
        }
        cache.insert((model.to_owned(), memory_id), (version, Arc::clone(vector)));
    }
}
