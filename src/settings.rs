//! Tunable runtime settings that live in the configuration file next to the
//! tokens and the listen address. Every field has a default, so a
//! configuration file may omit the whole `settings` object.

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

/// Limits for conversation recall, archiving and evidence pages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ConversationSettings {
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

impl Default for ConversationSettings {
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

impl ConversationSettings {
    pub fn validate(&self) -> Result<(), String> {
        check(self.recall_limit, 1..=100, "conversation.recall_limit")?;
        check(
            self.recall_max_chars,
            1..=100_000,
            "conversation.recall_max_chars",
        )?;
        check(
            self.batch_messages,
            1..=1_000,
            "conversation.batch_messages",
        )?;
        check(
            self.message_chars,
            1..=100_000,
            "conversation.message_chars",
        )?;
        check(
            self.evidence_page_size,
            1..=100,
            "conversation.evidence_page_size",
        )
    }
}

/// 组名允许的字符：ASCII 字母数字与 `-_.`，长度 1–64。
pub(crate) fn valid_group_name(name: &str) -> bool {
    (1..=64).contains(&name.chars().count())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Request body limits of the HTTP transports.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BodySettings {
    /// Maximum request body on `/mcp` and `/sse` messages.
    pub mcp_bytes: usize,
    /// Maximum request body on `/engram/*` (image descriptions have a separate limit).
    #[serde(alias = "astrbot_bytes")]
    pub conversation_bytes: usize,
}

impl Default for BodySettings {
    fn default() -> Self {
        Self {
            mcp_bytes: 256 * 1024,
            conversation_bytes: 4 * 1024 * 1024,
        }
    }
}

impl BodySettings {
    pub fn validate(&self) -> Result<(), String> {
        check(self.mcp_bytes, 1..=64 * 1024 * 1024, "body.mcp_bytes")?;
        check(
            self.conversation_bytes,
            1..=256 * 1024 * 1024,
            "body.conversation_bytes",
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

/// Wire protocol used by external vector, rerank/chat, and vision endpoints.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApiFormat {
    #[default]
    Openai,
    Gemini,
}

/// Embeddings for vector recall and embedding memories on write. Disabled by default.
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

/// The candidate window and the storage limit for verified profile references.
pub(crate) const PROFILE_WINDOW: usize = 96;

/// A missing model switch preserves the original opt-in through the reranker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProfileSettings {
    pub model_enabled: Option<bool>,
    pub learning_enabled: bool,
    pub auto_create: bool,
    pub min_messages: usize,
    pub max_messages: usize,
    pub interval_seconds: u64,
    pub refresh_minutes: i64,
}

impl Default for ProfileSettings {
    fn default() -> Self {
        Self {
            model_enabled: None,
            learning_enabled: true,
            auto_create: false,
            min_messages: 3,
            max_messages: 12,
            interval_seconds: 60,
            refresh_minutes: 60,
        }
    }
}

impl ProfileSettings {
    fn validate(&self) -> Result<(), String> {
        check(
            self.max_messages,
            1..=PROFILE_WINDOW,
            "profiles.max_messages",
        )?;
        check(
            self.min_messages,
            1..=self.max_messages,
            "profiles.min_messages",
        )?;
        check(self.interval_seconds, 5..=3600, "profiles.interval_seconds")?;
        check(self.refresh_minutes, 0..=10_080, "profiles.refresh_minutes")?;
        Ok(())
    }
}

/// Inferred names remain local mentions. Only an explicit opt-in may send text to a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntityMode {
    #[default]
    Strict,
    Heuristic,
    Semantic,
}

/// Local, evidence-backed projections. Each writer and reader must also opt in.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CognitionSettings {
    pub enabled: bool,
    pub working_hours: u32,
    pub focus_days: u32,
    pub idle_minutes: u32,
    pub automatic: bool,
}

impl Default for CognitionSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            working_hours: 12,
            focus_days: 14,
            idle_minutes: 30,
            automatic: true,
        }
    }
}

/// All tunable settings, nested under the `settings` key of the configuration file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub search: SearchSettings,
    pub limits: Limits,
    #[serde(alias = "astrbot")]
    pub conversation: ConversationSettings,
    pub cognition: CognitionSettings,
    pub features: FeatureSettings,
    pub entity_mode: EntityMode,
    pub profiles: ProfileSettings,
    pub body: BodySettings,
    pub lifecycle: LifecycleSettings,
    pub vector: VectorSettings,
    pub rerank: RerankSettings,
    pub vision: crate::vision::VisionSettings,
    pub social: crate::social::SocialSettings,
}

impl Settings {
    pub fn profile_model_enabled(&self) -> bool {
        self.profiles.model_enabled.unwrap_or(self.rerank.enabled)
    }

    pub fn validate(&self) -> Result<(), String> {
        self.search.validate()?;
        self.limits.validate()?;
        self.conversation.validate()?;
        let c = &self.cognition;
        if !(1..=365).contains(&c.focus_days)
            || !(1..=c.focus_days * 24).contains(&c.working_hours)
            || !(1..=1440).contains(&c.idle_minutes)
        {
            return Err("cognition requires focus_days 1–365, working_hours 1–24 × focus_days and idle_minutes 1–1440".into());
        }
        self.body.validate()?;
        self.lifecycle.validate()?;
        self.vector.validate()?;
        self.rerank.validate()?;
        self.profiles.validate()?;
        if (self.profile_model_enabled() || self.entity_mode == EntityMode::Semantic)
            && !self.rerank.enabled
        {
            let mut model = self.rerank.clone();
            model.enabled = true;
            model.validate().map_err(|_| {
                let option = if self.entity_mode == EntityMode::Semantic {
                    "entity_mode=semantic"
                } else {
                    "profiles.model_enabled"
                };
                format!("{option} 需要在聊天模型中配置有效的服务地址和模型名称")
            })?;
        }
        self.vision.validate()?;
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
        assert_eq!(settings.conversation.batch_messages, 120);
    }

    #[test]
    fn conversation_aliases_are_read_only_and_cannot_override_current_names() {
        use serde_json::json;
        let mut old = json!({"astrbot":{"recall_limit":19},"body":{"astrbot_bytes":1234}});
        let settings: Settings = serde_json::from_value(old.clone()).unwrap();
        let current = serde_json::to_value(&settings).unwrap();
        assert_eq!(current["conversation"]["recall_limit"], 19);
        assert_eq!(current["body"]["conversation_bytes"], 1234);
        assert!(current.get("astrbot").is_none());
        assert!(current["body"].get("astrbot_bytes").is_none());
        assert_eq!(
            serde_json::from_value::<Settings>(current).unwrap(),
            settings
        );
        old["conversation"] = json!({});
        assert!(serde_json::from_value::<Settings>(old.clone()).is_err());
        old.as_object_mut().unwrap().remove("conversation");
        old["body"]["conversation_bytes"] = json!(1);
        assert!(serde_json::from_value::<Settings>(old).is_err());
    }

    #[test]
    fn profile_settings_only_control_learning_and_model_parameters() {
        use serde_json::json;
        let legacy = Settings::default();
        assert!(!legacy.profiles.auto_create && !legacy.profile_model_enabled());
        let mut doc = json!({"settings":{"profiles":{"model_enabled":true}},
            "http":{"adapter_tokens":[{"name":"bot", "token":"demo"}]}});
        assert!(crate::parse_config(&doc).is_err());
        doc["settings"]["rerank"] = json!({"base_url":"http://localhost/v1", "model":"test"});
        let cfg = crate::parse_config(&doc).unwrap();
        assert!(cfg.settings.profile_model_enabled() && !cfg.settings.rerank.enabled);
        for (input, min, max) in [
            (json!({}), 3, 12),
            (json!({"min_messages":12}), 12, 12),
            (
                json!({"min_messages":1,"max_messages":1,"refresh_minutes":0}),
                1,
                1,
            ),
            (json!({"min_messages":2,"max_messages":24}), 2, 24),
            (json!({"min_messages":96,"max_messages":96}), 96, 96),
        ] {
            doc["settings"]["profiles"] = input;
            let profiles = crate::parse_config(&doc).unwrap().settings.profiles;
            assert_eq!((profiles.min_messages, profiles.max_messages), (min, max));
        }
        for invalid in [
            json!({"auto_clients":["unknown"]}),
            json!({"scene_rules":[]}),
            json!({"learn_private":true}),
            json!({"min_messages":0}),
            json!({"min_messages":13}),
            json!({"min_messages":4,"max_messages":3}),
            json!({"max_messages":0}),
            json!({"max_messages":97}),
            json!({"max_messages":3.5}),
            json!({"interval_seconds":4}),
            json!({"refresh_minutes":-1}),
            json!({"refresh_minutes":10081}),
        ] {
            doc["settings"]["profiles"] = invalid;
            assert!(crate::parse_config(&doc).is_err());
        }
        doc["settings"]["profiles"] = json!({});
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
}
