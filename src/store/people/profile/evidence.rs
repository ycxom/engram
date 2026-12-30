//! The model sees original messages. Only their references and digests survive the job.
use super::{Account, Result, Store, account_id, params};
use crate::settings::PROFILE_WINDOW;
use crate::store::{namespace_bounds, normalized_content};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};

// Preserve the v16 tuple for archived messages. Standalone observation N uses
// [-N, 0, 1, digest], a disjoint domain with no synthetic summary or graph edge.
type Reference = (i64, i64, i64, String);

struct Quote {
    order: (i64, i64),
    seq: i64,
    memory: i64,
    revision: i64,
    text: String,
}

enum Quotes {
    Individual,
    EarlyIndividual,
    Group,
    EarlyGroup,
    Restored,
    Reference,
}

pub(super) fn digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text))
}

// Both the legacy sender and the explicit provider:account form are individual
// scopes. A shared channel, account group or another base is not an author.
fn is_sender(namespace: &str, base: &str, provider: &str, account: &str) -> bool {
    let Some(raw) = namespace.strip_prefix(crate::store::CONVERSATION_PREFIX) else {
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
        mut visit: impl FnMut(&str) -> Result<()>,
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
            "SELECT namespace FROM actors WHERE provider=?1 AND account=?2
             AND namespace>=CAST(?3 AS TEXT) AND namespace<CAST(?4 AS TEXT)",
        )?;
        let mut rows = stmt.query(params![a.provider, a.account, low, high])?;
        while let Some(row) = rows.next()? {
            let ns: String = row.get(0)?;
            if is_sender(&ns, base, &a.provider, &a.account) {
                visit(&ns)?;
            }
        }
        Ok(())
    }

    // Use the same ownership and lifecycle checks for drafting, committing and
    // reading. Pre-v17 messages lack an actor pointer. Only infer authorship
    // inside a verified personal scope, on an unchanged, unshared summary
    // with its original actor edge. Never infer it from a name or mention.
    fn quote_sql(&self, quotes: Quotes) -> String {
        let active = self.typed_active_on("m", "NULL", false);
        let individual = "memory_sources s LEFT JOIN profile_authors p ON p.seq=s.seq";
        let (sources, filter, order) = match quotes {
            Quotes::Individual | Quotes::EarlyIndividual => (
                individual,
                "s.namespace=?1 AND b.multi_author=0",
                if matches!(quotes, Quotes::Individual) { "ORDER BY s.seq DESC LIMIT 96" } else { "ORDER BY s.seq ASC LIMIT 96" },
            ),
            Quotes::Group | Quotes::EarlyGroup => (
                "profile_authors p CROSS JOIN memory_sources s ON s.seq=p.seq",
                "p.base=?1 AND p.provider=?3 AND p.account=?4 AND b.multi_author=1",
                if matches!(quotes, Quotes::Group) { "ORDER BY p.seq DESC LIMIT 96" } else { "ORDER BY p.seq ASC LIMIT 96" },
            ),
            Quotes::Restored => (
                "profile_restored_evidence r CROSS JOIN memory_sources s ON s.seq=r.seq LEFT JOIN profile_authors p ON p.seq=s.seq",
                "r.base=?1 AND r.target_id=?3 AND r.memory_id=m.id AND r.revision=m.revision",
                "LIMIT 12",
            ),
            Quotes::Reference => (
                "memory_sources s LEFT JOIN profile_authors p ON p.seq=s.seq
                 LEFT JOIN profile_restored_evidence r ON r.seq=s.seq AND r.target_id=?3 AND r.base=?4",
                "s.seq=?1",
                "",
            ),
        };
        let (restored, expected) = match quotes {
            Quotes::Reference | Quotes::Restored => {
                ("(r.memory_id=m.id AND r.revision=m.revision)", "r.digest")
            }
            _ => ("0", "NULL"),
        };
        format!("SELECT s.seq,m.id,m.revision,substr(s.content,1,320),s.namespace,a.provider,a.account,
                   p.base,p.provider,p.account,{expected}
            FROM {sources}
            CROSS JOIN memory_batches b ON b.namespace=s.namespace AND b.batch_id=s.batch_id
            CROSS JOIN memories m ON m.id=b.memory_id AND m.namespace=b.namespace
            LEFT JOIN actors a ON a.namespace=s.namespace
            WHERE {filter} AND s.role='user' AND m.kind='summary' AND {active}
            AND ((b.multi_author=1 AND p.revision=m.revision AND s.actor_node_id IS NULL AND NOT ?2) OR
             (b.multi_author=0 AND p.seq IS NULL AND ((?2 AND s.actor_node_id IS NULL AND m.revision=1) OR
              ((s.actor_node_id=a.node_id OR (s.actor_node_id IS NULL AND b.origin IS NULL AND b.profile_adapter IS NULL
                AND ({restored} OR (m.revision=1 AND NOT EXISTS (
                    SELECT 1 FROM memory_batches other WHERE other.memory_id=m.id AND other.batch_id<>b.batch_id)))))
              AND EXISTS(SELECT 1 FROM graph_edges e WHERE e.source_id=a.node_id
              AND e.memory_id=m.id AND e.revision=m.revision AND e.origin='auto'
              AND e.relation='mentioned_in' AND (e.expires_at IS NULL OR e.expires_at>unixepoch()))))))
            {order}")
    }

    fn quote_matches_target(
        &self,
        id: &str,
        row: &rusqlite::Row<'_>,
        binding: Option<&str>,
    ) -> Result<bool> {
        let ns = row.get_ref(4)?.as_str()?;
        let base = self.namespace();
        if let Some(expected) = row.get_ref(10)?.as_str_or_null()?
            && digest(row.get_ref(3)?.as_str()?) != expected
        {
            return Ok(false);
        }
        if let Some(author_base) = row.get_ref(7)?.as_str_or_null()? {
            let provider = row.get_ref(8)?.as_str()?;
            let account = row.get_ref(9)?.as_str()?;
            return Ok(author_base == base
                && binding.is_none()
                && account_id(base, provider, account) == id);
        }
        if binding.is_some_and(|expected| expected != ns) {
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
        let mut stmt = self
            .db
            .prepare_cached(&self.quote_sql(Quotes::Individual))?;
        let mut early = self
            .db
            .prepare_cached(&self.quote_sql(Quotes::EarlyIndividual))?;
        let mut quotes = Vec::new();
        let mut collect = |mut rows: rusqlite::Rows<'_>| -> Result<bool> {
            let before = quotes.len();
            while let Some(row) = rows.next()? {
                if !self.quote_matches_target(id, row, binding.as_deref())? {
                    continue;
                }
                let seq = row.get(0)?;
                quotes.push(Quote {
                    order: (seq, 0),
                    seq,
                    memory: row.get(1)?,
                    revision: row.get(2)?,
                    text: row.get(3)?,
                });
            }
            Ok(quotes.len() - before == PROFILE_WINDOW)
        };
        self.visit_sample_namespaces(id, account, |ns| {
            if collect(stmt.query(params![ns, binding.is_some()])?)? {
                collect(early.query(params![ns, binding.is_some()])?)?;
            }
            Ok(())
        })?;
        if binding.is_some() || id.starts_with("a_") {
            let mut restored = self.db.prepare_cached(&self.quote_sql(Quotes::Restored))?;
            collect(restored.query(params![self.namespace(), binding.is_some(), id])?)?;
        }
        if let Some(a) = account
            && account_id(self.namespace(), &a.provider, &a.account) == id
        {
            let mut groups = self.db.prepare_cached(&self.quote_sql(Quotes::Group))?;
            let args = params![self.namespace(), false, a.provider, a.account];
            if collect(groups.query(args)?)? {
                let mut early = self
                    .db
                    .prepare_cached(&self.quote_sql(Quotes::EarlyGroup))?;
                collect(early.query(args)?)?;
            }
            let mut observations = self.db.prepare_cached(
                "SELECT seq,after_source,content,namespace FROM profile_observations
                 WHERE base=?1 AND provider=?2 AND account=?3 ORDER BY seq DESC LIMIT 96",
            )?;
            let mut rows = observations.query(params![self.namespace(), a.provider, a.account])?;
            while let Some(row) = rows.next()? {
                if is_sender(
                    row.get_ref(3)?.as_str()?,
                    self.namespace(),
                    &a.provider,
                    &a.account,
                ) {
                    let seq: i64 = row.get(0)?;
                    quotes.push(Quote {
                        order: (row.get(1)?, seq),
                        seq: -seq,
                        memory: 0,
                        revision: 1,
                        text: row.get(2)?,
                    });
                }
            }
        }
        quotes.sort_unstable_by_key(|q| std::cmp::Reverse(q.order));
        let mut seen = HashSet::new();
        let mut counts = HashMap::new();
        let mut selected = Vec::new();
        for quote in quotes {
            let key = normalized_content(&quote.text);
            if key.is_empty() || !seen.insert(key) {
                continue;
            }
            let round = counts
                .entry(if quote.memory == 0 {
                    quote.seq
                } else {
                    quote.memory
                })
                .or_insert(0);
            selected.push((*round, std::cmp::Reverse(quote.order), quote));
            *round += 1;
        }
        // Prefer one distinct quote per memory before taking a second, then
        // restore newest-first order to keep the model input deterministic.
        selected.sort_unstable_by_key(|q| (q.0, q.1));
        let limit = self.settings.profiles.max_messages;
        // Keep most slots for recent conversations. Spread the remaining
        // slots over older evidence instead of letting a burst erase it.
        // With just one extra candidate retain the normal rolling window.
        if selected.len() > limit + 1 && limit > 1 {
            let older = (limit / 3).max(1);
            let recent = limit - older;
            selected[recent..].sort_unstable_by_key(|q| q.1);
            let span = selected.len() - recent;
            for i in 0..older {
                let index = recent + (i + 1) * span / older - 1;
                selected.swap(recent + i, index);
            }
        }
        selected.truncate(limit);
        selected.sort_unstable_by_key(|q| q.1);
        let (samples, refs): (Vec<_>, Vec<Reference>) = selected
            .into_iter()
            .map(|(_, _, q)| {
                let reference = (q.seq, q.memory, q.revision, digest(&q.text));
                (q.text, reference)
            })
            .unzip();
        Ok((samples, serde_json::to_string(&refs)?))
    }

    /// Point reads only. A removed batch must invalidate the result even when
    /// another batch still reinforces the same summary at the same revision.
    pub(super) fn valid_evidence_count(&self, id: &str, evidence: &str) -> Result<usize> {
        let refs: Vec<Reference> = serde_json::from_str(evidence)?;
        // Changing the next sampling range does not revoke an existing result.
        if !(1..=PROFILE_WINDOW).contains(&refs.len()) {
            return Ok(0);
        }
        let base = self.namespace();
        let binding = self.profile_binding(id).map(|b| b.namespace(base));
        if binding.is_none() && !id.starts_with("a_") {
            return Ok(0);
        }
        let mut stmt = self.db.prepare_cached(&self.quote_sql(Quotes::Reference))?;
        for (seq, m, r, hash) in &refs {
            if *seq < 0 {
                let Some(observation) = seq.checked_neg() else {
                    return Ok(0);
                };
                if binding.is_some() || *m != 0 || *r != 1 {
                    return Ok(0);
                }
                let mut obs = self.db.prepare_cached(
                    "SELECT namespace,provider,account,content FROM profile_observations WHERE base=?1 AND seq=?2"
                )?;
                let mut rows = obs.query(params![base, observation])?;
                let Some(row) = rows.next()? else {
                    return Ok(0);
                };
                let provider = row.get_ref(1)?.as_str()?;
                let account = row.get_ref(2)?.as_str()?;
                if !is_sender(row.get_ref(0)?.as_str()?, base, provider, account)
                    || account_id(base, provider, account) != id
                    || digest(row.get_ref(3)?.as_str()?) != *hash
                {
                    return Ok(0);
                }
                continue;
            }
            let mut rows = stmt.query(params![seq, binding.is_some(), id, base])?;
            let Some(row) = rows.next()? else {
                return Ok(0);
            };
            if row.get::<_, i64>(1)? != *m
                || row.get::<_, i64>(2)? != *r
                || !self.quote_matches_target(id, row, binding.as_deref())?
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
        store.quote_sql(Quotes::Individual),
        store.quote_sql(Quotes::EarlyIndividual),
        store.quote_sql(Quotes::Group),
        store.quote_sql(Quotes::EarlyGroup),
        store.quote_sql(Quotes::Restored),
        store.quote_sql(Quotes::Reference),
        super::learning::DUE.to_owned(),
    ] {
        let mut stmt = store.db.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
        let mut rows = stmt.raw_query();
        while let Some(row) = rows.next()? {
            let detail: String = row.get(3)?;
            assert!(
                !detail.starts_with("SCAN ") && !detail.contains("TEMP B-TREE"),
                "{detail}"
            );
        }
    }
    Ok(())
}
