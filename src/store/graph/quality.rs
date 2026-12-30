//! Re-evaluate old text mentions, retaining the exact edges and tokens for undo.
//! Deleting the last edge would prune the entity and cascade through manual links.
use super::{Store, extract};
use crate::store::ALL_SCOPES;
use anyhow::Result;
use rusqlite::{Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

const PAGE: usize = 256;

#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Scope {
    #[default]
    All,
    Base,
    Conversation,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Action {
    Repair,
    Ignore,
    Restore,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Selection {
    pub id: i64,
    pub stamp: String,
}

#[derive(Serialize)]
struct Edge {
    id: i64,
    source: i64,
    target: i64,
    direct: bool,
    key: String,
    label: String,
    method: String,
    weight: f64,
    confidence: f64,
    suppressed: Option<f64>,
    token: String,
    protected: bool,
}

#[derive(Default, Serialize)]
struct Plan {
    id: i64,
    stamp: String,
    preview: String,
    scoped: bool,
    suspect: Vec<String>,
    weak: Vec<String>,
    hidden: Vec<String>,
    protected: Vec<String>,
    edges: usize,
    #[serde(skip)]
    repair: Vec<i64>,
    #[serde(skip)]
    ignore: Vec<i64>,
    #[serde(skip)]
    restore: Vec<i64>,
}

// Only local text extraction owns auto:person:* edges. Never modify imported
// names, actor observations, topic/vector links, or other evidence namespaces.
const EDGES: &str = "
    SELECT e.id,e.source_id,e.target_id,e.relation='mentioned_in',a.node_key,a.label,
           e.method,e.weight,e.confidence,e.suppressed_weight,t.token,
           t.confirmed OR EXISTS(SELECT 1 FROM person_links WHERE node_id=a.id)
             OR EXISTS(SELECT 1 FROM actors WHERE node_id=a.id)
             OR EXISTS(SELECT 1 FROM person_profiles WHERE base=?1 AND target_id=t.token)
             OR EXISTS(SELECT 1 FROM people_links WHERE base=?1 AND (left_id=t.token OR right_id=t.token))
             OR EXISTS(SELECT 1 FROM inferred_people WHERE base=?1 AND (left_id=t.token OR right_id=t.token))
    FROM graph_edges e JOIN graph_nodes a ON a.id=e.source_id AND a.namespace=?2
    JOIN graph_nodes b ON b.id=e.target_id AND b.namespace=?2
    JOIN person_tokens t ON t.node_id=a.id
    WHERE e.memory_id=?3 AND e.revision=?4 AND e.origin='auto' AND a.kind='person'
      AND a.node_key GLOB 'auto:person:*' AND e.confidence>0
      AND (e.weight>0 OR e.suppressed_weight IS NOT NULL)
      AND (e.expires_at IS NULL OR e.expires_at>unixepoch())
      AND ((e.relation='mentioned_in' AND b.memory_id=?3) OR
           (e.relation='co_occurs_with' AND b.kind='person' AND b.node_key GLOB 'auto:person:*'))
    ORDER BY e.id";

impl Store {
    fn mention_plan(&self, id: i64) -> Result<Option<Plan>> {
        let (low, high) = self.conversation_bounds()?;
        let active = self.typed_active_on("m", "NULL", false);
        let mut query = self.db.prepare_cached(&format!(
            "SELECT namespace,revision,content FROM memories m WHERE id=?4 AND {ALL_SCOPES}
              AND {active} AND (logical_key IS NULL OR logical_key NOT GLOB 'livingmemory/*')"
        ))?;
        let mut rows = query.query(params![self.namespace(), low, high, id])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let namespace = row.get_ref(0)?.as_str()?;
        let revision: i64 = row.get(1)?;
        let content = row.get_ref(2)?.as_str()?;
        let edges = self
            .db
            .prepare_cached(EDGES)?
            .query_map(params![self.namespace(), namespace, id, revision], |r| {
                Ok(Edge {
                    id: r.get(0)?,
                    source: r.get(1)?,
                    target: r.get(2)?,
                    direct: r.get(3)?,
                    key: r.get(4)?,
                    label: r.get(5)?,
                    method: r.get(6)?,
                    weight: r.get(7)?,
                    confidence: r.get(8)?,
                    suppressed: r.get(9)?,
                    token: r.get(10)?,
                    protected: r.get(11)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let explicit = extract(content, false).people;
        let mut plan = Plan {
            id,
            scoped: namespace != self.namespace(),
            ..Default::default()
        };
        let mut suspect = HashSet::new();
        let mut weak = HashSet::new();
        for e in edges.iter().filter(|e| e.direct) {
            if e.suppressed.is_some() {
                plan.hidden.push(e.label.clone());
                continue;
            }
            if e.method == "explicit" || explicit.contains_key(&e.key["auto:person:".len()..]) {
                continue;
            }
            if e.protected {
                plan.protected.push(e.label.clone());
            } else if e.method == "legacy" {
                plan.suspect.push(e.label.clone());
                suspect.insert(e.source);
            } else if matches!(e.method.as_str(), "heuristic" | "semantic") {
                plan.weak.push(e.label.clone());
                weak.insert(e.source);
            }
        }
        if suspect.is_empty()
            && weak.is_empty()
            && plan.hidden.is_empty()
            && plan.protected.is_empty()
        {
            return Ok(None);
        }
        for e in &edges {
            if e.suppressed.is_some() {
                plan.restore.push(e.id);
            } else if suspect.contains(&e.source) || suspect.contains(&e.target) {
                plan.repair.push(e.id);
            } else if weak.contains(&e.source) || weak.contains(&e.target) {
                plan.ignore.push(e.id);
            }
        }
        plan.edges = plan.repair.len() + plan.ignore.len();
        plan.preview = content.chars().take(128).collect();
        // Include the random person token: rowids can be recycled. Re-check the
        // entire evidence and protection set in the writer transaction on apply.
        let mut hash = Sha256::new();
        hash.update(content.as_bytes());
        hash.update(serde_json::to_vec(&(namespace, id, revision, edges))?);
        plan.stamp = format!("{:x}", hash.finalize());
        Ok(Some(plan))
    }

    pub(crate) fn graph_quality(&self, scope: Scope, before: Option<i64>) -> Result<Value> {
        let _snapshot = self.db.unchecked_transaction()?;
        let (low, high) = self.conversation_bounds()?;
        let active = self.typed_active_on("m", "NULL", false);
        let filter = match scope {
            Scope::All => "1",
            Scope::Base => "namespace=?1",
            Scope::Conversation => "namespace<>?1",
        };
        let mut query = self.db.prepare_cached(&format!(
            "SELECT m.id FROM memories m WHERE {ALL_SCOPES} AND {filter} AND {active}
             AND m.id < ?4 AND (m.logical_key IS NULL OR m.logical_key NOT GLOB 'livingmemory/*')
             AND EXISTS(SELECT 1 FROM graph_edges e JOIN graph_nodes a ON a.id=e.source_id
                         WHERE e.memory_id=m.id AND e.revision=m.revision AND e.origin='auto'
                         AND e.relation='mentioned_in' AND a.node_key GLOB 'auto:person:*')
             ORDER BY m.id DESC LIMIT ?5"
        ))?;
        let ids = query
            .query_map(
                params![
                    self.namespace(),
                    low,
                    high,
                    before.unwrap_or(i64::MAX),
                    PAGE as i64 + 1
                ],
                |r| r.get::<_, i64>(0),
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut items = Vec::new();
        for &id in ids.iter().take(PAGE) {
            if let Some(plan) = self.mention_plan(id)? {
                items.push(plan);
            }
        }
        let next = (ids.len() > PAGE).then(|| ids[PAGE - 1]);
        Ok(json!({"scanned":ids.len().min(PAGE),"items":items,"next_before_id":next}))
    }

    pub(crate) fn review_graph(&self, action: Action, items: Vec<Selection>) -> Result<Value> {
        let tx = Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        let mut changed = 0;
        let mut skipped = 0;
        for item in items {
            let Some(plan) = self
                .mention_plan(item.id)?
                .filter(|p| p.stamp == item.stamp)
            else {
                skipped += 1;
                continue;
            };
            let edges = match action {
                Action::Repair => plan.repair,
                Action::Ignore => [plan.repair, plan.ignore].concat(),
                Action::Restore => plan.restore,
            };
            let sql = match action {
                Action::Restore => {
                    "UPDATE graph_edges SET weight=suppressed_weight,suppressed_weight=NULL WHERE id=?1 AND suppressed_weight IS NOT NULL"
                }
                _ => {
                    "UPDATE graph_edges SET suppressed_weight=weight,weight=0 WHERE id=?1 AND weight>0 AND suppressed_weight IS NULL"
                }
            };
            let mut update = tx.prepare_cached(sql)?;
            for edge in edges {
                changed += update.execute([edge])?;
            }
        }
        tx.commit()?;
        Ok(json!({"changed":changed,"skipped":skipped}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::EntityMode;
    use crate::store::conversation_namespace;
    use std::path::Path;

    fn selection(plan: &Plan) -> Selection {
        Selection {
            id: plan.id,
            stamp: plan.stamp.clone(),
        }
    }

    #[test]
    fn repair_hides_only_obsolete_automatic_mentions_and_can_restore_exact_edges() -> Result<()> {
        let s = Store::open(Path::new(":memory:"), "base".into())?;
        let m = s.write("同时参与维护，另外负责部署。@小周 #阅读", "summary", 0.5)?;
        // Simulate pre-v26 verb guesses alongside a valid mention in one record.
        super::super::index(
            &s.db,
            "base",
            m.id,
            m.revision,
            extract("@同时 @另外 @小周", false),
        )?;
        s.db.execute("UPDATE graph_edges SET method='legacy',weight=0.375", [])?;
        let tokens = || -> Result<String> {
            Ok(s.db.query_row(
                "SELECT group_concat(token) FROM person_tokens ORDER BY node_id",
                [],
                |r| r.get(0),
            )?)
        };
        let before = tokens()?;
        let scan = s.graph_quality(Scope::Base, None)?;
        assert_eq!(scan["scanned"], 1);
        let p = s.mention_plan(m.id)?.unwrap();
        assert_eq!(p.suspect.len(), 2);
        assert_eq!(p.edges, 5);
        assert_eq!(
            s.review_graph(Action::Repair, vec![selection(&p)])?["changed"],
            5
        );
        assert_eq!(
            s.review_graph(Action::Repair, vec![selection(&p)])?["skipped"],
            1
        );
        let people = s.people_with_profiles()?;
        assert_eq!(people["people"].as_array().unwrap().len(), 1);
        assert_eq!(people["people"][0]["label"], "小周");
        let graph = s.graph_view("", None, 50)?;
        assert!(
            graph["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .all(|n| n["label"] != "另外" && n["label"] != "同时")
        );
        assert!(
            graph["edges"]
                .as_array()
                .unwrap()
                .iter()
                .all(|e| e["relation"] != "co_occurs_with")
        );
        assert_eq!(before, tokens()?);
        let undo = s.mention_plan(m.id)?.unwrap();
        assert_eq!(undo.hidden.len(), 2);
        assert_eq!(
            s.review_graph(Action::Restore, vec![selection(&undo)])?["changed"],
            5
        );
        assert_eq!(s.mention_plan(m.id)?.unwrap().stamp, p.stamp);
        assert!(
            !s.db
                .prepare(
                    "SELECT 1 FROM graph_edges WHERE weight<>0.375 OR suppressed_weight IS NOT NULL"
                )?
                .exists([])?
        );
        s.update(m.id, "新正文")?;
        assert_eq!(
            s.review_graph(Action::Restore, vec![selection(&undo)])?["skipped"],
            1
        );
        assert!(s.mention_plan(m.id)?.is_none());
        Ok(())
    }

    #[test]
    fn new_confirmation_and_manual_links_protect_old_names_during_review() -> Result<()> {
        let mut s = Store::open(Path::new(":memory:"), "base".into())?;
        s.settings.entity_mode = EntityMode::Heuristic;
        let m = s.write("小周和小林喜欢登山", "fact", 0.5)?;
        let plan = s.mention_plan(m.id)?.unwrap();
        assert_eq!(plan.weak.len(), 2);
        assert_eq!(
            s.review_graph(Action::Repair, vec![selection(&plan)])?["changed"],
            0
        );
        let list = s.people_with_profiles()?;
        let ids: Vec<_> = list["people"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["id"].as_str().unwrap().to_owned())
            .collect();
        s.confirm_mentions(&ids[..1], true)?;
        assert_eq!(
            s.review_graph(Action::Ignore, vec![selection(&plan)])?["skipped"],
            1
        );
        let old = s.mention_plan(m.id)?.unwrap();
        assert_eq!((old.protected.len(), old.weak.len()), (1, 1));
        s.people_link(&ids[0], &ids[1])?;
        assert_eq!(
            s.review_graph(Action::Ignore, vec![selection(&old)])?["skipped"],
            1
        );
        let current = s.mention_plan(m.id)?.unwrap();
        assert_eq!((current.protected.len(), current.edges), (2, 0));
        Ok(())
    }

    #[test]
    fn metadata_only_revision_preserves_reviews_until_the_text_changes() -> Result<()> {
        let mut s = Store::open(Path::new(":memory:"), "base".into())?;
        s.settings.entity_mode = EntityMode::Heuristic;
        let text = "小周喜欢绘画。@小林";
        let m = s.write(text, "fact", 0.5)?;
        let list = s.people_with_profiles()?;
        let person = list["people"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["label"] == "小林")
            .unwrap();
        let id = person["id"].as_str().unwrap().to_owned();
        s.confirm_mentions(std::slice::from_ref(&id), true)?;
        let before = s.mention_plan(m.id)?.unwrap();
        s.review_graph(Action::Ignore, vec![selection(&before)])?;
        let hidden = s.mention_plan(m.id)?.unwrap();
        let newer = s.write(text, "fact", 0.9)?;
        assert!(newer.revision > m.revision);
        let list = s.people_with_profiles()?;
        assert_eq!(list["people"].as_array().unwrap().len(), 1);
        assert_eq!(list["people"][0]["id"], id);
        assert_eq!(list["people"][0]["confirmed"], true);
        assert_eq!(
            s.review_graph(Action::Restore, vec![selection(&hidden)])?["skipped"],
            1
        );
        let current = s.mention_plan(m.id)?.unwrap();
        assert_eq!(current.hidden, ["小周"]);
        s.update(m.id, "新正文")?;
        assert!(s.mention_plan(m.id)?.is_none());
        assert!(
            s.people_with_profiles()?["people"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn review_requires_same_live_base_and_correct_conversation_prefix() -> Result<()> {
        let mut s = Store::open(Path::new(":memory:"), "base".into())?;
        s.settings.entity_mode = EntityMode::Heuristic;
        let ns = conversation_namespace("base", "a", Some("chat"), "p", Some("speaker"));
        let (id, _) = s.remember(&ns, "batch", "小周喜欢摄影", &[])?;
        assert_eq!(s.graph_quality(Scope::Base, None)?["scanned"], 0);
        let result = s.graph_quality(Scope::Conversation, None)?;
        assert_eq!(result["scanned"], 1);
        assert_eq!(result["items"][0]["scoped"], true);
        let plan = s.mention_plan(id)?.unwrap();
        s.namespace = "bas".into();
        assert_eq!(s.graph_quality(Scope::All, None)?["scanned"], 0);
        assert_eq!(
            s.review_graph(Action::Ignore, vec![selection(&plan)])?["skipped"],
            1
        );
        s.namespace = "base".into();
        s.db.execute(
            "UPDATE memories SET valid_until='2001-01-01' WHERE id=?1",
            [id],
        )?;
        assert_eq!(
            s.review_graph(Action::Ignore, vec![selection(&plan)])?["skipped"],
            1
        );
        assert_eq!(s.graph_quality(Scope::All, None)?["scanned"], 0);
        Ok(())
    }
}
