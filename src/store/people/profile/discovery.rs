//! Walk stable senders by key, never the graph of names, mentions or inferred links.
use super::{
    Account, LearningJob, Result, Store, Transaction, TransactionBehavior, account_id, binding_id,
    params,
};
use crate::store::namespace_bounds;
use rusqlite::OptionalExtension;

#[derive(Default)]
pub(crate) struct Discovery {
    binding: usize,
    last_namespace: Option<String>,
}

impl Discovery {
    pub(crate) fn next(&mut self, store: &Store) -> Result<Option<LearningJob>> {
        let policy = &store.settings.profiles;
        if !policy.learning_enabled {
            return Ok(None);
        }
        if policy.auto_create {
            self.discover_one(store)?;
        }
        store.next_profile_learning()
    }

    fn discover_one(&mut self, store: &Store) -> Result<()> {
        let base = store.namespace();
        let (low, high) = namespace_bounds(base)?;
        let mut actor = store.db.prepare_cached(
            "SELECT namespace,provider,account FROM actors WHERE namespace>CAST(?1 AS TEXT)
             AND namespace<CAST(?2 AS TEXT) ORDER BY namespace LIMIT 1",
        )?;
        let mut known = store.db.prepare_cached(
            "SELECT 1 FROM person_profiles WHERE base=?1 AND target_id=?2 UNION ALL
             SELECT 1 FROM person_profile_exclusions WHERE base=?1 AND target_id=?2",
        )?;
        // Bound work even if most accounts have no usable sources. Revisit the
        // beginning after each pass so older accounts with new messages qualify.
        for _ in 0..12 {
            let (id, label, account) =
                if let Some(b) = store.settings.social.bindings.get(self.binding) {
                    self.binding += 1;
                    (binding_id(base, b), format!("{} · {}", b.label, b.id), None)
                } else {
                    let after = self
                        .last_namespace
                        .as_ref()
                        .map_or(low.as_slice(), |s| s.as_bytes());
                    let Some((ns, a)) = actor
                        .query_row(params![after, high], |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                Account {
                                    provider: r.get(1)?,
                                    account: r.get(2)?,
                                },
                            ))
                        })
                        .optional()?
                    else {
                        *self = Self::default();
                        break;
                    };
                    self.last_namespace = Some(ns);
                    (
                        account_id(base, &a.provider, &a.account),
                        format!("{} / {}", a.provider, a.account),
                        Some(a),
                    )
                };
            if known.exists(params![base, id])? {
                continue;
            }
            let tx = Transaction::new_unchecked(&store.db, TransactionBehavior::Immediate)?;
            if known.exists(params![base, id])?
                || store.profile_evidence(&id, account.as_ref())?.0.len()
                    < store.settings.profiles.min_messages
            {
                continue;
            }
            // The row is a scheduling anchor only. No prompt exists until the
            // model succeeds and the original sources are checked again.
            tx.execute("INSERT INTO person_profiles(base,target_id,label,personality,tone,clients,mcp,automatic)
                        VALUES(?1,?2,?3,'','','[]',0,1)",params![base,id,label])?;
            store.configure_learning(&id, account)?;
            tx.commit()?;
            break;
        }
        Ok(())
    }
}
