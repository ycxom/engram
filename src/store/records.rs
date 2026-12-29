//! Versioned personal records. The caller resolves the owner and the local
//! namespace together. Neither search nor evidence resolution expands that scope.
use super::{Store, actors::Actor, valid_key};
use anyhow::Result;
use rusqlite::{Params, Row, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;

pub(crate) mod context;
mod episodes;
mod facts;
#[cfg(test)]
mod tests;
pub(crate) use episodes::{EpisodeGet, EpisodeSearch, EpisodeWrite};
pub(crate) use facts::{FactCorrection, FactSearch, FactWrite};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RecordError {
    Missing,
    Conflict,
    Invalid(&'static str),
}

impl std::fmt::Display for RecordError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for RecordError {}

fn check(ok: bool, message: &'static str) -> Result<()> {
    if !ok {
        return Err(RecordError::Invalid(message).into());
    }
    Ok(())
}

fn text(value: &str, max: usize) -> bool {
    !value.trim().is_empty() && !value.contains('\0') && value.chars().count() <= max
}

fn limit(value: Option<usize>) -> Result<usize> {
    let n = value.unwrap_or(20);
    check((1..=50).contains(&n), "limit must be between 1 and 50")?;
    Ok(n)
}

#[derive(Deserialize, Serialize, Debug)]
#[serde(deny_unknown_fields)]
struct Evidence {
    memory_id: i64,
    source_seq: i64,
    // Optional on input. When supplied it must still match the local revision.
    revision: Option<i64>,
}

#[derive(Serialize, Debug)]
struct Record {
    #[serde(flatten)]
    body: Value,
    version: i64,
    recorded_at: i64,
    evidence: Vec<Evidence>,
}

pub(crate) struct Records<'a> {
    store: &'a Store,
    owner: &'a str,
    namespace: &'a str,
    actor: &'a Actor,
}

impl Store {
    pub(crate) fn records<'a>(
        &'a self,
        owner: &'a str,
        namespace: &'a str,
        actor: &'a Actor,
    ) -> Records<'a> {
        Records {
            store: self,
            owner,
            namespace,
            actor,
        }
    }
}

// Select the head *before* checking visibility or applying search filters. A
// deleted, superseded, expired or corrected value must not expose its predecessor.
const HEAD: &str = "v.version = (SELECT max(h.version) FROM personal_record_versions h
    WHERE h.owner=v.owner AND h.kind=v.kind AND h.record_key=v.record_key)";

impl Records<'_> {
    /// All reads and writes call this in the same snapshot as the version lookup.
    /// Do not silently return a partial list when just one quote is no longer valid.
    fn load(&self, row: &Row<'_>) -> Result<Option<Record>> {
        let Some(body) = row.get::<_, Option<String>>(1)? else {
            return Ok(None);
        };
        let active = self.store.typed_active_on("m", "NULL", false);
        let mut stmt = self.store.db.prepare_cached(&format!(
            "SELECT e.memory_id,e.source_seq,e.revision,EXISTS(
               SELECT 1 FROM astrbot_sources s
               JOIN actors a ON a.node_id=s.actor_node_id AND a.namespace=s.namespace
               JOIN astrbot_batches b ON b.namespace=s.namespace AND b.batch_id=s.batch_id
               JOIN memories m ON m.id=b.memory_id AND m.namespace=b.namespace
               WHERE s.seq=e.source_seq AND s.namespace=?2 AND s.role='user'
                 AND a.provider=?3 AND a.account=?4 AND m.kind='summary'
                 AND m.id=e.memory_id AND m.revision=e.revision AND ({active})
             ) FROM personal_record_evidence e WHERE e.version_id=?1 ORDER BY e.source_seq"
        ))?;
        let mut rows = stmt.query(params![
            row.get::<_, i64>(0)?,
            self.namespace,
            self.actor.provider,
            self.actor.account
        ])?;
        let mut evidence = Vec::new();
        while let Some(reference) = rows.next()? {
            if !reference.get::<_, bool>(3)? {
                return Ok(None);
            }
            evidence.push(Evidence {
                memory_id: reference.get(0)?,
                source_seq: reference.get(1)?,
                revision: reference.get(2)?,
            });
        }
        if evidence.is_empty() {
            return Ok(None);
        }
        Ok(Some(Record {
            body: serde_json::from_str(&body)?,
            version: row.get(2)?,
            recorded_at: row.get(3)?,
            evidence,
        }))
    }

    // A missing or withdrawn head must never expose an older version.
    fn current(&self, kind: &str, key: &str) -> Result<Option<Record>> {
        let mut stmt = self.store.db.prepare_cached(
            "SELECT id,body,version,recorded_at FROM personal_record_versions
             WHERE owner=?1 AND kind=?2 AND record_key=?3 ORDER BY version DESC LIMIT 1",
        )?;
        let mut rows = stmt.query(params![self.owner, kind, key])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        self.load(row)?
            .map(Some)
            .ok_or_else(|| RecordError::Missing.into())
    }

    fn list(&self, filter: &str, args: impl Params, limit: usize) -> Result<Vec<Record>> {
        let mut stmt = self.store.db.prepare_cached(&format!(
            "SELECT v.id,v.body,v.version,v.recorded_at FROM personal_record_versions v
             WHERE v.owner=?1 AND v.body IS NOT NULL AND {filter} ORDER BY v.id DESC"
        ))?;
        let mut rows = stmt.query(args)?;
        let mut records = Vec::new();
        while let Some(row) = rows.next()? {
            if let Some(record) = self.load(row)? {
                records.push(record);
                if records.len() == limit {
                    break;
                }
            }
        }
        Ok(records)
    }

    fn write(
        &self,
        kind: &str,
        key: &str,
        expected: i64,
        replacement: Option<(Value, Vec<Evidence>)>,
    ) -> Result<Record> {
        check(
            valid_key(key) && (0..i64::MAX).contains(&expected),
            "invalid record key or expected_version",
        )?;
        let tx = Transaction::new_unchecked(&self.store.db, TransactionBehavior::Immediate)?;
        // A fresh, fully evidenced replacement can follow a withdrawn version.
        // Never reuse its version number or reactivate it on a stale create retry.
        let version: i64 = tx.query_row(
            "SELECT coalesce(max(version),0) FROM personal_record_versions
             WHERE owner=?1 AND kind=?2 AND record_key=?3",
            params![self.owner, kind, key],
            |row| row.get(0),
        )?;
        if version == 0 && expected != 0 {
            return Err(RecordError::Missing.into());
        }
        if version != expected {
            return Err(RecordError::Conflict.into());
        }
        let (body, evidence) = match replacement {
            Some(input) => input,
            None => {
                let mut old = self.current(kind, key)?.ok_or(RecordError::Missing)?;
                old.body["status"] = json!("invalidated");
                (old.body, old.evidence)
            }
        };
        let mut seen = HashSet::new();
        check(
            (1..=32).contains(&evidence.len())
                && evidence
                    .iter()
                    .all(|e| e.memory_id > 0 && e.source_seq > 0 && seen.insert(e.source_seq)),
            "evidence must reference 1–32 distinct original messages",
        )?;
        let id: i64 = tx.query_row(
            "INSERT INTO personal_record_versions(owner,kind,record_key,version,body)
             VALUES (?1,?2,?3,?4,?5) RETURNING id",
            params![
                self.owner,
                kind,
                key,
                expected + 1,
                serde_json::to_string(&body)?
            ],
            |row| row.get(0),
        )?;
        // Resolve the revision server-side. The final read below rechecks the
        // precise author, role, batch and lifecycle for every reference before commit.
        const INVALID: &str = "invalid or unavailable record evidence";
        {
            let mut insert = tx.prepare_cached(
                "INSERT INTO personal_record_evidence(version_id,source_seq,memory_id,revision)
                 SELECT ?1,s.seq,m.id,m.revision FROM astrbot_sources s
                 JOIN memories m ON m.namespace=s.namespace AND m.id=?2
                 WHERE s.seq=?3 AND s.namespace=?4 AND (?5 IS NULL OR m.revision=?5)",
            )?;
            for e in evidence {
                check(
                    insert.execute(params![
                        id,
                        e.memory_id,
                        e.source_seq,
                        self.namespace,
                        e.revision
                    ])? == 1,
                    INVALID,
                )?;
            }
        }
        let record = {
            let mut stmt = tx.prepare_cached(
                "SELECT id,body,version,recorded_at FROM personal_record_versions WHERE id=?1",
            )?;
            let mut rows = stmt.query([id])?;
            self.load(rows.next()?.ok_or(RecordError::Missing)?)?
                .ok_or(RecordError::Invalid(INVALID))?
        };
        tx.commit()?;
        Ok(record)
    }
}
