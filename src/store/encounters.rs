//! Read-only QQ group recognition. Never follow names, social grants or merged identities.
use super::{IMPORTED_KEY_PATTERN, Store};
use anyhow::Result;
use rusqlite::params;
use serde::Serialize;

#[cfg(test)]
mod tests;

pub(crate) fn valid_qq(value: &str) -> bool {
    !value.starts_with('0')
        && value.bytes().all(|b| b.is_ascii_digit())
        && value.parse::<u64>().is_ok()
}

pub(crate) fn qq_bot(adapter: &str) -> Option<&str> {
    adapter.strip_prefix("tyxo:qq:").filter(|id| valid_qq(id))
}

pub(crate) fn valid_group(conversation: &str) -> bool {
    conversation.strip_prefix("group:").is_some_and(valid_qq)
}

#[derive(Clone, Default, Serialize)]
pub(crate) struct Encounter {
    here: bool,
    elsewhere: bool,
    mentioned: bool,
}

impl Store {
    pub(crate) fn group_encounters(
        &self,
        adapter: &str,
        conversation: &str,
        accounts: &[String],
        client: &str,
    ) -> Result<Vec<Encounter>> {
        let mut results = vec![Encounter::default(); accounts.len()];
        let active = self.typed_active_on("m", "NULL", false);
        // One snapshot for all accounts. An actor edge can outlive a withdrawn batch
        // when another batch still holds the same summary. Require live user evidence.
        // Imported person_links alone have no bot or group provenance. Only the
        // revision-specific history link can supply it, and never proves authorship.
        // Keep requested accounts and batches first with SQLite CROSS JOIN. Otherwise
        // a miss can scan every imported memory or every user message in a scope.
        let mut stmt = self.db.prepare_cached(&format!(
            "WITH requested AS (SELECT key AS pos, value AS account FROM json_each(?1))
             SELECT r.pos, a.namespace, 1
             FROM requested r CROSS JOIN actors a ON a.provider='qq' AND a.account=r.account
             WHERE EXISTS (
                 SELECT 1 FROM graph_edges e
                 JOIN memories m ON m.id=e.memory_id AND m.revision=e.revision
                 WHERE e.source_id=a.node_id AND e.origin='auto' AND e.relation='mentioned_in'
                 AND m.namespace=a.namespace AND m.kind='summary'
                 AND (e.expires_at IS NULL OR e.expires_at>unixepoch()) AND {active}
                 AND EXISTS (
                     SELECT 1 FROM astrbot_batches b CROSS JOIN astrbot_sources s
                     ON s.namespace=b.namespace AND s.batch_id=b.batch_id
                     WHERE b.memory_id=m.id AND b.namespace=m.namespace AND s.role='user'))
             UNION ALL
             SELECT DISTINCT r.pos, h.scope_key, 0
             FROM requested r CROSS JOIN person_links p ON p.provider='qq' AND p.account=r.account
             CROSS JOIN graph_nodes n ON n.id=p.node_id AND n.kind='person' AND n.namespace=?2
             CROSS JOIN graph_edges e ON (e.source_id=p.node_id OR e.target_id=p.node_id)
             CROSS JOIN memories m ON m.id=e.memory_id AND m.revision=e.revision
             CROSS JOIN history_scope_links h ON h.memory_id=m.id AND h.memory_revision=m.revision
             WHERE e.origin='livingmemory' AND e.relation IN ('mentioned_in','co_occurs_with')
             AND m.namespace=?2 AND m.logical_key GLOB ?3
             AND (e.expires_at IS NULL OR e.expires_at>unixepoch()) AND {active}"
        ))?;
        let mut rows = stmt.query(params![
            serde_json::to_string(accounts)?,
            self.namespace(),
            IMPORTED_KEY_PATTERN
        ])?;
        while let Some(row) = rows.next()? {
            let pos = usize::from(row.get::<_, u16>(0)?);
            let mut key = row.get_ref(1)?.as_str()?;
            let author: bool = row.get(2)?;
            if author {
                let Some(raw) = key.strip_prefix("\0astrbot:") else {
                    continue;
                };
                key = raw;
            }
            // Merged or channel scopes contain null. Never infer field boundaries
            // from a string prefix, a label or an account in the summary text.
            let Ok([base, bot, chat, persona, sender]) = serde_json::from_str::<[String; 5]>(key)
            else {
                continue;
            };
            if base != self.namespace()
                || bot != adapter
                || !valid_group(&chat)
                || !valid_qq(&sender)
                || qq_bot(&bot) == Some(sender.as_str())
                || (author && sender != accounts[pos])
                || !crate::social::supported(&bot, &chat, &persona, &sender)
                || self
                    .settings
                    .social
                    .bindings
                    .iter()
                    .any(|b| b.client != client && b.covers_scope(&bot, &chat, &persona, &sender))
            {
                continue;
            }
            let result = &mut results[pos];
            if !author {
                result.mentioned = true;
            } else if chat == conversation {
                result.here = true;
            } else {
                result.elsewhere = true;
            }
        }
        Ok(results)
    }
}
