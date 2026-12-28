//! Client-computed snapshots, independent of memory, profiles and global mood.
use anyhow::Result;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::Store;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct RelationshipState {
    familiarity: f64,
    affinity: f64,
    trust: f64,
    recent_mood: f64,
    interaction_count: i64,
    last_interaction_at: i64,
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
    state: RelationshipState,
    revision: i64,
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
        let open = || Store::open(&path, "base".into());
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
            let current = open()?.relationship_get("a")?.unwrap();
            assert_eq!(current.revision, expected + 1);
            assert!(results.contains(&WriteResult::Conflict));
            assert!(results.contains(&WriteResult::Saved(current)));
        }
        Ok(())
    }
}
