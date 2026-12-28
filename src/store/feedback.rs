use super::{Store, actors::Actor};
use anyhow::Result;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Deserialize, Serialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Action {
    Helpful,
    Irrelevant,
    Confirmed,
    Contradicted,
    Superseded,
    Uncertain,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Evidence {
    memory_id: i64,
    source_seq: i64,
    revision: Option<i64>,
}

#[derive(Deserialize)]
pub(crate) struct Change {
    pub memory_id: i64,
    pub expected_revision: i64,
    action: Action,
    pub reason: Option<String>,
    evidence: Option<Evidence>,
    replacement_id: Option<i64>,
}

impl Change {
    fn retires(&self) -> bool {
        matches!(self.action, Action::Contradicted | Action::Superseded)
    }

    pub fn valid_evidence(&self) -> bool {
        let mandatory = self.action == Action::Confirmed || self.retires();
        (!mandatory || self.evidence.is_some())
            && self.evidence.as_ref().is_none_or(|e| {
                e.memory_id > 0 && e.source_seq > 0 && e.revision.is_none_or(|v| v > 0)
                    // Retiring the evidence itself would immediately erase the audit trail.
                    && (!self.retires() || e.memory_id != self.memory_id)
            })
            && (self.action == Action::Superseded) == self.replacement_id.is_some()
            && self
                .replacement_id
                .is_none_or(|id| id > 0 && id != self.memory_id)
    }
}

pub(crate) enum Outcome {
    Missing,
    Conflict,
    Saved(Value),
}

impl Store {
    pub(crate) fn feedback(
        &self,
        namespace: &str,
        owner: &str,
        actor: &Actor,
        change: Change,
    ) -> Result<Outcome> {
        let tx = Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        let active = self.typed_active_on("m", "NULL", false);
        let target = format!(
            "SELECT m.revision, ({active}) FROM memories m
             WHERE m.id=?1 AND m.namespace=?2 AND m.kind IN ('fact','summary')"
        );
        let lookup = |id| -> rusqlite::Result<Option<(i64, bool)>> {
            tx.query_row(&target, params![id, namespace], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()
        };
        let id = change.memory_id;
        let Some((revision, live)) = lookup(id)? else {
            return Ok(Outcome::Missing);
        };
        if revision != change.expected_revision {
            return Ok(Outcome::Conflict);
        }
        if !live {
            return Ok(Outcome::Missing);
        }
        if let Some(replacement) = change.replacement_id
            && !matches!(lookup(replacement)?, Some((_, true)))
        {
            return Ok(Outcome::Missing);
        }
        let (seq, proof_revision) = if let Some(e) = &change.evidence {
            let Some(proof_revision) = tx
                .query_row(
                    &format!(
                        "SELECT m.revision FROM astrbot_sources s
                         JOIN actors a ON a.node_id=s.actor_node_id AND a.namespace=s.namespace
                         JOIN astrbot_batches b ON b.namespace=s.namespace AND b.batch_id=s.batch_id
                         JOIN memories m ON m.id=b.memory_id AND m.namespace=b.namespace
                         WHERE s.seq=?1 AND m.id=?2 AND s.namespace=?3 AND s.role='user'
                           AND a.provider=?4 AND a.account=?5 AND m.kind='summary' AND {active}"
                    ),
                    params![
                        e.source_seq,
                        e.memory_id,
                        namespace,
                        actor.provider,
                        actor.account
                    ],
                    |r| r.get::<_, i64>(0),
                )
                .optional()?
            else {
                return Ok(Outcome::Missing);
            };
            if e.revision.is_some_and(|v| v != proof_revision) {
                return Ok(Outcome::Conflict);
            }
            (Some(e.source_seq), Some(proof_revision))
        } else {
            (None, None)
        };
        let action = serde_json::to_value(change.action)?;
        let feedback_id: i64 = tx.query_row(
            "INSERT INTO memory_feedback(memory_id, revision, owner, action, reason,
                                         source_seq, evidence_revision, replacement_id)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8) RETURNING id",
            params![
                id,
                revision,
                owner,
                action.as_str(),
                change.reason,
                seq,
                proof_revision,
                change.replacement_id
            ],
            |r| r.get(0),
        )?;
        let retired = change.retires();
        // Use the existing temporal boundary and version trigger. A later withdrawal of the
        // correction's evidence must not make a rejected statement current again.
        if retired {
            tx.execute(
                "UPDATE memories SET superseded_at=date('now'),revision=revision+1 WHERE id=?1",
                [id],
            )?;
        }
        tx.commit()?;
        Ok(Outcome::Saved(
            json!({"id":feedback_id,"memory_id":id,"action":action,"revision":revision+i64::from(retired),"retired":retired}),
        ))
    }

    pub(crate) fn feedback_history(
        &self,
        namespace: &str,
        owner: &str,
        id: i64,
        before: Option<i64>,
        limit: usize,
    ) -> Result<Vec<Value>> {
        let active = self.typed_active_on("m", "NULL", false);
        let mut stmt = self.db.prepare_cached(&format!(
            "SELECT f.id, f.revision, f.action, f.reason, f.created_at, f.replacement_id,
                    f.evidence_revision, m.id, s.seq FROM memory_feedback f
             JOIN memories target ON target.id=f.memory_id
             LEFT JOIN astrbot_sources s ON s.seq=f.source_seq AND s.namespace=target.namespace
                AND s.role='user' AND s.actor_node_id IS NOT NULL
             LEFT JOIN astrbot_batches b ON b.namespace=s.namespace AND b.batch_id=s.batch_id
             LEFT JOIN memories m ON m.id=b.memory_id AND m.namespace=b.namespace
                AND m.revision=f.evidence_revision AND m.kind='summary' AND {active}
             WHERE target.namespace=?1 AND f.owner=?2 AND f.memory_id=?3 AND (?4 IS NULL OR f.id<?4)
             ORDER BY f.id DESC LIMIT ?5"
        ))?;
        let rows = stmt.query_map(params![namespace, owner, id, before, limit as i64], |r| {
            let proof_revision: Option<i64> = r.get(6)?;
            let evidence_id: Option<i64> = r.get(7)?;
            let seq: Option<i64> = r.get(8)?;
            let withdrawn = proof_revision.is_some() && evidence_id.is_none();
            let reason: Option<String> = if withdrawn { None } else { r.get(3)? };
            Ok(json!({
                "id": r.get::<_,i64>(0)?, "revision": r.get::<_,i64>(1)?,
                "action": r.get::<_,String>(2)?, "reason": reason,
                "created_at": r.get::<_,i64>(4)?, "replacement_id": r.get::<_,Option<i64>>(5)?,
                "evidence": evidence_id.map(|mid| json!({"memory_id":mid,"source_seq":seq,"revision":proof_revision})),
                "evidence_unavailable": withdrawn
            }))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}
