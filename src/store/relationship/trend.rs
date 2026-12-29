//! Observations are successful snapshot writes, not estimated interactions.
use super::{RelationshipState, Store};
use anyhow::Result;
use rusqlite::{Connection, params};
use serde::Serialize;

pub(crate) const MAX_DAYS: u8 = 90;

#[derive(Debug, Serialize)]
pub(crate) struct Trend {
    days: u8,
    observed_days: usize,
    samples: i64,
    first_at: Option<i64>,
    last_at: Option<i64>,
    change: Option<Scores>,
    negative_mood_days: usize,
    longest_negative_mood_streak: usize,
    daily: Vec<Day>,
}

#[derive(Debug, Serialize)]
struct Day {
    day: String,
    samples: i64,
    first_at: i64,
    last_at: i64,
    mean: Scores,
    change: Option<Scores>,
}

#[derive(Debug, Serialize)]
struct Scores {
    familiarity: f64,
    affinity: f64,
    trust: f64,
    recent_mood: f64,
}

impl Scores {
    fn change_from(&self, start: &Self) -> Self {
        Self {
            familiarity: self.familiarity - start.familiarity,
            affinity: self.affinity - start.affinity,
            trust: self.trust - start.trust,
            recent_mood: self.recent_mood - start.recent_mood,
        }
    }
}

impl Store {
    pub(super) fn relationship_trends_enabled(&self) -> bool {
        let features = &self.settings().features;
        features.relationship && features.relationship_trends
    }

    pub(crate) fn relationship_trend(&self, owner: &str, days: u8) -> Result<Trend> {
        anyhow::ensure!(self.relationship_trends_enabled(), crate::social::Forbidden);
        read(&self.db, owner, days, "now")
    }
}

pub(super) fn record(
    tx: &Connection,
    owner: &str,
    state: RelationshipState,
    at: i64,
) -> Result<()> {
    tx.execute(
        "INSERT INTO relationship_daily(owner, utc_day, samples, familiarity_sum, affinity_sum,
                trust_sum, recent_mood_sum, first_at, last_at)
         VALUES (?1, ?2 / 86400, 1, ?3, ?4, ?5, ?6, ?2, ?2)
         ON CONFLICT(owner, utc_day) DO UPDATE SET
             samples = samples + 1,
             familiarity_sum = familiarity_sum + excluded.familiarity_sum,
             affinity_sum = affinity_sum + excluded.affinity_sum,
             trust_sum = trust_sum + excluded.trust_sum,
             recent_mood_sum = recent_mood_sum + excluded.recent_mood_sum,
             first_at = min(first_at, excluded.first_at),
             last_at = max(last_at, excluded.last_at)",
        params![
            owner,
            at,
            state.familiarity,
            state.affinity,
            state.trust,
            state.recent_mood
        ],
    )?;
    // Anchor retention to the newest bucket even if the server clock moves back.
    tx.execute(
        "DELETE FROM relationship_daily WHERE owner = ?1 AND utc_day <=
            (SELECT max(utc_day) FROM relationship_daily WHERE owner = ?1) - ?2",
        params![owner, MAX_DAYS],
    )?;
    Ok(())
}

fn read(db: &Connection, owner: &str, days: u8, as_of: &str) -> Result<Trend> {
    let mut statement = db.prepare(
        "SELECT date(utc_day * 86400, 'unixepoch'), samples, first_at, last_at,
                familiarity_sum / samples, affinity_sum / samples,
                trust_sum / samples, recent_mood_sum / samples
         FROM relationship_daily WHERE owner = ?1 AND utc_day BETWEEN
             unixepoch(?3) / 86400 - ?2 + 1 AND unixepoch(?3) / 86400
         ORDER BY utc_day",
    )?;
    let mut rows = statement.query(params![owner, days, as_of])?;
    let mut daily = Vec::<Day>::new();
    let mut negative_mood_days = 0;
    let mut streak = 0;
    let mut longest_negative_mood_streak = 0;
    while let Some(row) = rows.next()? {
        let first_at: i64 = row.get(2)?;
        let mean = Scores {
            familiarity: row.get(4)?,
            affinity: row.get(5)?,
            trust: row.get(6)?,
            recent_mood: row.get(7)?,
        };
        // Gaps break a streak and have no day-over-day change.
        let prior = daily
            .last()
            .filter(|day| day.last_at / 86_400 + 1 == first_at / 86_400);
        if prior.is_none() || mean.recent_mood >= 0.0 {
            streak = 0;
        }
        if mean.recent_mood < 0.0 {
            negative_mood_days += 1;
            streak += 1;
            longest_negative_mood_streak = longest_negative_mood_streak.max(streak);
        }
        daily.push(Day {
            day: row.get(0)?,
            samples: row.get(1)?,
            first_at,
            last_at: row.get(3)?,
            change: prior.map(|day| mean.change_from(&day.mean)),
            mean,
        });
    }
    let change = match daily.as_slice() {
        [first, .., last] => Some(last.mean.change_from(&first.mean)),
        _ => None,
    };
    Ok(Trend {
        days,
        observed_days: daily.len(),
        samples: daily.iter().map(|day| day.samples).sum(),
        first_at: daily.first().map(|day| day.first_at),
        last_at: daily.last().map(|day| day.last_at),
        change,
        negative_mood_days,
        longest_negative_mood_streak,
        daily,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::Path;

    const JAN_1: i64 = 1_704_067_200;
    const DAY: i64 = 86_400;
    const NEUTRAL: RelationshipState = RelationshipState {
        familiarity: 10.0,
        affinity: 10.0,
        trust: 20.0,
        recent_mood: 0.0,
        interaction_count: 0,
        last_interaction_at: 0,
    };
    const LOW: RelationshipState = RelationshipState {
        familiarity: 30.0,
        affinity: -20.0,
        trust: 50.0,
        recent_mood: -40.0,
        interaction_count: 20,
        last_interaction_at: 253_402_300_799,
    };

    fn existing_snapshots() -> Result<Store> {
        let mut store = Store::open(Path::new(":memory:"), "base".into())?;
        store.settings.features.relationship_trends = false;
        for owner in ["a", "b"] {
            store.relationship_upsert(owner, 0, NEUTRAL)?;
        }
        store.settings.features.relationship_trends = true;
        assert_eq!(store.relationship_trend("a", MAX_DAYS)?.samples, 0);
        Ok(store)
    }

    #[test]
    fn utc_means_change_and_streaks_use_only_observed_days() -> Result<()> {
        let store = existing_snapshots()?;
        let tx = store.db.unchecked_transaction()?;
        record(&tx, "a", LOW, JAN_1 + DAY - 1)?;
        record(&tx, "a", NEUTRAL, JAN_1 + 3)?;
        record(&tx, "a", LOW, JAN_1 + DAY)?;
        record(&tx, "a", LOW, JAN_1 + 3 * DAY)?;
        record(&tx, "a", NEUTRAL, JAN_1 + 4 * DAY)?;
        record(&tx, "a", LOW, JAN_1 + 5 * DAY)?;
        record(&tx, "a", NEUTRAL, JAN_1 + 6 * DAY)?;
        tx.commit()?;

        let trend = read(&store.db, "a", 6, "2024-01-06")?;
        assert_eq!((trend.observed_days, trend.samples), (5, 6));
        assert_eq!(trend.first_at, Some(JAN_1 + 3));
        assert_eq!(trend.last_at, Some(JAN_1 + 5 * DAY));
        assert_eq!(
            (trend.negative_mood_days, trend.longest_negative_mood_streak),
            (4, 2)
        );
        assert_eq!(
            json!(trend.daily[0]),
            json!({
                "day":"2024-01-01", "samples":2, "first_at":JAN_1 + 3, "last_at":JAN_1 + DAY - 1,
                "mean":{"familiarity":20.0,"affinity":-5.0,"trust":35.0,"recent_mood":-20.0},
                "change":null
            })
        );
        let change = json!({"familiarity":10.0,"affinity":-15.0,"trust":15.0,"recent_mood":-20.0});
        assert_eq!(json!(trend.daily[1].change), change);
        assert_eq!(json!(trend.change), change);
        assert_eq!(trend.daily[2].day, "2024-01-04");
        assert!(trend.daily[2].change.is_none());
        let one = read(&store.db, "a", 1, "2024-01-01")?;
        assert_eq!(one.samples, 2);
        assert!(one.change.is_none());
        assert_eq!(read(&store.db, "a", 1, "2024-01-03")?.samples, 0);
        Ok(())
    }

    #[test]
    fn retention_is_bounded_per_owner_and_late_samples_cannot_revive_old_days() -> Result<()> {
        let store = existing_snapshots()?;
        let tx = store.db.unchecked_transaction()?;
        record(&tx, "b", NEUTRAL, JAN_1)?;
        for day in 0..95 {
            record(&tx, "a", LOW, JAN_1 + day * DAY)?;
        }
        record(&tx, "a", LOW, JAN_1)?;
        tx.commit()?;
        let bounds: (i64, i64, i64) = store.db.query_row(
            "SELECT count(*), min(first_at), max(last_at) FROM relationship_daily WHERE owner='a'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!(bounds, (90, JAN_1 + 5 * DAY, JAN_1 + 94 * DAY));
        assert_eq!(read(&store.db, "b", 1, "2024-01-01")?.samples, 1);
        assert_eq!(read(&store.db, "a", MAX_DAYS, "2024-04-04")?.samples, 90);
        assert_eq!(read(&store.db, "a", MAX_DAYS, "2025-01-01")?.samples, 0);
        store
            .db
            .execute("DELETE FROM relationship_states WHERE owner='a'", [])?;
        assert_eq!(read(&store.db, "a", MAX_DAYS, "2024-04-04")?.samples, 0);
        Ok(())
    }
}
