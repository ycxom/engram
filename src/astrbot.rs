use std::collections::{HashMap, HashSet};

use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, State, rejection::JsonRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use serde::{Deserialize, Serialize};

use crate::{
    settings::{AccountsSettings, Settings},
    store::{
        BatchRemoval, MemType, MemoryInput, MutationError, RankedMemory, SearchQuery, SearchResult,
        SearchScope, SourceSearchResult,
        encounters::{Encounter, qq_bot, valid_group, valid_qq},
        valid_key,
    },
    tools::{MemoryTools, WHEN_TO_READ_ERROR, valid_when_to_read},
};

mod context;
#[cfg(test)]
mod feature_tests;
mod feedback;
mod records;
mod reinforce;
mod relationship;
mod timeline;
mod walk;

pub const PREFIX: &str = "/engram";
const LEGACY_PREFIX: &str = "/astrbot";

pub fn mount(routes: Router) -> Router {
    Router::new()
        .nest(PREFIX, routes.clone())
        .nest(LEGACY_PREFIX, routes)
}

pub fn operation(path: &str) -> Option<&str> {
    path.strip_prefix(PREFIX)
        .or_else(|| path.strip_prefix(LEGACY_PREFIX))
        .filter(|suffix| suffix.starts_with('/'))
}

pub fn routes(service: MemoryTools, body_bytes: usize) -> Router {
    Router::new()
        .merge(feedback::routes())
        .merge(context::routes())
        .merge(records::routes())
        .merge(relationship::routes())
        .merge(timeline::routes())
        .merge(walk::routes())
        .route("/search", post(search))
        .route("/recall", post(recall))
        .route("/identity", post(identity))
        .route("/encounters", post(encounters))
        .route("/get", post(get))
        .route("/search_sources", post(search_sources))
        .route("/remember", post(remember))
        .route("/memorize", post(memorize))
        .route("/evidence", post(evidence))
        .route("/forget", post(forget))
        .route("/forget_batch", post(forget_batch))
        .route("/stats", post(stats))
        .route("/recent", post(recent))
        .route("/social", post(social))
        .layer(DefaultBodyLimit::max(body_bytes))
        .with_state(service)
}

type Client = Option<Extension<crate::HistoryGrant>>;

fn read_scope<'a>(
    namespace: &'a str,
    access: &'a Client,
    linked_scope: Option<&'a str>,
) -> SearchScope<'a> {
    SearchScope {
        namespace,
        history_sources: access
            .as_ref()
            .map_or(&[], |Extension(g)| g.sources.as_ref()),
        all_history_sources: access.as_ref().is_some_and(|Extension(g)| g.all),
        linked_scope,
    }
}

#[derive(Deserialize)]
struct PersonalScope {
    scope: Scope,
    actor: crate::store::actors::Actor,
    #[serde(default)]
    channel: bool,
}

impl PersonalScope {
    fn validate(&self) -> Result<(), ApiError> {
        self.scope.validate()?;
        require(
            !self.channel && self.scope.matches_actor(&self.actor),
            "personal records require the individual sender and matching actor",
        )
    }

    fn resolve(&self, store: &crate::Store, access: &Client) -> anyhow::Result<(String, String)> {
        let scope = &self.scope;
        let accounts = &store.settings().accounts;
        let Extension(grant) = access
            .as_ref()
            .filter(|Extension(g)| {
                g.unique_client
                    && scope.individual(accounts)
                    && !scope
                        .bot
                        .as_deref()
                        .is_some_and(|bot| accounts.group_of(bot).is_some())
            })
            .ok_or(crate::social::Forbidden)?;
        let namespace = scope.checked_namespace(store, false, access)?;
        store.check_personal_actor(&namespace, &self.actor)?;
        let owner = scope.owner(&grant.client, &namespace, &self.actor);
        Ok((owner, namespace))
    }
}

impl Scope {
    fn owner(&self, client: &str, namespace: &str, actor: &crate::store::actors::Actor) -> String {
        // Never derive a private record key from display names, an inferred link or an alias alone.
        serde_json::json!([
            client,
            namespace,
            self.adapter,
            self.conversation,
            self.persona,
            self.sender,
            self.bot,
            self.sender_account,
            actor.provider,
            actor.account
        ])
        .to_string()
    }
}

// Serde also accepts positional arrays for structs. Require named fields at both
// levels without losing duplicate-key detection by parsing through a JSON Value.
struct Object<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Fields<T>(std::marker::PhantomData<T>);
        impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for Fields<T> {
            type Value = Object<T>;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                map: M,
            ) -> Result<Self::Value, M::Error> {
                T::deserialize(serde::de::value::MapAccessDeserializer::new(map)).map(Object)
            }
        }
        deserializer.deserialize_map(Fields(std::marker::PhantomData))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EncountersRequest {
    // Unlike Scope this accepts exactly four fields, even if an alias is explicitly null.
    scope: Object<crate::social::Identity>,
    accounts: Vec<String>,
}

#[derive(Serialize)]
struct EncountersReply {
    encounters: Vec<Encounter>,
}

async fn encounters(
    State(service): State<MemoryTools>,
    access: Client,
    body: Result<Json<Object<EncountersRequest>>, JsonRejection>,
) -> Result<Json<EncountersReply>, ApiError> {
    let Json(Object(args)) = body.map_err(|error| match error {
        JsonRejection::BytesRejection(_) => {
            ApiError(StatusCode::PAYLOAD_TOO_LARGE, "request body too large")
        }
        _ => ApiError(StatusCode::BAD_REQUEST, "invalid encounters request"),
    })?;
    let Object(identity) = args.scope;
    let scope = Scope {
        adapter: identity.adapter,
        conversation: identity.conversation,
        persona: identity.persona,
        sender: identity.sender,
        bot: None,
        sender_account: None,
    };
    scope.validate()?;
    let bot =
        qq_bot(&scope.adapter).ok_or(ApiError(StatusCode::BAD_REQUEST, "invalid QQ adapter"))?;
    require(
        valid_group(&scope.conversation)
            && valid_qq(&scope.sender)
            && scope.sender != bot
            && !scope.persona.contains('*'),
        "encounters requires a QQ group and an individual sender",
    )?;
    let mut seen = HashSet::new();
    require(
        (1..=8).contains(&args.accounts.len())
            && args
                .accounts
                .iter()
                .all(|id| valid_qq(id) && id != bot && seen.insert(id)),
        "accounts must contain 1–8 distinct QQ accounts excluding the bot",
    )?;
    let encounters = service
        .run_store(move |store| {
            let Extension(grant) = access
                .as_ref()
                .filter(|Extension(g)| {
                    store.settings().features.encounters
                        && g.recognition_providers.iter().any(|p| p == "qq")
                        && g.group_recognition_adapters.contains(&scope.adapter)
                })
                .ok_or(crate::social::Forbidden)?;
            scope.checked_namespace(store, false, &access)?;
            store.group_encounters(
                &scope.adapter,
                &scope.conversation,
                &args.accounts,
                &grant.client,
            )
        })
        .await?;
    Ok(Json(EncountersReply { encounters }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdentityRequest {
    scope: Scope,
    actor: crate::store::actors::Actor,
    action: String,
    #[serde(default)]
    id: String,
}

async fn identity(
    State(service): State<MemoryTools>,
    access: Client,
    Json(args): Json<IdentityRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    args.scope.validate()?;
    require(
        args.actor.validate().is_ok()
            && args.actor.account == args.scope.sender
            && args.scope.bot.is_none()
            && args.scope.sender_account.is_none(),
        "identity requires an unaliased individual sender",
    )?;
    require(
        match args.action.as_str() {
            "list" | "deny" => args.id.is_empty(),
            "link" | "unlink" => valid_text(&args.id, 128),
            _ => false,
        },
        "invalid identity action or candidate",
    )?;
    Ok(Json(
        service
            .run_store(move |store| {
                let _ = args.scope.checked_namespace(store, false, &access)?;
                let Extension(grant) = access
                    .as_ref()
                    .filter(|Extension(g)| {
                        store.settings().features.identity_inference
                            && g.identity_inference
                            && g.recognition_providers.contains(&args.actor.provider)
                    })
                    .ok_or(crate::social::Forbidden)?;
                let providers = &grant.recognition_providers;
                let changed = args.action != "list"
                    && store.identity_decide(&args.actor, providers, &args.id, &args.action)?;
                let candidates = store.identity_candidates(&args.actor, providers)?;
                Ok(serde_json::json!({"changed":changed,"candidates":candidates}))
            })
            .await?,
    ))
}

async fn social(
    State(service): State<MemoryTools>,
    Extension(access): Extension<crate::HistoryGrant>,
    Json(args): Json<crate::social::Request>,
) -> Result<Json<crate::social::Reply>, ApiError> {
    require(
        crate::social::valid_query(&args.query),
        "query must contain 1–1024 characters and no NUL",
    )?;
    require(
        args.mood.is_none_or(|score| (-100..=100).contains(&score)),
        "mood must be between -100 and 100",
    )?;
    Ok(Json(
        service
            .run_store(move |store| store.social_request(&access.client, &args))
            .await
            .inspect(|reply| service.activity.record(reply.memory_ids.iter().copied()))?,
    ))
}

#[derive(Deserialize)]
struct Scope {
    adapter: String,
    conversation: String,
    persona: String,
    sender: String,
    /// 可选上报：bot 自己的平台账号，形如 `qq:123456789`。属于某个共享组时，
    /// 组内所有 bot 账号共用一个命名空间。
    #[serde(default)]
    bot: Option<String>,
    /// 可选上报：发送者的平台账号，形如 `qq:10001`。属于某个共享组时，
    /// 同一个人的多个平台账号被识别为同一个人。
    #[serde(default)]
    sender_account: Option<String>,
}

impl Scope {
    fn linked_scope(&self, store: &crate::Store, access: &Client) -> Option<String> {
        access
            .as_ref()
            .filter(|Extension(grant)| grant.linked_only)
            .map(|_| {
                serde_json::json!([
                    store.namespace(),
                    self.adapter,
                    self.conversation,
                    self.persona,
                    self.sender
                ])
                .to_string()
            })
    }

    fn validate(&self) -> Result<(), ApiError> {
        for value in [
            &self.adapter,
            &self.conversation,
            &self.persona,
            &self.sender,
        ] {
            require(
                valid_text(value, 512) && !value.chars().any(char::is_control),
                "scope fields must contain 1–512 characters without control characters",
            )?;
        }
        for value in [self.bot.as_deref(), self.sender_account.as_deref()]
            .into_iter()
            .flatten()
        {
            require(
                valid_text(value, 512) && !value.chars().any(char::is_control),
                "bot and sender_account must contain 1–512 characters without control characters",
            )?;
        }
        Ok(())
    }

    /// 解析后的命名空间身份：`(bot_key, person_key)`。
    ///
    /// - `bot_key`：`bot` 属于某个共享组时为 `g:<组名>`，否则为上报的 `bot` 原值，
    ///   再否则退回 `adapter`（旧客户端行为）。
    /// - `person_key`：`sender_account` 属于某个共享组时为 `g:<组名>`，否则为其
    ///   原值，再否则退回 `sender`。
    fn identities(&self, accounts: &AccountsSettings) -> (String, String) {
        let bot_key = match self.bot.as_deref() {
            Some(bot) => accounts
                .group_of(bot)
                .map(|group| format!("g:{}", group.name))
                .unwrap_or_else(|| bot.to_owned()),
            None => self.adapter.clone(),
        };
        let person_key = match self.sender_account.as_deref() {
            Some(account) => accounts
                .group_of(account)
                .map(|group| format!("g:{}", group.name))
                .unwrap_or_else(|| account.to_owned()),
            None => self.sender.clone(),
        };
        (bot_key, person_key)
    }

    /// Check the final account mapping under the same store lock as the read or write.
    /// Supplying bot/sender_account aliases must not bypass the bound token.
    fn checked_namespace(
        &self,
        store: &crate::Store,
        channel: bool,
        access: &Client,
    ) -> anyhow::Result<String> {
        // Requests may have queued behind the writer while the token was revoked.
        if access
            .as_ref()
            .is_some_and(|Extension(g)| g.retired.load(std::sync::atomic::Ordering::Acquire))
        {
            return Err(crate::social::Forbidden.into());
        }
        let settings = store.settings();
        let namespace = self.namespace(store.namespace(), channel, &settings.accounts);
        // Pausing social sharing must not reopen the underlying chat records to other tokens.
        if !settings.social.bindings.is_empty() {
            let (adapter, sender) = self.identities(&settings.accounts);
            for binding in &settings.social.bindings {
                let matches = |a: &str, s: &str| {
                    binding.covers_scope(a, &self.conversation, &self.persona, s)
                };
                if (matches(&adapter, &sender) || matches(&self.adapter, &self.sender))
                    && !access
                        .as_ref()
                        .is_some_and(|Extension(grant)| grant.client.as_ref() == binding.client)
                {
                    return Err(crate::social::Forbidden.into());
                }
            }
        }
        Ok(namespace)
    }

    fn matches_actor(&self, actor: &crate::store::actors::Actor) -> bool {
        actor.validate().is_ok()
            && actor.account == self.sender
            && self
                .sender_account
                .as_ref()
                .is_none_or(|s| *s == format!("{}:{}", actor.provider, actor.account))
    }

    fn validate_profile_group(&self, group: Option<&str>) -> Result<(), ApiError> {
        if let Some(id) = group {
            require(
                valid_text(id, 506)
                    && id.trim() == id
                    && !id.chars().any(char::is_control)
                    && !self.conversation.starts_with("private:")
                    && self
                        .conversation
                        .strip_prefix("group:")
                        .is_none_or(|room| room == id),
                "invalid or inconsistent profile_group",
            )?;
        }
        Ok(())
    }

    fn group_author(
        &self,
        actor: &crate::store::actors::Actor,
        accounts: &AccountsSettings,
    ) -> bool {
        let key = format!("{}:{}", actor.provider, actor.account);
        actor.validate().is_ok()
            && self.bot.as_ref() != Some(&key)
            && accounts.group_of(&key).is_none()
    }

    fn individual(&self, accounts: &AccountsSettings) -> bool {
        !self
            .bot
            .as_deref()
            .is_some_and(|b| accounts.shares_across_chats(b))
            && !self
                .sender_account
                .as_deref()
                .is_some_and(|s| accounts.group_of(s).is_some())
    }

    fn namespace(&self, base: &str, channel: bool, accounts: &AccountsSettings) -> String {
        // Reserve this prefix outside the set of valid MCP namespaces. A JSON tuple
        // preserves field boundaries even when platform IDs contain separators.
        let (bot_key, person_key) = self.identities(accounts);
        let share = self
            .bot
            .as_deref()
            .is_some_and(|bot| accounts.shares_across_chats(bot))
            || self
                .sender_account
                .as_deref()
                .is_some_and(|account| accounts.shares_across_chats(account));
        // 跨群聊共享时不再区分会话；任一组要求共享即共享。
        let conversation = (!share).then_some(self.conversation.as_str());
        // 群聊（channel）内与会话共享时，保持旧语义：不按个人区分。
        let person = (!(share || channel)).then_some(person_key.as_str());
        // 字段顺序与升级前一致：`[base, adapter, conversation, persona, sender?]`。
        // 没有 `bot`/`sender_account` 时，逐字节等于旧命名空间。
        let identity = serde_json::json!([base, bot_key, conversation, self.persona, person]);
        format!("\0astrbot:{identity}")
    }
}

#[derive(Deserialize)]
struct ScopedQuery {
    scope: Scope,
    #[serde(default)]
    channel: bool,
    profile_group: Option<String>,
    profile_actor: Option<crate::store::actors::Actor>,
    query: String,
    mem_type: Option<MemType>,
    #[serde(flatten)]
    options: crate::store::SearchOptions,
}

impl ScopedQuery {
    fn search_query(&self) -> SearchQuery<'_> {
        let mut query = SearchQuery::new(self.query.trim(), self.options);
        query.mem_type = self.mem_type;
        query
    }

    fn profile(
        &self,
        store: &crate::Store,
        access: &Client,
        actor: Option<&crate::store::actors::Actor>,
        namespace: &str,
    ) -> anyhow::Result<Option<String>> {
        let Some(Extension(grant)) = access else {
            return Ok(None);
        };
        let scope = &self.scope;
        let settings = store.settings();
        if !grant.unique_client || !scope.individual(&settings.accounts) {
            return Ok(None);
        }
        let binding = settings.social.bindings.iter().find(|b| {
            b.client == grant.client.as_ref()
                && b.fields()
                    == (
                        &scope.adapter,
                        &scope.conversation,
                        &scope.persona,
                        &scope.sender,
                    )
                && b.namespace(store.namespace()) == namespace
        });
        let room = self.profile_group.as_ref().map(|id| format!("group:{id}"));
        let group = self.channel
            || room.is_some()
            || scope.conversation.starts_with("group:")
            || binding.is_some_and(|b| b.group());
        if !settings
            .profiles
            .scene(
                &scope.adapter,
                room.as_deref().unwrap_or(&scope.conversation),
                group,
            )
            .1
        {
            return Ok(None);
        }
        // Channel memory can be shared, but the profile recipient must always
        // be the current, individually identified sender. No recognition side effects.
        if let Some(speaker) = &self.profile_actor {
            if !group
                || actor.is_some()
                || !scope.matches_actor(speaker)
                || !scope.group_author(speaker, &settings.accounts)
            {
                return Ok(None);
            }
            return store.actor_profile(&grant.client, speaker, namespace);
        }
        if self.channel || room.is_some() {
            return Ok(None);
        }
        if let Some(actor) = actor {
            if !scope.matches_actor(actor)
                || (group && !scope.group_author(actor, &settings.accounts))
            {
                return Ok(None);
            }
            return store.actor_profile(&grant.client, actor, namespace);
        }
        if let Some(binding) = binding {
            return store.binding_profile(binding);
        }
        Ok(None)
    }

    fn checked_namespace(&self, store: &crate::Store, access: &Client) -> anyhow::Result<String> {
        if access
            .as_ref()
            .is_some_and(|Extension(g)| g.retired.load(std::sync::atomic::Ordering::Acquire))
        {
            return Err(crate::social::Forbidden.into());
        }
        self.scope.checked_namespace(store, self.channel, access)
    }

    fn validate(&self, settings: &Settings) -> Result<(), ApiError> {
        self.scope.validate()?;
        self.scope
            .validate_profile_group(self.profile_group.as_deref())?;
        require(
            valid_text(self.query.trim(), settings.limits.query_chars),
            "query must contain 1–configured limit characters and no NUL",
        )
    }
}

#[derive(Deserialize)]
struct RecallArgs {
    actor: Option<crate::store::actors::Actor>,
    kinds: Option<Vec<String>>,
    #[serde(flatten)]
    scoped: ScopedQuery,
    limit: Option<usize>,
    max_chars: Option<usize>,
}

#[derive(Deserialize)]
struct JointSearchArgs {
    actor: Option<crate::store::actors::Actor>,
    #[serde(flatten)]
    scoped: ScopedQuery,
    summary_limit: Option<usize>,
    summary_max_chars: Option<usize>,
    source_limit: Option<usize>,
    source_max_chars: Option<usize>,
}

#[derive(Serialize)]
struct JointSearchResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    profile_prompt: Option<String>,
    summaries: SearchResult,
    sources: SourceSearchResult,
    ranked: Vec<RankedMemory>,
}

#[derive(Deserialize)]
struct SourceSearchArgs {
    #[serde(flatten)]
    search: RecallArgs,
    id: Option<i64>,
}

#[derive(Deserialize)]
struct RememberArgs {
    #[serde(flatten)]
    validity: crate::store::Validity,
    scope: Scope,
    #[serde(default)]
    channel: bool,
    batch_id: String,
    summary: String,
    when_to_read: Option<String>,
    messages: Vec<SourceMessage>,
    actor: Option<crate::store::actors::Actor>,
    profile_group: Option<String>,
    #[serde(default)]
    profile_authors: HashMap<String, crate::store::actors::Actor>,
    /// 记忆类型（episodic/planned/factual/relational/preference），缺省 factual。
    #[serde(default)]
    mem_type: crate::store::MemType,
}

#[derive(Deserialize)]
struct MemorizeArgs {
    #[serde(flatten)]
    validity: crate::store::Validity,
    scope: Scope,
    #[serde(default)]
    channel: bool,
    content: String,
    when_to_read: Option<String>,
    #[serde(default)]
    mem_type: MemType,
    /// 可选的幂等键：重复提交同一键返回同一 id（`created = false`）；
    /// 缺省时每次写入都是一条新记忆。
    dedupe_key: Option<String>,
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
struct Remembered {
    id: i64,
    created: bool,
    mem_type: crate::store::MemType,
}

#[derive(Deserialize)]
struct EvidenceArgs {
    as_of: Option<crate::store::Date>,
    scope: Scope,
    #[serde(default)]
    channel: bool,
    id: i64,
    after: Option<i64>,
    source_seq: Option<i64>,
}

#[derive(Deserialize)]
struct ScopedId {
    as_of: Option<crate::store::Date>,
    scope: Scope,
    #[serde(default)]
    channel: bool,
    id: i64,
}

#[derive(Deserialize)]
struct ForgetBatchArgs {
    scope: Scope,
    #[serde(default)]
    channel: bool,
    batch_id: String,
}

/// 只带可选作用域的请求：不带 `scope` 时统计本实例全部 AstrBot 作用域。
#[derive(Deserialize)]
struct StatsArgs {
    #[serde(default)]
    scope: Option<Scope>,
    #[serde(default)]
    channel: bool,
}

/// 按作用域取最近的记忆：画像、状态卡这类「没有具体查询词」的读取走这里。
const MEMORY_KINDS: [&str; 3] = ["fact", "summary", "message"];

#[derive(Deserialize)]
struct RecentArgs {
    scope: Scope,
    #[serde(default)]
    channel: bool,
    limit: Option<usize>,
    kind: Option<String>,
    #[serde(default)]
    mem_type: Option<crate::store::MemType>,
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

fn search_budget(
    limit: Option<usize>,
    max_chars: Option<usize>,
    settings: &Settings,
) -> Result<(usize, usize), ApiError> {
    let astrbot = &settings.astrbot;
    let limits = &settings.limits;
    let limit = limit
        .unwrap_or(astrbot.recall_limit as usize)
        .min(limits.search_limit as usize);
    let max_chars = max_chars
        .unwrap_or(astrbot.recall_max_chars)
        .min(limits.search_max_chars);
    require(
        limit >= 1,
        "limit must be between 1 and the configured limit",
    )?;
    require(
        max_chars >= 1,
        "max_chars must be between 1 and the configured limit",
    )?;
    Ok((limit, max_chars))
}

async fn search(
    State(service): State<MemoryTools>,
    access: Client,
    Json(args): Json<JointSearchArgs>,
) -> Result<Json<reinforce::Reply<JointSearchResult>>, ApiError> {
    let settings = service.settings();
    args.scoped.validate(&settings)?;
    let (summary_limit, summary_chars) =
        search_budget(args.summary_limit, args.summary_max_chars, &settings)?;
    let (source_limit, source_chars) =
        search_budget(args.source_limit, args.source_max_chars, &settings)?;
    Ok(Json(
        service
            .run_search(
                args.scoped.options.mode != crate::store::SearchMode::Fast,
                move |store| {
                    let namespace = args.scoped.checked_namespace(store, &access)?;
                    let query = args.scoped.search_query();
                    let summaries = store.search_in_scope(
                        SearchScope::local(&namespace),
                        &query,
                        Some("summary"),
                        summary_limit,
                        summary_chars,
                    )?;
                    let mut response = JointSearchResult {
                        profile_prompt: args.scoped.profile(
                            store,
                            &access,
                            args.actor.as_ref(),
                            &namespace,
                        )?,
                        ranked: store.ranked_memories(
                            &namespace,
                            &query,
                            &summaries,
                            (source_limit, source_chars),
                            summary_limit.max(source_limit),
                        )?,
                        summaries,
                        sources: store.search_sources(
                            &namespace,
                            None,
                            &query,
                            source_limit,
                            source_chars,
                        )?,
                    };
                    let feedback_ranking = reinforce::apply(
                        store,
                        &access,
                        args.scoped,
                        args.actor,
                        &mut response.summaries,
                        Some(&mut response.ranked),
                    )?;
                    Ok(reinforce::Reply {
                        response,
                        feedback_ranking,
                    })
                },
            )
            .await
            .inspect(|reply| {
                let result = &reply.response;
                service.activity.record(
                    result
                        .ranked
                        .iter()
                        .map(|hit| hit.memory_id)
                        .chain(result.summaries.hits.iter().map(|hit| hit.memory.id()))
                        .chain(result.sources.hits.iter().map(|hit| hit.memory_id)),
                )
            })?,
    ))
}

#[derive(Serialize)]
struct RecallReply {
    #[serde(skip_serializing_if = "Option::is_none")]
    profile_prompt: Option<String>,
    #[serde(flatten)]
    result: SearchResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    familiar: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    known: Option<bool>,
}

async fn recall(
    State(service): State<MemoryTools>,
    access: Client,
    Json(args): Json<RecallArgs>,
) -> Result<Json<reinforce::Reply<RecallReply>>, ApiError> {
    let settings = service.settings();
    args.scoped.validate(&settings)?;
    if let Some(kinds) = &args.kinds {
        let mut seen = HashSet::new();
        require(
            !kinds.is_empty()
                && kinds
                    .iter()
                    .all(|k| MEMORY_KINDS.contains(&k.as_str()) && seen.insert(k)),
            "kinds must contain distinct values from fact, summary, message",
        )?;
    }
    if let Some(actor) = &args.actor {
        require(
            !args.scoped.channel && args.scoped.scope.matches_actor(actor),
            "recognition requires the actual individual sender",
        )?;
    }
    let (limit, max_chars) = search_budget(args.limit, args.max_chars, &settings)?;
    use crate::store::SearchMode;
    let mode = args.scoped.options.mode;
    let historical = access
        .as_ref()
        .is_some_and(|Extension(g)| g.all || !g.sources.is_empty());
    let history_semantic = historical
        && settings.features.history_semantic
        && matches!(mode, SearchMode::Semantic | SearchMode::Deep)
        && access
            .as_ref()
            .is_some_and(|Extension(g)| g.history_semantic);
    let slow = if historical {
        history_semantic
    } else {
        mode != SearchMode::Fast
    };
    Ok(Json(
        service
            .run_search(slow, move |store| {
                let namespace = args.scoped.checked_namespace(store, &access)?;
                let linked_scope = args.scoped.scope.linked_scope(store, &access);
                // Recognition never broadens the candidate set or discloses another chat's labels.
                let (familiar, known) = if let Some(actor) = args.actor.as_ref().filter(|actor| {
                    store.settings().features.recognition
                        && access.as_ref().is_some_and(|Extension(g)| {
                            g.recognition_providers.contains(&actor.provider)
                        })
                }) {
                    let (familiar, known) = store.recognition(&actor.provider, &actor.account)?;
                    (Some(familiar), Some(known))
                } else {
                    (None, None)
                };
                let mut query = args.scoped.search_query();
                // The switch may have been turned off while waiting for a reader.
                query.history_semantic =
                    history_semantic && store.settings().features.history_semantic;
                query.kinds = args.kinds.as_deref();
                let result = store.search_in_scope(
                    read_scope(&namespace, &access, linked_scope.as_deref()),
                    &query,
                    args.kinds.is_none().then_some("summary"),
                    limit,
                    max_chars,
                )?;
                let mut response = RecallReply {
                    profile_prompt: args.scoped.profile(
                        store,
                        &access,
                        args.actor.as_ref(),
                        &namespace,
                    )?,
                    result,
                    familiar,
                    known,
                };
                let feedback_ranking = reinforce::apply(
                    store,
                    &access,
                    args.scoped,
                    args.actor,
                    &mut response.result,
                    None,
                )?;
                Ok(reinforce::Reply {
                    response,
                    feedback_ranking,
                })
            })
            .await
            .inspect(|reply| {
                service
                    .activity
                    .record(reply.response.result.hits.iter().map(|hit| hit.memory.id()))
            })?,
    ))
}

async fn search_sources(
    State(service): State<MemoryTools>,
    access: Client,
    Json(SourceSearchArgs { search, id }): Json<SourceSearchArgs>,
) -> Result<Json<SourceSearchResult>, ApiError> {
    let settings = service.settings();
    search.scoped.validate(&settings)?;
    let (limit, max_chars) = search_budget(search.limit, search.max_chars, &settings)?;
    require(id.is_none_or(|id| id > 0), "id must be positive")?;
    Ok(Json(
        service
            .run_read(move |store| {
                let namespace = search.scoped.checked_namespace(store, &access)?;
                store.search_sources(
                    &namespace,
                    id,
                    &search.scoped.search_query(),
                    limit,
                    max_chars,
                )
            })
            .await
            .inspect(|result| {
                service
                    .activity
                    .record(result.hits.iter().map(|hit| hit.memory_id))
            })?,
    ))
}

async fn remember(
    State(service): State<MemoryTools>,
    access: Client,
    Json(args): Json<RememberArgs>,
) -> Result<Json<Remembered>, ApiError> {
    args.scope.validate()?;
    args.scope
        .validate_profile_group(args.profile_group.as_deref())?;
    require(
        (args.profile_authors.is_empty() || args.profile_group.is_some())
            && !(args.actor.is_some() && args.profile_group.is_some()),
        "group profile authors require profile_group and cannot use a batch actor",
    )?;
    let settings = service.settings();
    require(
        valid_text(&args.batch_id, 256),
        "batch_id must contain 1–256 characters and no NUL",
    )?;
    require(
        valid_text(args.summary.trim(), settings.limits.content_chars),
        "summary must contain 1–configured limit characters and no NUL",
    )?;
    require(
        args.when_to_read.as_deref().is_none_or(valid_when_to_read),
        WHEN_TO_READ_ERROR,
    )?;
    require(
        (1..=settings.astrbot.batch_messages as usize).contains(&args.messages.len()),
        "messages must contain 1–configured limit entries",
    )?;
    if let Some(actor) = &args.actor {
        require(
            !args.channel
                && args.scope.matches_actor(actor)
                && args.messages.iter().any(|m| m.role == "user"),
            "actor requires an individual sender matching the source user",
        )?;
    }
    let mut ids = HashSet::new();
    let mut attributed = 0;
    for message in &args.messages {
        if let Some(author) = args.profile_authors.get(&message.id) {
            require(
                message.role == "user"
                    && author.validate().is_ok()
                    && args.scope.bot.as_ref()
                        != Some(&format!("{}:{}", author.provider, author.account)),
                "profile_authors requires actual user messages",
            )?;
            attributed += 1;
        }
        require(
            valid_text(&message.id, 256) && ids.insert(&message.id),
            "message IDs must be unique and contain 1–256 characters and no NUL",
        )?;
        require(
            matches!(message.role.as_str(), "user" | "assistant"),
            "unsupported message role",
        )?;
        require(
            valid_text(&message.content, settings.astrbot.message_chars),
            "message content must contain 1–configured limit characters and no NUL",
        )?;
        require(
            message
                .occurred_at
                .is_none_or(|time| (0..=253402300799).contains(&time)),
            "occurred_at must be Unix seconds in 1970–9999",
        )?;
    }
    require(
        attributed == args.profile_authors.len(),
        "unknown profile_authors message ID",
    )?;
    let (id, created, mem_type) = service
        .run_store(move |store| {
            let namespace = args.scope.checked_namespace(store, args.channel, &access)?;
            let origin = args.scope.archive_origin(
                store,
                &access,
                &namespace,
                args.channel,
                args.actor.as_ref(),
            );
            let settings = store.settings();
            let room = args.profile_group.as_ref().map(|id| format!("group:{id}"));
            let authors = room
                .as_deref()
                .filter(|scene| {
                    access.as_ref().is_some_and(|Extension(g)| g.unique_client)
                        && args.scope.individual(&settings.accounts)
                        && settings.profiles.scene(&args.scope.adapter, scene, true).0
                })
                .map(|scene| (scene, &args.profile_authors));
            store.archive_batch(
                &namespace,
                &args.batch_id,
                args.summary.trim(),
                &args.messages,
                args.when_to_read.as_deref().map(str::trim),
                args.validity,
                args.mem_type,
                args.actor
                    .as_ref()
                    .filter(|_| args.scope.individual(&store.settings().accounts)),
                origin.as_deref(),
                crate::store::ProfileArchive {
                    adapter: Some(&args.scope.adapter),
                    multi_author: room.is_some() || args.channel,
                    authors,
                },
            )
        })
        .await?;
    Ok(Json(Remembered {
        id,
        created,
        mem_type,
    }))
}

/// 主动写入一条事实记忆：`kind = "fact"`，走与 `/engram/remember` 相同的存储路径
/// （校验、向量化、类型与有效期副作用一致）。
async fn memorize(
    State(service): State<MemoryTools>,
    access: Client,
    body: Result<Json<MemorizeArgs>, JsonRejection>,
) -> Result<Json<Remembered>, ApiError> {
    // 主动写入的请求体错误显式映射为 400（如非法的 mem_type、日期格式），
    // 与参数校验错误保持一致；只有请求体超限才沿用 413。
    let Json(args) = body.map_err(|rejection| match rejection {
        JsonRejection::BytesRejection(_) => {
            ApiError(StatusCode::PAYLOAD_TOO_LARGE, "request body too large")
        }
        _ => ApiError(
            StatusCode::BAD_REQUEST,
            "invalid request body: check content, when_to_read, mem_type, valid_from and valid_until",
        ),
    })?;
    args.scope.validate()?;
    let settings = service.settings();
    require(
        valid_text(args.content.trim(), settings.limits.content_chars),
        "content must contain 1–configured limit characters and no NUL",
    )?;
    require(
        args.when_to_read.as_deref().is_none_or(valid_when_to_read),
        WHEN_TO_READ_ERROR,
    )?;
    if let Some(key) = args.dedupe_key.as_deref() {
        require(
            valid_key(key) && !key.starts_with("id/"),
            "dedupe_key must contain 1–256 characters, no NUL, and must not start with id/",
        )?;
    }
    let written = service
        .run_store(move |store| {
            let namespace = args.scope.checked_namespace(store, args.channel, &access)?;
            let key = args
                .dedupe_key
                .unwrap_or_else(|| format!("memorize/{}", uuid::Uuid::new_v4()));
            // 已存在的键由 keyed 写入返回同一 id；没有键时 UUID 保证每次新建。
            let created = store.get_by_key_in(&namespace, &key)?.is_none();
            let input = MemoryInput {
                content: args.content.trim(),
                kind: "fact",
                importance: 0.5,
                when_to_read: args.when_to_read.as_deref().map(str::trim),
                validity: args.validity,
                mem_type: args.mem_type,
            };
            let memory = store
                .write_keyed_with_validity_in(&namespace, &key, None, input)?
                .map_err(memorize_error)?;
            Ok(Remembered {
                id: memory.id,
                created,
                mem_type: memory.mem_type,
            })
        })
        .await?;
    Ok(Json(written))
}

async fn evidence(
    State(service): State<MemoryTools>,
    access: Client,
    Json(args): Json<EvidenceArgs>,
) -> Result<Json<Evidence>, ApiError> {
    args.scope.validate()?;
    require(args.id > 0, "id must be positive")?;
    require(
        args.after.is_none_or(|after| after > 0),
        "after must be positive",
    )?;
    require(
        args.source_seq.is_none_or(|seq| seq > 0),
        "source_seq must be positive",
    )?;
    require(
        args.after.is_none() || args.source_seq.is_none(),
        "after and source_seq are mutually exclusive",
    )?;
    service
        .run_read(move |store| {
            let namespace = args.scope.checked_namespace(store, args.channel, &access)?;
            match args.source_seq {
                Some(seq) => store.evidence_source(&namespace, args.id, seq, args.as_of),
                None => store.evidence(&namespace, args.id, args.after.unwrap_or(0), args.as_of),
            }
        })
        .await?
        .inspect(|page| {
            service
                .activity
                .record(page.messages.first().map(|_| page.id))
        })
        .map(Json)
        .ok_or(ApiError(StatusCode::NOT_FOUND, "Memory not found"))
}

async fn get(
    State(service): State<MemoryTools>,
    access: Client,
    Json(args): Json<ScopedId>,
) -> Result<Json<crate::store::Memory>, ApiError> {
    args.scope.validate()?;
    require(args.id > 0, "id must be positive")?;
    service
        .run_read(move |store| {
            let namespace = args.scope.checked_namespace(store, args.channel, &access)?;
            let linked = args.scope.linked_scope(store, &access);
            store.get_granted(
                read_scope(&namespace, &access, linked.as_deref()),
                args.id,
                args.as_of,
            )
        })
        .await?
        .inspect(|memory| service.activity.record([memory.id]))
        .map(Json)
        .ok_or(ApiError(StatusCode::NOT_FOUND, "Memory not found"))
}

/// 取作用域内最近写入/刷新的记忆，不依赖查询词。画像与「最近聊到的事」用它。
async fn recent(
    State(service): State<MemoryTools>,
    access: Client,
    Json(args): Json<RecentArgs>,
) -> Result<Json<Vec<crate::store::Memory>>, ApiError> {
    args.scope.validate()?;
    let settings = service.settings();
    let limit = args.limit.unwrap_or(settings.limits.list_limit as usize);
    require(
        (1..=settings.limits.list_limit as usize).contains(&limit),
        "limit must be between 1 and the configured list limit",
    )?;
    if let Some(kind) = args.kind.as_deref() {
        require(
            MEMORY_KINDS.contains(&kind),
            "kind must be one of fact, summary, message",
        )?;
    }
    Ok(Json(
        service
            .run_read(move |store| {
                let namespace = args.scope.checked_namespace(store, args.channel, &access)?;
                store.list_recent_in(&namespace, limit, args.kind.as_deref(), args.mem_type)
            })
            .await
            .inspect(|memories| service.activity.record(memories.iter().map(|m| m.id)))?,
    ))
}

async fn forget(
    State(service): State<MemoryTools>,
    access: Client,
    Json(args): Json<ScopedId>,
) -> Result<Json<serde_json::Value>, ApiError> {
    args.scope.validate()?;
    require(args.id > 0, "id must be positive")?;
    let deleted = service
        .run_store(move |store| {
            let namespace = args.scope.checked_namespace(store, args.channel, &access)?;
            store.delete_in(&namespace, args.id)
        })
        .await?;
    Ok(Json(serde_json::json!({"deleted": deleted})))
}

fn valid_text(value: &str, max: usize) -> bool {
    !value.trim().is_empty() && value.chars().count() <= max && !value.contains('\0')
}

async fn forget_batch(
    State(service): State<MemoryTools>,
    access: Client,
    Json(args): Json<ForgetBatchArgs>,
) -> Result<Json<BatchRemoval>, ApiError> {
    args.scope.validate()?;
    require(
        valid_text(&args.batch_id, 256),
        "batch_id must contain 1–256 characters and no NUL",
    )?;
    Ok(Json(
        service
            .run_store(move |store| {
                let namespace = args.scope.checked_namespace(store, args.channel, &access)?;
                store.forget_batch(&namespace, &args.batch_id)
            })
            .await?,
    ))
}

/// 记忆规模统计：给接入方（AstrBot / MaiBot）汇报记忆条数、字符量、类型分布与批次量。
///
/// 带 `scope` 时只看该作用域，不带时汇总本实例的全部 AstrBot 作用域。
async fn stats(
    State(service): State<MemoryTools>,
    access: Client,
    Json(args): Json<StatsArgs>,
) -> Result<Json<ScopedStats>, ApiError> {
    args.scope.as_ref().map(Scope::validate).transpose()?;
    Ok(Json(
        service
            .run_read(move |store| {
                let namespace = args
                    .scope
                    .map(|scope| scope.checked_namespace(store, args.channel, &access))
                    .transpose()?;
                let (stats, mem_types) = match namespace {
                    Some(namespace) => (
                        store.stats_in(&namespace)?,
                        store.mem_type_counts_in(&namespace)?,
                    ),
                    None => (store.stats_all()?, store.mem_type_counts_all()?),
                };
                Ok(ScopedStats {
                    memories: stats.memories,
                    characters: stats.characters,
                    facts: stats.facts,
                    summaries: stats.summaries,
                    messages: stats.messages,
                    batches: stats.batches,
                    mem_types: mem_types
                        .into_iter()
                        .map(|(mem_type, count)| MemTypeCount {
                            mem_type: mem_type.as_str(),
                            count,
                        })
                        .collect(),
                })
            })
            .await?,
    ))
}

struct ApiError(StatusCode, &'static str);

/// 作用域统计：只暴露规模与类型分布，不泄露内部命名空间字符串。
#[derive(Serialize)]
struct ScopedStats {
    memories: i64,
    characters: i64,
    facts: i64,
    summaries: i64,
    messages: i64,
    batches: i64,
    /// 五种记忆类型全部出现，缺省为 0。
    mem_types: Vec<MemTypeCount>,
}

#[derive(Serialize)]
struct MemTypeCount {
    mem_type: &'static str,
    count: i64,
}

/// `dedupe_key` 已存在且内容不同：请求本身冲突，映射为 409。
#[derive(Debug, Clone, Copy)]
struct DedupeConflict;

impl std::fmt::Display for DedupeConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("dedupe_key already exists with different content")
    }
}

impl std::error::Error for DedupeConflict {}

fn memorize_error(error: MutationError) -> anyhow::Error {
    match error {
        MutationError::KeyExists { .. } => anyhow::Error::new(DedupeConflict),
        other => anyhow::anyhow!("memorize failed: {other:?}"),
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(error: anyhow::Error) -> Self {
        if error.is::<crate::social::Forbidden>() {
            return Self(StatusCode::FORBIDDEN, "Social access not granted");
        }
        if let Some(reason) = error.downcast_ref::<crate::store::InvalidValidity>() {
            return Self(StatusCode::BAD_REQUEST, reason.0);
        }
        if error.downcast_ref::<DedupeConflict>().is_some() {
            return Self(
                StatusCode::CONFLICT,
                "dedupe_key already exists with different content",
            );
        }
        eprintln!("Engram AstrBot request failed: {error}");
        Self(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Memory database operation failed",
        )
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(serde_json::json!({"error": self.1}))).into_response()
    }
}

fn require(condition: bool, message: &'static str) -> Result<(), ApiError> {
    if condition {
        Ok(())
    } else {
        Err(ApiError(StatusCode::BAD_REQUEST, message))
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use axum::{body::Body, http::Request};
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use super::*;
    use crate::settings::AccountGroup;
    use crate::store::Store;

    /// The old binary (`target/w2/release/engram.exe`, built before the accounts work)
    /// produced exactly this string for a scope with adapter=AAA, conversation=CCC,
    /// persona=PPP, sender=SSS. It is the byte-for-byte baseline for compatibility.
    const LEGACY_NAMESPACE: &str = "\0astrbot:[\"probe\",\"AAA\",\"CCC\",\"PPP\",\"SSS\"]";
    const LEGACY_CHANNEL_NAMESPACE: &str = "\0astrbot:[\"probe\",\"AAA\",\"CCC\",\"PPP\",null]";

    fn accounts(groups: &[(&str, &[&str], bool)]) -> AccountsSettings {
        AccountsSettings {
            enabled: true,
            groups: groups
                .iter()
                .map(|(name, members, share)| AccountGroup {
                    name: (*name).to_owned(),
                    members: members.iter().map(|member| (*member).to_owned()).collect(),
                    share_across_chats: *share,
                })
                .collect(),
        }
    }

    fn scope(
        adapter: &str,
        conversation: &str,
        bot: Option<&str>,
        sender_account: Option<&str>,
    ) -> Scope {
        Scope {
            adapter: adapter.to_owned(),
            conversation: conversation.to_owned(),
            persona: "PPP".to_owned(),
            sender: "SSS".to_owned(),
            bot: bot.map(str::to_owned),
            sender_account: sender_account.map(str::to_owned),
        }
    }

    fn service() -> MemoryTools {
        MemoryTools::new(
            Store::open(Path::new(":memory:"), "probe".into()).expect("open in-memory store"),
        )
    }

    fn memorize_scope() -> Value {
        json!({
            "adapter": "qq",
            "conversation": "private",
            "persona": "persona",
            "sender": "sender",
        })
    }

    fn memorize_scope_struct() -> Scope {
        Scope {
            adapter: "qq".to_owned(),
            conversation: "private".to_owned(),
            persona: "persona".to_owned(),
            sender: "sender".to_owned(),
            bot: None,
            sender_account: None,
        }
    }

    async fn call(service: &MemoryTools, path: &str, body: Value) -> (StatusCode, Value) {
        let response = routes(service.clone(), 16 * 1024)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(path)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .expect("build request"),
            )
            .await
            .expect("router response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("read response body");
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    #[test]
    fn namespace_without_optional_accounts_matches_pre_upgrade_bytes() {
        let legacy = scope("AAA", "CCC", None, None);
        let defaults = AccountsSettings::default();
        assert_eq!(
            legacy.namespace("probe", false, &defaults),
            LEGACY_NAMESPACE
        );
        assert_eq!(
            legacy.namespace("probe", true, &defaults),
            LEGACY_CHANNEL_NAMESPACE
        );
        // 空分组配置也是旧行为。
        assert_eq!(
            legacy.namespace("probe", false, &accounts(&[])),
            LEGACY_NAMESPACE
        );
    }

    #[test]
    fn bot_group_unifies_platform_accounts() {
        let grouped = accounts(&[
            ("main-bot", &["qq:123456789", "telegram:engram_bot"], false),
            ("other", &["qq:20002", "telegram:other_bot"], false),
        ]);
        let qq = scope("qq", "chat", Some("qq:123456789"), None);
        let telegram = scope("telegram", "chat", Some("telegram:engram_bot"), None);
        let namespace = qq.namespace("probe", false, &grouped);
        assert_eq!(namespace, telegram.namespace("probe", false, &grouped));
        assert!(namespace.contains("\"g:main-bot\""));

        let other = scope("qq", "chat", Some("qq:20002"), None);
        assert_ne!(namespace, other.namespace("probe", false, &grouped));

        // 未编组的账号按账号本身隔离。
        let stranger = scope("telegram", "chat", Some("telegram:stranger"), None);
        assert_ne!(namespace, stranger.namespace("probe", false, &grouped));
    }

    #[test]
    fn person_group_joins_platforms_and_honours_cross_chat_switch() {
        let separate = accounts(&[
            ("main-bot", &["qq:bot", "telegram:bot"], false),
            ("owner", &["qq:10001", "telegram:owner_tg"], false),
        ]);
        let qq_private = scope("qq", "private", Some("qq:bot"), Some("qq:10001"));
        let tg_private = scope(
            "telegram",
            "private",
            Some("telegram:bot"),
            Some("telegram:owner_tg"),
        );
        // bot 账号同组、person 账号同组：同一个人跨平台得到同一命名空间。
        assert_eq!(
            qq_private.namespace("probe", false, &separate),
            tg_private.namespace("probe", false, &separate)
        );

        // 跨群聊共享关闭：不同群仍有各自的命名空间。
        let qq_group = scope("qq", "group-a", Some("qq:bot"), Some("qq:10001"));
        let tg_group = scope(
            "telegram",
            "group-b",
            Some("telegram:bot"),
            Some("telegram:owner_tg"),
        );
        assert_ne!(
            qq_group.namespace("probe", false, &separate),
            tg_group.namespace("probe", false, &separate)
        );
        // 群聊（channel）内维持旧语义：不按个人区分。
        assert_ne!(
            qq_private.namespace("probe", false, &separate),
            qq_private.namespace("probe", true, &separate)
        );

        // 跨群聊共享开启：群聊编号不再参与命名空间。
        let shared = accounts(&[
            ("main-bot", &["qq:bot", "telegram:bot"], true),
            ("owner", &["qq:10001", "telegram:owner_tg"], true),
        ]);
        assert_eq!(
            qq_group.namespace("probe", false, &shared),
            tg_group.namespace("probe", false, &shared)
        );
    }

    #[test]
    fn disabled_groups_fall_back_to_per_account_isolation() {
        let mut disabled = accounts(&[
            ("main-bot", &["qq:1", "telegram:bot"], false),
            ("owner", &["qq:10001", "telegram:owner_tg"], false),
        ]);
        disabled.enabled = false;
        let qq = scope("qq", "conv", Some("qq:1"), Some("qq:10001"));
        let telegram = scope(
            "telegram",
            "conv",
            Some("telegram:bot"),
            Some("telegram:owner_tg"),
        );
        assert_ne!(
            qq.namespace("probe", false, &disabled),
            telegram.namespace("probe", false, &disabled)
        );
        assert_eq!(
            qq.namespace("probe", false, &disabled),
            "\0astrbot:[\"probe\",\"qq:1\",\"conv\",\"PPP\",\"qq:10001\"]"
        );
    }

    #[tokio::test]
    async fn joint_search_embeds_once_per_request_including_provider_failures() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        struct CountingProvider(AtomicUsize);

        impl crate::embedding::EmbeddingProvider for CountingProvider {
            fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, String> {
                assert_eq!(texts, ["violet"]);
                if self.0.fetch_add(1, Ordering::Relaxed) == 0 {
                    Err("timeout".into())
                } else {
                    Ok(vec![vec![1.0, 0.0]])
                }
            }
        }

        let provider = Arc::new(CountingProvider(AtomicUsize::new(0)));
        let mut settings = Settings::default();
        settings.vector.enabled = true;
        settings.vector.embed_on_write = false;
        let mut store = Store::open_with(Path::new(":memory:"), "probe".into(), settings).unwrap();
        store.set_providers(Some(provider.clone()), None);
        let service = MemoryTools::new(store);
        let (status, fact) = call(
            &service,
            "/memorize",
            json!({"scope":memorize_scope(),"content":"violet note"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        for (text, calls) in [("!!!", 0), ("violet", 1), ("violet", 2)] {
            let (status, found) = call(
                &service,
                "/search",
                json!({"scope":memorize_scope(),"query":text}),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(provider.0.load(Ordering::Relaxed), calls);
            assert_eq!(found["summaries"]["vector_used"], calls == 2);
            if calls == 0 {
                assert_eq!(found["ranked"], json!([]));
            } else {
                assert_eq!(found["ranked"][0]["memory_id"], fact["id"]);
            }
            if calls == 1 {
                assert_eq!(found["summaries"]["degraded"], "embedding_unavailable");
            }
        }
    }

    #[tokio::test]
    async fn per_request_mode_limits_external_calls_without_changing_settings() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        #[derive(Default)]
        struct Calls {
            embeds: AtomicUsize,
            reranks: AtomicUsize,
        }
        impl crate::embedding::EmbeddingProvider for Calls {
            fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, String> {
                self.embeds.fetch_add(1, Ordering::Relaxed);
                Ok(vec![vec![1.0, 0.0]; texts.len()])
            }
        }
        impl crate::rerank::RerankProvider for Calls {
            fn rerank(&self, _: &str, docs: &[String]) -> Result<Vec<usize>, String> {
                self.reranks.fetch_add(1, Ordering::Relaxed);
                Ok((0..docs.len()).rev().collect())
            }
        }
        let counts = Arc::new(Calls::default());
        let mut settings = Settings::default();
        settings.vector.enabled = true;
        settings.vector.embed_on_write = false;
        settings.rerank.enabled = true;
        let mut store = Store::open_with(Path::new(":memory:"), "probe".into(), settings).unwrap();
        store.set_providers(Some(counts.clone()), Some(counts.clone()));
        let service = MemoryTools::new(store);
        for content in ["violet one", "violet two"] {
            let (status, _) = call(
                &service,
                "/memorize",
                json!({"scope":memorize_scope(), "content":content}),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
        }
        for (mode, embeds, reranks) in [
            ("fast", 0, 0),
            ("semantic", 1, 0),
            ("deep", 2, 1),
            ("fast", 2, 1),
            ("", 3, 2),
        ] {
            let mut args = json!({"scope":memorize_scope(), "query":"violet", "kinds":["fact"],
                                "strict":true, "compact":true, "max_chars":3});
            if !mode.is_empty() {
                args["mode"] = json!(mode);
            }
            let (status, result) = call(&service, "/recall", args).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(counts.embeds.load(Ordering::Relaxed), embeds);
            assert_eq!(counts.reranks.load(Ordering::Relaxed), reranks);
            assert_eq!(result["hits"].as_array().unwrap().len(), 2);
            assert_eq!(result["used_chars"], 3);
            assert_eq!(result["vector_used"], mode != "fast");
            assert_eq!(result["reranked"], mode == "deep" || mode.is_empty());
        }
        let (status, result) = call(
            &service,
            "/search",
            json!({"scope":memorize_scope(),"query":"violet","mode":"fast"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(result["ranked"].as_array().unwrap().len(), 2);
        assert_eq!(counts.embeds.load(Ordering::Relaxed), 3);
        assert_eq!(counts.reranks.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn memorize_writes_typed_facts_and_recalls_only_inside_scope() {
        let service = service();
        let (status, body) = call(
            &service,
            "/memorize",
            json!({
                "scope": memorize_scope(),
                "content": "阿澈的生日是 3 月 14 日",
                "when_to_read": "用户提到生日时",
                "mem_type": "preference",
                "valid_from": "2026-03-01",
                "valid_until": "2030-01-01",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let id = body["id"].as_i64().expect("memory id");
        assert_eq!(body["created"], json!(true));
        assert_eq!(body["mem_type"], json!("preference"));

        let namespace =
            memorize_scope_struct().namespace("probe", false, &AccountsSettings::default());
        let stored = service
            .run_store(move |store| store.get_on(&namespace, Some(id), None, Some("fact"), None))
            .await
            .expect("store")
            .expect("stored memory");
        assert_eq!(stored.content, "阿澈的生日是 3 月 14 日");
        assert_eq!(stored.mem_type, MemType::Preference);
        assert_eq!(stored.when_to_read.as_deref(), Some("用户提到生日时"));
        assert_eq!(stored.valid_from.as_deref(), Some("2026-03-01"));
        assert_eq!(stored.valid_until.as_deref(), Some("2030-01-01"));

        let (status, found) = call(
            &service,
            "/search",
            json!({"scope": memorize_scope(), "query": "生日"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let hits = found["ranked"].as_array().expect("ranked");
        assert!(
            hits.iter().any(|hit| hit["memory_id"].as_i64() == Some(id)),
            "同一个范围应能召回：{found}"
        );

        // 另一个命名空间（不同 adapter）看不到这条记忆。
        let other_scope = json!({
            "adapter": "telegram",
            "conversation": "private",
            "persona": "persona",
            "sender": "sender",
        });
        let (status, found) = call(
            &service,
            "/search",
            json!({"scope": other_scope, "query": "生日"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(found["ranked"].as_array().unwrap().is_empty());
        let (status, _) = call(&service, "/get", json!({"scope": other_scope, "id": id})).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            serde_json::to_value(service.activity.page(Some(0))).unwrap(),
            json!({"cursor":"1","events":[{"ids":[id]}]})
        );
    }

    #[tokio::test]
    async fn memorize_dedupe_key_replays_the_same_memory() {
        let service = service();
        let request = json!({
            "scope": memorize_scope(),
            "content": "同一个事实",
            "dedupe_key": "probe/fact-1",
        });
        let (first_status, first) = call(&service, "/memorize", request.clone()).await;
        let (replay_status, replay) = call(&service, "/memorize", request).await;
        assert_eq!(first_status, StatusCode::OK);
        assert_eq!(replay_status, StatusCode::OK);
        assert_eq!(first["created"], json!(true));
        assert_eq!(replay["created"], json!(false));
        assert_eq!(first["id"], replay["id"]);

        // 同一个键对应不同内容：409。
        let (status, body) = call(
            &service,
            "/memorize",
            json!({
                "scope": memorize_scope(),
                "content": "另一个事实",
                "dedupe_key": "probe/fact-1",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(body["error"].as_str().unwrap().contains("dedupe_key"));

        // 不带 dedupe_key 时每次都是新记忆。
        let unkeyed = json!({"scope": memorize_scope(), "content": "无键事实"});
        let (_, a) = call(&service, "/memorize", unkeyed.clone()).await;
        let (_, b) = call(&service, "/memorize", unkeyed).await;
        assert_eq!(a["created"], json!(true));
        assert_ne!(a["id"], b["id"]);
    }

    #[tokio::test]
    async fn memorize_rejects_invalid_arguments() {
        let service = service();
        let (status, body) = call(
            &service,
            "/memorize",
            json!({"scope": memorize_scope(), "content": "   "}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body["error"].as_str().unwrap().contains("content"));

        let (status, _) = call(
            &service,
            "/memorize",
            json!({"scope": memorize_scope(), "content": "事实", "mem_type": "someday"}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, _) = call(
            &service,
            "/memorize",
            json!({"scope": memorize_scope(), "content": "事实", "valid_from": "2026-02-30"}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, _) = call(
            &service,
            "/memorize",
            json!({"scope": memorize_scope(), "content": "事实", "dedupe_key": "id/1"}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn stats_report_scope_sizes_and_mem_types() {
        let service = service();
        let empty = json!({"scope": memorize_scope()});
        let (status, body) = call(&service, "/stats", empty.clone()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["memories"], json!(0));
        // 五种类型恒定出现，缺省为 0。
        let types: Vec<&str> = body["mem_types"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["mem_type"].as_str().unwrap())
            .collect();
        assert_eq!(
            types,
            vec!["episodic", "planned", "factual", "relational", "preference"]
        );

        for (content, mem_type) in [("偏好喝咖啡", "preference"), ("明天买票", "planned")]
        {
            let (status, _) = call(
                &service,
                "/memorize",
                json!({"scope": memorize_scope(), "content": content, "mem_type": mem_type}),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
        }
        let (status, body) = call(&service, "/stats", empty).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["memories"], json!(2));
        assert_eq!(body["facts"], json!(2));
        let counts: Vec<(String, i64)> = body["mem_types"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| {
                (
                    item["mem_type"].as_str().unwrap().to_owned(),
                    item["count"].as_i64().unwrap(),
                )
            })
            .collect();
        assert!(counts.contains(&("preference".to_owned(), 1)));
        assert!(counts.contains(&("planned".to_owned(), 1)));
        assert!(counts.contains(&("factual".to_owned(), 0)));

        // 另一个作用域看不到这些记忆。
        let other = json!({"scope": {
            "adapter": "tg", "conversation": "other", "persona": "persona", "sender": "sender",
        }});
        let (status, body) = call(&service, "/stats", other).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["memories"], json!(0));
    }
}
