//! Client-computed snapshots, independent of memory, profiles and global mood.
use anyhow::Result;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::Store;

mod trend;
pub(crate) use trend::{MAX_DAYS, Trend};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct RelationshipState {
    pub(crate) familiarity: f64,
    pub(crate) affinity: f64,
    pub(crate) trust: f64,
    pub(crate) recent_mood: f64,
    pub(crate) interaction_count: i64,
    pub(crate) last_interaction_at: i64,
}

impl RelationshipState {
    fn valid(&self) -> bool {
        (0.0..=100.0).contains(&self.familiarity)
            && (-100.0..=100.0).contains(&self.affinity)
            && (0.0..=100.0).contains(&self.trust)
            && (-100.0..=100.0).contains(&self.recent_mood)
            && self.interaction_count >= 0
            // UTC through 9999-12-31; catches accidental millisecond timestamps.
            && (0..=253_402_300_799).contains(&self.last_interaction_at)
    }
}

#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct Snapshot {
    #[serde(flatten)]
    pub(crate) state: RelationshipState,
    pub(crate) revision: i64,
}

#[derive(Debug, PartialEq)]
pub(crate) enum WriteResult {
    Saved(Snapshot),
    Conflict,
    Invalid,
}

impl Store {
    pub(crate) fn relationship_get(&self, owner: &str) -> Result<Option<Snapshot>> {
        Ok(self
            .db
            .query_row(
                "SELECT familiarity, affinity, trust, recent_mood, interaction_count,
                    last_interaction_at, revision FROM relationship_states WHERE owner = ?1",
                [owner],
                |row| {
                    Ok(Snapshot {
                        state: RelationshipState {
                            familiarity: row.get(0)?,
                            affinity: row.get(1)?,
                            trust: row.get(2)?,
                            recent_mood: row.get(3)?,
                            interaction_count: row.get(4)?,
                            last_interaction_at: row.get(5)?,
                        },
                        revision: row.get(6)?,
                    })
                },
            )
            .optional()?)
    }

    pub(crate) fn relationship_upsert(
        &self,
        owner: &str,
        expected_revision: i64,
        state: RelationshipState,
    ) -> Result<WriteResult> {
        let tx = self.db.unchecked_transaction()?;
        let result = self.relationship_upsert_in(owner, expected_revision, state)?;
        tx.commit()?;
        Ok(result)
    }

    /// Callers adding event data must commit or roll back the whole transaction.
    pub(crate) fn relationship_upsert_in(
        &self,
        owner: &str,
        expected_revision: i64,
        state: RelationshipState,
    ) -> Result<WriteResult> {
        anyhow::ensure!(
            !self.db.is_autocommit(),
            "relationship update requires a transaction"
        );
        if !(0..i64::MAX).contains(&expected_revision) || !state.valid() {
            return Ok(WriteResult::Invalid);
        }
        // A single statement tests and writes even when another process owns a
        // second connection. A stale positive revision must never create a row.
        let sql = if expected_revision == 0 {
            "INSERT INTO relationship_states(owner, familiarity, affinity, trust, recent_mood,
                     interaction_count, last_interaction_at, revision)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8 + 1) ON CONFLICT(owner) DO NOTHING"
        } else {
            "UPDATE relationship_states SET familiarity = ?2, affinity = ?3, trust = ?4,
                    recent_mood = ?5, interaction_count = ?6, last_interaction_at = ?7,
                    revision = revision + 1 WHERE owner = ?1 AND revision = ?8"
        };
        let changed = self.db.execute(
            sql,
            params![
                owner,
                state.familiarity,
                state.affinity,
                state.trust,
                state.recent_mood,
                state.interaction_count,
                state.last_interaction_at,
                expected_revision,
            ],
        )?;
        if changed == 0 {
            return Ok(WriteResult::Conflict);
        }
        if self.relationship_trends_enabled() {
            // Stamp after the CAS acquired the write lock. The client-supplied
            // interaction time may be historical, missing (0), or in the future.
            let at = self
                .db
                .query_row("SELECT unixepoch()", [], |row| row.get(0))?;
            trend::record(&self.db, owner, state, at)?;
        }
        Ok(WriteResult::Saved(Snapshot {
            state,
            revision: expected_revision + 1,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        path::Path,
        sync::{Arc, Barrier},
        thread,
    };

    const FIRST: RelationshipState = RelationshipState {
        familiarity: 0.0,
        affinity: -100.0,
        trust: 100.0,
        recent_mood: 100.0,
        interaction_count: 0,
        last_interaction_at: 0,
    };
    const NEXT: RelationshipState = RelationshipState {
        familiarity: 100.0,
        affinity: 100.0,
        trust: 0.0,
        recent_mood: -100.0,
        interaction_count: 25,
        last_interaction_at: 253_402_300_799,
    };

    #[test]
    fn each_owner_has_an_independent_snapshot_and_revision() -> Result<()> {
        let store = Store::open(Path::new(":memory:"), "base".into())?;
        assert_eq!(
            store.relationship_upsert("a", 1, NEXT)?,
            WriteResult::Conflict
        );
        assert_eq!(store.relationship_get("a")?, None);
        for owner in ["a", "b"] {
            assert_eq!(store.relationship_get(owner)?, None);
            assert_eq!(
                store.relationship_upsert(owner, 0, FIRST)?,
                WriteResult::Saved(Snapshot {
                    state: FIRST,
                    revision: 1
                })
            );
        }
        assert_eq!(
            store.relationship_upsert("a", 1, NEXT)?,
            WriteResult::Saved(Snapshot {
                state: NEXT,
                revision: 2
            })
        );
        for stale in [0, 1, 3] {
            assert_eq!(
                store.relationship_upsert("a", stale, FIRST)?,
                WriteResult::Conflict
            );
        }
        assert_eq!(
            store.relationship_get("a")?,
            Some(Snapshot {
                state: NEXT,
                revision: 2
            })
        );
        assert_eq!(
            store.relationship_get("b")?,
            Some(Snapshot {
                state: FIRST,
                revision: 1
            })
        );
        Ok(())
    }

    #[test]
    fn invalid_inputs_cannot_create_or_change_a_snapshot() -> Result<()> {
        let store = Store::open(Path::new(":memory:"), "base".into())?;
        for revision in [-1, i64::MAX] {
            assert_eq!(
                store.relationship_upsert("a", revision, FIRST)?,
                WriteResult::Invalid
            );
        }
        assert_eq!(store.relationship_get("a")?, None);
        let original = store.relationship_upsert("a", 0, FIRST)?;
        let reject = |invalid| -> Result<()> {
            assert_eq!(
                store.relationship_upsert("a", 1, invalid)?,
                WriteResult::Invalid
            );
            Ok(())
        };
        for bad in [-0.1, 100.1, f64::NAN] {
            reject(RelationshipState {
                familiarity: bad,
                ..FIRST
            })?;
            reject(RelationshipState {
                trust: bad,
                ..FIRST
            })?;
        }
        for bad in [-100.1, 100.1, f64::INFINITY] {
            reject(RelationshipState {
                affinity: bad,
                ..FIRST
            })?;
            reject(RelationshipState {
                recent_mood: bad,
                ..FIRST
            })?;
        }
        reject(RelationshipState {
            interaction_count: -1,
            ..FIRST
        })?;
        for bad in [-1, 1_700_000_000_000] {
            reject(RelationshipState {
                last_interaction_at: bad,
                ..FIRST
            })?;
        }
        assert_eq!(
            original,
            WriteResult::Saved(store.relationship_get("a")?.unwrap())
        );
        Ok(())
    }

    #[test]
    fn concurrent_create_and_replace_each_commit_once_across_connections() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("relationships.db");
        let open = || -> Result<Store> {
            let mut store = Store::open(&path, "base".into())?;
            store.settings.features.relationship_trends = true;
            Ok(store)
        };
        for expected in [0, 1] {
            let start = Arc::new(Barrier::new(2));
            let writers = [(open()?, FIRST), (open()?, NEXT)].map(|(store, state)| {
                let start = start.clone();
                thread::spawn(move || {
                    start.wait();
                    store.relationship_upsert("a", expected, state)
                })
            });
            let results = writers.map(|writer| writer.join().unwrap().unwrap());
            let reader = open()?.open_report_reader()?.unwrap();
            let current = reader.relationship_get("a")?.unwrap();
            assert_eq!(current.revision, expected + 1);
            assert_eq!(
                serde_json::json!(reader.relationship_trend("a", 14)?)["samples"],
                current.revision
            );
            assert!(results.contains(&WriteResult::Conflict));
            assert!(results.contains(&WriteResult::Saved(current)));
        }
        Ok(())
    }

    #[test]
    fn snapshots_and_observations_share_the_caller_transaction() -> Result<()> {
        let mut store = Store::open(Path::new(":memory:"), "base".into())?;
        store.settings.features.relationship_trends = true;
        assert!(store.relationship_upsert_in("a", 0, FIRST).is_err());
        let tx = store.db.unchecked_transaction()?;
        store.relationship_upsert_in("a", 0, FIRST)?;
        assert_eq!(
            serde_json::json!(store.relationship_trend("a", 14)?)["samples"],
            1
        );
        tx.rollback()?;
        assert_eq!(store.relationship_get("a")?, None);
        assert_eq!(
            serde_json::json!(store.relationship_trend("a", 14)?)["samples"],
            0
        );

        let saved = store.relationship_upsert("a", 0, FIRST)?;
        store.db.execute_batch(
            "CREATE TRIGGER reject_sample BEFORE INSERT ON relationship_daily
             BEGIN SELECT RAISE(ABORT, 'sample rejected'); END;",
        )?;
        assert!(store.relationship_upsert("a", 1, NEXT).is_err());
        assert!(store.relationship_upsert("b", 0, NEXT).is_err());
        assert_eq!(
            saved,
            WriteResult::Saved(store.relationship_get("a")?.unwrap())
        );
        assert_eq!(store.relationship_get("b")?, None);
        assert_eq!(
            serde_json::json!(store.relationship_trend("a", 14)?)["samples"],
            1
        );
        Ok(())
    }
}
