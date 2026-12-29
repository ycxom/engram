//! Tunable runtime settings that live in the configuration file next to the
//! tokens and the listen address. Every field has a default, so a
//! configuration file may omit the whole `settings` object.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::store::MemType;

mod features;
pub use features::FeatureSettings;

/// Ranking formula: `relevance * w_r + importance * w_i + freshness * w_f`, where
/// `relevance` fuses the BM25 rank and the query-term coverage rank, and
/// `freshness = exp(-decay * days_since_last_seen)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SearchSettings {
    /// Weight of the lexical relevance term. Weights are normalised, so only
    /// their ratios matter.
    pub weight_relevance: f64,
    /// Weight of the importance value supplied when the memory was written.
    pub weight_importance: f64,
    /// Weight of the freshness term.
    pub weight_freshness: f64,
    /// Decay per day since `last_seen_at`: `0` disables freshness, `0.01` is
    /// the default (about 69 days half-life), `0.69` is a one-day half-life.
    pub freshness_decay: f64,
    /// Candidates taken from the full-text index before coverage ranking.
    pub candidate_limit: u32,
}

impl Default for SearchSettings {
    fn default() -> Self {
        Self {
            weight_relevance: 0.5,
            weight_importance: 0.25,
            weight_freshness: 0.25,
            freshness_decay: 0.01,
            candidate_limit: 128,
        }
    }
}

impl SearchSettings {
    pub fn validate(&self) -> Result<(), String> {
        let weights = [
            self.weight_relevance,
            self.weight_importance,
            self.weight_freshness,
        ];
        if weights.iter().any(|w| !w.is_finite() || *w < 0.0) {
            return Err("search.weight_relevance, search.weight_importance and search.weight_freshness must be finite numbers >= 0".into());
        }
        if !weights.iter().any(|&weight| weight > 0.0) {
            return Err("search weights must not all be 0".into());
        }
        check(self.freshness_decay, 0.0..=1.0, "search.freshness_decay")?;
        check(self.candidate_limit, 1..=10_000, "search.candidate_limit")
    }

    /// Normalised `(relevance, importance, freshness)` weights summing to 1.
    pub fn weights(&self) -> (f64, f64, f64) {
        let max = self
            .weight_relevance
            .max(self.weight_importance)
            .max(self.weight_freshness);
        let relevance = self.weight_relevance / max;
        let importance = self.weight_importance / max;
        let freshness = self.weight_freshness / max;
        let total = relevance + importance + freshness;
        (relevance / total, importance / total, freshness / total)
    }

    /// Freshness in `0..=1` for a memory last seen `age_seconds` ago.
    pub fn freshness(&self, age_seconds: i64) -> f64 {
        if self.freshness_decay <= 0.0 {
            return 1.0;
        }
        (-(self.freshness_decay) * age_seconds.max(0) as f64 / 86_400.0).exp()
    }
}

fn check<T: PartialOrd + std::fmt::Display + Copy>(
    value: T,
    range: std::ops::RangeInclusive<T>,
    field: &str,
) -> Result<(), String> {
    if range.contains(&value) {
        Ok(())
    } else {
        Err(format!(
            "{field} must be between {} and {}",
            range.start(),
            range.end()
        ))
    }
}

/// Upper bounds accepted from clients and from the configuration file itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    /// Maximum characters accepted for a single memory body (`memory_write`
    /// and the admin page). Existing longer records stay readable.
    pub content_chars: usize,
    /// Maximum characters accepted for a search query.
    pub query_chars: usize,
    /// Maximum number of search results per request.
    pub search_limit: u32,
    /// Maximum total characters of memory bodies returned by one search.
    pub search_max_chars: usize,
    /// Maximum number of memories returned by `memory_list` and the admin list.
    pub list_limit: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            content_chars: 16_000,
            query_chars: 1_024,
            search_limit: 20,
            search_max_chars: 16_000,
            list_limit: 50,
        }
    }
}

impl Limits {
    pub fn validate(&self) -> Result<(), String> {
        check(self.content_chars, 1..=100_000, "limits.content_chars")?;
        check(self.query_chars, 1..=8_192, "limits.query_chars")?;
        check(self.search_limit, 1..=100, "limits.search_limit")?;
        check(
            self.search_max_chars,
            1..=100_000,
            "limits.search_max_chars",
        )?;
        check(self.list_limit, 1..=500, "limits.list_limit")
    }
}

/// Limits of the Engram bot API. Keep the original configuration keys for compatibility.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AstrBotSettings {
    /// Default number of memories returned by `/engram/recall`.
    pub recall_limit: u32,
    /// Default character budget of `/engram/recall`.
    pub recall_max_chars: usize,
    /// Maximum source messages accepted by `/engram/remember`.
    pub batch_messages: u32,
    /// Maximum characters of one source message.
    pub message_chars: usize,
    /// Source messages returned per `/engram/evidence` page.
    pub evidence_page_size: u32,
}

impl Default for AstrBotSettings {
    fn default() -> Self {
        Self {
            recall_limit: 8,
            recall_max_chars: 2_000,
            batch_messages: 120,
            message_chars: 4_096,
            evidence_page_size: 4,
        }
    }
}

impl AstrBotSettings {
    pub fn validate(&self) -> Result<(), String> {
        check(self.recall_limit, 1..=100, "astrbot.recall_limit")?;
        check(
            self.recall_max_chars,
            1..=100_000,
            "astrbot.recall_max_chars",
        )?;
        check(self.batch_messages, 1..=1_000, "astrbot.batch_messages")?;
        check(self.message_chars, 1..=100_000, "astrbot.message_chars")?;
        check(
            self.evidence_page_size,
            1..=100,
            "astrbot.evidence_page_size",
        )
    }
}

/// 多账号共享组：把同一个 bot 在不同平台的账号、或同一个人在不同平台上的
/// 账号编成一组，组内账号共享同一份记忆。`enabled = false` 时全部分组失效，
/// 等价于每个账号各自独立一组（严格隔离，与升级前一致）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AccountsSettings {
    /// 分组总开关。关闭后 `groups` 被忽略，请求里的 bot/sender_account 仍按原值参与命名空间
    /// （即退化为按账号本身隔离）。
    pub enabled: bool,
    /// 共享组列表，为空表示每个账号各自独立。
    pub groups: Vec<AccountGroup>,
}

/// 一个共享组：`members` 为 `<platform>:<id>` 形式的平台账号。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountGroup {
    /// 组名，字母数字与 `-_.`，1–64 字符，全局唯一。
    pub name: String,
    /// 组成员账号，形如 `qq:123456789`、`telegram:engram_bot`。
    pub members: Vec<String>,
    /// 组内成员跨群聊共享记忆。默认关闭：只在同一会话内共享。
    #[serde(default)]
    pub share_across_chats: bool,
}

impl Default for AccountsSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            groups: Vec::new(),
        }
    }
}

/// 组名允许的字符：ASCII 字母数字与 `-_.`，长度 1–64。
pub(crate) fn valid_group_name(name: &str) -> bool {
    (1..=64).contains(&name.chars().count())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// 成员格式 `<platform>:<id>`：platform 为小写字母数字，id 为 1–128 字符且不含控制字符。
pub fn valid_member(member: &str) -> bool {
    let Some((platform, id)) = member.split_once(':') else {
        return false;
    };
    !platform.is_empty()
        && platform
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && (1..=128).contains(&id.chars().count())
        && !id.chars().any(char::is_control)
}

impl AccountsSettings {
    pub fn validate(&self) -> Result<(), String> {
        let mut names = HashSet::new();
        let mut owners: HashMap<&str, &str> = HashMap::new();
        for group in &self.groups {
            if !valid_group_name(&group.name) {
                return Err(format!(
                    "accounts: 组名 {:?} 非法，只允许字母数字与 -_.（1-64 字符）",
                    group.name
                ));
            }
            if !names.insert(group.name.as_str()) {
                return Err(format!("accounts: 组名 {:?} 重复", group.name));
            }
            for member in &group.members {
                if !valid_member(member) {
                    return Err(format!(
                        "accounts: 组 {:?} 的成员 {:?} 非法，必须是 <platform>:<id>（platform 为小写字母数字，id 1-128 字符且不含控制字符）",
                        group.name, member
                    ));
                }
                if let Some(previous) = owners.insert(member.as_str(), group.name.as_str()) {
                    return Err(format!(
                        "accounts: 账号 {:?} 同时出现在组 {:?} 与组 {:?} 中",
                        member, previous, group.name
                    ));
                }
            }
        }
        Ok(())
    }

    /// 账号所属的组；`enabled = false` 时一律返回 `None`（分组失效）。
    pub fn group_of(&self, member: &str) -> Option<&AccountGroup> {
        if !self.enabled {
            return None;
        }
        self.groups
            .iter()
            .find(|group| group.members.iter().any(|candidate| candidate == member))
    }

    /// 账号所在组是否开启「跨群聊共享」；账号不在任何组时返回 `false`。
    pub fn shares_across_chats(&self, member: &str) -> bool {
        self.group_of(member)
            .is_some_and(|group| group.share_across_chats)
    }
}

/// Request body limits of the HTTP transports.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BodySettings {
    /// Maximum request body on `/mcp` and `/sse` messages.
    pub mcp_bytes: usize,
    /// Maximum request body on `/engram/*` (image descriptions have a separate limit).
    pub astrbot_bytes: usize,
}

impl Default for BodySettings {
    fn default() -> Self {
        Self {
            mcp_bytes: 256 * 1024,
            astrbot_bytes: 4 * 1024 * 1024,
        }
    }
}

impl BodySettings {
    pub fn validate(&self) -> Result<(), String> {
        check(self.mcp_bytes, 1..=64 * 1024 * 1024, "body.mcp_bytes")?;
        check(
            self.astrbot_bytes,
            1..=256 * 1024 * 1024,
            "body.astrbot_bytes",
        )
    }
}

/// One memory type's decay policy inside [`LifecycleTypes`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TypeDecay {
    /// Daily decay rate of the `recency` term: `exp(-rate * days)`.
    /// `0` disables decay for this type, `0.005` keeps a memory fresh for
    /// months, `0.10` halves it in about a week.
    pub decay_rate_per_day: f64,
}

impl Default for TypeDecay {
    fn default() -> Self {
        Self {
            decay_rate_per_day: 0.01,
        }
    }
}

/// Per-type decay rates, one entry per [`MemType`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LifecycleTypes {
    /// 事件：快速衰减，旧对话很快不再新鲜。
    pub episodic: TypeDecay,
    /// 计划：衰减最快，且 `valid_until` 到期后作废。
    pub planned: TypeDecay,
    /// 事实：稳定知识，几乎不衰减。
    pub factual: TypeDecay,
    /// 关系：人物关系，缓慢衰减。
    pub relational: TypeDecay,
    /// 偏好：喜好习惯，中速衰减。
    pub preference: TypeDecay,
}

impl Default for LifecycleTypes {
    fn default() -> Self {
        Self {
            episodic: TypeDecay {
                decay_rate_per_day: 0.05,
            },
            planned: TypeDecay {
                decay_rate_per_day: 0.10,
            },
            factual: TypeDecay {
                decay_rate_per_day: 0.005,
            },
            relational: TypeDecay {
                decay_rate_per_day: 0.01,
            },
            preference: TypeDecay {
                decay_rate_per_day: 0.02,
            },
        }
    }
}

impl LifecycleTypes {
    pub fn validate(&self) -> Result<(), String> {
        for (field, decay) in [
            ("episodic", &self.episodic),
            ("planned", &self.planned),
            ("factual", &self.factual),
            ("relational", &self.relational),
            ("preference", &self.preference),
        ] {
            if !decay.decay_rate_per_day.is_finite() || decay.decay_rate_per_day < 0.0 {
                return Err(format!(
                    "lifecycle.types.{field}.decay_rate_per_day must be a finite number >= 0"
                ));
            }
        }
        Ok(())
    }

    /// The decay rate configured for one memory type.
    pub fn decay_rate(&self, mem_type: MemType) -> f64 {
        match mem_type {
            MemType::Episodic => self.episodic.decay_rate_per_day,
            MemType::Planned => self.planned.decay_rate_per_day,
            MemType::Factual => self.factual.decay_rate_per_day,
            MemType::Relational => self.relational.decay_rate_per_day,
            MemType::Preference => self.preference.decay_rate_per_day,
        }
    }
}

/// Memory lifecycle policy: per-type decay plus Planned expiry.
/// 接在 `settings.lifecycle` 段下；`enabled = false` 时回退到全局
/// `search.freshness_decay` 衰减与 v6 有效期语义（保持兼容）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LifecycleSettings {
    /// Turn the per-type decay and Planned expiry rules on. When `false` the
    /// ranking uses the global `search.freshness_decay` and `valid_until`
    /// keeps its plain v6 meaning for every type.
    pub enabled: bool,
    /// Decay rates per memory type.
    pub types: LifecycleTypes,
    /// Grace days after a Planned memory's `valid_until` before it counts as
    /// expired. A Planned memory without `valid_until` never expires.
    pub planned_expiry_grace_days: i64,
}

impl Default for LifecycleSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            types: LifecycleTypes::default(),
            planned_expiry_grace_days: 3,
        }
    }
}

impl LifecycleSettings {
    pub fn validate(&self) -> Result<(), String> {
        self.types.validate()?;
        check(
            self.planned_expiry_grace_days,
            0..=3_650,
            "lifecycle.planned_expiry_grace_days",
        )
    }

    /// Per-type freshness in `0..=1` for a memory last seen `age_seconds` ago:
    /// `exp(-decay_rate_per_day * days)`.
    pub fn freshness(&self, mem_type: MemType, age_seconds: i64) -> f64 {
        (-self.types.decay_rate(mem_type) * age_seconds.max(0) as f64 / 86_400.0).exp()
    }

    /// Grace days applied to a Planned `valid_until`; `0` when the lifecycle
    /// is disabled so expiry falls back to the plain v6 rule.
    pub fn planned_grace_days(&self) -> i64 {
        if self.enabled {
            self.planned_expiry_grace_days
        } else {
            0
        }
    }
}

/// Relative weights of the three recall routes in the RRF fusion. Only the
/// ratios matter; a zero weight disables that route. Defaults to 1 for all.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RouteWeights {
    pub lexical: f64,
    pub coverage: f64,
    pub vector: f64,
}

impl Default for RouteWeights {
    fn default() -> Self {
        Self {
            lexical: 1.0,
            coverage: 1.0,
            vector: 1.0,
        }
    }
}

impl RouteWeights {
    fn validate(&self) -> Result<(), String> {
        let weights = [self.lexical, self.coverage, self.vector];
        if weights.iter().any(|w| !w.is_finite() || *w < 0.0) {
            return Err(
                "vector.route_weights.lexical, .coverage and .vector must be finite numbers >= 0"
                    .into(),
            );
        }
        if !weights.iter().any(|&weight| weight > 0.0) {
            return Err("vector.route_weights must not all be 0".into());
        }
        Ok(())
    }
}

/// OpenAI-compatible embeddings endpoint used for the vector recall route and
/// for embedding memories on write. Disabled by default: everything then keeps
/// the lexical-only behaviour.
/// Wire protocol used by external vector, rerank/chat, and vision endpoints.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApiFormat {
    #[default]
    Openai,
    Gemini,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VectorSettings {
    pub enabled: bool,
    pub api_format: ApiFormat,
    /// Base URL of the endpoint, e.g. `https://api.openai.com/v1` or `https://generativelanguage.googleapis.com`.
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    /// Optional requested dimensionality forwarded to the endpoint.
    pub dimensions: Option<usize>,
    /// Number of vector candidates kept after the cosine threshold.
    pub top_k: u32,
    /// Minimum cosine similarity for a vector candidate.
    pub min_cosine: f64,
    /// Maximum vectors per batch for an exact scan above the cache budget.
    /// All eligible vectors are scored, regardless of update time.
    pub candidate_limit: u32,
    /// Minimum number of vectors for HNSW search. Zero disables HNSW.
    pub hnsw_threshold: u32,
    /// HNSW search breadth.
    pub hnsw_ef: u32,
    /// Use i8 scores during HNSW search, then rescore candidates with f32.
    pub quantize: bool,
    /// Vector cache budget in MiB. Larger sets use batched exact scans.
    pub cache_mb: u32,
    pub timeout_seconds: u64,
    /// Texts per embeddings request when embedding batches.
    pub batch_size: u32,
    /// Embed memories on write and refresh them on update.
    pub embed_on_write: bool,
    /// Queue write-time embeddings instead of waiting for the model. Neither
    /// mode holds the write lock during the model call.
    pub async_write: bool,
    pub route_weights: RouteWeights,
}

impl Default for VectorSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            api_format: ApiFormat::Openai,
            base_url: String::new(),
            api_key: String::new(),
            model: String::new(),
            dimensions: None,
            top_k: 30,
            min_cosine: 0.35,
            candidate_limit: 5_000,
            hnsw_threshold: 100_000,
            hnsw_ef: 128,
            quantize: false,
            cache_mb: 256,
            timeout_seconds: 30,
            batch_size: 32,
            embed_on_write: true,
            async_write: false,
            route_weights: RouteWeights::default(),
        }
    }
}

impl VectorSettings {
    pub fn validate(&self) -> Result<(), String> {
        if self.enabled {
            if self.base_url.trim().is_empty() {
                return Err("vector.base_url is required when vector.enabled is true".into());
            }
            if !(self.base_url.starts_with("http://") || self.base_url.starts_with("https://")) {
                return Err("vector.base_url must start with http:// or https://".into());
            }
            if self.model.trim().is_empty() {
                return Err("vector.model is required when vector.enabled is true".into());
            }
        }
        if let Some(dimensions) = self.dimensions {
            check(dimensions, 1..=8_192, "vector.dimensions")?;
        }
        check(self.top_k, 1..=200, "vector.top_k")?;
        check(self.min_cosine, 0.0..=1.0, "vector.min_cosine")?;
        check(self.candidate_limit, 1..=200_000, "vector.candidate_limit")?;
        check(self.hnsw_threshold, 0..=10_000_000, "vector.hnsw_threshold")?;
        check(self.hnsw_ef, 1..=4_096, "vector.hnsw_ef")?;
        check(self.cache_mb, 1..=8_192, "vector.cache_mb")?;
        check(self.timeout_seconds, 1..=600, "vector.timeout_seconds")?;
        check(self.batch_size, 1..=256, "vector.batch_size")?;
        self.route_weights.validate()
    }
}

/// Optional LLM reranker applied to the fused candidates. A rerank failure
/// never fails the search; results keep the fused order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RerankSettings {
    pub enabled: bool,
    pub api_format: ApiFormat,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    /// Leading candidates whose internal order the model may rewrite.
    pub top_n: u32,
    pub timeout_seconds: u64,
}

impl Default for RerankSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            api_format: ApiFormat::Openai,
            base_url: String::new(),
            api_key: String::new(),
            model: String::new(),
            top_n: 10,
            timeout_seconds: 30,
        }
    }
}

impl RerankSettings {
    pub fn validate(&self) -> Result<(), String> {
        if self.enabled {
            if self.base_url.trim().is_empty() {
                return Err("rerank.base_url is required when rerank.enabled is true".into());
            }
            if !(self.base_url.starts_with("http://") || self.base_url.starts_with("https://")) {
                return Err("rerank.base_url must start with http:// or https://".into());
            }
            if self.model.trim().is_empty() {
                return Err("rerank.model is required when rerank.enabled is true".into());
            }
        }
        check(self.top_n, 1..=100, "rerank.top_n")?;
        check(self.timeout_seconds, 1..=600, "rerank.timeout_seconds")
    }
}

/// A missing model switch preserves the original opt-in through the reranker.
/// Automatic grants are evaluated at read time, never copied to manual profiles.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProfileSettings {
    pub model_enabled: Option<bool>,
    pub learning_enabled: bool,
    pub auto_create: bool,
    pub min_messages: usize,
    pub interval_seconds: u64,
    pub refresh_minutes: i64,
    pub auto_clients: Vec<String>,
    pub auto_mcp: bool,
    pub inject_clients: bool,
    pub inject_mcp: bool,
    pub learn_private: bool,
    pub learn_group: bool,
    pub inject_private: bool,
    pub inject_group: bool,
    pub scene_rules: Vec<ProfileSceneRule>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileSceneRule {
    pub conversation: String,
    #[serde(default)]
    pub adapter: String,
    pub learn: Option<bool>,
    pub inject: Option<bool>,
}

impl Default for ProfileSettings {
    fn default() -> Self {
        Self {
            model_enabled: None,
            learning_enabled: true,
            auto_create: false,
            min_messages: 3,
            interval_seconds: 60,
            refresh_minutes: 60,
            auto_clients: Vec::new(),
            auto_mcp: false,
            inject_clients: true,
            inject_mcp: true,
            learn_private: true,
            learn_group: false,
            inject_private: true,
            inject_group: false,
            scene_rules: Vec::new(),
        }
    }
}

impl ProfileSettings {
    /// Resolve each permission independently. An adapter-specific decision wins
    /// over a conversation-wide one regardless of configuration order.
    pub(crate) fn scene(&self, adapter: &str, conversation: &str, group: bool) -> (bool, bool) {
        let (mut learn, mut inject) = if group || conversation.starts_with("group:") {
            (self.learn_group, self.inject_group)
        } else {
            (self.learn_private, self.inject_private)
        };
        for key in ["", adapter] {
            if let Some(rule) = self
                .scene_rules
                .iter()
                .find(|r| r.conversation == conversation && r.adapter == key)
            {
                learn = rule.learn.unwrap_or(learn);
                inject = rule.inject.unwrap_or(inject);
            }
        }
        (learn, inject)
    }

    fn validate(&self) -> Result<(), String> {
        check(self.min_messages, 3..=12, "profiles.min_messages")?;
        check(self.interval_seconds, 5..=3600, "profiles.interval_seconds")?;
        check(self.refresh_minutes, 1..=10_080, "profiles.refresh_minutes")?;
        let mut seen = HashSet::new();
        if self
            .auto_clients
            .iter()
            .any(|name| name.trim().is_empty() || !seen.insert(name))
        {
            return Err("profiles.auto_clients 不能包含空名称或重复名称".into());
        }
        let mut scenes = HashSet::new();
        for rule in &self.scene_rules {
            if matches!(rule.conversation.as_str(), "" | "private:" | "group:")
                || [&rule.adapter, &rule.conversation].iter().any(|value| {
                    value.trim() != value.as_str()
                        || value.chars().count() > 512
                        || value.contains('*')
                        || value.chars().any(char::is_control)
                })
                || (rule.learn.is_none() && rule.inject.is_none())
                || !scenes.insert((&rule.adapter, &rule.conversation))
            {
                return Err("profiles.scene_rules 请填写唯一的会话与适配器组合，至少指定一项开关，不支持通配符。".into());
            }
        }
        Ok(())
    }
}

#[test]
fn profile_scene_inheritance_is_per_action_and_order_independent() {
    use serde_json::json;
    let specific = json!({"adapter":"demo","conversation":"group:1","learn":false});
    let shared = json!({"conversation":"group:1","learn":true,"inject":true});
    let mut profiles: ProfileSettings = serde_json::from_value(json!({
        "scene_rules":[specific, shared, {"conversation":"private:2","inject":false}]
    }))
    .unwrap();
    for _ in 0..2 {
        assert!(profiles.validate().is_ok());
        assert_eq!(profiles.scene("demo", "group:1", true), (false, true));
        assert_eq!(profiles.scene("other", "group:1", true), (true, true));
        assert_eq!(profiles.scene("demo", "group:2", false), (false, false));
        assert_eq!(profiles.scene("demo", "opaque", true), (false, false));
        assert_eq!(profiles.scene("demo", "private:2", false), (true, false));
        profiles.scene_rules.reverse();
    }
    for rules in [
        json!([shared, shared]),
        json!([{"conversation":"group:","learn":true}]),
        json!([{"conversation":"group:*","inject":true}]),
        json!([{"conversation":"private:1"}]),
        json!([{"conversation":"group:1","adapter":" demo","learn":true}]),
    ] {
        profiles.scene_rules = serde_json::from_value(rules).unwrap();
        assert!(profiles.validate().is_err());
    }
}

/// All tunable settings, nested under the `settings` key of the configuration file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub search: SearchSettings,
    pub limits: Limits,
    pub astrbot: AstrBotSettings,
    pub features: FeatureSettings,
    pub profiles: ProfileSettings,
    pub body: BodySettings,
    pub lifecycle: LifecycleSettings,
    pub vector: VectorSettings,
    pub rerank: RerankSettings,
    pub vision: crate::vision::VisionSettings,
    pub accounts: AccountsSettings,
    pub social: crate::social::SocialSettings,
}

impl Settings {
    pub fn profile_model_enabled(&self) -> bool {
        self.profiles.model_enabled.unwrap_or(self.rerank.enabled)
    }

    pub fn validate(&self) -> Result<(), String> {
        self.search.validate()?;
        self.limits.validate()?;
        self.astrbot.validate()?;
        self.body.validate()?;
        self.lifecycle.validate()?;
        self.vector.validate()?;
        self.rerank.validate()?;
        self.profiles.validate()?;
        if self.profile_model_enabled() && !self.rerank.enabled {
            let mut model = self.rerank.clone();
            model.enabled = true;
            model.validate().map_err(|_| {
                "profiles.model_enabled 需要在聊天模型中配置有效的服务地址和模型名称".to_owned()
            })?;
        }
        self.vision.validate()?;
        self.accounts.validate()?;
        self.social.validate()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_valid_and_match_documented_values() {
        let settings = Settings::default();
        settings.validate().unwrap();
        assert_eq!(settings.search.weights(), (0.5, 0.25, 0.25));
        assert_eq!(settings.limits.content_chars, 16_000);
        assert_eq!(settings.astrbot.batch_messages, 120);
    }

    #[test]
    fn profile_policy_requires_explicit_creation_and_distinct_grantees() {
        use serde_json::json;
        let legacy = Settings::default();
        assert!(!legacy.profiles.auto_create && !legacy.profile_model_enabled());
        assert!(legacy.profiles.auto_clients.is_empty() && !legacy.profiles.auto_mcp);
        let mut doc = json!({"settings":{"profiles":{"model_enabled":true}},
            "http":{"adapter_tokens":[{"name":"bot", "token":"demo"}]}});
        assert!(crate::parse_config(&doc).is_err());
        doc["settings"]["rerank"] = json!({"base_url":"http://localhost/v1", "model":"test"});
        let cfg = crate::parse_config(&doc).unwrap();
        assert!(cfg.settings.profile_model_enabled() && !cfg.settings.rerank.enabled);
        for invalid in [
            json!({"auto_clients":["unknown"]}),
            json!({"auto_clients":["bot","bot"]}),
            json!({"auto_clients":[""]}),
            json!({"min_messages":2}),
            json!({"min_messages":13}),
            json!({"interval_seconds":4}),
            json!({"refresh_minutes":10081}),
        ] {
            doc["settings"]["profiles"] = invalid;
            assert!(crate::parse_config(&doc).is_err());
        }
        doc["settings"]["profiles"] = json!({"auto_clients":["bot"]});
        doc["settings"]["rerank"]["enabled"] = json!(true);
        assert!(
            crate::parse_config(&doc)
                .unwrap()
                .settings
                .profile_model_enabled()
        );
        doc["settings"]["profiles"]["model_enabled"] = json!(false);
        assert!(
            !crate::parse_config(&doc)
                .unwrap()
                .settings
                .profile_model_enabled()
        );
        doc["http"]["adapter_tokens"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name":"bot", "token":"duplicate"}));
        assert!(crate::parse_config(&doc).is_err());
    }

    #[test]
    fn validation_names_the_offending_field() {
        let mut settings = Settings::default();
        settings.search.freshness_decay = 2.0;
        assert_eq!(
            settings.validate().unwrap_err(),
            "search.freshness_decay must be between 0 and 1"
        );
        settings = Settings::default();
        settings.limits.search_limit = 0;
        assert_eq!(
            settings.validate().unwrap_err(),
            "limits.search_limit must be between 1 and 100"
        );
        settings = Settings::default();
        settings.search.weight_relevance = 0.0;
        settings.search.weight_importance = 0.0;
        settings.search.weight_freshness = 0.0;
        assert!(
            settings
                .validate()
                .unwrap_err()
                .contains("must not all be 0")
        );
    }

    #[test]
    fn partial_sections_fill_defaults_and_unknown_keys_are_rejected() {
        let settings: Settings =
            serde_json::from_str(r#"{"limits":{"list_limit":25},"search":{"freshness_decay":0}}"#)
                .unwrap();
        assert_eq!(settings.limits.list_limit, 25);
        assert_eq!(settings.limits.search_limit, 20);
        assert_eq!(settings.search.freshness_decay, 0.0);
        assert_eq!(settings.search.candidate_limit, 128);
        assert!(serde_json::from_str::<Settings>(r#"{"limits":{"typo":1}}"#).is_err());
        assert!(serde_json::from_str::<Settings>(r#"{"unknown":{}}"#).is_err());
    }

    #[test]
    fn weights_are_normalised_and_freshness_can_be_disabled() {
        let mut search = SearchSettings {
            weight_relevance: 2.0,
            weight_importance: 1.0,
            weight_freshness: 1.0,
            ..Default::default()
        };
        assert_eq!(search.weights(), (0.5, 0.25, 0.25));
        search.freshness_decay = 0.0;
        assert_eq!(search.freshness(86_400 * 400), 1.0);
        search.freshness_decay = 0.69;
        assert!((search.freshness(86_400) - 0.5).abs() < 0.01);
        assert_eq!(search.freshness(-5), 1.0);
    }

    #[test]
    fn lifecycle_defaults_match_documented_rates() {
        let settings = Settings::default();
        settings.validate().unwrap();
        assert!(settings.lifecycle.enabled);
        assert_eq!(settings.lifecycle.planned_expiry_grace_days, 3);
        let types = &settings.lifecycle.types;
        assert_eq!(types.episodic.decay_rate_per_day, 0.05);
        assert_eq!(types.planned.decay_rate_per_day, 0.10);
        assert_eq!(types.factual.decay_rate_per_day, 0.005);
        assert_eq!(types.relational.decay_rate_per_day, 0.01);
        assert_eq!(types.preference.decay_rate_per_day, 0.02);
    }

    #[test]
    fn lifecycle_freshness_uses_per_type_rates() {
        let lifecycle = LifecycleSettings::default();
        // Episodic decays faster than factual for the same age.
        let episodic = lifecycle.freshness(MemType::Episodic, 86_400 * 10);
        let factual = lifecycle.freshness(MemType::Factual, 86_400 * 10);
        assert!(episodic < factual);
        assert!((factual - (-0.05f64).exp()).abs() < 1e-9);
        assert!((lifecycle.freshness(MemType::Planned, 86_400) - (-0.10f64).exp()).abs() < 1e-9);
    }

    #[test]
    fn lifecycle_validation_names_the_offending_field() {
        let mut settings = Settings::default();
        settings.lifecycle.types.episodic.decay_rate_per_day = f64::NAN;
        assert_eq!(
            settings.validate().unwrap_err(),
            "lifecycle.types.episodic.decay_rate_per_day must be a finite number >= 0"
        );
        settings = Settings::default();
        settings.lifecycle.planned_expiry_grace_days = -1;
        assert_eq!(
            settings.validate().unwrap_err(),
            "lifecycle.planned_expiry_grace_days must be between 0 and 3650"
        );
    }

    #[test]
    fn lifecycle_can_be_disabled_and_partial_sections_fill_defaults() {
        let settings: Settings =
            serde_json::from_str(r#"{"lifecycle":{"enabled":false}}"#).unwrap();
        assert!(!settings.lifecycle.enabled);
        assert_eq!(settings.lifecycle.planned_grace_days(), 0);
        assert_eq!(settings.lifecycle.types.factual.decay_rate_per_day, 0.005);
        assert!(serde_json::from_str::<Settings>(r#"{"lifecycle":{"typo":1}}"#).is_err());
        assert!(
            serde_json::from_str::<Settings>(r#"{"lifecycle":{"types":{"fact":{}}}}"#).is_err()
        );
    }

    #[test]
    fn vector_and_rerank_defaults_are_disabled_and_valid() {
        let settings = Settings::default();
        settings.validate().unwrap();
        assert!(!settings.vector.enabled && !settings.rerank.enabled);
        assert_eq!(settings.vector.top_k, 30);
        assert_eq!(settings.vector.min_cosine, 0.35);
        assert_eq!(settings.vector.candidate_limit, 5_000);
        assert_eq!(settings.vector.hnsw_threshold, 100_000);
        assert_eq!(settings.vector.hnsw_ef, 128);
        assert!(!settings.vector.quantize);
        assert_eq!(settings.vector.cache_mb, 256);
        assert_eq!(settings.vector.batch_size, 32);
        assert!(settings.vector.embed_on_write);
        assert!(!settings.vector.async_write);
        assert_eq!(settings.vector.route_weights, RouteWeights::default());
        assert_eq!(settings.rerank.top_n, 10);
    }

    #[test]
    fn vector_search_bounds_and_write_options() {
        let mut vector: VectorSettings = serde_json::from_str(
            r#"{"hnsw_threshold":0,"hnsw_ef":1,"cache_mb":1,"quantize":true,"async_write":true}"#,
        )
        .unwrap();
        vector.validate().unwrap();
        assert_eq!(vector.hnsw_threshold, 0);
        assert!(vector.quantize && vector.async_write);
        vector.hnsw_threshold = 10_000_000;
        vector.hnsw_ef = 4_096;
        vector.cache_mb = 8_192;
        vector.validate().unwrap();

        for (key, value) in [
            ("hnsw_threshold", 10_000_001),
            ("hnsw_ef", 0),
            ("hnsw_ef", 4_097),
            ("cache_mb", 0),
            ("cache_mb", 8_193),
        ] {
            let invalid: VectorSettings =
                serde_json::from_value(serde_json::json!({(key): value})).unwrap();
            let error = invalid.validate().unwrap_err();
            assert!(error.starts_with(&format!("vector.{key} ")), "{error}");
        }
    }

    #[test]
    fn vector_and_rerank_validation_names_the_offending_field() {
        let mut settings = Settings::default();
        settings.vector.enabled = true;
        assert_eq!(
            settings.validate().unwrap_err(),
            "vector.base_url is required when vector.enabled is true"
        );
        settings.vector.base_url = "127.0.0.1:11434/v1".into();
        assert_eq!(
            settings.validate().unwrap_err(),
            "vector.base_url must start with http:// or https://"
        );
        settings.vector.base_url = "http://127.0.0.1:11434/v1".into();
        assert_eq!(
            settings.validate().unwrap_err(),
            "vector.model is required when vector.enabled is true"
        );
        settings.vector.model = "nomic-embed-text".into();
        settings.vector.top_k = 0;
        assert_eq!(
            settings.validate().unwrap_err(),
            "vector.top_k must be between 1 and 200"
        );
        settings.vector.top_k = 30;
        settings.vector.min_cosine = 1.5;
        assert_eq!(
            settings.validate().unwrap_err(),
            "vector.min_cosine must be between 0 and 1"
        );
        settings.vector.min_cosine = 0.35;
        settings.rerank.enabled = true;
        assert_eq!(
            settings.validate().unwrap_err(),
            "rerank.base_url is required when rerank.enabled is true"
        );
        settings.rerank.base_url = "http://127.0.0.1:11434/v1".into();
        settings.rerank.model = "qwen2.5:7b".into();
        settings.rerank.top_n = 101;
        assert_eq!(
            settings.validate().unwrap_err(),
            "rerank.top_n must be between 1 and 100"
        );
        settings.rerank.top_n = 10;
        settings.validate().unwrap();
    }

    #[test]
    fn vector_settings_accept_partial_sections_and_null_dimensions() {
        let settings: Settings = serde_json::from_str(
            r#"{"vector":{"enabled":true,"base_url":"http://127.0.0.1:11434/v1","model":"m","dimensions":null,"route_weights":{"vector":0.5}}}"#,
        )
        .unwrap();
        assert!(settings.vector.enabled);
        assert_eq!(settings.vector.dimensions, None);
        assert_eq!(settings.vector.route_weights.vector, 0.5);
        assert_eq!(settings.vector.route_weights.lexical, 1.0);
        assert_eq!(settings.vector.top_k, 30);
        assert!(!settings.rerank.enabled);
    }

    #[test]
    fn accounts_default_to_enabled_with_no_groups() {
        let settings = Settings::default();
        settings.validate().unwrap();
        assert!(settings.accounts.enabled);
        assert!(settings.accounts.groups.is_empty());
        assert!(settings.accounts.group_of("qq:1").is_none());
        assert!(!settings.accounts.shares_across_chats("qq:1"));
    }

    #[test]
    fn accounts_parse_partial_sections_and_reject_unknown_keys() {
        let settings: Settings = serde_json::from_str(
            r#"{"accounts":{"groups":[{"name":"main-bot","members":["qq:1","telegram:bot"]}]}}"#,
        )
        .unwrap();
        assert!(settings.accounts.enabled);
        assert_eq!(settings.accounts.groups.len(), 1);
        assert!(!settings.accounts.groups[0].share_across_chats);
        assert_eq!(
            settings.accounts.group_of("telegram:bot").unwrap().name,
            "main-bot"
        );
        let disabled: Settings = serde_json::from_str(r#"{"accounts":{"enabled":false}}"#).unwrap();
        assert!(!disabled.accounts.enabled);
        assert!(disabled.accounts.groups.is_empty());
        assert!(
            serde_json::from_str::<Settings>(r#"{"accounts":{"groups":[{"name":"a","extra":1}]}}"#)
                .is_err()
        );
        assert!(serde_json::from_str::<Settings>(r#"{"accounts":{"typo":1}}"#).is_err());
    }

    #[test]
    fn accounts_validation_names_conflicts_and_bad_formats() {
        let group = |name: &str, members: &[&str], share: bool| AccountGroup {
            name: name.into(),
            members: members.iter().map(|m| (*m).to_string()).collect(),
            share_across_chats: share,
        };

        let mut settings = AccountsSettings {
            groups: vec![group("main-bot", &["qq:1", "telegram:bot"], false)],
            ..AccountsSettings::default()
        };
        settings.validate().unwrap();
        assert!(!settings.shares_across_chats("qq:1"));
        assert!(settings.group_of("wechat:x").is_none());

        // 一个成员只能属于一个组：文案要同时点名账号与两个组。
        settings.groups = vec![
            group("main-bot", &["qq:1", "telegram:bot"], false),
            group("owner", &["telegram:bot", "qq:2"], true),
        ];
        let error = settings.validate().unwrap_err();
        assert!(error.contains("telegram:bot"), "{error}");
        assert!(error.contains("main-bot"), "{error}");
        assert!(error.contains("owner"), "{error}");

        // 组名：非法字符、超长、重复。
        settings.groups = vec![group("bad name", &[], false)];
        assert!(settings.validate().unwrap_err().contains("组名"));
        settings.groups = vec![group(&"a".repeat(65), &[], false)];
        assert!(settings.validate().unwrap_err().contains("组名"));
        settings.groups = vec![
            group("same", &["qq:1"], false),
            group("same", &["qq:2"], false),
        ];
        assert!(settings.validate().unwrap_err().contains("重复"));

        // 成员：必须 <platform>:<id>，platform 小写字母数字，id 1-128 字符且无控制字符。
        for member in ["qq", "qq:", "QQ:1", "qq:1\n2", ":1"] {
            settings.groups = vec![group("g", &[member], false)];
            assert!(
                settings.validate().is_err(),
                "member {member:?} should be rejected"
            );
        }
        settings.groups = vec![group("g", &[&format!("qq:{}", "1".repeat(129))], false)];
        assert!(settings.validate().is_err());

        // enabled=false 时分组整体失效，但配置仍然校验（防止带病配置潜伏）。
        settings.enabled = false;
        assert!(settings.group_of("qq:1234567890").is_none());
        settings.groups = vec![
            group("same", &["qq:1"], false),
            group("same", &["qq:2"], false),
        ];
        assert!(settings.validate().is_err());
    }

    #[test]
    fn accounts_json_round_trips_the_documented_shape() {
        let settings: Settings = serde_json::from_str(
            r#"{"accounts":{"enabled":true,"groups":[{"name":"owner","members":["qq:10001","telegram:owner_tg"],"share_across_chats":true}]}}"#,
        )
        .unwrap();
        let value = serde_json::to_value(&settings.accounts).unwrap();
        assert_eq!(
            value,
            serde_json::json!({"enabled": true, "groups": [{"name": "owner", "members": ["qq:10001", "telegram:owner_tg"], "share_across_chats": true}]})
        );
    }
}
