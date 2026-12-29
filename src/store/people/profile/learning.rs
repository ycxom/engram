//! One short reservation transaction, no database lock across the model call.
use super::{
    Account, LearningJob, PersonConflict, Result, Store, Transaction, TransactionBehavior, ensure,
    params, valid_text,
};
use rusqlite::{OptionalExtension, Row};

const CHECK_SECONDS: i64 = 600;
// Leave headroom beyond the maximum configured model timeout (600 seconds).
const LEASE_SECONDS: i64 = 660;

pub(super) const LEARNING_COLUMNS: &str = "l.target_id AS learning_id,
    l.personality AS learned_personality,l.tone AS learned_tone,l.learned_at,l.evidence,
    l.lease IS NOT NULL AND l.next_at>unixepoch() AS running,
    l.failures>0 AND l.next_at>unixepoch() AS retry,l.next_at";

#[derive(Default)]
pub(super) struct LearningView<'a> {
    pub enabled: bool,
    pub personality: &'a str,
    pub tone: &'a str,
    pub at: Option<i64>,
    pub count: usize,
    pub status: &'static str,
}

pub(super) const DUE: &str = "SELECT l.target_id,l.provider,l.account,l.evidence,p.revision
    FROM person_profile_learning l CROSS JOIN person_profiles p USING(base,target_id)
    WHERE l.base=?1 AND l.next_at<=unixepoch() AND (?2 OR NOT p.automatic) AND NOT EXISTS(
        SELECT 1 FROM person_profile_learning WHERE base=?1 AND lease IS NOT NULL AND next_at>unixepoch())
    ORDER BY l.next_at LIMIT 1";

pub(super) fn account_from_row(row: &Row<'_>) -> rusqlite::Result<Option<Account>> {
    Ok(row
        .get::<_, Option<String>>("provider")?
        .zip(row.get("account")?)
        .map(|(provider, account)| Account { provider, account }))
}

impl Store {
    pub(super) fn configure_learning(&self, id: &str, account: Option<Account>) -> Result<()> {
        // An orphaned manual profile can still be edited or deleted. Without a
        // stable account there is no safe indexed source to start learning from.
        ensure!(account.is_some() || id.starts_with("b_"), PersonConflict);
        self.db.execute(
            "INSERT INTO person_profile_learning(base,target_id,provider,account) VALUES(?1,?2,?3,?4)
             ON CONFLICT(base,target_id) DO UPDATE SET lease=NULL,
                next_at=CASE WHEN lease IS NULL THEN next_at ELSE 0 END",
            params![self.namespace(),id,account.as_ref().map(|a|&a.provider),account.as_ref().map(|a|&a.account)],
        )?;
        Ok(())
    }

    pub(super) fn visible_learning<'a>(
        &self,
        id: &str,
        row: &'a Row<'_>,
    ) -> Result<LearningView<'a>> {
        if row.get_ref("learning_id")?.as_str_or_null()?.is_none() {
            return Ok(LearningView {
                status: "已关闭",
                ..Default::default()
            });
        }
        let at = row.get::<_, Option<i64>>("learned_at")?;
        let mut view = LearningView {
            enabled: true,
            ..Default::default()
        };
        if at.is_some() {
            view.count = self.valid_evidence_count(id, row.get_ref("evidence")?.as_str()?)?;
            if view.count > 0 {
                view.at = at;
                view.personality = row.get_ref("learned_personality")?.as_str()?;
                view.tone = row.get_ref("learned_tone")?.as_str()?;
            }
        }
        view.status = if row.get::<_, bool>("automatic")? && !self.settings.profiles.auto_create {
            "全局自动创建已关闭"
        } else if !self.settings.profiles.learning_enabled {
            "全局学习已暂停"
        } else if row.get::<_, bool>("running")? {
            "学习中"
        } else if row.get::<_, bool>("retry")? {
            "更新失败，稍后重试"
        } else if view.at.is_some() {
            "已学习"
        } else if at.is_some() {
            "依据失效，等待更新"
        } else if row.get::<_, i64>("next_at")? == 0 {
            "等待更新"
        } else {
            "等待本人发言"
        };
        Ok(view)
    }

    pub(crate) fn next_profile_learning(&self) -> Result<Option<LearningJob>> {
        if !self.settings.profiles.learning_enabled {
            return Ok(None);
        }
        let base = self.namespace();
        let due = params![base, self.settings.profiles.auto_create];
        // Most ticks end here, with no writer lock and no message lookups.
        if !self.db.prepare_cached(DUE)?.exists(due)? {
            return Ok(None);
        }
        let tx = Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        // Unchanged profiles should not consume a whole provider interval each.
        for _ in 0..8 {
            let pending = tx
                .prepare_cached(DUE)?
                .query_row(due, |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        account_from_row(r)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                    ))
                })
                .optional()?;
            let Some((id, account, previous, revision)) = pending else {
                break;
            };
            let (samples, evidence) = self.profile_evidence(&id, account.as_ref())?;
            if samples.len() < self.settings.profiles.min_messages || previous == evidence {
                tx.execute(
                    "UPDATE person_profile_learning SET lease=NULL,failures=0,next_at=unixepoch()+?3
                     WHERE base=?1 AND target_id=?2",
                    params![base, id, CHECK_SECONDS],
                )?;
                continue;
            }
            let lease = tx.query_row(
                "UPDATE person_profile_learning SET lease=lower(hex(randomblob(16))),next_at=unixepoch()+?3
                 WHERE base=?1 AND target_id=?2 RETURNING lease",
                params![base, id, LEASE_SECONDS],
                |r| r.get(0),
            )?;
            tx.commit()?;
            return Ok(Some(LearningJob {
                samples,
                id,
                revision,
                lease,
                evidence,
            }));
        }
        tx.commit()?;
        Ok(None)
    }

    pub(crate) fn cancel_profile_learning(&self, job: LearningJob) -> Result<()> {
        self.db.execute(
            "UPDATE person_profile_learning SET lease=NULL,next_at=0
             WHERE base=?1 AND target_id=?2 AND lease=?3",
            params![self.namespace(), job.id, job.lease],
        )?;
        Ok(())
    }

    pub(crate) fn finish_profile_learning(
        &self,
        job: LearningJob,
        result: Option<(String, String)>,
    ) -> Result<bool> {
        let base = self.namespace();
        let tx = Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        // CAS against the exact manual edit and lease. The IMMEDIATE transaction
        // keeps both predicates and the evidence stable until commit.
        let current = tx.prepare_cached(
            "SELECT 1 FROM person_profile_learning l JOIN person_profiles p USING(base,target_id)
             WHERE l.base=?1 AND l.target_id=?2 AND p.revision=?3 AND l.lease=?4 AND l.next_at>unixepoch()
             AND (?5 OR NOT p.automatic)"
        )?.exists(params![base, job.id, job.revision, job.lease,self.settings.profiles.auto_create])?;
        if !current || !self.settings.profiles.learning_enabled {
            return Ok(false);
        }
        let result = result.filter(|(p, t)| valid_text(p, t));
        let success = if self.valid_evidence_count(&job.id, &job.evidence)?
            < self.settings.profiles.min_messages
        {
            tx.execute(
                "UPDATE person_profile_learning SET lease=NULL,failures=0,next_at=unixepoch()+?3
                WHERE base=?1 AND target_id=?2",
                params![base, job.id, CHECK_SECONDS],
            )?;
            false
        } else if let Some((personality, tone)) = result {
            let shorten = |s: &str| s.trim().chars().take(100).collect::<String>();
            tx.execute(
                "UPDATE person_profile_learning SET lease=NULL,failures=0,next_at=unixepoch()+?3,
                 learned_at=unixepoch(),personality=?4,tone=?5,evidence=?6 WHERE base=?1 AND target_id=?2",
                params![base, job.id, self.settings.profiles.refresh_minutes * 60, shorten(&personality), shorten(&tone), job.evidence],
            )?;
            true
        } else {
            // 15 minutes, 30 minutes, ... up to six hours. Keep any still-valid
            // previous result and never persist a provider's error message.
            tx.execute(
                "UPDATE person_profile_learning SET lease=NULL,failures=min(failures+1,5),
                next_at=unixepoch()+min(900 << failures,21600) WHERE base=?1 AND target_id=?2",
                params![base, job.id],
            )?;
            false
        };
        tx.commit()?;
        Ok(success)
    }
}
