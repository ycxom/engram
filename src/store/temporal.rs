use super::*;
use chrono::NaiveDate;
use rmcp::schemars;
use serde::Deserialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, schemars::JsonSchema)]
#[schemars(with = "String")]
pub struct Date([u8; 10]);

impl Date {
    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.0).expect("validated ASCII date")
    }
}

impl<'de> Deserialize<'de> for Date {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        let bytes = value.as_bytes();
        if bytes.len() == 10
            && bytes.iter().enumerate().all(|(i, &b)| match i {
                4 | 7 => b == b'-',
                _ => b.is_ascii_digit(),
            })
            && value.parse::<NaiveDate>().is_ok()
        {
            Ok(Self(bytes.try_into().unwrap()))
        } else {
            Err(serde::de::Error::custom(
                "expected a calendar date in YYYY-MM-DD format",
            ))
        }
    }
}

#[derive(Clone, Copy, Default, Deserialize, schemars::JsonSchema)]
pub struct Validity {
    /// First valid UTC calendar date (YYYY-MM-DD), inclusive.
    pub valid_from: Option<Date>,
    /// First invalid UTC calendar date (YYYY-MM-DD), exclusive.
    pub valid_until: Option<Date>,
    /// ID of the memory in this scope that this new memory replaces at valid_from (default today UTC).
    pub supersedes_id: Option<i64>,
}

#[derive(Debug)]
pub struct InvalidValidity(pub &'static str);
impl std::fmt::Display for InvalidValidity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for InvalidValidity {}

pub fn active_on(alias: &str, parameter: &str) -> String {
    let date = format!("coalesce({parameter}, date('now'))");
    format!(
        "({alias}.valid_from IS NULL OR {alias}.valid_from <= {date}) AND ({alias}.valid_until IS NULL OR {date} < {alias}.valid_until) AND ({alias}.superseded_at IS NULL OR {date} < {alias}.superseded_at)"
    )
}

/// Planned 过期谓词：valid_until + 宽限天数早于参照日期即过期作废；无 valid_until 永不过期。
pub fn planned_expired(alias: &str, parameter: &str, grace_days: i64) -> String {
    format!(
        "({alias}.mem_type = 'planned' AND {alias}.valid_until IS NOT NULL AND date({alias}.valid_until, '+{grace_days} days') < coalesce({parameter}, date('now')))"
    )
}

/// 类型化有效期谓词：Planned 的 valid_until 之后仍保留 planned_expiry_grace_days 天宽限期，
/// 宽限期内不算过期；include_expired 时过期的 Planned 记忆仍可见。其余类型维持原语义。
pub fn typed_active(
    alias: &str,
    parameter: &str,
    grace_days: i64,
    include_expired: bool,
) -> String {
    let date = format!("coalesce({parameter}, date('now'))");
    let planned_bound = if include_expired {
        "TRUE".to_string()
    } else {
        format!("{date} <= date({alias}.valid_until, '+{grace_days} days')")
    };
    format!(
        "({alias}.valid_from IS NULL OR {alias}.valid_from <= {date}) AND ({alias}.valid_until IS NULL OR ({alias}.mem_type = 'planned' AND ({planned_bound})) OR ({alias}.mem_type <> 'planned' AND {date} < {alias}.valid_until)) AND ({alias}.superseded_at IS NULL OR {date} < {alias}.superseded_at)"
    )
}

impl Store {
    pub fn get_on(
        &self,
        namespace: &str,
        id: Option<i64>,
        key: Option<&str>,
        kind: Option<&str>,
        as_of: Option<Date>,
    ) -> Result<Option<Memory>> {
        let auto = key
            .and_then(|k| k.strip_prefix("id/"))
            .and_then(|s| s.parse::<i64>().ok());
        let predicate = if id.is_some() || auto.is_some() {
            "id = ?2"
        } else {
            "logical_key = ?2"
        };
        let sql = format!(
            "SELECT {FIELDS} FROM memories WHERE namespace=?1 AND {predicate} AND (?3 IS NULL OR kind=?3) AND {}",
            active_on("memories", "?4")
        );
        let date = as_of.as_ref().map(Date::as_str);
        let memory = if let Some(id) = id.or(auto) {
            self.db
                .query_row(&sql, params![namespace, id, kind, date], Memory::from_row)
                .optional()?
        } else {
            self.db
                .query_row(&sql, params![namespace, key, kind, date], Memory::from_row)
                .optional()?
        };
        Ok(memory.filter(|m| key.is_none_or(|k| k == m.key)))
    }
}

impl Validity {
    pub fn specified(&self) -> bool {
        self.valid_from.is_some() || self.valid_until.is_some() || self.supersedes_id.is_some()
    }

    // The caller holds an immediate transaction until the successor has also been inserted.
    pub(super) fn prepare(
        &self,
        db: &Connection,
        namespace: &str,
        existing: Option<&Memory>,
    ) -> Result<Option<String>> {
        let mut start = self.valid_from.as_ref().map(|d| d.as_str().to_owned());
        let until = self.valid_until.as_ref().map(Date::as_str);
        if let Some(memory) = existing {
            if self.specified()
                && (self.supersedes_id != memory.supersedes_id
                    || until != memory.valid_until.as_deref()
                    || (start != memory.valid_from
                        && !(start.is_none() && self.supersedes_id.is_some())))
            {
                return Err(InvalidValidity("validity differs from existing memory; write a separate memory with a distinct key or content").into());
            }
            return Ok(memory.valid_from.clone());
        }
        if self.supersedes_id.is_some() && start.is_none() {
            start = Some(db.query_row("SELECT date('now')", [], |r| r.get(0))?);
        }
        if start.as_deref().zip(until).is_some_and(|(s, e)| s >= e) {
            return Err(InvalidValidity("valid_from must precede valid_until").into());
        }
        if let Some(id) = self.supersedes_id {
            let changed = db.execute(
                "UPDATE memories SET superseded_at=?3, revision=revision+1
                WHERE namespace=?1 AND id=?2 AND superseded_at IS NULL
                  AND (valid_from IS NULL OR valid_from <= ?3)",
                params![namespace, id, start],
            )?;
            if changed != 1 {
                return Err(InvalidValidity(
                    "supersedes_id must reference an eligible predecessor in this scope",
                )
                .into());
            }
        }
        Ok(start)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{from_value, json};

    #[test]
    fn calendar_validation_and_replacement_boundaries() -> Result<()> {
        let store = Store::open(Path::new(":memory:"), "test".into())?;
        for bad in ["2025-02-29", "2024-2-29", "2024-13-01", "2024-01-01Z"] {
            assert!(from_value::<Date>(json!(bad)).is_err());
        }
        let at = |day| from_value::<Option<Date>>(json!(day)).unwrap();
        let old = store.write("original assignment", "fact", 0.5)?;
        let write = |spec| {
            store.write_keyed_with_validity(
                "shift",
                None,
                MemoryInput {
                    content: "night shift",
                    kind: "fact",
                    importance: 0.8,
                    when_to_read: None,
                    validity: from_value(spec)?,
                    mem_type: MemType::Factual,
                },
            )
        };
        assert!(
            write(
                json!({"supersedes_id":old.id,"valid_from":"2024-03-01","valid_until":"2024-03-01"})
            )
            .is_err()
        );
        assert!(store.get(old.id)?.unwrap().superseded_at.is_none());
        let new = write(
            json!({"supersedes_id":old.id,"valid_from":"2024-02-29","valid_until":"2024-03-02"}),
        )?
        .unwrap();
        let list = |as_of| -> Result<Vec<i64>> {
            Ok(store
                .list_filtered(10, None, None, as_of, true, false)?
                .memories
                .into_iter()
                .map(|m| m.id)
                .collect())
        };
        assert_eq!(list(at("2024-02-28"))?, [old.id]);
        assert_eq!(list(at("2024-02-29"))?, [new.id]);
        assert_eq!(list(at("2024-03-01"))?, [new.id]);
        assert!(list(at("2024-03-02"))?.is_empty());
        assert!(list(None)?.is_empty());
        assert_eq!(
            store
                .get_on("test", None, Some("shift"), None, at("2024-03-01"))?
                .unwrap()
                .id,
            new.id
        );
        assert!(
            store
                .get_on("other", None, Some("shift"), None, at("2024-03-01"))?
                .is_none()
        );
        assert!(store.delete(new.id)?);
        assert!(list(None)?.is_empty()); // removing the successor cannot reactivate a retired fact
        Ok(())
    }

    #[test]
    fn dated_batches_keep_distinct_evidence_and_cannot_cross_scopes() -> Result<()> {
        let store = Store::open(Path::new(":memory:"), "channel".into())?;
        let archive = |scope: &str, batch: &str, spec| {
            store.remember_with_context(
                scope,
                batch,
                "小林值夜班",
                &[SourceMessage {
                    occurred_at: None,
                    id: "m1".into(),
                    role: "user".into(),
                    content: format!("roster {batch}"),
                }],
                None,
                from_value(spec)?,
                MemType::Episodic,
                None,
            )
        };
        let bounds = json!({"valid_from":"2000-01-01","valid_until":"2000-01-08"});
        let (jan, _, _) = archive("channel", "january", bounds.clone())?;
        assert_eq!(
            archive("channel", "january", bounds)?,
            (jan, false, MemType::Episodic)
        );
        assert!(
            archive(
                "sender",
                "invalid",
                json!({"supersedes_id":jan,"valid_from":"2000-01-08"})
            )
            .is_err()
        );
        let (feb, _, _) = archive(
            "channel",
            "february",
            json!({"valid_from":"2000-02-01","valid_until":"2000-02-08"}),
        )?;
        assert_ne!(jan, feb);
        archive("sender", "foreign", json!({}))?;
        for (day, expected) in [
            (Some("2000-01-01"), Some(jan)),
            (Some("2000-02-07"), Some(feb)),
            (Some("2000-02-08"), None),
            (None, None),
        ] {
            let options = SearchOptions {
                as_of: from_value(json!(day))?,
                strict: true,
                compact: true,
                ..SearchOptions::default()
            };
            let summaries =
                store.search_in_mode("channel", "小林", Some("summary"), 1, 100, options)?;
            assert_eq!(summaries.hits.first().map(|h| h.memory.id()), expected);
            let query = crate::store::SearchQuery::new("roster", options);
            let sources = store.search_sources("channel", None, &query, 1, 100)?;
            assert_eq!(sources.hits.first().map(|h| h.memory_id), expected);
            let summaries =
                store.search_in_mode("channel", "roster", Some("summary"), 1, 100, options)?;
            let ranked = serde_json::to_value(store.ranked_memories(
                "channel",
                &query,
                &summaries,
                (1, 100),
                1,
            )?)?;
            assert_eq!(
                ranked.get(0).and_then(|r| r["memory_id"].as_i64()),
                expected
            );
            for id in [jan, feb] {
                assert_eq!(
                    store.evidence("channel", id, 0, options.as_of)?.is_some(),
                    Some(id) == expected
                );
                let seq: i64 = store.db.query_row("SELECT s.seq FROM astrbot_sources s JOIN astrbot_batches b USING(namespace,batch_id) WHERE b.memory_id=?1",[id],|r|r.get(0))?;
                assert_eq!(
                    store
                        .evidence_source("channel", id, seq, options.as_of)?
                        .is_some(),
                    Some(id) == expected
                );
            }
        }
        Ok(())
    }
}
