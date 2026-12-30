use super::{Result, Store, Transaction, TransactionBehavior, account_id, params};
use crate::store::{actors::Actor, normalized_content};
use rusqlite::OptionalExtension;

#[derive(Debug, PartialEq)]
pub(crate) enum ObservationResult {
    Stored(bool),
    Conflict,
}

impl Store {
    pub(crate) fn observe_profile(
        &self,
        owner: &str,
        namespace: &str,
        actor: &Actor,
        message_id: &str,
        content: &str,
        occurred_at: Option<i64>,
    ) -> Result<ObservationResult> {
        let text: String = content.trim().chars().take(320).collect();
        let key = normalized_content(&text);
        let tx = Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        self.check_personal_actor(namespace, actor)?;
        let base = self.namespace();
        if let Some(previous) = tx
            .query_row(
                "SELECT content FROM profile_observations WHERE owner=?1 AND message_id=?2",
                params![owner, message_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
        {
            return Ok(if previous == text {
                ObservationResult::Stored(false)
            } else {
                ObservationResult::Conflict
            });
        }
        let target = account_id(base, &actor.provider, &actor.account);
        if key.is_empty() || tx.prepare_cached(
            "SELECT 1 FROM profile_observations WHERE base=?1 AND provider=?2 AND account=?3 AND owner=?4 AND normalized=?5"
        )?.exists(params![base,actor.provider,actor.account,owner,key])? {
            return Ok(ObservationResult::Stored(false));
        }
        tx.execute(
            "INSERT INTO profile_observations(base,namespace,owner,provider,account,display_name,message_id,content,normalized,occurred_at,after_source)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,coalesce((SELECT seq FROM sqlite_sequence WHERE name='memory_sources'),0))",
            params![base,namespace,owner,actor.provider,actor.account,actor.display_name.trim(),message_id,text,key,occurred_at],
        )?;
        // Keep a bounded window plus the exact evidence of the visible result. A busy
        // conversation must not make that result disappear before the next refresh.
        tx.execute(
            "DELETE FROM profile_observations WHERE seq IN (
                SELECT seq FROM profile_observations WHERE base=?1 AND provider=?2 AND account=?3
                ORDER BY seq DESC LIMIT -1 OFFSET 96)
             AND seq NOT IN (SELECT -json_extract(j.value,'$[0]') FROM person_profile_learning l, json_each(l.evidence) j
                 WHERE l.base=?1 AND l.target_id=?4 AND json_extract(j.value,'$[0]')<0)",
            params![base,actor.provider,actor.account,target],
        )?;
        self.wake_profile(&target)?;
        tx.commit()?;
        Ok(ObservationResult::Stored(true))
    }

    pub(crate) fn forget_observation(&self, owner: &str, message_id: &str) -> Result<bool> {
        let tx = Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        let author = tx
            .query_row(
                "DELETE FROM profile_observations WHERE base=?1 AND owner=?2 AND message_id=?3
             RETURNING provider,account",
                params![self.namespace(), owner, message_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;
        if let Some((provider, account)) = &author {
            self.wake_profile(&account_id(self.namespace(), provider, account))?;
        }
        tx.commit()?;
        Ok(author.is_some())
    }

    // An idle sample check backs off for ten minutes. End that wait on a new quote,
    // without bypassing a model cooldown, lease, pause or provider retry deadline.
    fn wake_profile(&self, id: &str) -> Result<()> {
        self.db.execute(
            "UPDATE person_profile_learning SET next_at=0 WHERE base=?1 AND target_id=?2
             AND enabled=1 AND failures=0 AND lease IS NULL AND next_at>unixepoch()
             AND (learned_at IS NULL OR learned_at+?3<=unixepoch())",
            params![
                self.namespace(),
                id,
                self.settings.profiles.refresh_minutes * 60
            ],
        )?;
        Ok(())
    }

    pub(in crate::store) fn wake_speaker(&self, actor: &Actor) -> Result<()> {
        self.wake_profile(&account_id(
            self.namespace(),
            &actor.provider,
            &actor.account,
        ))
    }

    pub(in crate::store) fn wake_binding(&self, namespace: &str) -> Result<()> {
        let base = self.namespace();
        for binding in &self.settings.social.bindings {
            if binding.namespace(base) == namespace {
                self.wake_profile(&super::binding_id(base, binding))?;
            }
        }
        Ok(())
    }
}
