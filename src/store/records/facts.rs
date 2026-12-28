use super::*;
use crate::store::Date;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FactWrite {
    fact_key: String,
    category: String,
    value: String,
    attribution: String,
    confidence: f64,
    status: String,
    valid_from: Option<Date>,
    valid_until: Option<Date>,
    evidence: Vec<Evidence>,
    expected_version: i64,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(crate) enum FactCorrection {
    Replace(FactWrite),
    Withdraw {
        fact_key: String,
        expected_version: i64,
        invalidate: bool,
    },
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct FactSearch {
    fact_key: Option<String>,
    category: Option<String>,
    query: Option<String>,
    limit: Option<usize>,
    #[serde(default)]
    include_history: bool,
    before_version: Option<i64>,
}

fn category(value: &str) -> bool {
    matches!(
        value,
        "identity"
            | "relationship"
            | "stable_fact"
            | "preference"
            | "recent_interaction"
            | "uncertain"
    )
}

impl Records<'_> {
    pub(crate) fn upsert_fact(&self, input: FactWrite) -> Result<Value> {
        let start = input.valid_from.as_ref().map(Date::as_str);
        let until = input.valid_until.as_ref().map(Date::as_str);
        check(
            start.zip(until).is_none_or(|(a, b)| a < b),
            "valid_until must follow valid_from",
        )?;
        check(
            category(&input.category) && text(&input.value, 2048),
            "invalid fact category or value",
        )?;
        check(
            (0.0..=1.0).contains(&input.confidence),
            "confidence must be between 0 and 1",
        )?;
        check(
            matches!(
                input.attribution.as_str(),
                "self_report" | "hearsay" | "inference"
            ),
            "invalid fact attribution",
        )?;
        check(
            input.status == "tentative"
                || (input.status == "confirmed"
                    && input.attribution == "self_report"
                    && input.category != "uncertain"),
            "only a non-uncertain self_report can be confirmed",
        )?;
        let body = json!({
            "fact_key": input.fact_key, "category": input.category, "value": input.value,
            "attribution": input.attribution, "confidence": input.confidence, "status": input.status,
            "valid_from": start, "valid_until": until,
        });
        let fact = self.write(
            "fact",
            &input.fact_key,
            input.expected_version,
            Some((body, input.evidence)),
        )?;
        Ok(json!({"fact":fact}))
    }

    pub(crate) fn correct_fact(&self, input: FactCorrection) -> Result<Value> {
        match input {
            FactCorrection::Replace(input) => {
                check(
                    input.expected_version > 0,
                    "correction requires a positive expected_version",
                )?;
                self.upsert_fact(input)
            }
            FactCorrection::Withdraw {
                fact_key,
                expected_version,
                invalidate,
            } => {
                check(
                    invalidate && expected_version > 0,
                    "invalidation requires a positive expected_version and invalidate=true",
                )?;
                Ok(json!({"fact": self.write("fact", &fact_key, expected_version, None)?}))
            }
        }
    }

    pub(crate) fn facts(&self, input: FactSearch) -> Result<Value> {
        let limit = limit(input.limit)?;
        check(
            input.fact_key.as_deref().is_none_or(valid_key)
                && input.category.as_deref().is_none_or(category)
                && input.query.as_deref().is_none_or(|q| text(q, 512))
                && input
                    .before_version
                    .is_none_or(|n| input.include_history && n > 0),
            "invalid person_facts filter",
        )?;
        let _snapshot = self.store.db.unchecked_transaction()?;
        let visible = if input.include_history {
            let key = input
                .fact_key
                .as_deref()
                .ok_or(RecordError::Invalid("history requires fact_key"))?;
            // Do not expose predecessors through the audit view after withdrawal.
            self.current("fact", key)?.ok_or(RecordError::Missing)?;
            "TRUE".to_owned()
        } else {
            format!(
                "{HEAD} AND v.body->>'status' <> 'invalidated'
                AND (v.body->>'valid_from' IS NULL OR v.body->>'valid_from' <= date('now'))
                AND (v.body->>'valid_until' IS NULL OR v.body->>'valid_until' > date('now'))"
            )
        };
        let facts = self.list(
            &format!(
                "v.kind='fact' AND {visible}
            AND (?2 IS NULL OR v.record_key=?2) AND (?3 IS NULL OR v.body->>'category'=?3)
            AND (?4 IS NULL OR instr(v.record_key,?4) OR instr(v.body->>'value',?4))
            AND (?5 IS NULL OR v.version<?5)"
            ),
            params![
                self.owner,
                input.fact_key,
                input.category,
                input.query,
                input.before_version
            ],
            limit,
        )?;
        Ok(json!({"facts":facts}))
    }
}
