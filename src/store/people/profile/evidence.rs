//! The model sees original messages. Only their references and digests survive the job.
use super::{Account, Result, Store, account_id, params};
use crate::store::{namespace_bounds, normalized_content};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};

type Reference = (i64, i64, i64, String);

const RECENT: &str = "(SELECT seq,namespace,batch_id,content,actor_node_id FROM astrbot_sources
    WHERE namespace=?1 AND role='user' ORDER BY seq DESC LIMIT 96)";
const GROUP_RECENT: &str = "(SELECT s.seq,s.namespace,s.batch_id,s.content,s.actor_node_id
    FROM profile_authors p CROSS JOIN astrbot_sources s ON s.seq=p.seq
    WHERE p.base=?1 AND p.provider=?3 AND p.account=?4 AND s.role='user' ORDER BY p.seq DESC LIMIT 96)";
const REFERENCED: &str = "(SELECT seq,namespace,batch_id,content,actor_node_id FROM astrbot_sources WHERE seq=?1 AND role='user')";

fn digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text))
}

// Both the legacy sender and the explicit provider:account form are individual
// scopes. A shared channel, account group or another base is not an author.
fn is_sender(namespace: &str, base: &str, provider: &str, account: &str) -> bool {
    let Some(raw) = namespace.strip_prefix("\0astrbot:") else {
        return false;
    };
    let Ok([root, _, _, _, sender]) = serde_json::from_str::<[String; 5]>(raw) else {
        return false;
    };
    root == base && (sender == account || sender == format!("{provider}:{account}"))
}

impl Store {
    fn visit_sample_namespaces(
        &self,
        id: &str,
        account: Option<&Account>,
        mut visit: impl FnMut(&str) -> Result<bool>,
    ) -> Result<()> {
        let base = self.namespace();
        if let Some(b) = self.profile_binding(id) {
            let ns = b.namespace(base);
            let conflict = self.db.prepare_cached(
                "SELECT 1 FROM actors WHERE namespace=?1 AND account<>?2 AND provider||':'||account<>?2"
            )?.exists(params![ns,b.sender])?;
            if !conflict {
                visit(&ns)?;
            }
            return Ok(());
        }
        let Some(a) = account else {
            return Ok(());
        };
        if account_id(base, &a.provider, &a.account) != id {
            return Ok(());
        }
        let (low, high) = namespace_bounds(base)?;
        let mut stmt = self.db.prepare_cached(
            "SELECT namespace FROM actors a WHERE provider=?1 AND account=?2
             AND CAST(namespace AS BLOB)>=?3 AND CAST(namespace AS BLOB)<?4
             ORDER BY (SELECT seq FROM astrbot_sources WHERE namespace=a.namespace AND role='user'
                       ORDER BY seq DESC LIMIT 1) DESC",
        )?;
        let mut scopes = 0;
        let mut rows = stmt.query(params![a.provider, a.account, low, high])?;
        while let Some(row) = rows.next()? {
            let ns: String = row.get(0)?;
            // A bot alias can combine batches from different adapters. Count
            // only scopes that contributed evidence after checking each batch.
            if is_sender(&ns, base, &a.provider, &a.account) && visit(&ns)? {
                scopes += 1;
                if scopes == 12 {
                    break;
                }
            }
        }
        Ok(())
    }

    // Use the same ownership and lifecycle checks for drafting, committing and
    // reading. actors.namespace is UNIQUE. A binding also permits legacy batches
    // without an actor, but only in that binding's own sender namespace.
    fn quote_sql(&self, sources: &str) -> String {
        let active = self.typed_active_on("m", "NULL", false);
        format!("SELECT s.seq,m.id,m.revision,substr(s.content,1,320),s.namespace,a.provider,a.account,
                   b.profile_adapter,p.base,p.scene,p.provider,p.account,s.actor_node_id IS a.node_id AND a.node_id IS NOT NULL
            FROM {sources} s
            CROSS JOIN astrbot_batches b ON b.namespace=s.namespace AND b.batch_id=s.batch_id
            CROSS JOIN memories m ON m.id=b.memory_id AND m.namespace=b.namespace
            LEFT JOIN actors a ON a.namespace=s.namespace
            LEFT JOIN profile_authors p ON p.seq=s.seq
            WHERE m.kind='summary' AND {active}
            AND ((b.multi_author=1 AND p.revision=m.revision AND NOT ?2) OR
             (b.multi_author=0 AND (?2 OR ((s.actor_node_id=a.node_id OR (s.actor_node_id IS NULL AND b.profile_adapter IS NULL))
              AND EXISTS(SELECT 1 FROM graph_edges e WHERE e.source_id=a.node_id
              AND e.memory_id=m.id AND e.revision=m.revision AND e.origin='auto'
              AND e.relation='mentioned_in' AND (e.expires_at IS NULL OR e.expires_at>unixepoch()))))))")
    }

    // Legacy single-sender scopes encode the conversation in the namespace.
    // A bot account may have replaced the adapter there. New batches retain it.
    fn individual_scene(&self, ns: &str, adapter: Option<&str>) -> (bool, bool) {
        let Some(raw) = ns.strip_prefix("\0astrbot:") else {
            return (false, false);
        };
        let Ok([base, _, conversation, _, _]) = serde_json::from_str::<[String; 5]>(raw) else {
            return (false, false);
        };
        if base != self.namespace() {
            return (false, false);
        }
        let group = conversation.starts_with("group:")
            || self
                .settings
                .social
                .bindings
                .iter()
                .any(|b| b.group() && b.namespace(&base) == ns);
        let policy = &self.settings.profiles;
        // Older namespaces cannot distinguish an adapter from a bot alias.
        // A specific allow cannot identify them, and an exclusion may apply.
        let enabled = policy
            .scene(adapter.unwrap_or_default(), &conversation, group)
            .0
            && (adapter.is_some()
                || !policy.scene_rules.iter().any(|rule| {
                    rule.conversation == conversation
                        && !rule.adapter.is_empty()
                        && rule.learn == Some(false)
                }));
        (enabled, group)
    }

    fn quote_allowed(
        &self,
        id: &str,
        row: &rusqlite::Row<'_>,
        binding: Option<&str>,
    ) -> Result<bool> {
        let ns = row.get_ref(4)?.as_str()?;
        let adapter = row.get_ref(7)?.as_str_or_null()?;
        let base = self.namespace();
        if let Some(scene) = row.get_ref(9)?.as_str_or_null()? {
            let provider = row.get_ref(10)?.as_str()?;
            let account = row.get_ref(11)?.as_str()?;
            return Ok(row.get_ref(8)?.as_str()? == base
                && binding.is_none()
                && account_id(base, provider, account) == id
                && self
                    .settings
                    .accounts
                    .group_of(&format!("{provider}:{account}"))
                    .is_none()
                && adapter.is_some_and(|a| self.settings.profiles.scene(a, scene, true).0));
        }
        let (enabled, group) = self.individual_scene(ns, adapter);
        if !enabled
            || binding.is_some_and(|expected| expected != ns)
            || (group && !row.get::<_, bool>(12)?)
        {
            return Ok(false);
        }
        if let Some(provider) = row.get_ref(5)?.as_str_or_null()? {
            let account = row.get_ref(6)?.as_str()?;
            return Ok(is_sender(ns, base, provider, account)
                && (binding.is_some() || account_id(base, provider, account) == id));
        }
        Ok(binding.is_some())
    }

    pub(super) fn profile_evidence(
        &self,
        id: &str,
        account: Option<&Account>,
    ) -> Result<(Vec<String>, String)> {
        // A separate indexed, bounded range per namespace avoids sorting the
        // entire message history of a frequent speaker before applying LIMIT.
        let binding = self
            .profile_binding(id)
            .map(|b| b.namespace(self.namespace()));
        let mut stmt = self.db.prepare_cached(&self.quote_sql(RECENT))?;
        let mut quotes = Vec::new();
        let mut collect = |mut rows: rusqlite::Rows<'_>, multi: bool| -> Result<bool> {
            let before = quotes.len();
            while let Some(row) = rows.next()? {
                if row.get_ref(9)?.as_str_or_null()?.is_some() != multi
                    || !self.quote_allowed(id, row, binding.as_deref())?
                {
                    continue;
                }
                quotes.push((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                ));
            }
            Ok(quotes.len() > before)
        };
        self.visit_sample_namespaces(id, account, |ns| {
            collect(stmt.query(params![ns, binding.is_some()])?, false)
        })?;
        if let Some(a) = account
            && id.starts_with("a_")
        {
            let mut groups = self.db.prepare_cached(&self.quote_sql(GROUP_RECENT))?;
            collect(
                groups.query(params![self.namespace(), false, a.provider, a.account])?,
                true,
            )?;
        }
        quotes.sort_unstable_by_key(|q| std::cmp::Reverse(q.0));
        quotes.truncate(96);
        let mut seen = HashSet::new();
        let mut counts = HashMap::new();
        let mut selected = Vec::new();
        for (seq, memory, revision, text) in quotes {
            let key = normalized_content(&text);
            if key.is_empty() || !seen.insert(key) {
                continue;
            }
            let round = counts.entry(memory).or_insert(0);
            selected.push((*round, std::cmp::Reverse(seq), memory, revision, text));
            *round += 1;
        }
        // Prefer one distinct quote per memory before taking a second, then
        // restore newest-first order to keep the model input deterministic.
        selected.sort_unstable_by_key(|q| (q.0, q.1));
        selected.truncate(12);
        selected.sort_unstable_by_key(|q| q.1);
        let (samples, refs): (Vec<_>, Vec<Reference>) = selected
            .into_iter()
            .map(|(_, seq, m, r, text)| {
                let reference = (seq.0, m, r, digest(&text));
                (text, reference)
            })
            .unzip();
        Ok((samples, serde_json::to_string(&refs)?))
    }

    /// Point reads only. A removed batch must invalidate the result even when
    /// another batch still reinforces the same summary at the same revision.
    pub(super) fn valid_evidence_count(&self, id: &str, evidence: &str) -> Result<usize> {
        let refs: Vec<Reference> = serde_json::from_str(evidence)?;
        if !(3..=12).contains(&refs.len()) {
            return Ok(0);
        }
        let base = self.namespace();
        let binding = self.profile_binding(id).map(|b| b.namespace(base));
        if binding.is_none() && !id.starts_with("a_") {
            return Ok(0);
        }
        let mut stmt = self.db.prepare_cached(&self.quote_sql(REFERENCED))?;
        for (seq, m, r, hash) in &refs {
            let mut rows = stmt.query(params![seq, binding.is_some()])?;
            let Some(row) = rows.next()? else {
                return Ok(0);
            };
            if row.get::<_, i64>(1)? != *m
                || row.get::<_, i64>(2)? != *r
                || !self.quote_allowed(id, row, binding.as_deref())?
                || digest(row.get_ref(3)?.as_str()?) != *hash
            {
                return Ok(0);
            }
        }
        Ok(refs.len())
    }
}

#[test]
fn profile_queries_use_bounded_indexes() -> Result<()> {
    let store = Store::open(std::path::Path::new(":memory:"), "main".into())?;
    for sql in [
        store.quote_sql(RECENT),
        store.quote_sql(GROUP_RECENT),
        store.quote_sql(REFERENCED),
        super::learning::DUE.to_owned(),
    ] {
        let mut stmt = store.db.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
        let mut rows = stmt.raw_query();
        while let Some(row) = rows.next()? {
            let detail: String = row.get(3)?;
            // The only scan should be the co-routine over the 96 recent rows.
            assert!(
                !detail.starts_with("SCAN ") || detail == "SCAN s",
                "{detail}"
            );
        }
    }
    Ok(())
}
