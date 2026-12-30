//! Identity facts remain stable across requests. Each caller selects its own sources and operations.
use std::collections::HashSet;

use serde::{Deserialize, Deserializer, Serialize, de::Error};

use crate::settings::valid_group_name;

#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct SocialSettings {
    pub bindings: Vec<Binding>,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ConversationKind {
    Private,
    Group,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub id: String,
    pub label: String,
    pub client: String,
    pub adapter: String,
    /// Companion adapters are identity metadata, never implicit lookup sources.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub related_adapters: Vec<String>,
    pub conversation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_kind: Option<ConversationKind>,
    pub persona: String,
    pub sender: String,
    #[serde(default)]
    pub person: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    pub adapter: String,
    pub conversation: String,
    pub persona: String,
    pub sender: String,
}

// An identity can outlive its credentials. New credentials with the same name
// refer to that same module, including when restoring a snapshot offline.
pub(crate) fn valid_client_name(value: &str) -> bool {
    value == value.trim()
        && (1..=128).contains(&value.chars().count())
        && !value.chars().any(char::is_control)
}

fn valid_identity_part(value: &str) -> bool {
    !value.trim().is_empty()
        && value.chars().count() <= 512
        && !value.contains('*')
        && !value.chars().any(char::is_control)
}

fn prefixed_kind(conversation: &str) -> Option<ConversationKind> {
    match conversation.split_once(':')?.0 {
        "private" => Some(ConversationKind::Private),
        "group" => Some(ConversationKind::Group),
        _ => None,
    }
}

pub fn supported(adapter: &str, conversation: &str, persona: &str, sender: &str) -> bool {
    [adapter, conversation, persona, sender]
        .into_iter()
        .all(valid_identity_part)
        && !matches!(conversation.trim_end(), "private:" | "group:")
}

impl Binding {
    pub fn fields(&self) -> (&str, &str, &str, &str) {
        (
            &self.adapter,
            &self.conversation,
            &self.persona,
            &self.sender,
        )
    }

    pub fn namespace(&self, base: &str) -> String {
        crate::store::conversation_namespace(
            base,
            &self.adapter,
            Some(&self.conversation),
            &self.persona,
            Some(&self.sender),
        )
    }

    /// Editing a label is harmless. Reassigning an id, client, chat or person must not transfer data.
    pub fn key(&self, base: &str) -> String {
        // Keep every legacy key intact. Only opaque group IDs can be reclassified as private.
        if self.group() && prefixed_kind(&self.conversation).is_none() {
            return serde_json::json!([
                base,
                self.id,
                self.client,
                self.fields(),
                self.person,
                "group"
            ])
            .to_string();
        }
        serde_json::json!([base, self.id, self.client, self.fields(), self.person]).to_string()
    }

    pub(crate) fn group(&self) -> bool {
        self.conversation_kind
            .or_else(|| prefixed_kind(&self.conversation))
            == Some(ConversationKind::Group)
    }

    fn validate(&self) -> Result<(), String> {
        if !valid_group_name(&self.id)
            || (!self.person.is_empty() && !valid_group_name(&self.person))
        {
            return Err(
                "social 绑定 ID 和非空个人 ID 只允许 1–64 位英文字母、数字、点、下划线或连字符"
                    .into(),
            );
        }
        if self.label.trim() != self.label
            || !(1..=48).contains(&self.label.chars().count())
            || self.label.chars().any(char::is_control)
        {
            return Err(format!(
                "social 绑定 {} 的别名应为 1–48 字，不能含首尾空格或控制字符",
                self.id
            ));
        }
        if !valid_client_name(&self.client)
            || !supported(
                &self.adapter,
                &self.conversation,
                &self.persona,
                &self.sender,
            )
        {
            return Err(format!(
                "social 绑定 {} 需要完整客户端、会话和发言人标识，不支持通配符或控制字符",
                self.id
            ));
        }
        if let (Some(kind), Some(prefix)) =
            (self.conversation_kind, prefixed_kind(&self.conversation))
            && kind != prefix
        {
            return Err(format!("social 绑定 {} 的会话类型与前缀不符", self.id));
        }
        if self.related_adapters.len() > 32
            || self
                .related_adapters
                .iter()
                .any(|a| !valid_identity_part(a))
        {
            return Err(format!(
                "social 绑定 {} 最多指定 32 个有效的关联适配器",
                self.id
            ));
        }
        Ok(())
    }
}

impl SocialSettings {
    pub fn validate(&self) -> Result<(), String> {
        if self.bindings.len() > 256 {
            return Err("social 最多支持 256 个绑定".into());
        }
        let mut ids = HashSet::new();
        let mut scopes = HashSet::new();
        for b in &self.bindings {
            b.validate()?;
            let (_, conversation, persona, sender) = b.fields();
            let mut adapters = std::iter::once(&b.adapter).chain(&b.related_adapters);
            if !ids.insert(&b.id)
                || adapters.any(|a| !scopes.insert((a, conversation, persona, sender)))
            {
                return Err(format!("social 绑定 {} 的 ID 或会话身份重复", b.id));
            }
        }
        Ok(())
    }

    pub fn binding(&self, id: &str) -> Option<&Binding> {
        self.bindings.iter().find(|b| b.id == id)
    }

    pub fn identify(&self, client: &str, scope: &Identity) -> Option<&Binding> {
        self.bindings.iter().find(|b| {
            b.client == client
                && b.fields()
                    == (
                        &scope.adapter,
                        &scope.conversation,
                        &scope.persona,
                        &scope.sender,
                    )
        })
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryRef {
    pub id: i64,
    pub revision: i64,
}

fn memory_refs<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<MemoryRef>, D::Error> {
    let refs = Vec::<MemoryRef>::deserialize(d)?;
    let mut ids = HashSet::new();
    if refs.len() > 128
        || refs
            .iter()
            .any(|r| r.id <= 0 || r.revision <= 0 || !ids.insert(r.id))
    {
        return Err(D::Error::custom(
            "expected up to 128 distinct positive memory IDs with positive revisions",
        ));
    }
    Ok(refs)
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Chat {
    Topics,
    Quotes,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Activity {
    Today,
    Yesterday,
    Tonight,
    LastNight,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub binding: String,
    #[serde(default)]
    pub facts: bool,
    #[serde(default)]
    pub mood: bool,
    #[serde(default)]
    pub recognition: bool,
    pub chat: Option<Chat>,
    pub activity: Option<Activity>,
    #[serde(default, deserialize_with = "memory_refs")]
    pub memory_refs: Vec<MemoryRef>,
}

fn sources<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Source>, D::Error> {
    let sources = Vec::<Source>::deserialize(d)?;
    let mut ids = HashSet::new();
    if sources.len() > 32
        || sources
            .iter()
            .any(|s| !valid_group_name(&s.binding) || !ids.insert(&s.binding))
    {
        return Err(D::Error::custom("expected up to 32 distinct binding IDs"));
    }
    Ok(sources)
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    Share,
    Withdraw,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Action {
    #[serde(rename = "type")]
    pub kind: ActionKind,
    #[serde(deserialize_with = "action_content")]
    pub content: String,
}

fn action_content<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let content = String::deserialize(d)?;
    if content.trim().is_empty()
        || content.chars().count() > 300
        || content.chars().any(char::is_control)
    {
        return Err(D::Error::custom(
            "expected a nonblank single line of at most 300 characters",
        ));
    }
    Ok(content)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub scope: Identity,
    pub query: String,
    #[serde(default, deserialize_with = "sources")]
    pub sources: Vec<Source>,
    #[serde(default, deserialize_with = "memory_refs")]
    pub base_memory_refs: Vec<MemoryRef>,
    pub mood: Option<i32>,
    pub action: Option<Action>,
}

#[derive(Serialize)]
pub struct Reply {
    #[serde(skip)]
    pub(crate) memory_ids: Vec<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity_topics: Option<usize>,
    pub context: String,
    pub action: Option<&'static str>,
}

#[derive(Debug)]
pub struct Forbidden;
impl std::fmt::Display for Forbidden {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("身份不匹配或功能未启用")
    }
}
impl std::error::Error for Forbidden {}

pub fn valid_query(value: &str) -> bool {
    !value.trim().is_empty() && value.chars().count() <= 1024 && !value.contains('\0')
}
