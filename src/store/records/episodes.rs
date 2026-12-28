use super::*;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EpisodeWrite {
    episode_id: String,
    title: String,
    participants: Vec<String>,
    topics: Vec<String>,
    started_at: i64,
    ended_at: Option<i64>,
    process: String,
    summary: String,
    outcome: Option<String>,
    status: String,
    memory_ids: Vec<i64>,
    evidence: Vec<Evidence>,
    expected_version: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EpisodeGet {
    episode_id: String,
    #[serde(default)]
    include_history: bool,
    before_version: Option<i64>,
    limit: Option<usize>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct EpisodeSearch {
    query: Option<String>,
    participant: Option<String>,
    topic: Option<String>,
    status: Option<String>,
    limit: Option<usize>,
}

fn status(value: &str) -> bool {
    matches!(
        value,
        "planned" | "ongoing" | "completed" | "cancelled" | "resolved"
    )
}

fn labels(values: &[String]) -> bool {
    let mut unique = HashSet::new();
    (1..=32).contains(&values.len()) && values.iter().all(|v| valid_key(v) && unique.insert(v))
}

impl Records<'_> {
    pub(crate) fn upsert_episode(&self, input: EpisodeWrite) -> Result<Value> {
        check(
            text(&input.title, 256)
                && text(&input.process, 4096)
                && text(&input.summary, 2048)
                && input.outcome.as_deref().is_none_or(|v| text(v, 2048))
                && status(&input.status),
            "invalid episode content or status",
        )?;
        check(
            labels(&input.participants) && labels(&input.topics),
            "participants and topics each require 1–32 distinct labels",
        )?;
        check(
            (0..=253_402_300_799).contains(&input.started_at)
                && input
                    .ended_at
                    .is_none_or(|t| (input.started_at..=253_402_300_799).contains(&t)),
            "invalid episode time range in Unix seconds",
        )?;
        let ids: HashSet<_> = input.memory_ids.iter().copied().collect();
        check(
            ids.len() == input.memory_ids.len()
                && ids == input.evidence.iter().map(|e| e.memory_id).collect(),
            "memory_ids must exactly cover the evidence without duplicates",
        )?;
        let body = json!({
            "episode_id":input.episode_id, "title":input.title, "participants":input.participants,
            "topics":input.topics, "started_at":input.started_at, "ended_at":input.ended_at,
            "process":input.process, "summary":input.summary, "outcome":input.outcome,
            "status":input.status, "memory_ids":input.memory_ids,
        });
        let episode = self.write(
            "episode",
            &input.episode_id,
            input.expected_version,
            Some((body, input.evidence)),
        )?;
        Ok(json!({"episode":episode}))
    }

    pub(crate) fn episode(&self, input: EpisodeGet) -> Result<Value> {
        let limit = limit(input.limit)?;
        check(
            valid_key(&input.episode_id)
                && input
                    .before_version
                    .is_none_or(|n| input.include_history && n > 0),
            "invalid episode_id or history filter",
        )?;
        let _snapshot = self.store.db.unchecked_transaction()?;
        let head = self
            .current("episode", &input.episode_id)?
            .ok_or(RecordError::Missing)?;
        let mut result = json!({"episode":head});
        if input.include_history {
            let before = input
                .before_version
                .unwrap_or(head.version)
                .min(head.version);
            result["history"] = json!(self.list(
                "v.kind='episode' AND v.record_key=?2 AND v.version<?3",
                params![self.owner, input.episode_id, before],
                limit
            )?);
        }
        Ok(result)
    }

    pub(crate) fn episodes(&self, input: EpisodeSearch) -> Result<Value> {
        let limit = limit(input.limit)?;
        check(
            input.query.as_deref().is_none_or(|q| text(q, 512))
                && input.participant.as_deref().is_none_or(valid_key)
                && input.topic.as_deref().is_none_or(valid_key)
                && input.status.as_deref().is_none_or(status),
            "invalid episode filter",
        )?;
        let _snapshot = self.store.db.unchecked_transaction()?;
        let episodes = self.list(&format!("v.kind='episode' AND {HEAD}
            AND (?2 IS NULL OR v.body->>'status'=?2)
            AND (?3 IS NULL OR EXISTS(SELECT 1 FROM json_each(v.body,'$.participants') WHERE value=?3))
            AND (?4 IS NULL OR EXISTS(SELECT 1 FROM json_each(v.body,'$.topics') WHERE value=?4))
            AND (?5 IS NULL OR instr(v.record_key,?5) OR instr(v.body->>'title',?5)
                OR instr(v.body->>'summary',?5) OR instr(v.body->>'process',?5)
                OR instr(v.body->>'outcome',?5)
                OR EXISTS(SELECT 1 FROM json_each(v.body,'$.topics') WHERE instr(value,?5))
                OR EXISTS(SELECT 1 FROM json_each(v.body,'$.participants') WHERE instr(value,?5)))"),
            params![self.owner,input.status,input.participant,input.topic,input.query],limit)?;
        Ok(json!({"episodes":episodes}))
    }
}
