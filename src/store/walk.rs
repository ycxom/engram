//! Request-local, evidence-backed traversal. Never join aliases or merged person IDs.
use std::collections::{HashSet, VecDeque};

use anyhow::{Result, ensure};
use rusqlite::{named_params, params};
use serde::Serialize;

use super::{
    IMPORTED_KEY_PATTERN, Memory, SELECTED_HISTORY, SearchMode, SearchOptions, SearchQuery,
    SearchScope, Store, snippet, valid_history_source,
};

const MAX_HITS: usize = 32;
const MAX_SEEDS: usize = 4;
const MAX_STEPS: usize = 256;
const EXCERPT: usize = 256;

#[derive(Default, Serialize)]
pub(crate) struct GraphResult {
    pub hits: Vec<GraphHit>,
    used_chars: usize,
    budget_truncated: bool,
}

#[derive(Serialize)]
pub(crate) struct GraphHit {
    pub memory_id: i64,
    revision: i64,
    kind: String,
    snippet: String,
    depth: usize,
    seed_id: i64,
    path: Vec<String>,
}

struct Visit {
    node: i64,
    namespace: String,
    memory: Option<i64>,
    seed: i64,
    session: Option<String>,
    path: Vec<String>,
}

struct Walk<'a> {
    store: &'a Store,
    scope: SearchScope<'a>,
    query: SearchQuery<'a>,
    max_depth: usize,
    limit: usize,
    max_chars: usize,
    result: GraphResult,
}

impl Store {
    pub(crate) fn graph_search(
        &self,
        scope: SearchScope<'_>,
        query: &str,
        max_depth: usize,
        limit: usize,
        max_chars: usize,
    ) -> Result<GraphResult> {
        ensure!(
            (1..=3).contains(&max_depth) && limit > 0 && max_chars > 0,
            "invalid graph budget"
        );
        let mut walk = Walk {
            store: self,
            scope,
            query: SearchQuery::new(
                query,
                SearchOptions {
                    mode: SearchMode::Fast,
                    ..Default::default()
                },
            ),
            max_depth,
            limit: limit.min(MAX_HITS),
            max_chars,
            result: GraphResult::default(),
        };
        if walk.query.terms.is_empty() {
            return Ok(walk.result);
        }
        let _snapshot = self.db.unchecked_transaction()?;
        if !walk.run(false)? && scope.extended() {
            walk.run(true)?;
        }
        Ok(walk.result)
    }
}

impl Walk<'_> {
    // A hit is emitted when enqueued, so a seed will always precede its descendants.
    fn emit(&mut self, visit: &Visit, memory: Memory) -> bool {
        let remaining = self.max_chars - self.result.used_chars;
        let width = remaining.min(EXCERPT);
        self.result.budget_truncated |= memory.content.chars().take(EXCERPT).count() > width;
        if width == 0 {
            return true;
        }
        let text = snippet(&memory.content, &self.query.terms, width, false);
        self.result.used_chars += text.chars().count();
        self.result.hits.push(GraphHit {
            memory_id: memory.id,
            revision: memory.revision,
            kind: memory.kind,
            snippet: text,
            depth: visit.path.len(),
            seed_id: visit.seed,
            path: visit.path.clone(),
        });
        self.result.hits.len() == self.limit || self.result.budget_truncated
    }

    // Query only the full-text index. Entity display labels can have provenance
    // outside the selected sources, and embedding / rerank providers must never run here.
    fn seeds(&self, history: bool) -> Result<Vec<(i64, i64, String)>> {
        let (expression, identifiers) = self.query.text_filter()?;
        let active = self.store.typed_active_on("memories", "NULL", false);
        let mut stmt = self.store.db.prepare_cached(&format!(
            "SELECT n.node, memories.id, memories.namespace FROM memory_fts CROSS JOIN memories ON memories.id=memory_fts.rowid
               CROSS JOIN (SELECT id AS node,namespace AS space,memory_id FROM graph_nodes) n
                 ON n.memory_id=memories.id AND n.space=memories.namespace
             WHERE memory_fts MATCH :query AND {active}
               AND ((NOT :archive AND namespace=:local) OR (:archive AND namespace<>:local AND {SELECTED_HISTORY}))
               AND (:required IS NULL OR NOT EXISTS (SELECT 1 FROM json_each(:required) term
                 WHERE instr(' '||memories.terms||' '||memories.context_terms||' ',' '||term.value||' ')=0))
             ORDER BY rank LIMIT 32"
        ))?;
        let rows = stmt.query_map(
            named_params! {
                ":query":expression, ":required": identifiers, ":archive":history, ":local":self.scope.namespace,
                ":base": self.store.namespace(), ":all_sources":self.scope.all_history_sources,
                ":sources":self.scope.sources_json()?, ":pattern":IMPORTED_KEY_PATTERN, ":linked":self.scope.linked_scope,
                ":collections":self.scope.collections_json()?, ":sessions":self.scope.sessions_json()?,
            },
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn run(&mut self, history: bool) -> Result<bool> {
        let store = self.store;
        let scope = if history {
            self.scope
        } else {
            SearchScope::local(self.scope.namespace)
        };
        let mut queue = VecDeque::new();
        let mut seen = HashSet::new();
        for (node, id, namespace) in self.seeds(history)? {
            let Some(memory) = store.get_in_scope(scope, id, None)? else {
                continue;
            };
            let session = if history && namespace == store.namespace() {
                let Some(key) = history_session(store, &memory)? else {
                    continue;
                };
                Some(key)
            } else {
                None
            };
            let seed = Visit {
                node,
                namespace,
                memory: Some(id),
                seed: id,
                session,
                path: vec![],
            };
            if self.emit(&seed, memory) {
                return Ok(true);
            }
            seen.insert(node);
            queue.push_back(seed);
            if queue.len() >= MAX_SEEDS.min(self.limit.div_ceil(2)) {
                break;
            }
        }

        let mut neighbors = store.db.prepare_cached(NEIGHBORS)?;
        let mut steps = 0;
        while let Some(from) = queue.pop_front() {
            let mut rows = neighbors.query(params![
                from.node,
                from.namespace,
                from.memory,
                from.session.is_some()
            ])?;
            while let Some(row) = rows.next()? {
                steps += 1;
                if steps > MAX_STEPS {
                    return Ok(false);
                }
                let node = row.get(0)?;
                if seen.contains(&node) {
                    continue;
                }
                let target: Option<i64> = row.get(1)?;
                let evidence: i64 = row.get(3)?;
                // A co-occurrence is backed by a third memory. Its visibility
                // must be established before admitting even the next entity.
                let in_session = |id| -> Result<Option<Memory>> {
                    let Some(m) = store.get_in_scope(scope, id, None)? else {
                        return Ok(None);
                    };
                    if from.session.is_some() && history_session(store, &m)? != from.session {
                        return Ok(None);
                    }
                    Ok(Some(m))
                };
                if Some(evidence) != from.memory
                    && Some(evidence) != target
                    && in_session(evidence)?.is_none()
                {
                    continue;
                }
                let memory = if let Some(id) = target {
                    let Some(m) = in_session(id)? else { continue };
                    Some(m)
                } else {
                    None
                };
                let mut path = from.path.clone();
                path.push(row.get(2)?);
                let visit = Visit {
                    node,
                    namespace: from.namespace.clone(),
                    memory: target,
                    seed: from.seed,
                    session: from.session.clone(),
                    path,
                };
                seen.insert(node);
                if let Some(m) = memory
                    && self.emit(&visit, m)
                {
                    return Ok(true);
                }
                if visit.path.len() < self.max_depth {
                    queue.push_back(visit);
                }
            }
        }
        Ok(false)
    }
}

// Limit each indexed adjacency read *before* filtering or sorting a hub. Graph
// edges are traversed both ways. Read/manual links preserve their direction.
const NEIGHBORS: &str = "
    WITH adjacent AS MATERIALIZED (
        SELECT * FROM (SELECT * FROM graph_edges WHERE source_id=?1 LIMIT 24)
        UNION ALL SELECT * FROM (SELECT * FROM graph_edges WHERE target_id=?1 ORDER BY id DESC LIMIT 24)
    ), links AS MATERIALIZED (
        SELECT * FROM memory_relations WHERE from_id=?3 LIMIT 24
    )
    SELECT CASE WHEN a.id=?1 THEN b.id ELSE a.id END AS node,
           CASE WHEN a.id=?1 THEN b.memory_id ELSE a.memory_id END,
           e.relation, e.memory_id, e.weight*e.confidence AS strength
    FROM adjacent e CROSS JOIN graph_nodes a ON a.id=e.source_id AND a.namespace=?2
      CROSS JOIN graph_nodes b ON b.id=e.target_id AND b.namespace=?2
      CROSS JOIN memories m ON m.id=e.memory_id AND m.namespace=?2 AND m.revision=e.revision
    WHERE e.weight>0 AND e.confidence>0 AND (e.expires_at IS NULL OR e.expires_at>unixepoch())
      AND (e.method NOT IN ('heuristic','semantic') OR EXISTS(
           SELECT 1 FROM person_tokens WHERE node_id=e.source_id AND confirmed=1))
      AND (e.origin='livingmemory')=?4
      AND ((e.relation='mentioned_in' AND a.kind='person' AND b.memory_id=e.memory_id)
        OR (e.relation='describes' AND a.kind='topic' AND b.memory_id=e.memory_id)
        OR (e.relation='similar' AND a.memory_id=e.memory_id AND b.memory_id IS NOT NULL)
        OR (e.relation='co_occurs_with' AND a.kind='person' AND b.kind='person'))
    UNION ALL
    SELECT n.id, r.to_id, CASE WHEN r.manual THEN 'manual' ELSE 'read' END, r.from_id,
           CASE WHEN r.manual THEN max(1.0,r.weight) ELSE r.weight END
    FROM links r CROSS JOIN graph_nodes n ON n.memory_id=r.to_id AND n.namespace=?2
      CROSS JOIN memories m ON m.id=r.to_id AND m.namespace=?2
    WHERE r.manual OR r.weight>0
    ORDER BY strength DESC, node LIMIT 32";

// Imported memory IDs share the base namespace. Only the importer's entity
// keys attest the original session. Reject ambiguous or oversized evidence
// sets instead of guessing a session from a prefix of an adjacency list.
fn history_session(store: &Store, memory: &Memory) -> Result<Option<String>> {
    let Some((source, tail)) = memory
        .key
        .strip_prefix("livingmemory/")
        .and_then(|s| s.split_once('/'))
    else {
        return Ok(None);
    };
    if !valid_history_source(source) || tail.is_empty() {
        return Ok(None);
    }
    let mut stmt = store.db.prepare_cached(
        "WITH links AS MATERIALIZED (
            SELECT * FROM graph_edges INDEXED BY graph_edges_memory WHERE memory_id=?1 LIMIT 33
         )
         SELECT a.node_key, a.kind, b.node_key, b.kind, b.memory_id FROM links e
           CROSS JOIN graph_nodes a ON a.id=e.source_id AND a.namespace=?3
           CROSS JOIN graph_nodes b ON b.id=e.target_id AND b.namespace=?3
         WHERE (SELECT count(*) FROM links)<=32 AND e.revision=?2 AND e.origin='livingmemory'
           AND e.weight>0 AND e.confidence>0 AND (e.expires_at IS NULL OR e.expires_at>unixepoch())"
    )?;
    let prefix = format!("livingmemory:{source}:");
    let mut session = None;
    let mut rows = stmt.query(params![memory.id, memory.revision, store.namespace()])?;
    while let Some(row) = rows.next()? {
        let target: Option<i64> = row.get(4)?;
        if target.is_some_and(|id| id != memory.id) {
            return Ok(None);
        }
        // Direct links have one entity. Co-occurrence links have two.
        let entities: &[usize] = if target.is_some() { &[0] } else { &[0, 2] };
        for &i in entities {
            let key = row.get_ref(i)?.as_str()?;
            let kind = row.get_ref(i + 1)?.as_str()?;
            let Some((hash, suffix)) = key.strip_prefix(&prefix).and_then(|s| s.split_once(':'))
            else {
                return Ok(None);
            };
            let Some((node_kind, id)) = suffix.split_once(':') else {
                return Ok(None);
            };
            if hash.len() != 64
                || !hash.bytes().all(|c| c.is_ascii_hexdigit())
                || kind != node_kind
                || !matches!(kind, "person" | "topic")
                || id.is_empty()
                || id.starts_with('0')
                || !id.bytes().all(|c| c.is_ascii_digit())
            {
                return Ok(None);
            }
            let domain = format!("{prefix}{hash}");
            if session.as_ref().is_some_and(|previous| previous != &domain) {
                return Ok(None);
            }
            session = Some(domain);
        }
    }
    Ok(session)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    const CHAT: &str = "\0engram:chat";

    fn store() -> Result<Store> {
        Store::open(Path::new(":memory:"), "main".into())
    }

    fn ids(result: &GraphResult) -> Vec<i64> {
        result.hits.iter().map(|h| h.memory_id).collect()
    }

    #[test]
    fn walks_real_topic_then_manual_link_with_depth_and_cycle_limits() -> Result<()> {
        let store = store()?;
        let a = store.remember(CHAT, "a", "lighthouse #Orion", &[])?.0;
        let b = store.remember(CHAT, "b", "周五复盘 #Orion", &[])?.0;
        let c = store.remember(CHAT, "c", "准备材料", &[])?.0;
        let d = store.remember(CHAT, "d", "无效的阅读关联", &[])?.0;
        let other = store
            .remember("\0engram:other", "x", "lighthouse #Orion", &[])?
            .0;
        store.db.execute(
            "INSERT INTO memory_relations(from_id,to_id,manual,weight) VALUES
             (?2,?3,1,0),(?3,?1,0,1),(?1,?4,0,0),(?1,?5,1,1)",
            params![a, b, c, d, other],
        )?;
        let search =
            |depth| store.graph_search(SearchScope::local(CHAT), "lighthouse", depth, 8, 512);
        assert_eq!(ids(&search(1)?), [a]);
        assert_eq!(ids(&search(2)?), [a, b]);
        let result = search(3)?;
        assert_eq!(ids(&result), [a, b, c]);
        assert_eq!(result.hits[2].seed_id, a);
        assert_eq!(result.hits[2].path, ["describes", "describes", "manual"]);
        assert!(search(0).is_err() && search(4).is_err());
        store
            .db
            .execute("UPDATE memory_relations SET weight=1 WHERE to_id=?1", [d])?;
        store.db.execute(
            "INSERT INTO memory_relations(from_id,to_id,weight) VALUES (?1,?2,1)",
            params![d, a],
        )?;
        assert_eq!(ids(&search(3)?), [a, d, b, c]);
        store.db.execute(
            "UPDATE memories SET superseded_at='2000-01-01' WHERE id=?1",
            [b],
        )?;
        assert_eq!(ids(&search(3)?), [a, d]);
        store.db.execute(
            "UPDATE memories SET valid_from='2999-01-01' WHERE id=?1",
            [a],
        )?;
        assert!(search(3)?.hits.is_empty());
        Ok(())
    }

    #[test]
    fn invalid_graph_evidence_cannot_bridge_two_people() -> Result<()> {
        let store = store()?;
        let seed = store.remember(CHAT, "a", "lighthouse @Nori", &[])?.0;
        let proof = store.remember(CHAT, "b", "@Nori @Aria", &[])?.0;
        let other = store.remember(CHAT, "c", "@Aria 周五开会", &[])?.0;
        let search = || store.graph_search(SearchScope::local(CHAT), "lighthouse", 3, 8, 512);
        let result = search()?;
        assert_eq!(ids(&result), [seed, proof, other]);
        assert_eq!(
            result.hits[2].path,
            ["mentioned_in", "co_occurs_with", "mentioned_in"]
        );
        for condition in [
            "expires_at=unixepoch()",
            "weight=0",
            "confidence=0",
            "revision=revision+1",
        ] {
            store.db.execute(
                &format!("UPDATE graph_edges SET {condition} WHERE memory_id=?1"),
                [proof],
            )?;
            assert_eq!(ids(&search()?), [seed]);
            store.db.execute("UPDATE graph_edges SET expires_at=NULL,weight=1,confidence=1,revision=1 WHERE memory_id=?1", [proof])?;
        }
        store.db.execute(
            "UPDATE memories SET valid_until='2000-01-01' WHERE id=?1",
            [proof],
        )?;
        assert_eq!(ids(&search()?), [seed]);
        Ok(())
    }

    fn archive(
        store: &Store,
        source: &str,
        room: &str,
        number: i64,
        topic: i64,
        text: &str,
    ) -> Result<i64> {
        let key = format!("livingmemory/{source}/atom/{number}");
        let memory = store
            .write_keyed(&key, None, text, "fact", 0.6, None)?
            .unwrap();
        let entity = format!("livingmemory:{source}:{}:topic:{topic}", room.repeat(64));
        store.db.execute(
            "INSERT OR IGNORE INTO graph_nodes(namespace,node_key,kind,label) VALUES ('main',?1,'topic','内部标签')",
            [&entity],
        )?;
        store.db.execute(
            "INSERT INTO graph_edges(source_id,target_id,relation,origin,memory_id,revision,weight,confidence)
             SELECT a.id,b.id,'describes','livingmemory',?2,?3,1,1 FROM graph_nodes a,graph_nodes b
             WHERE a.node_key=?1 AND b.memory_id=?2",
            params![entity,memory.id,memory.revision],
        )?;
        Ok(memory.id)
    }

    #[test]
    fn archive_requires_matching_source_session_and_link_for_each_step() -> Result<()> {
        let store = store()?;
        let local = store.remember(CHAT, "local", "lighthouse 本地", &[])?.0;
        let seed = archive(&store, "Old", "a", 1, 10, "lighthouse 历史入口")?;
        let related = archive(&store, "Old", "a", 2, 10, "同一会话")?;
        let hidden = archive(&store, "Old", "a", 3, 10, "其他来源的中间人")?;
        let elsewhere = archive(&store, "Old", "b", 4, 10, "另一会话")?;
        let foreign = archive(&store, "Older", "a", 5, 10, "另一来源")?;
        // A separate topic leaves only the two-step read path via hidden.
        let end = archive(&store, "Old", "a", 6, 11, "跨越隐藏记录")?;
        store.db.execute(
            "INSERT INTO memory_relations(from_id,to_id,weight) VALUES
            (?1,?2,1),(?2,?3,1),(?1,?4,1),(?1,?5,1),(?1,?6,1)",
            params![seed, hidden, end, elsewhere, foreign, local],
        )?;
        let sources = ["Old".to_owned()];
        let scoped = SearchScope {
            namespace: CHAT,
            history_sources: &sources,
            all_history_sources: false,
            linked_scope: Some("room"),
            ..Default::default()
        };
        let search = |scope| store.graph_search(scope, "lighthouse", 3, 12, 512);
        assert_eq!(ids(&search(SearchScope::local(CHAT))?), [local]);
        assert_eq!(ids(&search(scoped)?), [local]);
        let collections = ["groups".to_string()];
        let selected = SearchScope {
            collections: &collections,
            ..SearchScope::local(CHAT)
        };
        store.db.execute("INSERT INTO history_collections SELECT 'groups',id,revision,CASE WHEN id=?1 THEN 1 END FROM memories",[hidden])?;
        // Other sources, other sessions and paths through expired evidence stay excluded.
        assert_eq!(ids(&search(selected)?), [local, seed, related]);
        store
            .db
            .execute("DELETE FROM history_collections WHERE memory_id=?", [seed])?;
        assert_eq!(ids(&search(selected)?), [local]);
        store.db.execute("INSERT INTO history_scope_links SELECT 'batch',id,revision+(id=?1),'room' FROM memories", [hidden])?;
        let result = search(scoped)?;
        assert_eq!(ids(&result), [local, seed, related]);
        assert!(!serde_json::to_string(&result)?.contains("内部标签"));
        assert_eq!(
            ids(&search(SearchScope {
                all_history_sources: true,
                ..scoped
            })?),
            [local, seed, related]
        );
        assert_eq!(
            ids(&search(SearchScope {
                linked_scope: None,
                ..scoped
            })?),
            [local, seed, hidden, related, end]
        );
        assert_eq!(
            ids(&store.graph_search(scoped, "lighthouse", 3, 1, 512)?),
            [local]
        );
        store.db.execute(
            "UPDATE graph_edges SET expires_at=1 WHERE memory_id=?1",
            [seed],
        )?;
        assert_eq!(ids(&search(scoped)?), [local]);
        Ok(())
    }

    #[test]
    fn archive_rejects_ambiguous_session_even_with_all_sources_selected() -> Result<()> {
        let store = store()?;
        let seed = archive(&store, "Old", "a", 1, 10, "lighthouse")?;
        let other = archive(&store, "Old", "b", 2, 20, "另一会话的片段")?;
        let scope = SearchScope {
            all_history_sources: true,
            ..SearchScope::local(CHAT)
        };
        let search = || store.graph_search(scope, "lighthouse", 2, 8, 512);
        assert_eq!(ids(&search()?), [seed]);
        store.db.execute(
            "INSERT INTO graph_edges(source_id,target_id,relation,origin,memory_id,revision,weight,confidence)
             SELECT a.source_id,b.target_id,b.relation,b.origin,b.memory_id,b.revision,1,1
             FROM graph_edges a,graph_edges b WHERE a.memory_id=?1 AND b.memory_id=?2",
            params![other, seed],
        )?;
        assert!(search()?.hits.is_empty());
        Ok(())
    }

    #[test]
    fn large_hubs_respect_adjacency_and_total_result_caps() -> Result<()> {
        let store = store()?;
        let seed = store.remember(CHAT, "seed", "lighthouse #Orion", &[])?.0;
        for i in 0..48 {
            let related = store
                .remember(
                    CHAT,
                    &format!("tag-{i}"),
                    &format!("related {i} #Orion"),
                    &[],
                )?
                .0;
            let direct = store
                .remember(CHAT, &format!("read-{i}"), &format!("direct {i}"), &[])?
                .0;
            store.db.execute(
                "INSERT INTO memory_relations(from_id,to_id,weight) VALUES (?1,?2,1),(?2,?3,1)",
                params![seed, direct, related],
            )?;
        }
        let search =
            |depth| store.graph_search(SearchScope::local(CHAT), "lighthouse", depth, 100, 16000);
        assert_eq!(search(1)?.hits.len(), 1 + 24);
        let result = search(3)?;
        assert_eq!(
            ids(&result).into_iter().collect::<HashSet<_>>().len(),
            MAX_HITS
        );
        assert_eq!(result.hits.len(), MAX_HITS);
        assert!(!result.budget_truncated);
        Ok(())
    }

    #[test]
    fn budget_counts_unicode_scalars_and_does_not_emit_empty_hits() -> Result<()> {
        let store = store()?;
        let seed = store.remember(CHAT, "a", "灯塔🧭海图 #Orion", &[])?.0;
        store.remember(CHAT, "b", "另一个片段 #Orion", &[])?;
        let search =
            |limit, chars| store.graph_search(SearchScope::local(CHAT), "灯塔", 2, limit, chars);
        let short = search(8, 3)?;
        assert_eq!(ids(&short), [seed]);
        assert_eq!(short.hits[0].snippet, "灯塔🧭");
        assert_eq!(short.used_chars, 3);
        assert!(short.budget_truncated);
        let first = search(1, 500)?;
        assert!(!first.budget_truncated);
        let exact = search(8, first.used_chars)?;
        assert_eq!(ids(&exact), [seed]);
        assert!(exact.budget_truncated);
        Ok(())
    }
}
