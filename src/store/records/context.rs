//! Context that never expands via aliases, history grants or inferred identity.
use super::*;
use crate::store::relationship::WriteResult;
use rusqlite::OptionalExtension;

mod shared;
mod topics;

pub(crate) struct Context<'a> {
    pub(crate) store: &'a Store,
    pub(crate) owner: &'a str,
    pub(crate) room: &'a str,
    pub(crate) namespace: &'a str,
    pub(crate) actor: Option<&'a Actor>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Resolve {
    batch_id: String,
    message_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Empty {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Event {
    expected_revision: i64,
    evidence: Evidence,
    affinity_delta: f64,
    trust_delta: f64,
}

fn cas(expected: i64, current: i64) -> Result<i64> {
    check(
        (0..i64::MAX).contains(&expected),
        "invalid expected_revision",
    )?;
    if current != expected {
        return Err(RecordError::Conflict.into());
    }
    Ok(current + 1)
}

impl Context<'_> {
    fn write(&self) -> Result<Transaction<'_>> {
        Ok(Transaction::new_unchecked(
            &self.store.db,
            TransactionBehavior::Immediate,
        )?)
    }

    fn now(&self) -> Result<i64> {
        Ok(self
            .store
            .db
            .query_row("SELECT unixepoch()", [], |row| row.get(0))?)
    }

    fn check_source(&self, e: &Evidence, literal: Option<&str>) -> Result<()> {
        check(
            e.source_seq > 0 && e.memory_id > 0 && e.revision.is_some_and(|r| r > 0),
            "source_seq, memory_id and revision are required",
        )?;
        let sql = format!(
            "SELECT 1 {} AND s.seq=?5 AND m.id=?6 AND m.revision=?7 AND (?8 IS NULL OR instr(s.content,?8))",
            self.source_sql()
        );
        let ok = self.store.db.prepare_cached(&sql)?.exists(params![
            self.namespace,
            self.owner,
            self.actor.map(|a| &a.provider),
            self.actor.map(|a| &a.account),
            e.source_seq,
            e.memory_id,
            e.revision,
            literal
        ])?;
        if !ok {
            return Err(RecordError::Missing.into());
        }
        Ok(())
    }

    pub(crate) fn event(&self, req: Event) -> Result<Value> {
        check(
            req.affinity_delta.abs() <= 5.0
                && req.trust_delta.abs() <= 5.0
                && (req.affinity_delta != 0.0 || req.trust_delta != 0.0),
            "expected a nonzero adjustment within ±5",
        )?;
        let tx = self.write()?;
        self.check_source(&req.evidence, None)?;
        let seq = req.evidence.source_seq;
        let current = self
            .store
            .relationship_get(self.owner)?
            .ok_or(RecordError::Missing)?;
        let previous = tx
            .query_row(
                "SELECT affinity_delta,trust_delta,applied_revision FROM relationship_events
             WHERE owner=?1 AND source_seq=?2",
                params![self.owner, seq],
                |r| {
                    Ok((
                        r.get::<_, f64>(0)?,
                        r.get::<_, f64>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                },
            )
            .optional()?;
        if let Some((affinity, trust, revision)) = previous {
            if (affinity, trust) != (req.affinity_delta, req.trust_delta) {
                return Err(RecordError::Conflict.into());
            }
            return Ok(json!({"applied":false,"applied_revision":revision,"relationship":current}));
        }
        let revision = cas(req.expected_revision, current.revision)?;
        let mut state = current.state;
        state.affinity = (state.affinity + req.affinity_delta).clamp(-100.0, 100.0);
        state.trust = (state.trust + req.trust_delta).clamp(0.0, 100.0);
        let WriteResult::Saved(saved) =
            self.store
                .relationship_upsert_in(self.owner, current.revision, state)?
        else {
            return Err(RecordError::Conflict.into());
        };
        tx.execute("INSERT INTO relationship_events(owner,source_seq,affinity_delta,trust_delta,applied_revision) VALUES(?1,?2,?3,?4,?5)",
            params![self.owner, seq, req.affinity_delta, req.trust_delta,revision])?;
        tx.commit()?;
        Ok(json!({"applied":true,"applied_revision":revision,"relationship":saved}))
    }

    // Personal lookups require both the original client and the literal author.
    // Shared lookups require an expressly channel-scoped batch without an actor.
    fn source_sql(&self) -> String {
        let active = self.store.typed_active_on("m", "NULL", false);
        format!(
            "FROM astrbot_sources s JOIN astrbot_batches b USING(namespace,batch_id)
            JOIN memories m ON m.id=b.memory_id AND m.namespace=b.namespace
            LEFT JOIN actors a ON a.node_id=s.actor_node_id AND a.namespace=s.namespace
            WHERE s.namespace=?1 AND b.origin=?2 AND s.role='user' AND m.kind='summary'
              AND ((?3 IS NULL AND s.actor_node_id IS NULL) OR (a.provider=?3 AND a.account=?4))
              AND ({active})"
        )
    }

    pub(crate) fn resolve(&self, req: Resolve) -> Result<Value> {
        check(
            text(&req.batch_id, 256) && text(&req.message_id, 256),
            "invalid batch_id or message_id",
        )?;
        let sql = format!(
            "SELECT m.id,m.revision,s.seq,s.occurred_at {} AND s.batch_id=?5 AND s.message_id=?6",
            self.source_sql()
        );
        self.store
            .db
            .query_row(
                &sql,
                params![
                    self.namespace,
                    self.owner,
                    self.actor.map(|a| &a.provider),
                    self.actor.map(|a| &a.account),
                    req.batch_id,
                    req.message_id
                ],
                |row| {
                    let evidence = Evidence {
                        memory_id: row.get(0)?,
                        revision: row.get(1)?,
                        source_seq: row.get(2)?,
                    };
                    Ok(json!({"evidence": evidence, "occurred_at": row.get::<_,Option<i64>>(3)?}))
                },
            )
            .optional()?
            .ok_or_else(|| RecordError::Missing.into())
    }
}
