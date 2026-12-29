use std::collections::BTreeMap;

use super::{
    Date, MatchedTerms, MemType, Memory, SearchQuery, SearchResult, SearchScope, SourceHit, Store,
    is_identifier_term, source_hit,
};
use anyhow::Result;
use rusqlite::params;
use serde::Serialize;

#[derive(Serialize)]
pub struct RankedMemory {
    pub(crate) memory_id: i64,
    #[serde(flatten)]
    metadata: RankedMetadata,
    score: f64,
    summary: Option<SummaryMatch>,
    source: Option<SourceHit>,
    #[serde(skip)]
    coverage: usize,
}

impl RankedMemory {
    pub(crate) fn revision(&self) -> i64 {
        self.metadata.revision
    }

    pub(crate) fn coverage(&self) -> usize {
        self.coverage
    }
}

impl super::Hit {
    pub(crate) fn revision(&self) -> i64 {
        self.metadata.revision
    }
}

#[derive(Serialize, Clone)]
pub(super) struct RankedMetadata {
    kind: String,
    mem_type: MemType,
    revision: i64,
    content_chars: usize,
    pub(super) truncated: bool,
}

impl RankedMetadata {
    pub(super) fn new(memory: &Memory, content_chars: usize) -> Self {
        Self {
            kind: memory.kind.clone(),
            mem_type: memory.mem_type,
            revision: memory.revision,
            content_chars,
            truncated: false,
        }
    }
}

#[derive(Serialize)]
struct SummaryMatch {
    matched_field: &'static str,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    matched_terms: MatchedTerms,
    snippet: String,
}

impl Store {
    pub fn ranked_memories(
        &self,
        namespace: &str,
        query: &SearchQuery<'_>,
        summaries: &SearchResult,
        (source_limit, source_chars): (usize, usize),
        limit: usize,
    ) -> Result<Vec<RankedMemory>> {
        let terms = &query.terms;
        let options = query.options;
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let mut groups = BTreeMap::new();
        // Each branch contributes at most one reciprocal rank to a memory.
        let weight = |rank: usize| 1.0 / (60.0 + rank as f64);
        // 主动写入的 fact 没有摘要与消息来源。若不为它单独取一路，
        // /astrbot/memorize 写入的事实永远无法出现在联合搜索里；
        // 该分支与既有两路同样用 RRF 倒数排名融合，不改变既有排序。
        let facts = self.search_in_scope(
            SearchScope::local(namespace),
            query,
            Some("fact"),
            source_limit,
            source_chars,
        )?;
        for (index, hit) in summaries
            .hits
            .iter()
            .enumerate()
            .chain(facts.hits.iter().enumerate())
        {
            let memory_id = hit.memory.id();
            groups.insert(
                memory_id,
                RankedMemory {
                    memory_id,
                    metadata: hit.metadata.clone(),
                    score: weight(index),
                    summary: Some(SummaryMatch {
                        matched_field: hit.matched_field,
                        matched_terms: hit.matched_terms.clone(),
                        snippet: hit.snippet.clone(),
                    }),
                    source: None,
                    coverage: hit.coverage,
                },
            );
        }

        // One FTS posting per distinct query term per message. Rank messages within
        // each memory before applying the limit, including when one batch has many hits.
        let required: BTreeMap<_, _> = terms
            .iter()
            .map(|term| (term, options.strict || is_identifier_term(term)))
            .collect();
        let identifier_count = required.values().filter(|&&value| value).count();
        // Intersect common words with identifier postings inside FTS before touching
        // source rows, including rows that belong to other conversations.
        let identifier_filter: String = required
            .iter()
            .filter(|(_, flag)| **flag)
            .take(64)
            .map(|(term, _)| format!(" AND \"{term}\""))
            .collect();
        let active = self.typed_active_on("memories", "?6", options.include_expired);
        let mut statement = self.db.prepare_cached(&format!(
            "WITH coverage AS (
                 SELECT batch.memory_id, source.seq, count(*) AS matches
                 FROM json_each(?1) term CROSS JOIN astrbot_source_fts
                 CROSS JOIN astrbot_sources source ON source.seq = astrbot_source_fts.rowid
                  CROSS JOIN astrbot_batches batch USING (namespace,batch_id)
                  JOIN memories ON memories.id = batch.memory_id AND memories.namespace = batch.namespace
                 WHERE astrbot_source_fts MATCH ('\"' || term.key || '\"' || ?5) AND source.namespace = ?2
                    AND (?7 IS NULL OR memories.mem_type = ?7)
                    AND {active} AND (NOT term.value OR instr(' ' || astrbot_source_fts.terms || ' ', ' ' || term.key || ' ') > 0)
                 GROUP BY source.seq, batch.memory_id
                 HAVING sum(term.value) = ?4
             ), best AS (
                 SELECT *, row_number() OVER (
                     PARTITION BY memory_id ORDER BY matches DESC, seq DESC
                 ) AS position FROM coverage
             )
             SELECT best.memory_id, source.seq, source.batch_id, source.message_id,
                    source.role, source.content, source.occurred_at, best.matches,
                    m.kind,m.mem_type,m.revision,length(m.content)
             FROM best JOIN astrbot_sources source USING (seq)
             JOIN memories m ON m.id=best.memory_id
             WHERE position = 1 ORDER BY matches DESC, seq DESC LIMIT ?3",
        ))?;
        let mut rows = statement.query(params![
            serde_json::to_string(&required)?,
            namespace,
            source_limit as i64,
            identifier_count as i64,
            identifier_filter,
            options.as_of.as_ref().map(Date::as_str),
            query.mem_type.map(MemType::as_str),
        ])?;
        let mut remaining = source_chars;
        for rank in 0..source_limit {
            if remaining == 0 {
                break;
            }
            let Some(row) = rows.next()? else { break };
            let source = source_hit(row, terms, remaining, options.strict)?;
            remaining -= source.snippet.chars().count();
            let group = match groups.entry(source.memory_id) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => entry.insert(RankedMemory {
                    memory_id: source.memory_id,
                    metadata: RankedMetadata {
                        kind: row.get(8)?,
                        mem_type: row.get::<_, String>(9)?.parse()?,
                        revision: row.get(10)?,
                        content_chars: row.get::<_, i64>(11)? as usize,
                        truncated: true,
                    },
                    score: 0.0,
                    summary: None,
                    source: None,
                    coverage: 0,
                }),
            };
            group.score += weight(rank);
            group.coverage = group.coverage.max(row.get::<_, i64>(7)? as usize);
            group.source = Some(source);
        }
        let mut ranked: Vec<_> = groups.into_values().collect();
        if ranked.iter().any(|item| item.coverage == terms.len()) {
            ranked.retain(|item| item.coverage * 2 > terms.len());
        }
        for item in &mut ranked {
            item.score += item.coverage as f64;
        }
        ranked.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| b.memory_id.cmp(&a.memory_id))
        });
        ranked.truncate(limit);
        Ok(ranked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::astrbot::SourceMessage;
    use crate::store::SearchOptions;
    use std::path::Path;

    #[test]
    fn default_search_needs_one_statement_per_branch() -> Result<()> {
        use rusqlite::trace::{TraceEvent, TraceEventCodes};
        use std::cell::Cell;

        thread_local! { static STATEMENTS: Cell<usize> = const { Cell::new(0) }; }
        let store = Store::open(Path::new(":memory:"), "test".into())?;
        for i in 0..3 {
            let body = format!("violet note {i}");
            let source = SourceMessage {
                occurred_at: None,
                id: i.to_string(),
                role: "user".into(),
                content: body.clone(),
            };
            store.remember("test", &i.to_string(), &body, &[source])?;
        }
        store.db.trace_v2(
            TraceEventCodes::SQLITE_TRACE_STMT,
            Some(|event| {
                if let TraceEvent::Stmt(_, sql) = event
                    && !sql.starts_with("--")
                {
                    STATEMENTS.set(STATEMENTS.get() + 1);
                }
            }),
        );
        let query = SearchQuery::new("violet note", SearchOptions::default());
        let summaries = store.search_in_scope(SearchScope::local("test"), &query, None, 4, 200)?;
        let sources = store.search_sources("test", None, &query, 4, 200)?;
        let ranked = store.ranked_memories("test", &query, &summaries, (4, 200), 4)?;
        assert_eq!(summaries.hits.len(), 3);
        assert_eq!(sources.hits.len(), 3);
        assert_eq!(ranked.len(), 3);
        // 每路一条语句：摘要、消息来源、主动写入的 fact、消息来源的 RRF 聚合。
        assert_eq!(STATEMENTS.get(), 4);
        assert!(!serde_json::to_string(&summaries)?.contains("matched_terms"));
        assert!(!serde_json::to_string(&sources)?.contains("matched_terms"));
        assert!(!serde_json::to_string(&ranked)?.contains("matched_terms"));
        Ok(())
    }

    #[test]
    fn strict_evidence_cannot_pool_terms_across_messages_or_with_summary() -> Result<()> {
        let store = Store::open(Path::new(":memory:"), "test".into())?;
        let batch = |batch, summary, bodies: &[&str]| {
            let messages = bodies
                .iter()
                .enumerate()
                .map(|(i, body)| SourceMessage {
                    occurred_at: None,
                    id: i.to_string(),
                    role: "user".into(),
                    content: body.to_string(),
                })
                .collect::<Vec<_>>();
            store.remember("test", batch, summary, &messages)
        };
        batch("split", "amber", &["violet", "amber"])?;
        let (valid, _) = batch("whole", "unrelated", &["amber violet", "violet"])?;
        let opts = SearchOptions {
            strict: true,
            ..Default::default()
        };
        let query = SearchQuery::new("ＡＭＢＥＲ violet amber", opts);
        let summaries = store.search_in_scope(SearchScope::local("test"), &query, None, 8, 200)?;
        assert!(summaries.hits.is_empty());
        let sources = store.search_sources("test", None, &query, 1, 1)?;
        assert_eq!(sources.hits.len(), 1);
        assert_eq!(sources.hits[0].memory_id, valid);
        assert_eq!(sources.hits[0].matched_terms["source"], ["amber", "violet"]);
        let ranked = store.ranked_memories("test", &query, &summaries, (1, 1), 1)?;
        assert_eq!(ranked.len(), 1);
        assert_eq!(
            ranked[0].source.as_ref().unwrap().source_seq,
            sources.hits[0].source_seq
        );
        Ok(())
    }

    #[test]
    fn groups_before_limiting_and_prefers_distinct_terms() -> Result<()> {
        let store = Store::open(Path::new(":memory:"), "test".into())?;
        let remember = |ns, batch, summary, bodies: &[&str]| {
            let messages: Vec<_> = bodies
                .iter()
                .enumerate()
                .map(|(i, body)| SourceMessage {
                    occurred_at: None,
                    id: i.to_string(),
                    role: "user".into(),
                    content: (*body).into(),
                })
                .collect();
            store.remember(ns, batch, summary, &messages)
        };
        let (source_only, _) = remember("test", "one", "meeting", &["amber violet"])?;
        let (both, _) = remember(
            "test",
            "two",
            "amber violet",
            &[
                "amber violet note",
                "amber violet",
                "amber",
                "amber amber amber",
            ],
        )?;
        remember("test", "three", "other", &["amber amber amber"])?;
        remember("outside", "one", "amber violet", &["amber violet"])?;
        let query = SearchQuery::new("amber amber violet", SearchOptions::default());
        let summaries =
            store.search_in_scope(SearchScope::local("test"), &query, Some("summary"), 2, 200)?;
        let ranked = store.ranked_memories("test", &query, &summaries, (2, 200), 2)?;
        assert_eq!(
            ranked.iter().map(|hit| hit.memory_id).collect::<Vec<_>>(),
            [both, source_only]
        );
        assert!(ranked[0].summary.is_some());
        assert!(ranked[1].summary.is_none());
        let best = ranked[0].source.as_ref().unwrap();
        assert_eq!(best.message_id, "1");
        let evidence = store
            .evidence_source("test", both, best.source_seq, None)?
            .unwrap();
        assert_eq!(evidence.messages[0].source.content, "amber violet");
        let broad = store.ranked_memories("test", &query, &summaries, (8, 200), 8)?;
        assert_eq!(broad.len(), 2);

        let (ticket, _) = remember("test", "four", "attachment", &["amber fq9k119"])?;
        for (query, expected) in [("amber FQ9K119", Some(ticket)), ("amber FQ9K120", None)] {
            let query = SearchQuery::new(query, SearchOptions::default());
            let sources = store.search_sources("test", None, &query, 8, 200)?;
            assert_eq!(
                sources
                    .hits
                    .iter()
                    .map(|hit| hit.memory_id)
                    .collect::<Vec<_>>(),
                expected.into_iter().collect::<Vec<_>>()
            );
            let summaries = store.search_in_scope(
                SearchScope::local("test"),
                &query,
                Some("summary"),
                8,
                200,
            )?;
            let ranked = store.ranked_memories("test", &query, &summaries, (8, 200), 8)?;
            assert_eq!(
                ranked.iter().map(|item| item.memory_id).collect::<Vec<_>>(),
                expected.into_iter().collect::<Vec<_>>()
            );
        }
        Ok(())
    }
}
