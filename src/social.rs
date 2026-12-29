//! Direct, opt-in grants between exact chat identities. Never infer an owner from a display name.
use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::settings::valid_group_name;

#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct SocialSettings {
    pub enabled: bool,
    pub bindings: Vec<Binding>,
    pub grants: Vec<Grant>,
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
    /// Protect companion namespaces without making them social request identities.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub related_adapters: Vec<String>,
    pub conversation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_kind: Option<ConversationKind>,
    pub persona: String,
    pub sender: String,
    #[serde(default)]
    pub person: String,
    #[serde(default)]
    pub owner: bool,
    #[serde(default)]
    pub memory_refs: Vec<MemoryRef>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryRef {
    pub id: i64,
    pub revision: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Grant {
    pub from: String,
    pub to: String,
    pub memories: bool,
    /// Fixed desktop activity categories only. Never includes approved or raw text.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub activity: bool,
    pub mood: bool,
    pub gossip: bool,
    pub report: bool,
    pub quotes: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    pub adapter: String,
    pub conversation: String,
    pub persona: String,
    pub sender: String,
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
    pub(crate) fn covers_scope(
        &self,
        adapter: &str,
        conversation: &str,
        persona: &str,
        sender: &str,
    ) -> bool {
        (adapter == self.adapter || self.related_adapters.iter().any(|other| other == adapter))
            && conversation == self.conversation
            && persona == self.persona
            && sender == self.sender
    }

    pub fn fields(&self) -> (&str, &str, &str, &str) {
        (
            &self.adapter,
            &self.conversation,
            &self.persona,
            &self.sender,
        )
    }

    pub fn namespace(&self, base: &str) -> String {
        let identity = serde_json::json!([
            base,
            self.adapter,
            self.conversation,
            self.persona,
            self.sender
        ]);
        format!("\0astrbot:{identity}")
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
        // Existing opaque conversation IDs represented private local sessions.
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
        if !supported(
            &self.adapter,
            &self.conversation,
            &self.persona,
            &self.sender,
        ) {
            return Err(format!(
                "social 绑定 {} 需要完整会话和发言人标识，不支持通配符或控制字符",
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
        if (self.group() && !self.person.is_empty())
            || ((self.owner || !self.memory_refs.is_empty()) && self.person.is_empty())
        {
            return Err(format!(
                "social 绑定 {} 只能为私聊指定个人 ID，主人和核准记忆必须有个人 ID",
                self.id
            ));
        }
        let mut ids = HashSet::new();
        if self.memory_refs.len() > 128
            || self
                .memory_refs
                .iter()
                .any(|r| r.id <= 0 || r.revision <= 0 || !ids.insert(r.id))
        {
            return Err(format!(
                "social 绑定 {} 最多核准 128 个不同的记忆 ID，ID 和版本需为正整数",
                self.id
            ));
        }
        Ok(())
    }
}

impl SocialSettings {
    /// A group cannot have a person id. Verify its exact sender through an existing
    /// owner DM on the same trusted client and adapter, independent of the group persona.
    pub fn allows_activity(&self, from: &Binding, to: &Binding) -> bool {
        if from.adapter != "vpetllm" || !from.owner || from.group() || from.person.is_empty() {
            return false;
        }
        if !to.group() {
            return to.owner && to.person == from.person;
        }
        let mut owners = self.bindings.iter().filter(|b| {
            !b.group()
                && b.owner
                && b.client == to.client
                && b.adapter == to.adapter
                && b.sender == to.sender
        });
        owners.next().is_some_and(|b| b.person == from.person)
            && owners.all(|b| b.person == from.person)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.bindings.len() > 256 || self.grants.len() > 1024 {
            return Err("social 最多支持 256 个绑定与 1024 条授权".into());
        }
        let mut bindings = HashMap::new();
        let mut scopes = HashSet::new();
        for b in &self.bindings {
            b.validate()?;
            let (_, conversation, persona, sender) = b.fields();
            let mut adapters = std::iter::once(&b.adapter).chain(&b.related_adapters);
            if bindings.insert(&b.id, b).is_some()
                || adapters.any(|a| !scopes.insert((a, conversation, persona, sender)))
            {
                return Err(format!("social 绑定 {} 的 ID 或会话身份重复", b.id));
            }
        }
        let mut pairs = HashSet::new();
        let mut inputs = HashMap::new();
        for g in &self.grants {
            let (Some(from), Some(to)) = (bindings.get(&g.from), bindings.get(&g.to)) else {
                return Err("social 授权必须引用已配置的绑定 ID".into());
            };
            let count = inputs.entry(&g.to).or_insert(0);
            *count += 1;
            if *count > 32
                || g.from == g.to
                || !pairs.insert((&g.from, &g.to))
                || !(g.memories || g.activity || g.gossip || g.report || g.mood)
            {
                return Err(format!(
                    "social 授权 {} → {} 不能为空、重复或指向自身，每个接收方最多 32 条",
                    g.from, g.to
                ));
            }
            if g.memories && (from.person.is_empty() || from.person != to.person) {
                return Err("social 个人记忆仅能共享给已核实为同一个人的私聊".into());
            }
            if g.activity && !self.allows_activity(from, to) {
                return Err("social 桌宠活动摘要需要同一人的桌宠和主人私聊绑定，群成员须与主人私聊的客户端、适配器和发言人一致".into());
            }
            if (g.gossip || g.report) && (!from.group() || from.conversation == to.conversation) {
                return Err("social 八卦和告状只能使用其他群里指定成员的发言".into());
            }
            if g.report && !to.owner {
                return Err("social 告状接收方必须是已绑定的主人私聊".into());
            }
            if g.quotes && !(g.gossip || g.report) {
                return Err("social 引用原话需要同时授权八卦或告状".into());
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

#[derive(Clone, Copy, Default, Deserialize, Serialize, PartialEq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Intent {
    #[default]
    Auto,
    Context,
    Gossip,
    Report,
}

impl Intent {
    /// Direct opt-outs and memory edits must not enable a second, model-planned chat lookup.
    pub fn suppress_chat(query: &str) -> bool {
        command(query).is_some()
            || [
                "不要告状",
                "别告状",
                "别打小报告",
                "不要打小报告",
                "不要八卦",
                "别八卦",
                "不想听八卦",
                "别说其他群",
                "别说别的群",
                "不要说其他群",
                "不要说别的群",
                "别聊其他群",
                "别聊别的群",
                "不要聊其他群",
                "不要聊别的群",
                "别吃瓜",
                "不要吃瓜",
            ]
            .iter()
            .any(|v| query.contains(v))
    }

    pub fn resolve(self, query: &str) -> Self {
        if self != Self::Auto {
            return self;
        }
        if Self::suppress_chat(query) {
            return Self::Context;
        }
        if [
            "告状",
            "告个状",
            "打小报告",
            "谁欺负",
            "谁惹你",
            "谁骂你",
            "受委屈",
            "欺负你",
            "跟主人说",
            "向主人汇报",
        ]
        .iter()
        .any(|v| query.contains(v))
        {
            return Self::Report;
        }
        if [
            "八卦",
            "吃瓜",
            "有瓜",
            "什么瓜",
            "别的群",
            "其他群",
            "别群",
            "隔壁群",
            "群友在聊",
            "群里在聊",
            "其他平台",
            "别的平台",
        ]
        .iter()
        .any(|v| query.contains(v))
        {
            return Self::Gossip;
        }
        Self::Context
    }
}

pub enum Command<'a> {
    Share(&'a str),
    Withdraw(&'a str),
}

pub fn command(query: &str) -> Option<Command<'_>> {
    let (action, content) = query.trim().split_once([':', '：'])?;
    match action.trim() {
        "共享记忆" => Some(Command::Share(content.trim())),
        "撤回共享记忆" => Some(Command::Withdraw(content.trim())),
        _ => None,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub scope: Identity,
    pub query: String,
    #[serde(default)]
    pub intent: Intent,
    pub mood: Option<i32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Preview {
    pub binding: String,
    pub query: String,
    #[serde(default)]
    pub intent: Intent,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reset {
    pub binding: String,
}

#[derive(Default, Serialize)]
pub struct Permissions {
    pub gossip: bool,
    pub report: bool,
    pub mood: bool,
    pub memories: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub activity: bool,
}

#[derive(Serialize)]
pub struct Reply {
    #[serde(skip)]
    pub(crate) memory_ids: Vec<i64>,
    /// Missing when the user did not request a digest or no grant was available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity_topics: Option<usize>,
    pub mode: Intent,
    pub context: String,
    pub permissions: Permissions,
    pub action: Option<&'static str>,
}

#[derive(Debug)]
pub struct Forbidden;
impl std::fmt::Display for Forbidden {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("未启用或未授权此社交身份")
    }
}
impl std::error::Error for Forbidden {}

pub fn valid_query(value: &str) -> bool {
    !value.trim().is_empty() && value.chars().count() <= 1024 && !value.contains('\0')
}
