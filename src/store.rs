use std::{
    cell::{OnceCell, RefCell},
    collections::{BTreeMap, HashMap, HashSet},
    path::Path,
    sync::Arc,
    time::Duration,
};

use anyhow::{Result, bail, ensure};
use rmcp::schemars;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;

pub(crate) mod activity;
pub(crate) mod actors;
mod author_import;
pub(crate) mod cognition;
mod dashboard;
pub(crate) mod encounters;
pub(crate) mod feedback;
pub(crate) mod graph;
mod graph_view;
mod joint;
mod keyed;
mod nebula;
pub(crate) mod people;
pub(crate) mod records;
mod reflection;
pub(crate) mod relationship;
mod social;
mod temporal;
pub(crate) mod timeline;
mod vector;
use vector::VectorJob;
pub(crate) use vector::finish_vector_jobs;
pub(crate) mod walk;
pub use joint::RankedMemory;
pub use keyed::{MutationError, valid_key};
pub use temporal::{Date, InvalidValidity, Validity, active_on, planned_expired, typed_active};

use crate::embedding::EmbeddingProvider;
use crate::rerank::RerankProvider;

#[derive(Default)]
pub(crate) struct ProfileArchive<'a> {
    pub cognition: bool,
    pub adapter: Option<&'a str>,
    pub multi_author: bool,
    pub authors: Option<(&'a str, &'a HashMap<String, actors::Actor>)>,
    pub sample: bool,
}

#[cfg(test)]
use crate::database::SCHEMA_VERSION;

/// 记忆类型（吸收 VPetLLM 的 MemoryAtomType 设计）：决定按类型衰减速率与
/// Planned 到期行为。写入非法值会报错。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename_all = "snake_case")]
pub enum MemType {
    /// 事件：快衰减。
    Episodic,
    /// 计划：valid_until 过了宽限期即过期作废。
    Planned,
    /// 稳定事实：几乎不衰减（默认）。
    #[default]
    Factual,
    /// 人物关系。
    Relational,
    /// 喜好习惯。
    Preference,
}

impl MemType {
    /// 全部合法类型，按枚举顺序。
    pub const ALL: [MemType; 5] = [
        MemType::Episodic,
        MemType::Planned,
        MemType::Factual,
        MemType::Relational,
        MemType::Preference,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            MemType::Episodic => "episodic",
            MemType::Planned => "planned",
            MemType::Factual => "factual",
            MemType::Relational => "relational",
            MemType::Preference => "preference",
        }
    }
}

impl std::str::FromStr for MemType {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "episodic" => Ok(MemType::Episodic),
            "planned" => Ok(MemType::Planned),
            "factual" => Ok(MemType::Factual),
            "relational" => Ok(MemType::Relational),
            "preference" => Ok(MemType::Preference),
            _ => {
                // 用 ALL 生成合法值清单，避免文案与枚举定义漂移。
                let names = MemType::ALL.map(MemType::as_str);
                bail!(
                    "invalid mem_type {value:?}; expected {} or {}",
                    names[..4].join(", "),
                    names[4]
                )
            }
        }
    }
}

/// 反序列化走 `FromStr`，让非法类型在 MCP/REST 边界得到与存储层一致的中文/英文错误文案。
impl<'de> serde::Deserialize<'de> for MemType {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let value = <String as serde::Deserialize>::deserialize(deserializer)?;
        value.parse().map_err(serde::de::Error::custom)
    }
}

pub struct MemoryInput<'a> {
    pub content: &'a str,
    pub kind: &'a str,
    pub importance: f64,
    pub when_to_read: Option<&'a str>,
    pub validity: Validity,
    pub mem_type: MemType,
}
const FIELDS: &str = "id, kind, content, importance, reinforcement, created_at, last_seen_at, when_to_read, coalesce(logical_key, 'id/' || id), revision, valid_from, valid_until, supersedes_id, superseded_at, mem_type";

#[derive(Clone, Serialize)]
pub struct Memory {
    pub id: i64,
    pub kind: String,
    pub content: String,
    pub importance: f64,
    pub reinforcement: i64,
    pub created_at: i64,
    pub last_seen_at: i64,
    pub when_to_read: Option<String>,
    pub key: String,
    pub revision: i64,
    pub valid_from: Option<String>,
    pub valid_until: Option<String>,
    pub supersedes_id: Option<i64>,
    pub superseded_at: Option<String>,
    pub mem_type: MemType,
    /// 写入响应在释放写锁后补全，读取已有记忆不携带本次任务的状态。
    #[serde(flatten)]
    vector_write: Option<vector::WriteStatus>,
}

impl Memory {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        let raw: String = row.get(14)?;
        Ok(Self {
            id: row.get(0)?,
            kind: row.get(1)?,
            content: row.get(2)?,
            importance: row.get(3)?,
            reinforcement: row.get(4)?,
            created_at: row.get(5)?,
            last_seen_at: row.get(6)?,
            when_to_read: row.get(7)?,
            key: row.get(8)?,
            revision: row.get(9)?,
            valid_from: row.get(10)?,
            valid_until: row.get(11)?,
            supersedes_id: row.get(12)?,
            superseded_at: row.get(13)?,
            mem_type: raw.parse().map_err(|_| {
                rusqlite::Error::InvalidColumnType(
                    14,
                    "mem_type".to_owned(),
                    rusqlite::types::Type::Text,
                )
            })?,
            vector_write: None,
        })
    }
}

#[derive(Serialize)]
pub struct Page {
    pub memories: Vec<Memory>,
    pub next_before_id: Option<i64>,
}

/// 按页码切片的记忆列表：当前页（从 1 起）、每页条数与总条数。
#[derive(Serialize)]
pub struct MemoryPage {
    pub memories: Vec<Memory>,
    pub page: usize,
    pub page_size: usize,
    pub total: i64,
}

#[derive(Serialize)]
#[serde(untagged)]
pub enum SearchMemory {
    Full(Box<Memory>),
    Compact { id: i64, content_chars: usize },
}

impl SearchMemory {
    pub fn id(&self) -> i64 {
        match self {
            Self::Full(memory) => memory.id,
            Self::Compact { id, .. } => *id,
        }
    }
}

#[derive(Serialize)]
pub struct Hit {
    pub memory: SearchMemory,
    #[serde(skip)]
    metadata: joint::RankedMetadata,
    #[serde(skip)]
    pub coverage: usize,
    pub score: f64,
    pub matched_field: &'static str,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub matched_terms: MatchedTerms,
    pub snippet: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
}

type MatchedTerms = BTreeMap<&'static str, Vec<String>>;

#[derive(Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SearchMode {
    Fast,
    Semantic,
    Deep,
    // Locally equivalent to deep, but never opts into historical embeddings.
    #[default]
    #[serde(skip)]
    Implicit,
}

#[derive(Clone, Copy, Default, serde::Deserialize, schemars::JsonSchema)]
pub struct SearchOptions {
    /// Fast uses local text and graph. Semantic allows embeddings. Deep also allows configured reranking.
    #[serde(default)]
    pub mode: SearchMode,
    /// Return IDs and excerpts within the summary character budget.
    #[serde(default)]
    pub compact: bool,
    /// Require every distinct query term in one memory or one original message.
    #[serde(default)]
    pub strict: bool,
    /// Effective date (YYYY-MM-DD). Defaults to today in UTC.
    pub as_of: Option<Date>,
    /// Include expired Planned memories (valid_until + grace days) instead of hiding them.
    #[serde(default)]
    pub include_expired: bool,
}

/// 单次请求内的查询输入。摘要、事实和来源共用分词，只有需要向量的分支才触发嵌入。
/// 不跨请求保留文本或向量，也不缓存候选、来源选择或排序结果。
pub(crate) struct SearchQuery<'a> {
    text: &'a str,
    pub(crate) history_semantic: bool,
    pub(crate) kinds: Option<&'a [String]>,
    pub(crate) mem_type: Option<MemType>,
    options: SearchOptions,
    terms: Vec<String>,
    embedding: OnceCell<Option<Vec<f32>>>,
}

impl<'a> SearchQuery<'a> {
    pub(crate) fn new(text: &'a str, options: SearchOptions) -> Self {
        Self {
            text,
            history_semantic: false,
            kinds: None,
            mem_type: None,
            options,
            terms: query_terms(text, options.strict),
            embedding: OnceCell::new(),
        }
    }

    /// Match identifiers within the same evidence row, even for a broad query.
    /// FTS narrows the candidates. SQL checks the literal terms before LIMIT.
    fn text_filter(&self) -> Result<(String, Option<String>)> {
        let strict = self.options.strict;
        let mut expression = format!("({})", fts_expression(&self.terms, strict));
        let required: Vec<_> = self
            .terms
            .iter()
            .filter(|term| strict || is_identifier_term(term))
            .collect();
        if required.is_empty() {
            return Ok((expression, None));
        }
        if !strict {
            for term in &required {
                expression.push_str(&format!(" AND \"{term}\""));
            }
        }
        Ok((expression, Some(serde_json::to_string(&required)?)))
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SessionSource {
    pub adapter: String,
    pub conversation_prefix: String,
    // Only omission opts into all senders. A failed identity lookup serialized
    // as null must never silently widen a request.
    #[serde(
        default,
        deserialize_with = "required_sender",
        skip_serializing_if = "Option::is_none"
    )]
    pub sender: Option<String>,
}

fn required_sender<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    String::deserialize(d).map(Some)
}

#[derive(Clone, Copy, Default)]
pub(crate) struct SearchScope<'a> {
    pub namespace: &'a str,
    pub history_sources: &'a [String],
    pub all_history_sources: bool,
    pub linked_scope: Option<&'a str>,
    pub collections: &'a [String],
    pub sessions: &'a [SessionSource],
}

impl<'a> SearchScope<'a> {
    pub(crate) fn local(namespace: &'a str) -> Self {
        Self {
            namespace,
            ..Self::default()
        }
    }

    fn extended(self) -> bool {
        self.all_history_sources
            || !self.history_sources.is_empty()
            || !self.collections.is_empty()
            || !self.sessions.is_empty()
    }

    fn collections_json(self) -> Result<Option<String>> {
        Ok((!self.collections.is_empty())
            .then(|| serde_json::to_string(self.collections))
            .transpose()?)
    }

    fn sessions_json(self) -> Result<Option<String>> {
        Ok((!self.sessions.is_empty())
            .then(|| serde_json::to_string(self.sessions))
            .transpose()?)
    }

    fn sources_json(&self) -> Result<Option<String>> {
        Ok(
            (!self.all_history_sources && !self.history_sources.is_empty())
                .then(|| serde_json::to_string(self.history_sources))
                .transpose()?,
        )
    }
}

const IMPORTED_KEY_PATTERN: &str = "livingmemory/*/?*";

// Discovery, expansion and direct reads use the same union. A collection is
// independent of legacy per-speaker links. Live reads require the physical
// tuple AND its archive row. Strip the 8-byte NUL prefix as a BLOB, never TEXT.
const SELECTED_HISTORY: &str = "((namespace = :base
    AND logical_key GLOB :pattern AND instr(substr(logical_key, length('livingmemory/') + 1), '/') > 1
    AND (((:all_sources OR :sources IS NOT NULL)
    AND (:linked IS NULL OR EXISTS (SELECT 1 FROM history_scope_links link
        WHERE link.scope_key = :linked AND link.memory_id = memories.id AND link.memory_revision = memories.revision))
    AND (:all_sources OR EXISTS (SELECT 1 FROM json_each(:sources) source
        WHERE instr(logical_key, 'livingmemory/' || source.value || '/') = 1)))
    OR (:collections IS NOT NULL AND EXISTS (SELECT 1 FROM history_collections c
        WHERE c.memory_id=memories.id AND c.memory_revision=memories.revision
          AND (c.expires_at IS NULL OR c.expires_at>unixepoch('subsec'))
          AND c.collection IN (SELECT value FROM json_each(:collections))))))
    OR (:sessions IS NOT NULL AND namespace<>:base AND kind='summary' AND EXISTS (
        SELECT 1 FROM memory_batches b CROSS JOIN json_each(:sessions) s
        WHERE b.memory_id=memories.id AND b.namespace=memories.namespace
          AND (b.profile_adapter IS NULL OR b.profile_adapter=s.value->>'$.adapter')
          AND substr(CAST(b.namespace AS BLOB),1,8)=CAST(char(0)||'engram:' AS BLOB)
          AND CASE WHEN json_valid(CAST(substr(CAST(b.namespace AS BLOB),9) AS TEXT)) THEN
            json_extract(CAST(substr(CAST(b.namespace AS BLOB),9) AS TEXT),'$[0]')=:base
            AND json_extract(CAST(substr(CAST(b.namespace AS BLOB),9) AS TEXT),'$[1]')=s.value->>'$.adapter'
            AND instr(json_extract(CAST(substr(CAST(b.namespace AS BLOB),9) AS TEXT),'$[2]'),s.value->>'$.conversation_prefix')=1
            AND (s.value->>'$.sender' IS NULL OR (b.multi_author=0 AND
                json_extract(CAST(substr(CAST(b.namespace AS BLOB),9) AS TEXT),'$[4]')=s.value->>'$.sender'))
          END)))";

pub(crate) fn valid_history_source(name: &str) -> bool {
    !name.is_empty() && !name.contains('/') && !name.chars().any(char::is_control)
}

#[derive(Serialize)]
pub struct SearchResult {
    pub hits: Vec<Hit>,
    pub used_chars: usize,
    pub budget_truncated: bool,
    /// 向量路由是否参与本次排序。
    pub vector_used: bool,
    /// 精排是否成功改写候选顺序。
    pub reranked: bool,
    /// 降级原因（如 "embedding_unavailable"）；未降级时不返回。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub degraded: Option<String>,
}

#[derive(Serialize)]
pub struct SourceSearchResult {
    pub hits: Vec<SourceHit>,
    pub used_chars: usize,
}

#[derive(Serialize)]
pub struct SourceHit {
    pub(crate) memory_id: i64,
    source_seq: i64,
    batch_id: String,
    message_id: String,
    role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    occurred_at: Option<i64>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    matched_terms: MatchedTerms,
    snippet: String,
}

#[derive(Serialize)]
pub struct VersionPage {
    pub items: Vec<MemoryVersion>,
    pub next_before_id: Option<i64>,
}

#[derive(Serialize)]
pub struct MemoryVersion {
    id: i64,
    pub(crate) memory_id: i64,
    content: String,
    kind: String,
    importance: f64,
    when_to_read: Option<String>,
    recorded_at: i64,
    revision: i64,
}

#[derive(Serialize)]
pub struct RelatedPage {
    pub items: Vec<RelatedMemory>,
}

#[derive(Serialize)]
pub struct RelatedMemory {
    pub(crate) id: i64,
    content: String,
    kind: String,
    weight: f64,
    manual: bool,
}

#[derive(Serialize)]
pub struct Batch {
    pub memory: Memory,
    pub sources: i64,
    pub batch_id: String,
}

/// 一页批次：条目、当前页码（从 1 起）、每页条数与总条数。
#[derive(Serialize)]
pub struct BatchPage {
    pub items: Vec<Batch>,
    pub page: usize,
    pub page_size: usize,
    pub total: i64,
}

/// 星云图节点：一条记忆在二维平面上的投影。
#[derive(Serialize)]
pub struct NebulaNode {
    pub id: i64,
    pub kind: String,
    /// 展示标签：正文首行截断。
    pub label: String,
    pub x: f64,
    pub y: f64,
    /// 节点权重，决定点的大小（重要度 × 强化次数）。
    pub weight: f64,
    /// 关联条数，决定点的亮度。
    pub degree: i64,
    pub mem_type: String,
    /// 关联记忆的创建时间（unix 秒），用于时间轴着色。
    pub created_at: i64,
}

/// 星云图边：两条记忆之间的关联。
#[derive(Serialize)]
pub struct NebulaEdge {
    pub from: i64,
    pub to: i64,
    pub weight: f64,
    pub manual: bool,
}

#[derive(Serialize)]
pub struct NebulaGraph {
    pub nodes: Vec<NebulaNode>,
    pub edges: Vec<NebulaEdge>,
    /// 向量投影所用模型；为空表示布局为确定性伪随机（无向量）。
    pub model: String,
    /// 图中包含的记忆类型。
    pub kinds: Vec<String>,
    /// 图中包含的命名空间数量（基础命名空间 + 会话作用域）。
    pub namespaces: i64,
}

#[derive(Default, Serialize)]
pub struct BatchRemoval {
    pub deleted: bool,
    pub memory_id: Option<i64>,
    pub summary_deleted: bool,
}

/// A base namespace cannot contain NUL. Only derived conversation keys use this prefix.
pub(crate) const CONVERSATION_PREFIX: &str = "\0engram:";

pub(crate) fn conversation_namespace(
    base: &str,
    adapter: &str,
    conversation: Option<&str>,
    persona: &str,
    sender: Option<&str>,
) -> String {
    let identity = serde_json::json!([base, adapter, conversation, persona, sender]);
    format!("{CONVERSATION_PREFIX}{identity}")
}

/// The comma after the quoted base pins the first element. Compare BLOBs to include the NUL.
fn namespace_bounds(namespace: &str) -> Result<(Vec<u8>, Vec<u8>)> {
    let base = serde_json::to_string(namespace)?;
    let low = format!("{CONVERSATION_PREFIX}[{base},").into_bytes();
    let mut high = low.clone();
    *high.last_mut().expect("nonempty") += 1;
    Ok((low, high))
}

/// 基础命名空间本身（?1）与它名下全部作用域（?2..?3）的并集。
const ALL_SCOPES: &str =
    "(namespace = ?1 OR (CAST(namespace AS BLOB) >= ?2 AND CAST(namespace AS BLOB) < ?3))";

#[derive(Serialize)]
pub struct Stats {
    pub namespace: String,
    pub memories: i64,
    pub characters: i64,
    pub facts: i64,
    pub summaries: i64,
    pub messages: i64,
    pub batches: i64,
}

#[derive(Deserialize, Serialize)]
pub struct SourceMessage {
    pub id: String,
    pub role: String,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub occurred_at: Option<i64>,
}

#[derive(Serialize)]
pub struct Evidence {
    pub id: i64,
    pub messages: Vec<EvidenceMessage>,
    pub next_after: Option<i64>,
}

#[derive(Serialize)]
pub struct EvidenceMessage {
    pub batch_id: String,
    #[serde(flatten)]
    pub source: SourceMessage,
}

use crate::settings::Settings;

pub struct Store {
    db: Connection,
    namespace: String,
    settings: Settings,
    /// 可注入的向量化提供者；未配置时向量路由不可用。
    embedder: Option<Arc<dyn EmbeddingProvider>>,
    /// 可注入的精排提供者；未配置时跳过精排。
    reranker: Option<Arc<dyn RerankProvider>>,
    vectors: Arc<vector::Runtime>,
    vector_jobs: Option<RefCell<Vec<VectorJob>>>,
}

impl Store {
    /// Open a store with default settings.
    #[cfg(test)]
    pub fn open(path: &Path, namespace: String) -> Result<Self> {
        Self::open_with(path, namespace, Settings::default())
    }

    pub fn open_with(path: &Path, namespace: String, settings: Settings) -> Result<Self> {
        ensure!(
            (1..=128).contains(&namespace.chars().count())
                && namespace.trim() == namespace
                && !namespace.chars().any(char::is_control),
            "namespace must contain 1–128 characters with no surrounding whitespace or control characters"
        );
        let mut store = Self::from_connection(Connection::open(path)?, namespace, settings)?;
        store.db.pragma_update(None, "journal_mode", "WAL")?;
        crate::database::initialize(&mut store.db)?;
        Ok(store)
    }

    /// 文件库通过独立只读连接读取 WAL，各连接共享向量缓存。内存库和临时库使用原连接。
    pub(crate) fn open_report_reader(&self) -> Result<Option<Self>> {
        let Some(path) = self.db.path().filter(|p| !p.is_empty()) else {
            return Ok(None);
        };
        let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let mut reader = Self::from_connection(db, self.namespace.clone(), self.settings.clone())?;
        reader.vectors = self.vectors.clone();
        reader.set_providers(self.embedder.clone(), self.reranker.clone());
        Ok(Some(reader))
    }

    fn from_connection(db: Connection, namespace: String, settings: Settings) -> Result<Self> {
        db.busy_timeout(Duration::from_secs(5))?;
        // 大库的随机读可复用系统文件页。只限制映射的地址范围，物理页由系统按需调入和回收。
        #[cfg(target_pointer_width = "64")]
        db.pragma_update(None, "mmap_size", 256 * 1024 * 1024)?;
        Ok(Self {
            db,
            namespace,
            settings,
            embedder: None,
            reranker: None,
            vectors: Arc::default(),
            vector_jobs: None,
        })
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    pub fn apply_settings(&mut self, settings: Settings) {
        if self.settings.vector != settings.vector {
            self.embedder = crate::embedding_provider(&settings.vector);
            if self.vector_jobs.is_some() {
                self.vectors.clear();
            }
        }
        if self.settings.rerank != settings.rerank {
            self.reranker = crate::rerank_provider(&settings.rerank);
        }
        self.settings = settings;
    }

    /// 装配向量化/精排提供者；`main` 按配置调用，单测注入确定性假实现。
    pub fn set_providers(
        &mut self,
        embedder: Option<Arc<dyn EmbeddingProvider>>,
        reranker: Option<Arc<dyn RerankProvider>>,
    ) {
        self.embedder = embedder;
        self.reranker = reranker;
    }

    #[cfg(test)]
    pub fn write(&self, content: &str, kind: &str, importance: f64) -> Result<Memory> {
        self.write_with_context(content, kind, importance, None, MemType::Factual)
    }

    pub fn write_with_context(
        &self,
        content: &str,
        kind: &str,
        importance: f64,
        when_to_read: Option<&str>,
        mem_type: MemType,
    ) -> Result<Memory> {
        self.write_with_validity(MemoryInput {
            content,
            kind,
            importance,
            when_to_read,
            validity: Validity::default(),
            mem_type,
        })
    }

    pub fn write_with_validity(&self, input: MemoryInput<'_>) -> Result<Memory> {
        self.write_local(input, false)
    }

    pub(crate) fn write_local(&self, input: MemoryInput<'_>, cognition: bool) -> Result<Memory> {
        let tx = Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        let memory = Self::write_in(&tx, &self.namespace, input, None)?;
        self.index_entities(&self.namespace, &memory, false)?;
        if cognition {
            self.capture_trace(&cognition::mcp_owner(self.namespace()), &memory, None)?;
        }
        tx.commit()?;
        Ok(self.vectorize(memory))
    }

    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    pub(crate) fn check_personal_actor(
        &self,
        namespace: &str,
        actor: &actors::Actor,
    ) -> Result<()> {
        if actors::conflicts(&self.db, namespace, actor)? {
            return Err(crate::social::Forbidden.into());
        }
        Ok(())
    }

    pub(crate) fn get_in_scope(
        &self,
        scope: SearchScope<'_>,
        id: i64,
        as_of: Option<Date>,
    ) -> Result<Option<Memory>> {
        let active = self.typed_active_on("memories", ":day", false);
        let mut stmt = self.db.prepare_cached(&format!(
            "SELECT {FIELDS} FROM memories WHERE id=:id AND {active} AND (namespace=:local OR {SELECTED_HISTORY})"
        ))?;
        Ok(stmt.query_row(rusqlite::named_params! {
            ":id": id, ":day": as_of.as_ref().map(Date::as_str), ":local": scope.namespace,
            ":all_sources": scope.all_history_sources, ":sources": scope.sources_json()?, ":base": self.namespace(),
            ":pattern": IMPORTED_KEY_PATTERN, ":linked": scope.linked_scope,
            ":collections":scope.collections_json()?, ":sessions":scope.sessions_json()?,
        }, Memory::from_row).optional()?)
    }

    fn write_in(
        db: &Connection,
        namespace: &str,
        input: MemoryInput<'_>,
        batch_key: Option<&str>,
    ) -> Result<Memory> {
        let MemoryInput {
            content,
            kind,
            importance,
            when_to_read,
            validity,
            mem_type,
        } = input;
        let normalized = normalized_content(content);
        let existing = if validity.specified() && batch_key.is_none() {
            db.query_row(&format!("SELECT {FIELDS} FROM memories WHERE namespace=?1 AND kind=?2 AND normalized=?3 AND logical_key IS NULL"), params![namespace,kind,normalized], Memory::from_row).optional()?
        } else {
            None
        };
        let start = validity.prepare(db, namespace, existing.as_ref())?;
        let terms = tokenize(&normalized, false).join(" ");
        let context_terms = context_index(when_to_read);
        // 强化续命时保留原有 mem_type（被复述不改变记忆类别）。
        let sql = format!(
            "INSERT INTO memories(namespace, kind, content, normalized, terms, importance, when_to_read, context_terms, valid_from, valid_until, supersedes_id,logical_key,mem_type)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(namespace, kind, normalized) WHERE logical_key IS NULL DO UPDATE SET
                revision = revision + (importance < excluded.importance OR
                    (excluded.when_to_read IS NOT NULL AND when_to_read IS NOT excluded.when_to_read)),
                reinforcement = reinforcement + 1,
                last_seen_at = max(last_seen_at, unixepoch()),
                importance = max(importance, excluded.importance),
                when_to_read = coalesce(excluded.when_to_read, when_to_read),
                context_terms = CASE WHEN excluded.when_to_read IS NULL THEN context_terms ELSE excluded.context_terms END
             RETURNING {FIELDS}"
        );
        let memory = db.query_row(
            &sql,
            params![
                namespace,
                kind,
                content,
                normalized,
                terms,
                importance,
                when_to_read,
                context_terms,
                start,
                validity.valid_until.as_ref().map(Date::as_str),
                validity.supersedes_id,
                batch_key,
                mem_type.as_str()
            ],
            Memory::from_row,
        )?;
        Ok(memory)
    }

    #[cfg(test)]
    pub fn remember(
        &self,
        namespace: &str,
        batch_id: &str,
        summary: &str,
        messages: &[SourceMessage],
    ) -> Result<(i64, bool)> {
        self.remember_with_context(
            namespace,
            batch_id,
            summary,
            messages,
            None,
            Validity::default(),
            MemType::Factual,
            None,
        )
        .map(|(id, created, _)| (id, created))
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn remember_with_context(
        &self,
        namespace: &str,
        batch_id: &str,
        summary: &str,
        messages: &[SourceMessage],
        when_to_read: Option<&str>,
        validity: Validity,
        mem_type: MemType,
        actor: Option<&actors::Actor>,
    ) -> Result<(i64, bool, MemType)> {
        self.archive_batch(
            namespace,
            batch_id,
            summary,
            messages,
            when_to_read,
            validity,
            mem_type,
            actor,
            None,
            ProfileArchive::default(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn archive_batch(
        &self,
        namespace: &str,
        batch_id: &str,
        summary: &str,
        messages: &[SourceMessage],
        when_to_read: Option<&str>,
        validity: Validity,
        mem_type: MemType,
        actor: Option<&actors::Actor>,
        origin: Option<&str>,
        profiles: ProfileArchive<'_>,
    ) -> Result<(i64, bool, MemType)> {
        let transaction = Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        if let Some(actor) = actor {
            actors::check_scope(&transaction, namespace, actor)?;
        }
        if let Some((id, raw_type)) = transaction
            .query_row(
                "SELECT batch.memory_id, memories.mem_type FROM memory_batches AS batch
                 JOIN memories ON memories.id = batch.memory_id AND memories.namespace = batch.namespace
                 WHERE batch.namespace = ?1 AND batch.batch_id = ?2",
                params![namespace, batch_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
        {
            let existing: String = raw_type;
            let existing = existing
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid mem_type {existing:?} in database"))?;
            return Ok((id, false, existing));
        }
        // The logical key separates dated summaries with identical text. A fact may
        // already own the preferred key. Replays use the batch ID checked above.
        let batch_key = if validity.specified() {
            let mut key = format!("memory-batch/{batch_id}");
            if transaction
                .prepare_cached("SELECT 1 FROM memories WHERE namespace=?1 AND logical_key=?2")?
                .exists(params![namespace, key])?
            {
                key.push('/');
                key.push_str(&uuid::Uuid::new_v4().simple().to_string());
            }
            Some(key)
        } else {
            None
        };
        let memory = Self::write_in(
            &transaction,
            namespace,
            MemoryInput {
                content: summary,
                kind: "summary",
                importance: 0.5,
                when_to_read,
                validity,
                mem_type,
            },
            batch_key.as_deref(),
        )?;
        let actor_node = actor
            .map(|a| actors::attach(&transaction, namespace, &memory, a))
            .transpose()?;
        self.index_entities(namespace, &memory, actor.is_some() || profiles.multi_author)?;
        transaction.execute(
            "INSERT INTO memory_batches(namespace,batch_id,memory_id,origin,profile_adapter,multi_author,profile_sample)
             VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![namespace, batch_id, memory.id, origin, profiles.adapter, profiles.multi_author, profiles.sample],
        )?;
        {
            let mut insert = transaction.prepare(
                "INSERT INTO memory_sources(namespace,batch_id,message_id,role,content,occurred_at,actor_node_id)
                 VALUES (?1,?2,?3,?4,?5,?6,CASE WHEN ?4='user' THEN ?7 END)",
            )?;
            let mut index = transaction
                .prepare("INSERT INTO memory_source_fts(rowid, terms) VALUES (?1, ?2)")?;
            for message in messages {
                insert.execute(params![
                    namespace,
                    batch_id,
                    message.id,
                    message.role,
                    message.content,
                    message.occurred_at,
                    actor_node
                ])?;
                let seq = transaction.last_insert_rowid();
                if profiles.cognition
                    && !profiles.multi_author
                    && message.role == "user"
                    && let (Some(owner), Some(_)) = (origin, actor_node)
                {
                    self.capture_trace(owner, &memory, Some((seq, message)))?;
                }
                if profiles.multi_author
                    && message.role == "user"
                    && let Some((scene, authors)) = profiles.authors
                    && let Some(author) = authors.get(&message.id)
                {
                    transaction
                        .prepare_cached(
                            "INSERT INTO profile_authors(seq,base,provider,account,scene,revision)
                         VALUES(?1,?2,?3,?4,?5,?6)",
                        )?
                        .execute(params![
                            seq,
                            self.namespace(),
                            author.provider,
                            author.account,
                            scene,
                            memory.revision
                        ])?;
                }
                index.execute(params![seq, context_index(Some(&message.content))])?;
            }
        }
        // profile_sample is a historical adapter hint. Any newly archived
        // utterance with verifiable authorship can change a profile.
        if messages.iter().any(|m| m.role == "user") {
            if !profiles.multi_author {
                self.wake_binding(namespace)?;
            }
            if let Some(a) = actor {
                self.wake_speaker(a)?;
            }
            if let Some((_, authors)) = profiles.authors {
                let mut seen = HashSet::new();
                for a in authors.values() {
                    if seen.insert((&a.provider, &a.account)) {
                        self.wake_speaker(a)?;
                    }
                }
            }
        }
        transaction.commit()?;
        let memory = self.vectorize(memory);
        Ok((memory.id, true, memory.mem_type))
    }

    pub fn forget_batch(&self, namespace: &str, batch_id: &str) -> Result<BatchRemoval> {
        self.remove_batch(namespace, batch_id, None)
    }

    fn remove_batch(
        &self,
        namespace: &str,
        batch_id: &str,
        expected_memory: Option<i64>,
    ) -> Result<BatchRemoval> {
        let tx = Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        let memory_id: Option<i64> = tx
            .query_row(
                "DELETE FROM memory_batches WHERE namespace = ?1 AND batch_id = ?2
             AND (?3 IS NULL OR memory_id = ?3) RETURNING memory_id",
                params![namespace, batch_id, expected_memory],
                |row| row.get(0),
            )
            .optional()?;
        let Some(id) = memory_id else {
            return Ok(BatchRemoval::default());
        };
        let summary_deleted = tx.execute(
            "DELETE FROM memories WHERE id = ?1 AND namespace = ?2 AND kind = 'summary'
             AND NOT EXISTS (SELECT 1 FROM memory_batches WHERE memory_id = ?1)",
            params![id, namespace],
        )? == 1;
        if !summary_deleted {
            tx.execute(
                "UPDATE memories SET reinforcement = max(1, reinforcement - 1)
                        WHERE id = ?1 AND namespace = ?2",
                params![id, namespace],
            )?;
        }
        tx.commit()?;
        Ok(BatchRemoval {
            deleted: true,
            memory_id,
            summary_deleted,
        })
    }

    pub fn search_sources(
        &self,
        namespace: &str,
        id: Option<i64>,
        query: &SearchQuery<'_>,
        limit: usize,
        max_chars: usize,
    ) -> Result<SourceSearchResult> {
        let terms = &query.terms;
        let options = query.options;
        let mut result = SourceSearchResult {
            hits: Vec::new(),
            used_chars: 0,
        };
        if terms.is_empty() {
            return Ok(result);
        }
        let (expression, required) = query.text_filter()?;
        let active = self.typed_active_on("memories", "?5", options.include_expired);
        let mut statement = self.db.prepare_cached(&format!(
            "SELECT batch.memory_id, source.seq, source.batch_id, source.message_id,
                    source.role, source.content, source.occurred_at
             FROM memory_source_fts
             JOIN memory_sources AS source ON source.seq = memory_source_fts.rowid
             JOIN memory_batches AS batch USING (namespace,batch_id)
             JOIN memories ON memories.id = batch.memory_id AND memories.namespace = batch.namespace
             WHERE memory_source_fts MATCH ?1 AND source.namespace = ?2
                   AND (?3 IS NULL OR batch.memory_id = ?3)
                   AND (?7 IS NULL OR memories.mem_type = ?7)
                   AND {active} AND (?6 IS NULL OR NOT EXISTS (
                      SELECT 1 FROM json_each(?6) term WHERE instr(' ' || memory_source_fts.terms || ' ', ' ' || term.value || ' ') = 0))
             ORDER BY bm25(memory_source_fts), source.seq DESC LIMIT ?4",
        ))?;
        let mut rows = statement.query(params![
            expression,
            namespace,
            id,
            limit as i64,
            options.as_of.as_ref().map(Date::as_str),
            required,
            query.mem_type.map(MemType::as_str)
        ])?;
        while result.used_chars < max_chars {
            let Some(row) = rows.next()? else { break };
            let hit = source_hit(row, terms, max_chars - result.used_chars, options.strict)?;
            result.used_chars += hit.snippet.chars().count();
            result.hits.push(hit);
        }
        Ok(result)
    }

    pub fn evidence_source(
        &self,
        namespace: &str,
        id: i64,
        seq: i64,
        as_of: Option<Date>,
    ) -> Result<Option<Evidence>> {
        let message = self
            .db
            .query_row(
                &format!("SELECT source.seq, source.batch_id, source.message_id, source.role, source.content, source.occurred_at
             FROM memory_batches AS batch JOIN memory_sources AS source USING (namespace,batch_id)
             JOIN memories m ON m.id=batch.memory_id AND m.namespace=batch.namespace
             WHERE batch.memory_id = ?1 AND batch.namespace = ?2 AND source.seq = ?3 AND {}", self.typed_active_on("m","?4",false)),
                params![id, namespace, seq, as_of.as_ref().map(Date::as_str)],
                evidence_message,
            )
            .optional()?;
        Ok(message.map(|message| Evidence {
            id,
            messages: vec![message],
            next_after: None,
        }))
    }

    pub fn evidence(
        &self,
        namespace: &str,
        id: i64,
        after: i64,
        as_of: Option<Date>,
    ) -> Result<Option<Evidence>> {
        let page_size = self.settings.conversation.evidence_page_size as usize;
        let date = as_of.as_ref().map(Date::as_str);
        let mut statement = self.db.prepare(&format!(
            "SELECT source.seq, source.batch_id, source.message_id, source.role, source.content, source.occurred_at
             FROM memory_batches AS batch JOIN memory_sources AS source USING (namespace,batch_id)
             JOIN memories m ON m.id=batch.memory_id AND m.namespace=batch.namespace
             WHERE batch.memory_id = ?1 AND batch.namespace = ?2 AND source.seq > ?3 AND {}
             ORDER BY source.seq LIMIT ?4",
            self.typed_active_on("m", "?5", false)
        ))?;
        let mut rows =
            statement.query(params![id, namespace, after, (page_size + 1) as i64, date])?;
        let mut messages = Vec::new();
        let mut last_seq = 0;
        while let Some(row) = rows.next()? {
            if messages.len() == page_size {
                return Ok(Some(Evidence {
                    id,
                    messages,
                    next_after: Some(last_seq),
                }));
            }
            last_seq = row.get(0)?;
            messages.push(evidence_message(row)?);
        }
        if messages.is_empty() && !self.db.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM memory_batches b JOIN memories m ON m.id=b.memory_id AND m.namespace=b.namespace WHERE b.memory_id = ?1 AND b.namespace = ?2 AND {})",self.typed_active_on("m","?3",false)),
            params![id, namespace, date],
            |row| row.get::<_, bool>(0),
        )? {
            return Ok(None);
        }
        Ok(Some(Evidence {
            id,
            messages,
            next_after: None,
        }))
    }

    pub fn get(&self, id: i64) -> Result<Option<Memory>> {
        self.get_in(&self.namespace, id, None)
    }

    pub fn get_in(&self, namespace: &str, id: i64, kind: Option<&str>) -> Result<Option<Memory>> {
        let sql = format!(
            "SELECT {FIELDS} FROM memories WHERE namespace = ?1 AND id = ?2 AND (?3 IS NULL OR kind = ?3)"
        );
        Ok(self
            .db
            .query_row(&sql, params![namespace, id, kind], Memory::from_row)
            .optional()?)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn list(&self, limit: usize, before_id: Option<i64>, kind: Option<&str>) -> Result<Page> {
        self.list_filtered(limit, before_id, kind, None, false, false)
    }

    /// 生命周期启用时返回类型化有效期谓词，否则回退 v6 全局行为。
    fn typed_active_on(&self, alias: &str, parameter: &str, include_expired: bool) -> String {
        if self.settings.lifecycle.enabled {
            typed_active(
                alias,
                parameter,
                self.settings.lifecycle.planned_grace_days(),
                include_expired,
            )
        } else {
            active_on(alias, parameter)
        }
    }

    /// 生命周期启用时返回 Planned 过期排除谓词，否则不排除任何行。
    fn hide_expired_planned(&self, alias: &str, parameter: &str, include_expired: bool) -> String {
        if self.settings.lifecycle.enabled && !include_expired {
            format!(
                "NOT ({})",
                planned_expired(
                    alias,
                    parameter,
                    self.settings.lifecycle.planned_grace_days()
                )
            )
        } else {
            "TRUE".to_string()
        }
    }

    pub fn list_page(
        &self,
        page: usize,
        page_size: usize,
        kind: Option<&str>,
        include_expired: bool,
    ) -> Result<MemoryPage> {
        let offset = page_offset(page, page_size)?;
        // 独立读连接上，总数和本页内容必须取自同一快照。
        let _snapshot = self.db.unchecked_transaction()?;
        let visible = self.hide_expired_planned("memories", "NULL", include_expired);
        let filter = format!(
            "FROM memories WHERE namespace = ?1 AND (?2 IS NULL OR kind = ?2) AND ({visible})"
        );
        let total = self.db.query_row(
            &format!("SELECT count(*) {filter}"),
            params![self.namespace, kind],
            |row| row.get(0),
        )?;
        let mut stmt = self.db.prepare(&format!(
            "SELECT {FIELDS} {filter} ORDER BY id DESC LIMIT ?3 OFFSET ?4"
        ))?;
        let memories = stmt
            .query_map(
                params![self.namespace, kind, page_size as i64, offset],
                Memory::from_row,
            )?
            .collect::<rusqlite::Result<_>>()?;
        Ok(MemoryPage {
            memories,
            page,
            page_size,
            total,
        })
    }

    pub fn list_filtered(
        &self,
        limit: usize,
        before_id: Option<i64>,
        kind: Option<&str>,
        as_of: Option<Date>,
        active_only: bool,
        include_expired: bool,
    ) -> Result<Page> {
        let active = self.typed_active_on("memories", "?6", include_expired);
        let hide_expired = self.hide_expired_planned("memories", "?6", include_expired);
        let sql = format!(
            "SELECT {FIELDS} FROM memories
             WHERE namespace = ?1 AND (?2 IS NULL OR id < ?2) AND (?3 IS NULL OR kind = ?3)
             AND (NOT ?5 OR ({active})) AND ({hide_expired}) ORDER BY id DESC LIMIT ?4",
        );
        let mut stmt = self
            .db
            .prepare(&sql)
            .map_err(|error| anyhow::anyhow!("lexical prepare: {error}"))?;
        let mut memories = stmt
            .query_map(
                params![
                    self.namespace,
                    before_id,
                    kind,
                    limit as i64 + 1,
                    active_only,
                    as_of.as_ref().map(Date::as_str)
                ],
                Memory::from_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let has_more = memories.len() > limit;
        memories.truncate(limit);
        let next_before_id = memories.last().filter(|_| has_more).map(|memory| memory.id);
        Ok(Page {
            memories,
            next_before_id,
        })
    }

    /// 取某命名空间里最近活跃的记忆，不依赖查询词：画像、状态卡这类读取用它。
    ///
    /// 与 [`Self::list_filtered`] 的区别是这里按 `last_seen_at` 排序，而不是写入顺序：
    /// 「最近提到的事」比「最近新写的事」更贴近回忆的语义。
    pub(crate) fn list_recent_in(
        &self,
        scope: SearchScope<'_>,
        limit: usize,
        kind: Option<&str>,
        mem_type: Option<MemType>,
    ) -> Result<Vec<Memory>> {
        let active = self.typed_active_on("memories", "NULL", false);
        let hide_expired = self.hide_expired_planned("memories", "NULL", false);
        let mem_type = mem_type.map(|value| value.as_str());
        let mut selection = "namespace = :local".to_owned();
        if scope.extended() {
            selection.push_str(" OR ");
            selection.push_str(SELECTED_HISTORY);
        }
        let sql = format!(
            "SELECT {FIELDS} FROM memories
             WHERE ({selection}) AND (:kind IS NULL OR kind = :kind) AND (:type IS NULL OR mem_type = :type)
             AND ({active}) AND ({hide_expired})
             ORDER BY last_seen_at DESC, id DESC LIMIT :limit",
        );
        let mut stmt = self.db.prepare_cached(&sql)?;
        let sources = scope.sources_json()?;
        let collections = scope.collections_json()?;
        let sessions = scope.sessions_json()?;
        let limit = limit as i64;
        let base = self.namespace();
        let mut bindings: Vec<(&str, &dyn rusqlite::ToSql)> = vec![
            (":local", &scope.namespace),
            (":kind", &kind),
            (":type", &mem_type),
            (":limit", &limit),
        ];
        if scope.extended() {
            bindings.extend_from_slice(rusqlite::named_params! {
                ":base":base, ":all_sources":scope.all_history_sources, ":sources":sources,
                ":pattern":IMPORTED_KEY_PATTERN, ":linked":scope.linked_scope, ":collections":collections, ":sessions":sessions,
            });
        }
        Ok(stmt
            .query_map(bindings.as_slice(), Memory::from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn delete(&self, id: i64) -> Result<bool> {
        self.delete_in(&self.namespace, id)
    }

    pub fn delete_in(&self, namespace: &str, id: i64) -> Result<bool> {
        // 外键级联删除向量，vector_remove 在同一事务中同步索引变更。
        let deleted = self.db.execute(
            "DELETE FROM memories WHERE namespace = ?1 AND id = ?2",
            params![namespace, id],
        )? == 1;
        Ok(deleted)
    }

    #[cfg(test)]
    pub fn update(&self, id: i64, content: &str) -> Result<Option<Memory>> {
        self.update_with_context(id, content, None, None)
    }

    pub fn update_with_context(
        &self,
        id: i64,
        content: &str,
        when_to_read: Option<Option<&str>>,
        mem_type: Option<MemType>,
    ) -> Result<Option<Memory>> {
        let tx = Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        let memory = self.update_content(id, content, when_to_read, mem_type)?;
        tx.commit()?;
        Ok(memory.map(|memory| self.vectorize(memory)))
    }

    /// 更新正文与索引，不做向量化；由最外层入口在事务提交后统一向量化。
    pub(crate) fn update_content(
        &self,
        id: i64,
        content: &str,
        when_to_read: Option<Option<&str>>,
        mem_type: Option<MemType>,
    ) -> Result<Option<Memory>> {
        let normalized = normalized_content(content);
        let terms = tokenize(&normalized, false).join(" ");
        let context = when_to_read.flatten();
        let sql = format!(
            "UPDATE memories SET content = ?3, normalized = ?4, terms = ?5,
                    revision = revision + (content IS NOT ?3 OR (?6 AND when_to_read IS NOT ?7)
                        OR (?9 IS NOT NULL AND mem_type IS NOT ?9)),
                    when_to_read = CASE WHEN ?6 THEN ?7 ELSE when_to_read END,
                    context_terms = CASE WHEN ?6 THEN ?8 ELSE context_terms END,
                    mem_type = coalesce(?9, mem_type)
             WHERE namespace = ?1 AND id = ?2 AND NOT EXISTS (
                 SELECT 1 FROM memories AS other
                 WHERE other.namespace = memories.namespace AND other.kind = memories.kind
                    AND other.logical_key IS NULL AND memories.logical_key IS NULL
                    AND other.id <> memories.id AND other.normalized = ?4)
             RETURNING {FIELDS}"
        );
        let memory = self
            .db
            .query_row(
                &sql,
                params![
                    self.namespace,
                    id,
                    content,
                    normalized,
                    terms,
                    when_to_read.is_some(),
                    context,
                    context_index(context),
                    mem_type.map(MemType::as_str)
                ],
                Memory::from_row,
            )
            .optional()?;
        if let Some(value) = &memory {
            self.index_entities(&self.namespace, value, false)?;
        }
        Ok(memory)
    }

    pub fn list_versions(
        &self,
        id: i64,
        limit: usize,
        before_id: Option<i64>,
    ) -> Result<Option<VersionPage>> {
        if !self.contains(id)? {
            return Ok(None);
        }
        let mut statement = self.db.prepare(
            "SELECT version.id, memory_id, version.content, version.kind, version.importance,
                    version.when_to_read, recorded_at, version.revision
             FROM memory_versions AS version JOIN memories ON memories.id = version.memory_id
             WHERE memory_id = ?1 AND namespace = ?2 AND (?3 IS NULL OR version.id < ?3)
             ORDER BY version.id DESC LIMIT ?4",
        )?;
        let mut items = statement
            .query_map(
                params![id, self.namespace, before_id, limit as i64 + 1],
                |row| {
                    Ok(MemoryVersion {
                        id: row.get(0)?,
                        memory_id: row.get(1)?,
                        content: row.get(2)?,
                        kind: row.get(3)?,
                        importance: row.get(4)?,
                        when_to_read: row.get(5)?,
                        recorded_at: row.get(6)?,
                        revision: row.get(7)?,
                    })
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let has_more = items.len() > limit;
        items.truncate(limit);
        let next_before_id = items.last().filter(|_| has_more).map(|item| item.id);
        Ok(Some(VersionPage {
            items,
            next_before_id,
        }))
    }

    pub fn restore_version(&self, id: i64, version_id: i64) -> Result<Option<Memory>> {
        let transaction = Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        let result = self.restore_in(id, version_id)?;
        transaction.commit()?;
        Ok(result.ok().map(|memory| self.vectorize(memory)))
    }

    fn restore_in(&self, id: i64, version_id: i64) -> keyed::MutationResult {
        let version = self
            .db
            .query_row(
                "SELECT version.content, version.kind, version.importance, version.when_to_read
             FROM memory_versions AS version JOIN memories ON memories.id = version.memory_id
             WHERE version.id = ?1 AND memory_id = ?2 AND namespace = ?3",
                params![version_id, id, self.namespace],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, f64>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                },
            )
            .optional()?;
        let Some((content, kind, importance, context)) = version else {
            return Ok(Err(MutationError::NotFound));
        };
        let normalized = normalized_content(&content);
        let terms = tokenize(&normalized, false).join(" ");
        let sql = format!(
            "UPDATE memories SET content = ?3, normalized = ?4, terms = ?5, kind = ?6,
                    importance = ?7, when_to_read = ?8, context_terms = ?9,
                    revision = revision + (content IS NOT ?3 OR kind IS NOT ?6 OR importance IS NOT ?7 OR when_to_read IS NOT ?8)
             WHERE namespace = ?1 AND id = ?2 AND NOT EXISTS (
                 SELECT 1 FROM memories AS other
                  WHERE other.namespace = ?1 AND other.id <> ?2 AND other.kind = ?6 AND other.normalized = ?4
                        AND other.logical_key IS NULL AND memories.logical_key IS NULL)
             RETURNING {FIELDS}"
        );
        let memory = self
            .db
            .query_row(
                &sql,
                params![
                    self.namespace,
                    id,
                    content,
                    normalized,
                    terms,
                    kind,
                    importance,
                    context,
                    context_index(context.as_deref())
                ],
                Memory::from_row,
            )
            .optional()?;
        if let Some(value) = &memory {
            self.index_entities(&self.namespace, value, false)?;
        }
        Ok(memory.ok_or(MutationError::ContentConflict))
    }

    fn contains(&self, id: i64) -> Result<bool> {
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM memories WHERE namespace = ?1 AND id = ?2)",
            params![self.namespace, id],
            |row| row.get(0),
        )?)
    }

    pub fn related(&self, id: i64, limit: usize) -> Result<Option<RelatedPage>> {
        self.related_on(id, limit, None)
    }

    pub fn related_on(
        &self,
        id: i64,
        limit: usize,
        as_of: Option<Date>,
    ) -> Result<Option<RelatedPage>> {
        if self
            .get_on(&self.namespace, Some(id), None, None, as_of)?
            .is_none()
        {
            return Ok(None);
        }
        let mut statement = self.db.prepare(
            &format!("SELECT target.id, target.content, target.kind, link.weight, link.manual FROM memory_relations AS link
             JOIN memories AS source ON source.id = link.from_id
             JOIN memories AS target ON target.id = link.to_id AND target.namespace = source.namespace
             WHERE source.id = ?1 AND source.namespace = ?2 AND {} AND {}
             ORDER BY link.manual DESC, link.weight DESC, target.id ASC LIMIT ?3",active_on("source","?4"),active_on("target","?4")),
        )?;
        let items = statement
            .query_map(
                params![
                    id,
                    self.namespace,
                    limit as i64,
                    as_of.as_ref().map(Date::as_str)
                ],
                |row| {
                    Ok(RelatedMemory {
                        id: row.get(0)?,
                        content: row.get(1)?,
                        kind: row.get(2)?,
                        weight: row.get(3)?,
                        manual: row.get(4)?,
                    })
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(Some(RelatedPage { items }))
    }

    pub fn set_related(&self, id: i64, target_id: i64, manual: bool) -> Result<bool> {
        let transaction = Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        if id == target_id || !self.contains(id)? || !self.contains(target_id)? {
            return Ok(false);
        }
        if manual {
            transaction.execute(
                "INSERT INTO memory_relations(from_id, to_id, manual) VALUES (?1, ?2, 1)
                 ON CONFLICT(from_id, to_id) DO UPDATE SET manual = 1",
                params![id, target_id],
            )?;
        } else {
            transaction.execute(
                "DELETE FROM memory_relations WHERE from_id = ?1 AND to_id = ?2 AND weight < 0.05",
                params![id, target_id],
            )?;
            transaction.execute(
                "UPDATE memory_relations SET manual = 0 WHERE from_id = ?1 AND to_id = ?2",
                params![id, target_id],
            )?;
        }
        transaction.commit()?;
        Ok(true)
    }

    pub fn record_read(&self, id: i64, session_id: &str) -> Result<bool> {
        let transaction = Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        if !self.contains(id)? {
            return Ok(false);
        }
        transaction.execute(
            "DELETE FROM memory_reads WHERE read_at < unixepoch() - 1800",
            [],
        )?;
        let recent: Vec<i64> = transaction
            .prepare(
                "SELECT memory_id FROM memory_reads WHERE namespace = ?1 AND session_id = ?2
             GROUP BY memory_id ORDER BY max(id) DESC LIMIT 4",
            )?
            .query_map(params![self.namespace, session_id], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        if recent.first() == Some(&id) {
            // Keep the latest read recent without reinforcing a repeated click.
            transaction.execute(
                "UPDATE memory_reads SET read_at = unixepoch()
                 WHERE id = (SELECT max(id) FROM memory_reads WHERE namespace = ?1 AND session_id = ?2)",
                params![self.namespace, session_id],
            )?;
            transaction.commit()?;
            return Ok(true);
        }
        for (source, relevance) in recent
            .into_iter()
            .filter(|source| *source != id)
            .zip([1.0_f64, 0.5, 0.25])
        {
            transaction.execute(
                "UPDATE memory_relations SET weight = weight * ?2 WHERE from_id = ?1 AND weight > 0",
                params![source, 0.95_f64.powf(relevance)],
            )?;
            transaction.execute(
                "INSERT INTO memory_relations(from_id, to_id, weight) VALUES (?1, ?2, ?3)
                 ON CONFLICT(from_id, to_id) DO UPDATE SET weight = weight + excluded.weight",
                params![source, id, 0.8 * relevance],
            )?;
            transaction.execute(
                "DELETE FROM memory_relations WHERE from_id = ?1 AND manual = 0 AND
                    (weight < 0.05 OR to_id IN (SELECT to_id FROM memory_relations
                        WHERE from_id = ?1 AND manual = 0 ORDER BY weight DESC, to_id ASC LIMIT -1 OFFSET 32))",
                [source],
            )?;
        }
        transaction.execute(
            "DELETE FROM memory_reads WHERE namespace = ?1 AND session_id = ?2 AND memory_id = ?3",
            params![self.namespace, session_id, id],
        )?;
        transaction.execute(
            "INSERT INTO memory_reads(namespace, session_id, memory_id) VALUES (?1, ?2, ?3)",
            params![self.namespace, session_id, id],
        )?;
        transaction.execute(
            "DELETE FROM memory_reads WHERE id IN (SELECT id FROM memory_reads
                WHERE namespace = ?1 AND session_id = ?2 ORDER BY id DESC LIMIT -1 OFFSET 4)",
            params![self.namespace, session_id],
        )?;
        transaction.commit()?;
        Ok(true)
    }

    /// Half-open range of conversation namespaces for this instance.
    fn conversation_bounds(&self) -> Result<(Vec<u8>, Vec<u8>)> {
        namespace_bounds(&self.namespace)
    }

    /// One row per batch, including batches sharing a summary.
    pub fn batches(&self) -> Result<Vec<Batch>> {
        let (low, high) = self.conversation_bounds()?;
        let sql = format!(
            "SELECT {FIELDS}, (
                  SELECT count(*) FROM memory_sources AS source
                   WHERE source.namespace = batch.namespace AND source.batch_id = batch.batch_id), batch.batch_id
             FROM memory_batches AS batch JOIN memories ON memories.id = batch.memory_id
             WHERE CAST(batch.namespace AS BLOB) >= ?1 AND CAST(batch.namespace AS BLOB) < ?2
              ORDER BY memories.id DESC, batch.batch_id"
        );
        let mut statement = self.db.prepare(&sql)?;
        let rows = statement.query_map(params![low, high], |row| {
            Ok(Batch {
                memory: Memory::from_row(row)?,
                sources: row.get(15)?,
                batch_id: row.get(16)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// 按页返回批次；`page` 从 1 起。按 `(memories.id DESC, batch_id)` 的顺序切片，
    /// 与 [`Self::batches`] 的全量顺序一致，便于前端按需翻页。
    pub fn batches_page(
        &self,
        page: usize,
        page_size: usize,
        q: &str,
        memory_id: Option<i64>,
    ) -> Result<BatchPage> {
        let offset = page_offset(page, page_size)?;
        let (low, high) = self.conversation_bounds()?;
        let filter = "FROM memory_batches AS batch JOIN memories ON memories.id = batch.memory_id
              WHERE CAST(batch.namespace AS BLOB) >= ?1 AND CAST(batch.namespace AS BLOB) < ?2
              AND (?4 IS NULL OR batch.memory_id = ?4)
              AND (?3 = '' OR instr(lower(batch.batch_id), lower(?3)) OR instr(lower(memories.content), lower(?3)) OR instr(CAST(memories.id AS TEXT), ?3))";
        let total: i64 = self.db.query_row(
            &format!("SELECT count(*) {filter}"),
            params![low, high, q, memory_id],
            |row| row.get(0),
        )?;
        let sql = format!(
            "SELECT {FIELDS}, (
                  SELECT count(*) FROM memory_sources AS source
                   WHERE source.namespace = batch.namespace AND source.batch_id = batch.batch_id), batch.batch_id
             {filter} ORDER BY memories.id DESC, batch.batch_id LIMIT ?5 OFFSET ?6"
        );
        let mut statement = self.db.prepare(&sql)?;
        let rows = statement.query_map(
            params![low, high, q, memory_id, page_size as i64, offset],
            |row| {
                Ok(Batch {
                    memory: Memory::from_row(row)?,
                    sources: row.get(15)?,
                    batch_id: row.get(16)?,
                })
            },
        )?;
        let items = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(BatchPage {
            items,
            page,
            page_size,
            total,
        })
    }

    pub fn admin_forget_batch(&self, id: i64, batch_id: &str) -> Result<BatchRemoval> {
        let (low, high) = self.conversation_bounds()?;
        let namespace: Option<String> = self
            .db
            .query_row(
                "SELECT namespace FROM memories WHERE id = ?1
             AND CAST(namespace AS BLOB) >= ?2 AND CAST(namespace AS BLOB) < ?3",
                params![id, low, high],
                |row| row.get(0),
            )
            .optional()?;
        match namespace {
            Some(ns) => self.remove_batch(&ns, batch_id, Some(id)),
            None => Ok(BatchRemoval::default()),
        }
    }

    pub fn batch_count(&self, id: i64) -> Result<i64> {
        Ok(self.db.query_row(
            "SELECT count(*) FROM memory_batches WHERE memory_id = ?1 AND namespace = ?2",
            params![id, self.namespace],
            |row| row.get(0),
        )?)
    }

    pub fn admin_delete_summary(&self, id: i64, expected_batches: i64) -> Result<bool> {
        let (low, high) = self.conversation_bounds()?;
        let deleted = self.db.execute(
            "DELETE FROM memories WHERE id = ?1 AND kind = 'summary'
             AND CAST(namespace AS BLOB) >= ?2 AND CAST(namespace AS BLOB) < ?3
             AND (SELECT count(*) FROM memory_batches WHERE memory_id = ?1) = ?4 AND ?4 > 0",
            params![id, low, high, expected_batches],
        )? == 1;
        Ok(deleted)
    }

    /// Retained source messages of one memory in the configured namespace.
    pub fn sources(&self, id: i64, batch_id: Option<&str>) -> Result<Vec<EvidenceMessage>> {
        let (low, high) = self.conversation_bounds()?;
        let mut statement = self.db.prepare(
            "SELECT source.batch_id, source.message_id, source.role, source.content, source.occurred_at
             FROM memory_batches AS batch JOIN memory_sources AS source USING (namespace, batch_id)
             WHERE batch.memory_id = ?1
               AND CAST(batch.namespace AS BLOB) >= ?2 AND CAST(batch.namespace AS BLOB) < ?3
               AND (?4 IS NULL OR batch.batch_id = ?4)
             ORDER BY source.seq",
        )?;
        let rows = statement.query_map(params![id, low, high, batch_id], |row| {
            Ok(EvidenceMessage {
                batch_id: row.get(0)?,
                source: SourceMessage {
                    id: row.get(1)?,
                    role: row.get(2)?,
                    content: row.get(3)?,
                    occurred_at: row.get(4)?,
                },
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn stats(&self) -> Result<Stats> {
        self.stats_in(&self.namespace)
    }

    /// `/engram/stats` 使用指定命名空间统计调用方作用域内的记忆规模。
    pub fn stats_in(&self, namespace: &str) -> Result<Stats> {
        self.stats_for(namespace, "namespace = ?1")
    }

    /// 本实例全部记忆的合计统计，含基础命名空间及其名下的全部机器人作用域。
    pub fn stats_all(&self) -> Result<Stats> {
        self.stats_for(self.namespace(), ALL_SCOPES)
    }

    fn stats_for(&self, namespace: &str, filter: &str) -> Result<Stats> {
        // 一次扫描直接计数，避免 GROUP BY 将所有正文写入临时排序表。
        // 批次始终挂在作用域命名空间下，按前缀区间统计。
        let (low, high) = namespace_bounds(namespace)?;
        let sql = format!(
            "SELECT count(*), coalesce(sum(length(content)), 0),
                    count(*) FILTER (WHERE kind = 'fact'),
                    count(*) FILTER (WHERE kind = 'summary'),
                    count(*) FILTER (WHERE kind = 'message'),
                    (SELECT count(*) FROM memory_batches
                     WHERE CAST(namespace AS BLOB) >= ?2 AND CAST(namespace AS BLOB) < ?3)
             FROM memories WHERE {filter}"
        );
        Ok(self
            .db
            .query_row(&sql, params![namespace, low, high], |row| {
                Ok(Stats {
                    namespace: namespace.to_owned(),
                    memories: row.get(0)?,
                    characters: row.get(1)?,
                    facts: row.get(2)?,
                    summaries: row.get(3)?,
                    messages: row.get(4)?,
                    batches: row.get(5)?,
                })
            })?)
    }

    /// 指定命名空间内按记忆类型分布的条数（五种类型全部出现，缺省为 0）。
    pub fn mem_type_counts_in(&self, namespace: &str) -> Result<Vec<(MemType, i64)>> {
        self.mem_type_totals("namespace = ?1", params![namespace])
    }

    /// 本实例全部 会话作用域内按记忆类型分布的条数。
    pub fn mem_type_counts_all(&self) -> Result<Vec<(MemType, i64)>> {
        let (low, high) = self.conversation_bounds()?;
        self.mem_type_totals(ALL_SCOPES, params![self.namespace, low, high])
    }

    fn mem_type_totals(
        &self,
        filter: &str,
        args: impl rusqlite::Params,
    ) -> Result<Vec<(MemType, i64)>> {
        let sql =
            format!("SELECT mem_type, count(*) FROM memories WHERE {filter} GROUP BY mem_type");
        let mut statement = self.db.prepare(&sql)?;
        let rows = statement.query_map(args, |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut counts = vec![0_i64; MemType::ALL.len()];
        for row in rows {
            let (name, count) = row?;
            if let Some(index) = MemType::ALL
                .iter()
                .position(|kind| kind.as_str() == name.as_str())
            {
                counts[index] = count;
            }
        }
        Ok(MemType::ALL.into_iter().zip(counts).collect())
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn search(
        &self,
        query: &str,
        kind: Option<&str>,
        limit: usize,
        max_chars: usize,
    ) -> Result<SearchResult> {
        self.search_in(&self.namespace, query, kind, limit, max_chars)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn search_in(
        &self,
        namespace: &str,
        query: &str,
        kind: Option<&str>,
        limit: usize,
        max_chars: usize,
    ) -> Result<SearchResult> {
        self.search_in_mode(
            namespace,
            query,
            kind,
            limit,
            max_chars,
            SearchOptions::default(),
        )
    }

    pub fn search_in_mode(
        &self,
        namespace: &str,
        query: &str,
        kind: Option<&str>,
        limit: usize,
        max_chars: usize,
        options: SearchOptions,
    ) -> Result<SearchResult> {
        self.search_in_scope(
            SearchScope::local(namespace),
            &SearchQuery::new(query, options),
            kind,
            limit,
            max_chars,
        )
    }

    pub(crate) fn history_sources(&self) -> Result<Vec<String>> {
        let mut statement = self.db.prepare(
            "WITH imported AS (
                 SELECT substr(logical_key, length('livingmemory/') + 1) AS suffix
                 FROM memories WHERE namespace = ?1 AND logical_key GLOB ?2
             )
             SELECT DISTINCT substr(suffix, 1, instr(suffix, '/') - 1) AS source
             FROM imported ORDER BY source",
        )?;
        let sources = statement
            .query_map(params![self.namespace(), IMPORTED_KEY_PATTERN], |row| {
                row.get::<_, String>(0)
            })?;
        let mut found = Vec::new();
        for source in sources {
            let source = source?;
            if valid_history_source(&source) {
                found.push(source);
            }
        }
        Ok(found)
    }

    pub(crate) fn search_in_scope(
        &self,
        scope: SearchScope<'_>,
        query: &SearchQuery<'_>,
        kind: Option<&str>,
        limit: usize,
        max_chars: usize,
    ) -> Result<SearchResult> {
        let terms = &query.terms;
        let options = query.options;
        let compact = options.compact;
        let mut result = SearchResult {
            hits: Vec::new(),
            used_chars: 0,
            budget_truncated: false,
            vector_used: false,
            reranked: false,
            degraded: None,
        };
        if terms.is_empty() {
            return Ok(result);
        }
        let (expression, required_ids) = query.text_filter()?;
        let active = self.typed_active_on("memories", ":day", options.include_expired);
        let namespace = scope.namespace;
        let historical = scope.extended();
        let weights = &self.settings.vector.route_weights;
        let allow_vectors = options.mode != SearchMode::Fast
            && self.settings.vector.enabled
            && (!historical || query.history_semantic);
        // Network calls must not pin the WAL snapshot. Read links and candidate
        // bodies together only after the query embedding has arrived.
        let use_vector_route = allow_vectors && weights.vector > 0.0;
        if use_vector_route {
            self.prepare_embedding(query);
        }
        // The single FTS + graph statement already has its own SQLite snapshot.
        let snapshot = (use_vector_route && self.db.is_autocommit())
            .then(|| self.db.unchecked_transaction())
            .transpose()?;
        // Both recall routes must check the same memory row and source filter.
        let eligible = format!(
            "{active}
               AND ((namespace = :local AND (:kind IS NULL OR kind = :kind)) OR {SELECTED_HISTORY})
               AND (:kinds IS NULL OR kind IN (SELECT value FROM json_each(:kinds)))
               AND (:mem_type IS NULL OR memories.mem_type = :mem_type)
                   AND (:required IS NULL OR NOT EXISTS (
                       SELECT 1 FROM json_each(:required) identifier
                       WHERE instr(' ' || memories.terms || ' ' || memories.context_terms || ' ',
                                   ' ' || identifier.value || ' ') = 0))"
        );
        let labels = required_ids
            .is_none()
            .then(|| graph::query_labels(query.text))
            .filter(|names| !names.is_empty())
            .map(|names| serde_json::to_string(&names))
            .transpose()?;
        // CROSS JOIN 固定由命中的证据驱动主键查找。否则 SQLite 可能先遍历来源条件
        // 涉及的整个空间，再反查 matches，连没有匹配实体的请求也会扫完整个历史库。
        let sql = format!(
            "WITH lexical AS (
                 SELECT {FIELDS}, memories.terms, memories.context_terms, max(0, unixepoch() - last_seen_at), NULL AS strength, NULL AS labels_matched
                 FROM memory_fts JOIN memories ON memories.id = memory_fts.rowid
                  WHERE memory_fts MATCH :terms AND {eligible}
                  ORDER BY bm25(memory_fts, 1.0, 2.0), memories.id DESC LIMIT :cap
             ), matches AS ({matches}), by_entity AS (
                 SELECT {FIELDS}, NULL, NULL, max(0, unixepoch()-last_seen_at), strength, labels_matched
                 FROM matches CROSS JOIN memories ON memories.id=evidence AND revision=evidence_version AND namespace=space
                  WHERE {eligible} ORDER BY strength DESC, importance DESC, id DESC LIMIT min(:cap,64)
              ) SELECT * FROM lexical UNION ALL SELECT * FROM by_entity",
            matches = graph::ENTITY_MATCHES.replace("{active_name}", &self.typed_active_on("am", ":day", options.include_expired)),
        );
        let mut stmt = self.db.prepare_cached(&sql)?;
        let candidate_limit = i64::from(self.settings.search.candidate_limit);
        let date = options.as_of.as_ref().map(Date::as_str);
        let base = self.namespace();
        let mut rows = stmt.query(rusqlite::named_params! {
            ":terms": expression, ":local": namespace, ":kind": kind, ":cap": candidate_limit,
            ":required": required_ids, ":day": date, ":base": base, ":sources": scope.sources_json()?,
            ":pattern": IMPORTED_KEY_PATTERN, ":all_sources": scope.all_history_sources,
            ":linked": scope.linked_scope, ":labels": labels,
            ":collections":scope.collections_json()?, ":sessions":scope.sessions_json()?,
            ":kinds": query.kinds.map(serde_json::to_string).transpose()?,
            ":mem_type": query.mem_type.map(MemType::as_str),
        })?;
        let mut candidates = Vec::new();
        let mut graph_hits = Vec::new();
        let mut matcher = TermMatcher::new(terms);
        while let Some(row) = rows.next()? {
            let memory = Memory::from_row(row)?;
            let age_seconds: f64 = row.get(17)?;
            if let Some(strength) = row.get::<_, Option<f64>>(18)? {
                graph_hits.push((memory, strength, age_seconds, row.get::<_, i64>(19)?));
                continue;
            }
            let (coverage, matched_field, matched_terms) = matcher.measure(
                row.get_ref(15)?.as_str()?,
                row.get_ref(16)?.as_str()?,
                options.strict,
            );
            // FTS5 can match a diacritic variant absent from the literal term sets.
            // Every row returned by MATCH therefore covers at least one query term.
            let coverage = coverage.max(1);
            candidates.push((
                memory,
                candidates.len(),
                coverage,
                age_seconds,
                matched_field,
                matched_terms,
            ));
        }
        drop(rows);
        drop(stmt);
        candidates
            .sort_by_key(|(_, bm25_rank, coverage, ..)| (std::cmp::Reverse(*coverage), *bm25_rank));
        // A full match makes hits covering half the query or less weak evidence.
        // When every hit is partial, keep the OR search as a recall fallback.
        if candidates.first().is_some_and(|row| row.2 == terms.len()) {
            candidates.retain(|row| row.2 * 2 > terms.len());
        }
        // 只有通过全文候选筛选的记录才有 BM25 和覆盖度排名。
        let lexical_count = candidates.len();
        let mut degraded = None;
        let mut vector_used = false;
        let mut vector_ranks = HashMap::new();
        if use_vector_route {
            match self
                .vector_route(scope, kind, query)
                .map_err(|error| anyhow::anyhow!("vector route: {error}"))?
            {
                vector::VectorRoute::Ranked(mut route) => {
                    vector_used = true;
                    let known: HashSet<_> = candidates.iter().map(|row| row.0.id).collect();
                    // 严格查询和包含编号的查询都只能重排已通过词法约束的候选。
                    if required_ids.is_some() {
                        route.retain(|candidate| known.contains(&candidate.memory.id));
                    }
                    for (rank, candidate) in route.into_iter().enumerate() {
                        vector_ranks.insert(candidate.memory.id, rank);
                        if known.contains(&candidate.memory.id) {
                            continue;
                        }
                        let (coverage, field, matched_terms) =
                            matcher.measure(&candidate.terms, &candidate.context_terms, false);
                        candidates.push((
                            candidate.memory,
                            // No BM25 rank. Only the lexical prefix participates in text scoring.
                            0,
                            coverage,
                            candidate.age_seconds,
                            if coverage == 0 { "vector" } else { field },
                            matched_terms,
                        ));
                    }
                }
                vector::VectorRoute::Unavailable => {
                    degraded = Some("embedding_unavailable".to_string());
                }
            }
        }
        drop(snapshot);
        let (w_relevance, w_importance, w_freshness) = self.settings.search.weights();
        // 先得到相关度分量（0–1），再套用既有最终公式。
        let mut items: Vec<(Memory, f64, usize, f64, &'static str, MatchedTerms)> =
            Vec::with_capacity(candidates.len());
        if allow_vectors && degraded.is_none() {
            let scale = weights.lexical.max(weights.coverage).max(weights.vector);
            let mut max = 0.0_f64;
            for (
                coverage_rank,
                (memory, bm25_rank, coverage, age_seconds, matched_field, matched_terms),
            ) in candidates.into_iter().enumerate()
            {
                let mut rrf = 0.0;
                if coverage_rank < lexical_count {
                    rrf += (weights.lexical / scale) / (60.0 + bm25_rank as f64)
                        + (weights.coverage / scale) / (60.0 + coverage_rank as f64);
                }
                if let Some(rank) = vector_ranks.get(&memory.id) {
                    rrf += (weights.vector / scale) / (60.0 + *rank as f64);
                }
                if rrf == 0.0 {
                    continue;
                }
                max = max.max(rrf);
                items.push((
                    memory,
                    rrf,
                    coverage,
                    age_seconds,
                    matched_field,
                    matched_terms,
                ));
            }
            for (_, relevance, ..) in &mut items {
                *relevance /= max;
            }
        } else {
            for (
                coverage_rank,
                (memory, bm25_rank, coverage, age_seconds, matched_field, matched_terms),
            ) in candidates.into_iter().enumerate()
            {
                let rank_relevance =
                    (1.0 / (60 + bm25_rank) as f64 + 1.0 / (60 + coverage_rank) as f64) * 30.0;
                let relevance = rank_relevance * coverage as f64 / terms.len() as f64;
                items.push((
                    memory,
                    relevance,
                    coverage,
                    age_seconds,
                    matched_field,
                    matched_terms,
                ));
            }
        }
        // Only explicit entity → evidence edges may add results. Never follow a
        // co-occurrence or a vector guess to a second person's memories.
        if !graph_hits.is_empty() {
            let positions: HashMap<_, _> =
                items.iter().enumerate().map(|(i, r)| (r.0.id, i)).collect();
            for (memory, relevance, age, labels) in graph_hits {
                if let Some(&i) = positions.get(&memory.id) {
                    if items[i].2 == 0 || labels > 1 {
                        items[i].1 = items[i].1.max(relevance);
                    }
                    if items[i].2 == 0 {
                        items[i].2 = 1;
                        items[i].4 = "graph";
                    }
                } else {
                    items.push((memory, relevance, 1, age, "graph", MatchedTerms::new()));
                }
            }
        }
        let mut ranked: Vec<_> = items
            .into_iter()
            .map(
                |(memory, relevance, coverage, age_seconds, matched_field, matched_terms)| {
                    let freshness = if self.settings.lifecycle.enabled {
                        self.settings
                            .lifecycle
                            .freshness(memory.mem_type, age_seconds as i64)
                    } else {
                        self.settings.search.freshness(age_seconds as i64)
                    };
                    let score = w_relevance * relevance
                        + w_importance * memory.importance
                        + w_freshness * freshness;
                    (memory, score, coverage, matched_field, matched_terms)
                },
            )
            .collect();
        ranked.sort_by(|(a, a_score, ..), (b, b_score, ..)| {
            b_score.total_cmp(a_score).then_with(|| b.id.cmp(&a.id))
        });
        // 可选精排：只改写前 top_n 条的内部顺序，失败或非法返回时保持融合顺序。
        let mut reranked = false;
        if matches!(options.mode, SearchMode::Deep | SearchMode::Implicit)
            && self.settings.rerank.enabled
            && !historical
            && ranked.len() >= 2
            && let Some(reranker) = &self.reranker
        {
            let cap = ranked.len().min(self.settings.rerank.top_n as usize);
            let docs = ranked[..cap]
                .iter()
                .map(|(memory, ..)| memory.content.clone())
                .collect::<Vec<_>>();
            if let Ok(order) = reranker.rerank(query.text, &docs)
                && is_permutation(&order, cap)
            {
                let mut taken: Vec<Option<_>> = ranked.drain(..cap).map(Some).collect::<Vec<_>>();
                let mut reordered = Vec::with_capacity(cap);
                for index in order {
                    if let Some(item) = taken[index].take() {
                        reordered.push(item);
                    }
                }
                reordered.append(&mut ranked);
                ranked = reordered;
                reranked = true;
            }
        }
        let mut emitted = HashSet::new();
        for (memory, score, coverage, matched_field, matched_terms) in ranked {
            let identity = memory
                .key
                .starts_with("id/")
                .then(|| normalize(&memory.content));
            if identity.as_ref().is_some_and(|key| emitted.contains(key)) {
                continue;
            }
            let chars = memory.content.chars().count();
            let remaining = max_chars - result.used_chars;
            if !compact && chars > remaining {
                result.budget_truncated = true;
                continue;
            }
            if let Some(key) = identity {
                emitted.insert(key);
            }
            let source = if matches!(matched_field, "content" | "graph" | "vector") {
                &memory.content
            } else {
                memory.when_to_read.as_ref().unwrap_or(&memory.content)
            };
            let mut metadata = joint::RankedMetadata::new(&memory, chars);
            metadata.truncated =
                source != &memory.content || chars > if compact { remaining.min(120) } else { 120 };
            let (memory, snippet, truncated) = if compact {
                let source_chars = source.chars().count();
                let width = remaining.min(120);
                let excerpt = if width == 0 {
                    String::new()
                } else {
                    snippet(source, terms, width, false)
                };
                result.used_chars += excerpt.chars().count();
                result.budget_truncated |= remaining < source_chars.min(120);
                let reference = SearchMemory::Compact {
                    id: memory.id,
                    content_chars: chars,
                };
                (reference, excerpt, Some(source_chars > width))
            } else {
                let excerpt = snippet(source, terms, 120, true);
                result.used_chars += chars;
                (SearchMemory::Full(Box::new(memory)), excerpt, None)
            };
            result.hits.push(Hit {
                memory,
                metadata,
                coverage,
                score,
                matched_field,
                matched_terms,
                snippet,
                truncated,
            });
            if result.hits.len() == limit {
                break;
            }
        }
        result.vector_used = vector_used;
        result.reranked = reranked;
        result.degraded = degraded;
        Ok(result)
    }
}

fn source_hit(
    row: &Row<'_>,
    terms: &[String],
    remaining: usize,
    strict: bool,
) -> rusqlite::Result<SourceHit> {
    let ellipses = remaining >= 3;
    let width = remaining - if ellipses { 2 } else { 0 };
    Ok(SourceHit {
        memory_id: row.get(0)?,
        source_seq: row.get(1)?,
        batch_id: row.get(2)?,
        message_id: row.get(3)?,
        role: row.get(4)?,
        occurred_at: row.get(6)?,
        matched_terms: if strict {
            BTreeMap::from([("source", terms.to_vec())])
        } else {
            BTreeMap::new()
        },
        snippet: snippet(row.get_ref(5)?.as_str()?, terms, width.min(120), ellipses),
    })
}

fn evidence_message(row: &Row<'_>) -> rusqlite::Result<EvidenceMessage> {
    Ok(EvidenceMessage {
        batch_id: row.get(1)?,
        source: SourceMessage {
            id: row.get(2)?,
            role: row.get(3)?,
            content: row.get(4)?,
            occurred_at: row.get(5)?,
        },
    })
}

/// 只为查询词建一次索引，逐条扫描候选，避免为每段正文和阅读时机分配两套词表。
struct TermMatcher<'a> {
    terms: &'a [String],
    positions: HashMap<&'a str, usize>,
    matched: Vec<(bool, bool)>,
}

impl<'a> TermMatcher<'a> {
    fn new(terms: &'a [String]) -> Self {
        Self {
            terms,
            positions: terms
                .iter()
                .enumerate()
                .map(|(i, t)| (t.as_str(), i))
                .collect(),
            matched: vec![(false, false); terms.len()],
        }
    }

    fn measure(
        &mut self,
        body: &str,
        context: &str,
        explain: bool,
    ) -> (usize, &'static str, MatchedTerms) {
        self.matched.fill((false, false));
        for word in body.split_whitespace() {
            if let Some(&i) = self.positions.get(word) {
                self.matched[i].0 = true;
            }
        }
        for word in context.split_whitespace() {
            if let Some(&i) = self.positions.get(word) {
                self.matched[i].1 = true;
            }
        }
        let mut coverage = 0;
        let mut body_match = false;
        let mut context_match = false;
        let mut details = MatchedTerms::new();
        // 按原查询顺序解释命中，同一词在两处出现只计一次覆盖度。
        for (term, &(in_body, in_context)) in self.terms.iter().zip(&self.matched) {
            coverage += usize::from(in_body || in_context);
            body_match |= in_body;
            context_match |= in_context;
            if explain && in_body {
                details.entry("content").or_default().push(term.clone());
            }
            if explain && in_context {
                details
                    .entry("when_to_read")
                    .or_default()
                    .push(term.clone());
            }
        }
        let field = match (body_match, context_match) {
            (true, true) => "both",
            (_, true) => "when_to_read",
            _ => "content",
        };
        (coverage, field, details)
    }
}

/// 精排返回的索引必须是 `0..len` 的置换；否则视为非法返回并保持原序。
fn is_permutation(order: &[usize], len: usize) -> bool {
    if order.len() != len {
        return false;
    }
    let mut seen = vec![false; len];
    for &index in order {
        if index >= len || seen[index] {
            return false;
        }
        seen[index] = true;
    }
    true
}

fn query_terms(query: &str, strict: bool) -> Vec<String> {
    let mut seen = HashSet::new();
    tokenize(&normalize(query), true)
        .into_iter()
        .filter(|term| seen.insert(term.clone()))
        .take(if strict { usize::MAX } else { 64 })
        .collect()
}

pub(crate) fn contains_identifier(text: &str) -> bool {
    query_terms(text, false)
        .iter()
        .any(|term| is_identifier_term(term))
}

fn is_identifier_term(term: &str) -> bool {
    let bytes = term.as_bytes();
    bytes.iter().all(u8::is_ascii_alphanumeric)
        && bytes.iter().any(u8::is_ascii_alphabetic)
        && bytes
            .windows(3)
            .any(|digits| digits.iter().all(u8::is_ascii_digit))
}

fn fts_expression(terms: &[String], strict: bool) -> String {
    terms
        .iter()
        .take(64) // Longer strict queries are verified against the complete term list in SQL.
        .map(|term| format!("\"{term}\""))
        .collect::<Vec<_>>()
        .join(if strict { " AND " } else { " OR " })
}

fn snippet(text: &str, terms: &[String], width: usize, ellipses: bool) -> String {
    let text_chars = text.chars().count();
    if text_chars <= width {
        return text.to_owned();
    }
    let first_match = |normalized: &str| {
        terms
            .iter()
            .filter_map(|term| normalized.find(term).map(|start| start..start + term.len()))
            .min_by_key(|span| (span.start, std::cmp::Reverse(span.end)))
    };
    let first = if text.is_ascii() {
        first_match(&text.to_ascii_lowercase())
    } else {
        let (normalized, origins) = normalize_with_origins(text);
        first_match(&normalized).map(|span| {
            let offset = normalized[..span.start].chars().count();
            let size = normalized[span].chars().count();
            origins[offset..offset + size].iter().fold(
                origins[offset].0..origins[offset].1,
                |bounds, &(start, end)| bounds.start.min(start)..bounds.end.max(end),
            )
        })
    };
    let start = first
        .map_or(0, |span| {
            let before = 35.min(width / 3).min(width.saturating_sub(span.len()));
            span.start.saturating_sub(before)
        })
        .min(text_chars - width);
    let excerpt: String = text.chars().skip(start).take(width).collect();
    let prefix = if ellipses && start > 0 { "…" } else { "" };
    let suffix = if ellipses && text_chars > start + width {
        "…"
    } else {
        ""
    };
    format!("{prefix}{excerpt}{suffix}")
}

type SourceSpan = (usize, usize); // Half-open range in original Unicode scalars.

// Carry original scalar positions through the same NFKC and lowercase operations as the index.
fn normalize_with_origins(text: &str) -> (String, Vec<SourceSpan>) {
    use unicode_normalization::char::{canonical_combining_class, compose, decompose_compatible};
    use unicode_normalization::{IsNormalized, is_nfkc_quick};

    if is_nfkc_quick(text.chars()) == IsNormalized::Yes {
        return lowercase_with_origins(
            text.chars().enumerate().map(|(i, ch)| (ch, (i, i + 1))),
            text.len(),
        );
    }

    let mut decomposed = Vec::new();
    let mut marks_start = 0;
    for (origin, ch) in text.chars().enumerate() {
        decompose_compatible(ch, |part| {
            let class = canonical_combining_class(part);
            if class == 0 {
                decomposed[marks_start..].sort_by_key(|&(_, class, _)| class);
                marks_start = decomposed.len() + 1;
            }
            decomposed.push((part, class, origin));
        });
    }
    decomposed[marks_start..].sort_by_key(|&(_, class, _)| class);

    let mut composed: Vec<(char, SourceSpan)> = Vec::with_capacity(decomposed.len());
    let mut starter: Option<usize> = None;
    let mut previous_class = 0;
    for (part, class, origin) in decomposed {
        if let Some(index) = starter
            && (previous_class == 0 || previous_class < class)
            && let Some(joined) = compose(composed[index].0, part)
        {
            let (start, end) = composed[index].1;
            composed[index] = (joined, (start.min(origin), end.max(origin + 1)));
            continue;
        }
        if class == 0 {
            starter = Some(composed.len());
        }
        composed.push((part, (origin, origin + 1)));
        previous_class = class;
    }

    lowercase_with_origins(composed.into_iter(), text.len())
}

fn lowercase_with_origins(
    chars: impl Iterator<Item = (char, SourceSpan)>,
    bytes: usize,
) -> (String, Vec<SourceSpan>) {
    let mut normalized = String::with_capacity(bytes);
    let mut origins = Vec::with_capacity(chars.size_hint().0);
    for (ch, origin) in chars {
        for lower in ch.to_lowercase() {
            normalized.push(lower);
            origins.push(origin);
        }
    }
    (normalized, origins)
}

fn normalized_content(text: &str) -> String {
    normalize(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn context_index(context: Option<&str>) -> String {
    context.map_or_else(String::new, |text| {
        tokenize(&normalize(text), false).join(" ")
    })
}

fn normalize(text: &str) -> String {
    text.nfkc().flat_map(char::to_lowercase).collect()
}

fn is_han(character: char) -> bool {
    matches!(character as u32, 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x20000..=0x2FFFF | 0x30000..=0x323AF)
}

// Index a single Han character as well as adjacent pairs. For multi-character query
// runs, use pairs to avoid returning every record containing a common character.
fn tokenize(text: &str, query: bool) -> Vec<String> {
    let mut output = Vec::new();
    let mut word = String::new();
    let mut han = Vec::new();
    for character in text.chars().chain(std::iter::once(' ')) {
        if is_han(character) {
            if !word.is_empty() {
                output.push(std::mem::take(&mut word));
            }
            han.push(character);
            continue;
        }
        if !query || han.len() == 1 {
            output.extend(han.iter().map(char::to_string));
        }
        output.extend(han.windows(2).map(|pair| pair.iter().collect()));
        han.clear();
        if character.is_alphanumeric() {
            word.push(character);
        } else if !word.is_empty() {
            output.push(std::mem::take(&mut word));
        }
    }
    output
}

fn page_offset(page: usize, size: usize) -> Result<i64> {
    ensure!(
        (1..=200).contains(&size) && (1..=u32::MAX as usize).contains(&page),
        "invalid page or size"
    );
    Ok((page as i64 - 1) * size as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snippet_anchors_in_original_unicode_text() -> Result<()> {
        let store = Store::open(Path::new(":memory:"), "test".into())?;
        for prefix in ["ﬃ", "İ", "e\u{301}", "\u{1100}\u{1161}\u{11a8}"] {
            let content = format!("{} needle {}", prefix.repeat(180), "尾".repeat(500));
            let memory = store.write(&content, "summary", 0.5)?;
            let results = store.search("needle", Some("summary"), 8, 10000)?;
            let hit = results
                .hits
                .iter()
                .find(|h| h.memory.id() == memory.id)
                .unwrap();
            assert!(
                hit.snippet.contains(" needle "),
                "{prefix:?}: {}",
                hit.snippet
            );
            assert_eq!(snippet(&content, &["needle".into()], 1, false), "n");
        }
        let source = "xﬃİe\u{301}q\u{315}\u{300}\u{1100}\u{1161}\u{11a8}";
        let (normalized, origins) = normalize_with_origins(source);
        assert_eq!(normalized, normalize(source));
        assert_eq!(
            origins,
            [
                (0, 1),
                (1, 2),
                (1, 2),
                (1, 2),
                (2, 3),
                (2, 3),
                (3, 5),
                (5, 6),
                (7, 8),
                (6, 7),
                (8, 11)
            ]
        );
        Ok(())
    }

    #[test]
    fn recent_lists_by_last_seen_within_one_namespace() -> Result<()> {
        let store = Store::open(Path::new(":memory:"), "test".into())?;
        let older = store.write("旧事一桩", "fact", 0.5)?;
        let newer = store.write("新近摘要", "summary", 0.5)?;
        store.db.execute(
            "UPDATE memories SET last_seen_at = unixepoch('now','-90 days') WHERE id = ?1",
            [older.id],
        )?;
        let ids = |memories: Vec<Memory>| memories.into_iter().map(|m| m.id).collect::<Vec<_>>();
        assert_eq!(
            ids(store.list_recent_in(SearchScope::local("test"), 10, None, None)?),
            vec![newer.id, older.id]
        );
        assert_eq!(
            ids(store.list_recent_in(SearchScope::local("test"), 10, Some("fact"), None)?),
            vec![older.id]
        );
        assert_eq!(
            store
                .list_recent_in(SearchScope::local("test"), 1, None, None)?
                .len(),
            1
        );
        assert!(
            store
                .list_recent_in(SearchScope::local("elsewhere"), 10, None, None)?
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn snippet_preserves_long_matches_within_the_available_width() -> Result<()> {
        let store = Store::open(Path::new(":memory:"), "test".into())?;
        for identifier in ["L".repeat(100), "ﬃ".repeat(100), "e\u{301}".repeat(60)] {
            let content = format!("{} {identifier} {}", "x".repeat(200), "z".repeat(200));
            store.write(&content, "summary", 0.5)?;
            let results = store.search(&identifier, Some("summary"), 1, 1000)?;
            assert!(results.hits[0].snippet.contains(&identifier));
            let terms = query_terms(&identifier, false);
            assert_eq!(
                snippet(&content, &terms, 3, false),
                identifier.chars().take(3).collect::<String>()
            );
        }
        Ok(())
    }

    #[test]
    fn search_counts_distinct_terms_across_fields() -> Result<()> {
        let store = Store::open(Path::new(":memory:"), "test".into())?;
        for (first, second, third) in [("gold", "silver", "bronze"), ("记忆", "检索", "排序")]
        {
            let weak =
                store.write_with_context(first, "fact", 1.0, Some(first), MemType::Factual)?;
            let partial = store.write(&format!("{first} {second}"), "fact", 0.5)?;
            let query = format!("{first} {second} {third} {first}");
            let ids = || -> Result<Vec<i64>> {
                Ok(store
                    .search(&query, None, 8, 1000)?
                    .hits
                    .into_iter()
                    .map(|hit| hit.memory.id())
                    .collect())
            };
            let fallback = ids()?;
            assert!(fallback.contains(&weak.id) && fallback.contains(&partial.id));
            let full = store.write_with_context(
                third,
                "fact",
                0.5,
                Some(&partial.content),
                MemType::Factual,
            )?;
            assert_eq!(ids()?, [full.id, partial.id]);
        }
        store.write("café", "fact", 0.5)?;
        store.write("cafe", "fact", 0.5)?;
        assert_eq!(store.search("cafe", None, 8, 1000)?.hits.len(), 2);
        Ok(())
    }

    #[test]
    fn strict_search_explains_all_terms_across_body_and_trigger() -> Result<()> {
        let store = Store::open(Path::new(":memory:"), "test".into())?;
        let options = SearchOptions {
            strict: true,
            compact: true,
            ..Default::default()
        };
        store.write_with_context(
            "amber violet",
            "summary",
            0.5,
            Some("violet blue"),
            MemType::Episodic,
        )?;
        store.write("amber blue", "summary", 0.8)?;
        let result =
            store.search_in_mode("test", "amber blue VIOLET amber", None, 8, 1, options)?;
        assert_eq!(result.hits.len(), 1);
        assert_eq!(result.hits[0].matched_terms["content"], ["amber", "violet"]);
        assert_eq!(
            result.hits[0].matched_terms["when_to_read"],
            ["blue", "violet"]
        );
        assert_eq!(result.used_chars, 1);
        let first = (0..64)
            .map(|i| format!("word{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        store.write(&first, "summary", 0.5)?;
        let long = format!("{first} final");
        assert!(
            store
                .search_in_mode("test", &long, None, 8, 20, options)?
                .hits
                .is_empty()
        );
        store.write(&long, "summary", 0.5)?;
        assert_eq!(
            store
                .search_in_mode("test", &long, None, 8, 20, options)?
                .hits[0]
                .matched_terms["content"]
                .len(),
            65
        );
        Ok(())
    }

    #[test]
    fn search_requires_ticket_identifiers_in_content_or_context() -> Result<()> {
        let mut store = Store::open(Path::new(":memory:"), "test".into())?;
        store.write("交接工单 FQ9K118", "fact", 1.0)?;
        let wanted =
            store.write_with_context("交接工单", "fact", 0.5, Some("FQ9K117"), MemType::Factual)?;
        let found = store.search("交接工单 fq9K117", None, 8, 1000)?;
        assert_eq!(found.hits.len(), 1);
        assert_eq!(found.hits[0].memory.id(), wanted.id);
        assert!(
            store
                .search("交接工单 FQ9K119", None, 8, 1000)?
                .hits
                .is_empty()
        );
        assert!(
            store
                .search("交接工单 FQ9K117 FQ9K118", None, 8, 1000)?
                .hits
                .is_empty()
        );
        for query in ["交接工单 r2d2", "交接工单 3d"] {
            assert_eq!(store.search(query, None, 8, 1000)?.hits.len(), 2);
        }
        let exact = store.write("FQ9K119", "fact", 0.5)?;
        store.write("FQ9Ḱ119", "fact", 1.0)?;
        store.settings.search.candidate_limit = 1;
        let hits = store.search("FQ9K119", None, 1, 1000)?.hits;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].memory.id(), exact.id);
        Ok(())
    }

    #[test]
    fn search_signals_only_character_budget_omissions() -> Result<()> {
        let store = Store::open(Path::new(":memory:"), "test".into())?;
        store.write("needle", "summary", 0.5)?;
        store.write("needle", "fact", 0.5)?;
        assert!(!store.search("needle", None, 8, 6)?.budget_truncated);
        assert!(!store.search("missing", None, 8, 1)?.budget_truncated);
        let empty = store.search("needle", None, 8, 5)?;
        assert!(empty.hits.is_empty() && empty.budget_truncated);
        store.write("needle with more text", "summary", 0.5)?;
        let partial = store.search("needle", None, 8, 6)?;
        assert_eq!(partial.hits.len(), 1);
        assert!(partial.budget_truncated);
        assert!(!store.search("needle", None, 1, 100)?.budget_truncated);
        Ok(())
    }

    #[test]
    fn compact_search_keeps_ids_and_budgets_only_matched_text() -> Result<()> {
        let store = Store::open(Path::new(":memory:"), "test".into())?;
        let body = "summary ".repeat(100);
        let cue = format!("{} 钥匙 {}", "前".repeat(100), "后".repeat(100));
        let first =
            store.write_with_context(&body, "summary", 1.0, Some(&cue), MemType::Episodic)?;
        store.write("another 钥匙", "fact", 0.1)?;
        let results = store.search_in_mode(
            "test",
            "钥匙",
            None,
            2,
            2,
            SearchOptions {
                compact: true,
                ..Default::default()
            },
        )?;
        assert!(results.budget_truncated);
        assert_eq!(results.used_chars, 2);
        let json = serde_json::to_value(results)?;
        let hits = json["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(
            hits[0]["memory"],
            serde_json::json!({"id": first.id, "content_chars": body.chars().count()})
        );
        assert_eq!(hits[0]["matched_field"], "when_to_read");
        assert_eq!(hits[0]["snippet"], "钥匙");
        assert_eq!(hits[0]["truncated"], true);
        assert_eq!(hits[1]["snippet"], "");
        assert!(hits[1]["memory"]["id"].is_i64());
        assert!(
            store
                .get_in("another", first.id, Some("summary"))?
                .is_none()
        );
        assert!(store.get_in("test", first.id, Some("fact"))?.is_none());
        assert_eq!(
            store
                .get_in("test", first.id, Some("summary"))?
                .unwrap()
                .content,
            body
        );
        let full = serde_json::to_value(store.search("钥匙", None, 2, 2000)?)?;
        assert_eq!(full["hits"][0]["memory"]["content"], body);
        assert!(full["hits"][0].get("truncated").is_none());
        Ok(())
    }

    #[test]
    fn memory_updates_index_and_respects_budget() -> Result<()> {
        let store = Store::open(Path::new(":memory:"), "test".into())?;
        let first = store.write("Ｅngram 喜欢喝咖啡", "fact", 0.3)?;
        let duplicate = store.write("engram  喜欢喝咖啡", "fact", 0.8)?;
        assert_eq!(first.id, duplicate.id);
        assert_eq!(duplicate.content, first.content);
        assert_eq!(duplicate.reinforcement, 2);
        assert_eq!(duplicate.importance, 0.8);
        let short = store.write("咖啡", "summary", 0.5)?;
        let hit = store.search("咖啡", None, 8, 2)?;
        assert_eq!(hit.used_chars, 2);
        assert_eq!(hit.hits[0].memory.id(), short.id);
        assert_eq!(
            store
                .search("\"ASTERISK* OR (咖啡)", Some("fact"), 8, 16000)?
                .hits
                .len(),
            1
        );
        assert!(store.delete(first.id)?);
        assert!(store.search("engram", None, 8, 16000)?.hits.is_empty());
        Ok(())
    }

    #[test]
    fn pagination_cursor_is_exclusive() -> Result<()> {
        let store = Store::open(Path::new(":memory:"), "test".into())?;
        let first = store.write("first", "fact", 0.5)?;
        let last = store.write("last", "fact", 0.5)?;
        let page = store.list(1, None, Some("fact"))?;
        assert_eq!(page.next_before_id, Some(last.id));
        let page = store.list(1, page.next_before_id, Some("fact"))?;
        assert_eq!(page.memories[0].id, first.id);
        assert_eq!(page.next_before_id, None);
        store.write("another kind", "summary", 0.5)?;
        let numbered = store.list_page(2, 1, Some("fact"), false)?;
        assert_eq!(numbered.total, 2);
        assert_eq!(numbered.memories[0].id, first.id);
        assert!(store.list_page(0, 1, None, false).is_err());
        assert!(store.list_page(usize::MAX, 200, None, false).is_err());
        assert!(store.list_page(4, 1, None, false)?.memories.is_empty());
        Ok(())
    }

    #[test]
    fn update_reindexes_and_rejects_duplicates() -> Result<()> {
        let store = Store::open(Path::new(":memory:"), "test".into())?;
        let tea = store.write("喜欢喝茶", "fact", 0.5)?;
        store.write("喜欢喝咖啡", "fact", 0.5)?;
        let updated = store.update(tea.id, "喜欢喝可乐")?.expect("memory exists");
        assert_eq!(updated.id, tea.id);
        assert_eq!(updated.reinforcement, 1);
        assert!(store.search("茶", None, 8, 16000)?.hits.is_empty());
        assert_eq!(
            store.search("可乐", None, 8, 16000)?.hits[0].memory.id(),
            tea.id
        );
        assert!(store.update(tea.id, "喜欢喝咖啡")?.is_none());
        assert_eq!(store.get(tea.id)?.unwrap().content, "喜欢喝可乐");
        assert!(store.update(999, "不存在")?.is_none());
        let stats = store.stats()?;
        assert_eq!((stats.facts, stats.memories, stats.batches), (2, 2, 0));
        assert!(store.batches()?.is_empty());
        assert!(store.sources(tea.id, None)?.is_empty());
        Ok(())
    }

    #[test]
    fn revoke_batch_preserves_siblings_and_other_namespaces() -> Result<()> {
        let store = Store::open(Path::new(":memory:"), "base".into())?;
        let mine = "\0engram:[\"base\",\"a\",\"c\",\"p\",null]";
        let other = "\0engram:[\"other\",\"a\",\"c\",\"p\",null]";
        let message = |content: &str| SourceMessage {
            occurred_at: None,
            id: "1".into(),
            role: "user".into(),
            content: content.into(),
        };
        let (id, _) = store.remember(mine, "撤 /?", "summary", &[message("private")])?;
        assert_eq!(
            store.remember(mine, "keep", "summary", &[message("retained")])?,
            (id, true)
        );
        let (other_id, _) = store.remember(other, "撤 /?", "summary", &[message("separate")])?;
        assert_eq!(store.batches()?.len(), 2);
        let second = store.batches_page(2, 1, "", Some(id))?;
        assert_eq!(second.total, 2);
        assert_eq!(second.items[0].batch_id, "撤 /?");
        let filtered = store.batches_page(1, 10, "KEEP", None)?;
        assert_eq!(filtered.total, 1);
        assert_eq!(filtered.items[0].batch_id, "keep");
        assert!(!store.admin_delete_summary(id, 1)?);
        assert!(!store.admin_delete_summary(other_id, 1)?);
        assert_eq!(
            store.sources(id, Some("撤 /?"))?[0].source.content,
            "private"
        );
        assert!(!store.admin_forget_batch(other_id, "撤 /?")?.deleted);
        let removed = store.admin_forget_batch(id, "撤 /?")?;
        assert!(removed.deleted && !removed.summary_deleted);
        assert_eq!(removed.memory_id, Some(id));
        let kept = store.batches()?.pop().unwrap();
        assert_eq!(
            (
                kept.batch_id.as_str(),
                kept.sources,
                kept.memory.reinforcement
            ),
            ("keep", 1, 1)
        );
        assert_eq!(store.sources(id, None)?.len(), 1);
        assert_eq!(
            store
                .search_sources(
                    mine,
                    None,
                    &SearchQuery::new("private", SearchOptions::default()),
                    10,
                    100
                )?
                .hits
                .len(),
            0
        );
        assert!(store.evidence(other, other_id, 0, None)?.is_some());
        assert!(!store.forget_batch(mine, "撤 /?")?.deleted);
        assert!(store.forget_batch(mine, "keep")?.summary_deleted);
        assert!(store.evidence(mine, id, 0, None)?.is_none());
        assert_eq!(
            store.search_in(mine, "summary", None, 10, 100)?.hits.len(),
            0
        );
        let (new_id, created) = store.remember(mine, "撤 /?", "new", &[message("fresh")])?;
        assert!(created && new_id != id);
        assert!(!store.admin_forget_batch(id, "撤 /?")?.deleted);
        assert!(store.evidence(mine, new_id, 0, None)?.is_some());
        assert!(store.admin_delete_summary(new_id, 1)?);
        assert!(store.sources(new_id, None)?.is_empty());
        Ok(())
    }

    #[test]
    fn batches_and_sources_follow_the_configured_namespace() -> Result<()> {
        let store = Store::open(Path::new(":memory:"), "base".into())?;
        let messages = [
            SourceMessage {
                occurred_at: None,
                id: "m1".into(),
                role: "user".into(),
                content: "你好".into(),
            },
            SourceMessage {
                occurred_at: None,
                id: "m2".into(),
                role: "assistant".into(),
                content: "你好".into(),
            },
        ];
        let (mine, created) = store.remember("scope-a", "b1", "问候过", &messages)?;
        assert!(created);
        store.remember("scope-b", "b1", "别的范围", &messages)?;
        let batches = store.batches()?;
        assert!(
            batches.is_empty(),
            "scoped memories stay out of the base namespace"
        );
        let evidence = store.evidence("scope-a", mine, 0, None)?.expect("evidence");
        assert_eq!(evidence.messages.len(), 2);
        assert_eq!(evidence.next_after, None);
        assert!(store.evidence("scope-b", mine, 0, None)?.is_none());
        Ok(())
    }

    #[test]
    fn search_settings_change_the_ranking_and_evidence_page_size() -> Result<()> {
        let mut settings = Settings::default();
        settings.search.weight_importance = 1.0;
        settings.search.weight_relevance = 0.0;
        settings.search.weight_freshness = 0.0;
        settings.conversation.evidence_page_size = 1;
        let store = Store::open_with(Path::new(":memory:"), "test".into(), settings)?;
        store.write("低优先级 猫", "fact", 0.1)?;
        let high = store.write("高优先级 猫", "fact", 0.9)?;
        let hits = store.search("猫", None, 8, 2_000)?.hits;
        assert_eq!(hits.len(), 2);
        assert_eq!(
            hits[0].memory.id(),
            high.id,
            "importance-only ranking must win"
        );
        assert!((hits[0].score - 0.9).abs() < 1e-9);
        let messages = [
            SourceMessage {
                occurred_at: None,
                id: "m1".into(),
                role: "user".into(),
                content: "一".into(),
            },
            SourceMessage {
                occurred_at: None,
                id: "m2".into(),
                role: "user".into(),
                content: "二".into(),
            },
            SourceMessage {
                occurred_at: None,
                id: "m3".into(),
                role: "user".into(),
                content: "三".into(),
            },
        ];
        let (id, _) = store.remember("scope", "b1", "三句话", &messages)?;
        let page = store.evidence("scope", id, 0, None)?.expect("evidence");
        assert_eq!(page.messages.len(), 1);
        assert_eq!(page.next_after, Some(1));
        let page = store.evidence("scope", id, 1, None)?.expect("evidence");
        assert_eq!(page.messages.len(), 1);
        let page = store.evidence("scope", id, 2, None)?.expect("evidence");
        assert_eq!(page.messages.len(), 1);
        assert_eq!(page.next_after, None);
        Ok(())
    }

    struct MigrationDatabase(std::path::PathBuf);

    impl MigrationDatabase {
        fn new() -> Self {
            Self(
                std::env::current_exe()
                    .unwrap()
                    .with_file_name(format!("engram-v7-{}.db", uuid::Uuid::new_v4())),
            )
        }
    }

    impl Drop for MigrationDatabase {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// ① v6 → v7 迁移按 kind 回填 mem_type（summary/message → episodic，fact → factual）。
    #[test]
    fn migrating_v6_backfills_mem_type_from_kind() -> Result<()> {
        let file = MigrationDatabase::new();
        {
            let db = Connection::open(&file.0)?;
            crate::database::reference_schema(&db, 6)?;
            let version: u32 = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
            assert_eq!(version, 6, "fixture must stop at the v6 schema");
            db.execute_batch(
                "INSERT INTO memories(namespace,kind,content,normalized,terms,importance) VALUES
                    ('n','fact','事实存量','事实存量','事实存量',0.5),
                    ('n','summary','摘要存量','摘要存量','摘要存量',0.5),
                    ('n','message','消息存量','消息存量','消息存量',0.5);",
            )?;
        }
        let store = Store::open(&file.0, "n".into())?;
        let version: u32 = store
            .db
            .query_row("PRAGMA user_version", [], |row| row.get(0))?;
        assert_eq!(version, SCHEMA_VERSION);
        assert_eq!(store.get(1)?.unwrap().mem_type, MemType::Factual);
        assert_eq!(store.get(2)?.unwrap().mem_type, MemType::Episodic);
        assert_eq!(store.get(3)?.unwrap().mem_type, MemType::Episodic);
        // 回填后新写入的记忆仍可用显式类型。
        let planned = store.write_with_context("新计划", "summary", 0.5, None, MemType::Planned)?;
        assert_eq!(planned.mem_type, MemType::Planned);
        Ok(())
    }

    /// 只保留新鲜度权重，使打分等于 freshness，便于比较不同记忆类型的衰减速度。
    fn freshness_only_settings() -> crate::settings::Settings {
        let mut settings = crate::settings::Settings::default();
        settings.search.weight_relevance = 0.0;
        settings.search.weight_importance = 0.0;
        settings.search.weight_freshness = 1.0;
        settings
    }

    fn hit_score(store: &Store, query: &str, id: i64) -> f64 {
        store
            .search(query, None, 8, 2_000)
            .unwrap()
            .hits
            .iter()
            .find(|hit| hit.memory.id() == id)
            .unwrap_or_else(|| panic!("memory {id} missing from results"))
            .score
    }

    /// ② 同样年龄下 episodic 比 factual 衰减更快（按类型衰减率生效）。
    #[test]
    fn episodic_memories_decay_faster_than_factual_ones() -> Result<()> {
        let store = Store::open_with(
            Path::new(":memory:"),
            "test".into(),
            freshness_only_settings(),
        )?;
        let episodic =
            store.write_with_context("同日 交付 事件", "summary", 0.5, None, MemType::Episodic)?;
        let factual =
            store.write_with_context("同日 交付 事实", "fact", 0.5, None, MemType::Factual)?;
        store.db.execute(
            "UPDATE memories SET last_seen_at = unixepoch('now','-120 days')",
            [],
        )?;
        let episodic_score = hit_score(&store, "同日", episodic.id);
        let factual_score = hit_score(&store, "同日", factual.id);
        assert!(
            episodic_score < factual_score,
            "episodic {episodic_score:.6} must decay below factual {factual_score:.6}"
        );
        // 120 天 × 0.05/天 与 120 天 × 0.005/天 的解析解。
        assert!((episodic_score - (-6.0f64).exp()).abs() < 1e-6);
        assert!((factual_score - (-0.6f64).exp()).abs() < 1e-6);
        Ok(())
    }

    /// ③ 过期的 Planned 默认从 search/list 排除，as_of 与 include_expired 可显式列出。
    #[test]
    fn expired_planned_memories_are_hidden_unless_requested() -> Result<()> {
        use serde_json::{from_value, json};
        let store = Store::open(Path::new(":memory:"), "test".into())?;
        let expired = store.write_with_validity(MemoryInput {
            content: "交付 计划 旧",
            kind: "summary",
            importance: 0.5,
            when_to_read: None,
            validity: Validity {
                valid_until: from_value(json!("2000-01-02"))?,
                ..Validity::default()
            },
            mem_type: MemType::Planned,
        })?;
        let ongoing =
            store.write_with_context("交付 计划 新", "summary", 0.5, None, MemType::Planned)?;
        let ids = |result: &crate::store::SearchResult| -> Vec<i64> {
            result.hits.iter().map(|hit| hit.memory.id()).collect()
        };
        assert_eq!(ids(&store.search("交付", None, 8, 2_000)?), [ongoing.id]);
        let options = SearchOptions {
            include_expired: true,
            ..SearchOptions::default()
        };
        assert_eq!(
            ids(&store.search_in_mode("test", "交付", None, 8, 2_000, options)?),
            [ongoing.id, expired.id]
        );
        // 回到过期日之前，默认视图就能看到这条计划。
        let options = SearchOptions {
            as_of: from_value(json!("2000-01-01"))?,
            ..SearchOptions::default()
        };
        let past = store.search_in_mode("test", "交付", None, 8, 2_000, options)?;
        assert_eq!(ids(&past).len(), 2);
        let listed = store.list_filtered(8, None, None, None, false, false)?;
        assert_eq!(listed.memories.len(), 1);
        assert_eq!(
            store
                .list_filtered(8, None, None, None, false, true)?
                .memories
                .len(),
            2
        );
        // 过期只影响检索/列表/召回，按 id 直读仍可见。
        assert!(store.get(expired.id)?.is_some());
        Ok(())
    }

    /// ④ 非法 mem_type 在解析阶段就报错，并列出合法值。
    #[test]
    fn invalid_mem_type_is_rejected_with_a_named_error() {
        let error = "planned2".parse::<MemType>().unwrap_err().to_string();
        assert!(error.contains("invalid mem_type \"planned2\""), "{error}");
        assert!(
            error.contains("episodic, planned, factual, relational or preference"),
            "{error}"
        );
        assert!(serde_json::from_str::<MemType>("\"Factual\"").is_err());
        assert_eq!(
            "preference".parse::<MemType>().unwrap(),
            MemType::Preference
        );
    }

    /// ⑤ lifecycle.enabled=false 时回退全局衰减，且不再按宽限期保留 Planned。
    #[test]
    fn disabled_lifecycle_restores_global_decay_and_strict_expiry() -> Result<()> {
        let mut settings = freshness_only_settings();
        settings.lifecycle.enabled = false;
        let store = Store::open_with(Path::new(":memory:"), "test".into(), settings)?;
        let episodic =
            store.write_with_context("回退 事件", "summary", 0.5, None, MemType::Episodic)?;
        let factual = store.write_with_context("回退 事实", "fact", 0.5, None, MemType::Factual)?;
        store.db.execute(
            "UPDATE memories SET last_seen_at = unixepoch('now','-120 days')",
            [],
        )?;
        let result = store.search("回退", None, 10, 10_000)?;
        let score = |id| {
            result
                .hits
                .iter()
                .find(|hit| hit.memory.id() == id)
                .unwrap()
                .score
        };
        let episodic_score = score(episodic.id);
        let factual_score = score(factual.id);
        assert!(
            (episodic_score - factual_score).abs() < 1e-12,
            "disabled lifecycle must use the same global rate for every type"
        );
        assert!((episodic_score - (-1.2f64).exp()).abs() < 1e-6);
        // 宽限期只在 lifecycle 开启时生效：昨天下线的计划在关闭后按旧的 hard bound 立即从检索消失。
        let soon = store.write_with_context("回退 计划", "summary", 0.5, None, MemType::Planned)?;
        store.db.execute(
            "UPDATE memories SET valid_until = date('now','-1 day') WHERE id = ?1",
            [soon.id],
        )?;
        assert!(
            store
                .search("回退", None, 8, 2_000)?
                .hits
                .iter()
                .all(|hit| hit.memory.id() != soon.id)
        );
        // 列表在关闭时也不再按类型排除（与 v6 的管理端列表一致）。
        let listed = store.list_filtered(8, None, None, None, false, false)?;
        assert!(listed.memories.iter().any(|memory| memory.id == soon.id));
        Ok(())
    }

    /// 对照：同一宽限期内的计划在 lifecycle 开启时仍然可见。
    #[test]
    fn planned_memories_stay_visible_inside_the_grace_window() -> Result<()> {
        let store = Store::open(Path::new(":memory:"), "test".into())?;
        let soon = store.write_with_context("宽限 计划", "summary", 0.5, None, MemType::Planned)?;
        store.db.execute(
            "UPDATE memories SET valid_until = date('now','-1 day') WHERE id = ?1",
            [soon.id],
        )?;
        let listed = store.list_filtered(8, None, None, None, false, false)?;
        assert!(listed.memories.iter().any(|memory| memory.id == soon.id));
        assert_eq!(store.search("宽限", None, 8, 2_000)?.hits.len(), 1);
        Ok(())
    }

    // ==== 语义召回 / 精排 =================================================

    struct FakeEmbedder;

    impl crate::embedding::EmbeddingProvider for FakeEmbedder {
        fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, String> {
            Ok(texts.iter().map(|text| fake_vector(text)).collect())
        }
    }

    /// 确定性假向量：少量同义词映射到固定维度（模拟「语义相近」）。
    /// 其余词按哈希落到另外四维（模拟「词面共享则余弦高」）。
    fn fake_vector(text: &str) -> Vec<f32> {
        let normalized = normalize(text);
        let mut vector = vec![0.0f32; 8];
        for (words, dim) in [
            (["单车", "自行车"], 0usize),
            (["咖啡", "拿铁"], 1usize),
            (["海边", "沙滩"], 2usize),
            (["合同", "协议"], 3usize),
        ] {
            if words.iter().any(|word| normalized.contains(word)) {
                vector[dim] += 1.0;
            }
        }
        if vector[..4].iter().all(|value| *value == 0.0) {
            for term in tokenize(&normalized, false) {
                let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
                for byte in term.bytes() {
                    hash ^= u64::from(byte);
                    hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
                }
                vector[4 + (hash % 4) as usize] += 1.0;
            }
        }
        let norm = vector.iter().map(|value| value * value).sum::<f32>().sqrt();
        if norm > 0.0 {
            for value in &mut vector {
                *value /= norm;
            }
        }
        vector
    }

    struct FailingEmbedder;

    impl crate::embedding::EmbeddingProvider for FailingEmbedder {
        fn embed(&self, _: &[String]) -> Result<Vec<Vec<f32>>, String> {
            Err("embedding service offline".into())
        }
    }

    struct ReverseRerank;

    impl crate::rerank::RerankProvider for ReverseRerank {
        fn rerank(&self, _: &str, docs: &[String]) -> Result<Vec<usize>, String> {
            Ok((0..docs.len()).rev().collect())
        }
    }

    struct InvalidRerank;

    impl crate::rerank::RerankProvider for InvalidRerank {
        fn rerank(&self, _: &str, docs: &[String]) -> Result<Vec<usize>, String> {
            Ok(vec![0; docs.len()])
        }
    }

    fn vector_settings(model: &str) -> Settings {
        let mut settings = Settings::default();
        settings.vector.enabled = true;
        settings.vector.base_url = "http://127.0.0.1:9/v1".into();
        settings.vector.model = model.into();
        settings
    }

    fn result_ids(result: &SearchResult) -> Vec<i64> {
        result.hits.iter().map(|hit| hit.memory.id()).collect()
    }

    fn vector_row_count(store: &Store) -> Result<i64> {
        Ok(store
            .db
            .query_row("SELECT count(*) FROM memory_vectors", [], |row| row.get(0))?)
    }

    struct TempDatabase(std::path::PathBuf);

    impl TempDatabase {
        fn new(label: &str) -> Self {
            Self(
                std::env::current_exe()
                    .unwrap()
                    .with_file_name(format!("engram-{label}-{}.db", uuid::Uuid::new_v4())),
            )
        }
    }

    impl Drop for TempDatabase {
        fn drop(&mut self) {
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
            }
        }
    }

    #[test]
    fn report_reader_is_read_only_and_sees_commits_between_snapshots() -> Result<()> {
        let db = TempDatabase::new("report");
        let writer = Store::open(&db.0, "test".into())?;
        let reader = writer.open_report_reader()?.unwrap();
        assert_eq!(reader.namespace(), writer.namespace());
        assert!(reader.db.is_readonly(rusqlite::MAIN_DB)?);
        let snapshot = reader.db.unchecked_transaction()?;
        assert_eq!(reader.stats()?.memories, 0);
        writer.write("茶🍵", "fact", 0.5)?;
        writer.write("tea", "message", 0.5)?;
        writer.remember(
            "\0engram:[\"test\",\"a\",\"c\",\"p\",null]",
            "b",
            "note",
            &[],
        )?;
        writer.remember("elsewhere", "x", "hidden", &[])?;
        assert_eq!(reader.stats()?.memories, 0);
        snapshot.commit()?;
        let local = reader.stats()?;
        assert_eq!((local.memories, local.characters, local.batches), (2, 5, 1));
        let all = reader.stats_all()?;
        assert_eq!((all.memories, all.characters, all.batches), (3, 9, 1));
        assert_eq!((all.facts, all.summaries, all.messages), (1, 1, 1));
        assert!(
            Store::open(Path::new(":memory:"), "test".into())?
                .open_report_reader()?
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn vector_limits_break_ties_by_id_and_cache_respects_model_changes() -> Result<()> {
        let mut settings = vector_settings("model-a");
        settings.vector.candidate_limit = 4;
        settings.vector.top_k = 2;
        let mut store = Store::open_with(Path::new(":memory:"), "test".into(), settings.clone())?;
        store.set_providers(Some(Arc::new(FakeEmbedder)), None);
        let mut ids = Vec::new();
        for (i, updated) in [3, 3, 2, 2, 2, 1].into_iter().enumerate() {
            let id = store.write(&format!("单车 {i}"), "fact", 0.5)?.id;
            store.db.execute(
                "UPDATE memory_vectors SET updated_at=?1 WHERE memory_id=?2",
                params![updated, id],
            )?;
            ids.push(id);
        }
        let ranked = |store: &Store| -> Result<Vec<i64>> {
            let query = SearchQuery::new("自行车", SearchOptions::default());
            let vector::VectorRoute::Ranked(hits) =
                store.vector_route(SearchScope::local("test"), None, &query)?
            else {
                panic!("expected vector search");
            };
            Ok(hits.iter().map(|hit| hit.memory.id).collect())
        };
        // 最旧的向量也参与全量比较，等分取大 ID。
        assert_eq!(ranked(&store)?, [ids[5], ids[4]]);
        assert_eq!(ranked(&store)?, [ids[5], ids[4]]);
        store.db.execute(
            "INSERT INTO memory_vectors(memory_id,model,dimensions,vector,updated_at)
             SELECT memory_id,'model-b',dimensions,?1,updated_at FROM memory_vectors WHERE model='model-a'",
            params![crate::embedding::encode_vector(&fake_vector("咖啡"))],
        )?;
        settings.vector.model = "model-b".into();
        store.apply_settings(settings);
        store.set_providers(Some(Arc::new(FakeEmbedder)), None);
        assert!(ranked(&store)?.is_empty());
        Ok(())
    }

    /// ① 词面完全不重叠、但语义相近（假向量同义词）的记忆能被向量路由召回。
    #[test]
    fn vector_route_recalls_semantically_similar_memories() -> Result<()> {
        let mut store = Store::open_with(
            Path::new(":memory:"),
            "test".into(),
            vector_settings("fake"),
        )?;
        store.set_providers(Some(Arc::new(FakeEmbedder)), None);
        let target = store.write("单车 需要 定期 打气", "fact", 0.5)?;
        store.write("合同 模板 位于 共享盘", "fact", 0.5)?;
        store.write("海边 度假 行程", "fact", 0.5)?;
        let result = store.search("自行车 气压", None, 8, 10_000)?;
        assert!(result.vector_used);
        assert_eq!(result_ids(&result), [target.id]);
        Ok(())
    }

    #[test]
    fn only_matching_routes_contribute_to_hybrid_ranking() -> Result<()> {
        let mut settings = vector_settings("fake");
        let mut store = Store::open_with(Path::new(":memory:"), "test".into(), settings.clone())?;
        store.set_providers(Some(Arc::new(FakeEmbedder)), None);
        let exact = store.write("咖啡 豆子", "fact", 0.5)?;
        let synonym = store.write("拿铁 配方", "fact", 0.9)?;
        let lexical = store.write("豆子 烘焙", "fact", 0.5)?;
        let result = store.search("咖啡", None, 8, 1000)?;
        assert_eq!(result_ids(&result), [exact.id, synonym.id]);
        assert_eq!(result.hits[1].coverage, 0);
        assert_eq!(result.hits[1].matched_field, "vector");

        settings.vector.route_weights.vector = 0.0;
        store.apply_settings(settings.clone());
        store.set_providers(Some(Arc::new(FailingEmbedder)), None);
        let result = store.search("咖啡", None, 8, 1000)?;
        assert_eq!(result_ids(&result), [exact.id]);
        assert!(!result.vector_used && result.degraded.is_none());

        settings.vector.route_weights.vector = 1.0;
        settings.vector.route_weights.lexical = 0.0;
        settings.vector.route_weights.coverage = 0.0;
        store.apply_settings(settings);
        store.set_providers(Some(Arc::new(FakeEmbedder)), None);
        let result = store.search("咖啡 豆子 烘焙", None, 8, 1000)?;
        assert_eq!(result_ids(&result), [synonym.id, exact.id]);
        assert!(!result_ids(&result).contains(&lexical.id));
        Ok(())
    }

    #[test]
    fn historical_bot_recall_uses_local_search_and_selected_sources() -> Result<()> {
        let mut store = Store::open_with(
            Path::new(":memory:"),
            "test".into(),
            vector_settings("fake"),
        )?;
        store.set_providers(Some(Arc::new(FakeEmbedder)), None);
        let mut ids = Vec::new();
        for (source, text) in [
            ("Archive-current", "单车 需要 定期 打气"),
            ("新导入[*]", "单车 的 轮胎 需要 打气"),
            ("新导入*", "单车 很久 没有 打气"),
        ] {
            let memory = store.write(text, "fact", 0.5)?;
            store.db.execute(
                "UPDATE memories SET logical_key=?1 WHERE id=?2",
                params![format!("livingmemory/{source}/fixture"), memory.id],
            )?;
            ids.push(memory.id);
        }
        assert_eq!(
            store.history_sources()?,
            ["Archive-current", "新导入*", "新导入[*]"]
        );
        let recall = |history_sources: &[String]| {
            store.search_in_scope(
                SearchScope {
                    namespace: "other",
                    history_sources,
                    ..Default::default()
                },
                &SearchQuery::new("单车", SearchOptions::default()),
                Some("summary"),
                8,
                10_000,
            )
        };
        assert!(recall(&[])?.hits.is_empty());
        let only_current = recall(&["Archive-current".into()])?;
        assert!(!only_current.vector_used);
        assert!(!only_current.reranked);
        assert_eq!(result_ids(&only_current), [ids[0]]);
        let both = recall(&["Archive-current".into(), "新导入[*]".into()])?;
        assert_eq!(
            result_ids(&both).into_iter().collect::<HashSet<_>>(),
            HashSet::from([ids[0], ids[1]])
        );
        Ok(())
    }

    /// ② 关闭向量时排序与得分与默认（升级前）路径完全一致。
    #[test]
    fn disabled_vector_keeps_lexical_scores_unchanged() -> Result<()> {
        let db = TempDatabase::new("vector-off");
        let default_store = Store::open_with(&db.0, "test".into(), Settings::default())?;
        for (content, importance) in [
            ("alpha 检索", 0.3),
            ("alpha beta 检索", 0.9),
            ("gamma", 0.5),
        ] {
            default_store.write(content, "fact", importance)?;
        }
        let mut settings = Settings::default();
        settings.vector.enabled = false;
        settings.rerank.enabled = false;
        let disabled = Store::open_with(&db.0, "test".into(), settings)?;
        let baseline = default_store.search("alpha 检索", None, 8, 10_000)?;
        let result = disabled.search("alpha 检索", None, 8, 10_000)?;
        assert!(!result.vector_used);
        assert!(!result.reranked);
        assert!(result.degraded.is_none());
        assert_eq!(result_ids(&result), result_ids(&baseline));
        for (left, right) in baseline.hits.iter().zip(result.hits.iter()) {
            assert_eq!(left.memory.id(), right.memory.id());
            // 得分含按调用时刻计算的时效衰减，两次检索的时间差会带来极小差异。
            assert!((left.score - right.score).abs() < 1e-6);
        }
        Ok(())
    }

    /// ③ 嵌入服务失败：写入照常成功并标记原因，检索降级为词法。
    #[test]
    fn embedding_failures_degrade_search_and_do_not_block_writes() -> Result<()> {
        let db = TempDatabase::new("vector-fail");
        let mut store = Store::open_with(&db.0, "test".into(), vector_settings("fake"))?;
        store.set_providers(Some(Arc::new(FailingEmbedder)), None);
        let memory = store.write("alpha 记忆", "fact", 0.5)?;
        let status = serde_json::to_value(&memory)?;
        assert_eq!(status["vector_embedded"], false);
        assert!(status["vector_error"].is_string());
        assert!(store.get(memory.id)?.is_some());
        let result = store.search("alpha", None, 8, 10_000)?;
        assert_eq!(result.degraded.as_deref(), Some("embedding_unavailable"));
        assert!(!result.vector_used);
        let baseline = Store::open_with(&db.0, "test".into(), Settings::default())?
            .search("alpha", None, 8, 10_000)?;
        assert_eq!(result_ids(&result), result_ids(&baseline));
        assert!((result.hits[0].score - baseline.hits[0].score).abs() < 1e-6);
        assert_eq!(vector_row_count(&store)?, 0);
        Ok(())
    }

    /// ④ strict 的「全部词命中」不被语义近似放宽。
    #[test]
    fn strict_search_is_not_relaxed_by_vector_candidates() -> Result<()> {
        let mut store = Store::open_with(
            Path::new(":memory:"),
            "test".into(),
            vector_settings("fake"),
        )?;
        store.set_providers(Some(Arc::new(FakeEmbedder)), None);
        let partial = store.write("单车的保养方法", "fact", 0.5)?;
        let full = store.write("自行车保养指南", "fact", 0.5)?;
        let options = SearchOptions {
            strict: true,
            ..SearchOptions::default()
        };
        let result = store.search_in_mode("test", "自行车 保养", None, 8, 10_000, options)?;
        assert!(result.vector_used);
        assert_eq!(result_ids(&result), [full.id]);
        assert!(!result.hits.iter().any(|hit| hit.memory.id() == partial.id));
        Ok(())
    }

    #[test]
    fn identifier_search_rejects_similar_memories_with_a_different_id() -> Result<()> {
        let mut store = Store::open_with(
            Path::new(":memory:"),
            "test".into(),
            vector_settings("fake"),
        )?;
        store.set_providers(Some(Arc::new(FakeEmbedder)), None);
        let wanted = store.write("@Nori 的合同 A123", "fact", 0.5)?;
        store.write("@Nori 的协议 A124", "fact", 0.5)?;
        let result = store.search_in_mode(
            "test",
            "Nori 合同 A123",
            None,
            8,
            10_000,
            SearchOptions::default(),
        )?;
        assert!(result.vector_used);
        assert_eq!(result_ids(&result), [wanted.id]);
        Ok(())
    }

    /// ⑤ 向量候选只取同命名空间，不串作用域。
    #[test]
    fn vector_candidates_stay_inside_the_namespace() -> Result<()> {
        let db = TempDatabase::new("vector-scope");
        let mut first = Store::open_with(&db.0, "test".into(), vector_settings("fake"))?;
        first.set_providers(Some(Arc::new(FakeEmbedder)), None);
        first.write("单车 保养", "fact", 0.5)?;
        let mut other = Store::open_with(&db.0, "other".into(), vector_settings("fake"))?;
        other.set_providers(Some(Arc::new(FakeEmbedder)), None);
        let result = other.search("自行车", None, 8, 10_000)?;
        assert!(result.vector_used);
        assert!(result.hits.is_empty());
        Ok(())
    }

    /// ⑥ 换模型后旧向量不参与检索。
    #[test]
    fn vectors_are_filtered_by_model() -> Result<()> {
        let db = TempDatabase::new("vector-model");
        let mut old = Store::open_with(&db.0, "test".into(), vector_settings("model-a"))?;
        old.set_providers(Some(Arc::new(FakeEmbedder)), None);
        old.write("单车 保养", "fact", 0.5)?;
        let mut new = Store::open_with(&db.0, "test".into(), vector_settings("model-b"))?;
        new.set_providers(Some(Arc::new(FakeEmbedder)), None);
        assert!(new.search("自行车", None, 8, 10_000)?.hits.is_empty());
        assert_eq!(old.search("自行车", None, 8, 10_000)?.hits.len(), 1);
        Ok(())
    }

    /// ⑦ 精排只重排 top_n；非法返回保持原序且 reranked=false。
    #[test]
    fn rerank_only_reorders_the_top_n_and_ignores_invalid_output() -> Result<()> {
        let db = TempDatabase::new("rerank");
        let mut settings = Settings::default();
        settings.rerank.enabled = true;
        settings.rerank.base_url = "http://127.0.0.1:9/v1".into();
        settings.rerank.model = "fake".into();
        settings.rerank.top_n = 2;
        let mut store = Store::open_with(&db.0, "test".into(), settings)?;
        for content in ["alpha one", "alpha two", "alpha three", "alpha four"] {
            store.write(content, "fact", 0.5)?;
        }
        let baseline = store.search("alpha", None, 8, 10_000)?;
        assert!(!baseline.reranked);
        let mut expected = result_ids(&baseline);
        expected[..2].reverse();
        store.set_providers(None, Some(Arc::new(ReverseRerank)));
        let reranked = store.search("alpha", None, 8, 10_000)?;
        assert!(reranked.reranked);
        assert_eq!(result_ids(&reranked), expected);
        store.set_providers(None, Some(Arc::new(InvalidRerank)));
        let invalid = store.search("alpha", None, 8, 10_000)?;
        assert!(!invalid.reranked);
        assert_eq!(result_ids(&invalid), result_ids(&baseline));
        Ok(())
    }

    /// ⑧ 更新正文后向量重算，删除记忆后向量消失。
    #[test]
    fn vectors_follow_updates_and_deletes() -> Result<()> {
        let mut store = Store::open_with(
            Path::new(":memory:"),
            "test".into(),
            vector_settings("fake"),
        )?;
        store.set_providers(Some(Arc::new(FakeEmbedder)), None);
        let memory = store.write("单车 保养", "fact", 0.5)?;
        assert_eq!(vector_row_count(&store)?, 1);
        assert_eq!(store.search("自行车", None, 8, 10_000)?.hits.len(), 1);
        let updated = store
            .update(memory.id, "合同 模板")?
            .expect("updated memory");
        assert_eq!(serde_json::to_value(&updated)?["vector_embedded"], true);
        assert_eq!(vector_row_count(&store)?, 1);
        assert!(store.search("自行车", None, 8, 10_000)?.hits.is_empty());
        assert_eq!(store.search("协议", None, 8, 10_000)?.hits.len(), 1);
        assert!(store.delete(memory.id)?);
        assert_eq!(vector_row_count(&store)?, 0);
        Ok(())
    }

    #[test]
    fn inferred_edges_are_scoped_and_removed_on_target_change() -> Result<()> {
        let mut store = Store::open_with(
            Path::new(":memory:"),
            "main".into(),
            vector_settings("fake"),
        )?;
        store.set_providers(Some(Arc::new(FakeEmbedder)), None);
        let target = store.write("单车", "fact", 0.5)?;
        store.remember("other", "batch", "自行车", &[])?;
        store
            .write_keyed("livingmemory/Test/atom/9", None, "单车", "fact", 0.5, None)?
            .unwrap();
        let source = store.write("自行车", "fact", 0.5)?;
        let edge_count = || {
            store.db.query_row(
                "SELECT count(*) FROM graph_edges WHERE origin='vector'",
                [],
                |r| r.get::<_, i64>(0),
            )
        };
        assert_eq!(edge_count()?, 1);
        let view = store.graph_view("", None, 10)?;
        assert_eq!(view["edges"][0]["relation"], "similar");
        assert_eq!(view["edges"][0]["memory_id"], source.id);
        store.update(target.id, "合同")?;
        assert_eq!(edge_count()?, 0);
        Ok(())
    }

    /// ⑨ v7 → v8 迁移保留记忆并建出向量表。
    #[test]
    fn migrating_v7_database_keeps_memories() -> Result<()> {
        let db = TempDatabase::new("migrate-v8");
        let old = Connection::open(&db.0)?;
        crate::database::reference_schema(&old, 7)?;
        old.execute(
            "INSERT INTO memories(namespace,kind,content,normalized,terms,importance)
                     VALUES ('test','fact','迁移 alpha','迁移 alpha','迁移 alpha',0.5)",
            [],
        )?;
        let id = old.last_insert_rowid();
        drop(old);
        let reopened = Store::open_with(&db.0, "test".into(), Settings::default())?;
        assert_eq!(
            reopened.get(id)?.map(|memory| memory.content),
            Some("迁移 alpha".into())
        );
        assert_eq!(
            reopened.graph_view("", None, 10)?["nodes"][0]["memory_id"],
            id
        );
        let version: u32 = reopened
            .db
            .query_row("PRAGMA user_version", [], |row| row.get(0))?;
        assert_eq!(version, SCHEMA_VERSION);
        let table: i64 = reopened.db.query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'memory_vectors'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(table, 1);
        Ok(())
    }

    /// 手动基准：2048 条向量记忆、8 个并发读者，比较关闭/开启向量路由的 P50/P95。
    /// 默认忽略，避免常规 `cargo test` 变慢；用 `cargo test -- --ignored bench_vector` 运行。
    #[test]
    #[ignore = "manual benchmark: 2048 memories, 8 concurrent readers"]
    fn bench_vector_route_p95() -> Result<()> {
        use std::time::Instant;

        struct BigEmbedder;
        impl crate::embedding::EmbeddingProvider for BigEmbedder {
            fn embed(&self, texts: &[String]) -> std::result::Result<Vec<Vec<f32>>, String> {
                Ok(texts
                    .iter()
                    .map(|text| {
                        let mut vector = vec![0.0f32; 384];
                        for (index, byte) in text.bytes().enumerate() {
                            vector[index % 384] += f32::from(byte);
                        }
                        vector
                    })
                    .collect())
            }
        }

        let db = TempDatabase::new("bench-vector");
        let mut settings = Settings::default();
        settings.vector.enabled = true;
        settings.vector.model = "fake".into();
        settings.vector.dimensions = Some(384);
        let mut store = Store::open_with(&db.0, "test".into(), settings)?;
        store.set_providers(Some(Arc::new(BigEmbedder)), None);
        for index in 0..2048 {
            store.write_with_context(
                &format!("记忆 {index} 主题 {}", index % 23),
                "fact",
                0.5,
                None,
                MemType::Factual,
            )?;
        }
        drop(store);

        let measure = |enabled: bool| -> Result<(f64, f64, usize)> {
            let mut handles = Vec::new();
            for worker in 0..8 {
                let path = db.0.clone();
                handles.push(std::thread::spawn(move || -> Result<Vec<f64>> {
                    let mut settings = Settings::default();
                    settings.vector.enabled = enabled;
                    settings.vector.model = "fake".into();
                    let mut store = Store::open_with(&path, "test".into(), settings)?;
                    if enabled {
                        store.set_providers(Some(Arc::new(BigEmbedder)), None);
                    }
                    let mut samples = Vec::new();
                    for round in 0..20 {
                        let query = format!("主题 {}", (worker * 3 + round) % 23);
                        let start = Instant::now();
                        let result = store.search(&query, None, 10, 2_000)?;
                        samples.push(start.elapsed().as_secs_f64() * 1_000.0);
                        assert!(!result.hits.is_empty());
                    }
                    Ok(samples)
                }));
            }
            let mut samples = Vec::new();
            for handle in handles {
                samples.extend(handle.join().expect("benchmark worker panicked")?);
            }
            samples.sort_by(f64::total_cmp);
            let percentile = |fraction: f64| samples[(samples.len() as f64 * fraction) as usize];
            Ok((percentile(0.5), percentile(0.95), samples.len()))
        };

        let (baseline_p50, baseline_p95, count) = measure(false)?;
        let (vector_p50, vector_p95, _) = measure(true)?;
        let (single_p50, single_p95) = {
            let mut settings = Settings::default();
            settings.vector.enabled = true;
            settings.vector.model = "fake".into();
            let mut store = Store::open_with(&db.0, "test".into(), settings)?;
            store.set_providers(Some(Arc::new(BigEmbedder)), None);
            let mut samples = Vec::new();
            for round in 0..20 {
                let start = Instant::now();
                let _ = store.search(&format!("主题 {round}"), None, 10, 2_000)?;
                samples.push(start.elapsed().as_secs_f64() * 1_000.0);
            }
            samples.sort_by(f64::total_cmp);
            (samples[10], samples[19])
        };
        println!(
            "bench 2048 memories x 8 readers x {count} queries: \
             lexical p50={baseline_p50:.2}ms p95={baseline_p95:.2}ms; \
             vector p50={vector_p50:.2}ms p95={vector_p95:.2}ms; \
             single-reader vector p50={single_p50:.2}ms p95={single_p95:.2}ms"
        );
        {
            let mut settings = Settings::default();
            settings.vector.enabled = true;
            settings.vector.model = "fake".into();
            let mut probe = Store::open_with(&db.0, "test".into(), settings)?;
            probe.set_providers(Some(Arc::new(BigEmbedder)), None);
            let _ = probe.vector_route(
                SearchScope::local("test"),
                None,
                &SearchQuery::new("主题 3", SearchOptions::default()),
            )?;
            let start = Instant::now();
            for round in 0..20 {
                let _ = probe.vector_route(
                    SearchScope::local("test"),
                    None,
                    &SearchQuery::new(&format!("主题 {round}"), SearchOptions::default()),
                )?;
            }
            println!(
                "vector_route alone: {:.2}ms/query",
                start.elapsed().as_secs_f64() * 1_000.0 / 20.0
            );
        }
        Ok(())
    }
}
