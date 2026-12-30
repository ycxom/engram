//! Group encounters require exact provider, adapter and account evidence.
use super::{IMPORTED_KEY_PATTERN, Store, actors::valid_identifier};
use anyhow::Result;
use rusqlite::params;
use serde::Serialize;

#[cfg(test)]
mod tests;

pub(crate) fn valid_account(value: &str) -> bool {
    valid_identifier(value, 512) && !value.contains('*') && !value.starts_with("g:")
}

// Apply the same structural checks to the request and stored provenance. Only the
// adapter can attest the platform's account format and the actual group event.
pub(crate) fn valid_group_scope(adapter: &str, chat: &str, persona: &str, sender: &str) -> bool {
    crate::social::supported(adapter, chat, persona, sender)
        && !adapter.starts_with("g:")
        && adapter.trim() == adapter
        && chat
            .strip_prefix("group:")
            .is_some_and(|id| id.trim() == id)
        && valid_account(sender)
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
        provider: &str,
        bot_account: &str,
        accounts: &[String],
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
             FROM requested r CROSS JOIN actors a ON a.provider=?5 AND a.account=r.account
             WHERE EXISTS (
                 SELECT 1 FROM graph_edges e
                 JOIN memories m ON m.id=e.memory_id AND m.revision=e.revision
                 WHERE e.source_id=a.node_id AND e.origin='auto' AND e.relation='mentioned_in'
                 AND m.namespace=a.namespace AND m.kind='summary'
                 AND (e.expires_at IS NULL OR e.expires_at>unixepoch()) AND {active}
                 AND EXISTS (
                     SELECT 1 FROM memory_batches b CROSS JOIN memory_sources s
                     ON s.namespace=b.namespace AND s.batch_id=b.batch_id
                     WHERE b.memory_id=m.id AND b.namespace=m.namespace AND s.role='user'
                     AND b.multi_author=0 AND (b.profile_adapter IS NULL OR b.profile_adapter=?4)))
             UNION ALL
             SELECT DISTINCT r.pos, h.scope_key, 0
             FROM requested r CROSS JOIN person_links p ON p.provider=?5 AND p.account=r.account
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
            IMPORTED_KEY_PATTERN,
            adapter,
            provider
        ])?;
        while let Some(row) = rows.next()? {
            let pos = usize::from(row.get::<_, u16>(0)?);
            let mut key = row.get_ref(1)?.as_str()?;
            let author: bool = row.get(2)?;
            if author {
                let Some(raw) = key.strip_prefix(crate::store::CONVERSATION_PREFIX) else {
                    continue;
                };
                key = raw;
            }
            // Merged or channel scopes contain null. Never infer field boundaries
            // from a string prefix, a label or an account in the summary text.
            let Ok([base, instance, chat, persona, sender]) =
                serde_json::from_str::<[String; 5]>(key)
            else {
                continue;
            };
            if base != self.namespace()
                || instance != adapter
                || sender == bot_account
                || (author && sender != accounts[pos])
                || !valid_group_scope(&instance, &chat, &persona, &sender)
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
