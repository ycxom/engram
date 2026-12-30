//! A sender's identity is opaque. Names are searchable observations, never keys.
use super::{Memory, normalized_content};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;

#[derive(Deserialize)]
pub(crate) struct Actor {
    pub provider: String,
    pub account: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub alias: String,
}

pub(crate) fn valid_identifier(value: &str, limit: usize) -> bool {
    !value.is_empty()
        && value.trim() == value
        && value.chars().count() <= limit
        && !value.chars().any(char::is_control)
}

impl Actor {
    pub(crate) fn validate(&self) -> Result<(), String> {
        if !valid_identifier(&self.provider, 64) || !valid_identifier(&self.account, 512) {
            return Err("invalid actor identifier".into());
        }
        for value in [&self.display_name, &self.alias] {
            if value.chars().count() > 64 || value.chars().any(char::is_control) {
                return Err("invalid actor name".into());
            }
        }
        Ok(())
    }
}

/// The first observation can precede the first archived reply. Both must
/// identify the same sender for a given personal conversation namespace.
pub(super) fn conflicts(db: &Connection, namespace: &str, actor: &Actor) -> Result<bool> {
    Ok(db.prepare_cached(
        "SELECT 1 FROM actors WHERE namespace=?1 AND (provider<>?2 OR account<>?3)
         UNION ALL SELECT 1 FROM profile_observations WHERE namespace=?1 AND (provider<>?2 OR account<>?3)"
    )?.exists(params![namespace, actor.provider, actor.account])?)
}

/// Check before a write can retire the only edge through a revision change.
pub(crate) fn check_scope(db: &Connection, namespace: &str, actor: &Actor) -> Result<()> {
    actor.validate().map_err(anyhow::Error::msg)?;
    ensure!(
        !conflicts(db, namespace, actor)?,
        "actor conflicts with this sender scope"
    );
    Ok(())
}

/// Runs inside the transaction that wrote the summary and its graph node.
pub(crate) fn attach(
    db: &Connection,
    namespace: &str,
    memory: &Memory,
    actor: &Actor,
) -> Result<i64> {
    check_scope(db, namespace, actor)?;
    let node: Option<i64> = db
        .query_row(
            "SELECT node_id FROM actors WHERE namespace=?1 AND provider=?2 AND account=?3",
            params![namespace, actor.provider, actor.account],
            |r| r.get(0),
        )
        .optional()?;
    let node = match node {
        Some(id) => id,
        None => {
            let id: i64 = db.query_row(
                "INSERT INTO graph_nodes(namespace,kind,node_key,label)
                 VALUES (?1,'person','actor:' || lower(hex(randomblob(16))),'用户') RETURNING id",
                [namespace],
                |r| r.get(0),
            )?;
            db.execute(
                "INSERT INTO actors(node_id,namespace,provider,account) VALUES (?1,?2,?3,?4)",
                params![id, namespace, actor.provider, actor.account],
            )?;
            id
        }
    };
    // v10 validates namespace, endpoints and revision. Reinforcing an identical
    // summary reuses its edge, but can supply a new name for the same speaker.
    let edge: i64 = db.query_row(
        "INSERT INTO graph_edges(source_id,target_id,relation,origin,memory_id,revision,weight,confidence,method)
         VALUES (?1,(SELECT id FROM graph_nodes WHERE memory_id=?2),'mentioned_in','auto',?2,?3,1,1,'actor')
         ON CONFLICT(source_id,target_id,relation,origin,memory_id) DO UPDATE SET confidence=1 RETURNING id",
        params![node, memory.id, memory.revision], |r| r.get(0),
    )?;
    let account = normalized_content(&actor.account);
    for (label, is_alias) in [(&actor.display_name, false), (&actor.alias, true)] {
        let name = normalized_content(label);
        if name.is_empty() || name.contains(&account) {
            continue;
        }
        // Reusing a previous name moves that observation to the front.
        db.execute(
            "INSERT OR REPLACE INTO actor_labels(edge_id,node_id,name,label,is_alias)
             VALUES (?1,?2,?3,?4,?5)",
            params![edge, node, name, label.trim(), is_alias],
        )?;
    }
    db.execute(
        "UPDATE graph_nodes SET label=coalesce((SELECT label FROM actor_labels WHERE node_id=?1
         ORDER BY is_alias DESC,id DESC LIMIT 1),'用户') WHERE id=?1",
        [node],
    )?;
    Ok(node)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{MemType, Store, Validity};
    use std::path::Path;

    fn remember(store: &Store, ns: &str, batch: &str, text: &str, actor: &Actor) -> Result<i64> {
        Ok(store
            .remember_with_context(
                ns,
                batch,
                text,
                &[],
                None,
                Validity::default(),
                MemType::Factual,
                Some(actor),
            )?
            .0)
    }

    fn label(store: &Store, ns: &str) -> Result<String> {
        Ok(store.db.query_row(
            "SELECT g.label FROM actors a JOIN graph_nodes g ON g.id=a.node_id
            WHERE a.namespace=?1",
            [ns],
            |r| r.get(0),
        )?)
    }

    #[test]
    fn names_follow_their_evidence_and_never_merge_scopes() -> Result<()> {
        let store = Store::open(Path::new(":memory:"), "main".into())?;
        let mut actor: Actor = serde_json::from_str(r#"{"provider":"source","account":"823991"}"#)?;
        actor.display_name = "Nori".into();
        let first = remember(&store, "main", "one", "今天散步", &actor)?;
        remember(&store, "\0other", "one", "看了电影", &actor)?;
        actor.display_name = "Mina".into();
        let second = remember(&store, "main", "two", "明天上课", &actor)?;
        assert_eq!(label(&store, "main")?, "Mina");
        assert_eq!(label(&store, "\0other")?, "Nori");
        assert_eq!(store.search("Nori", None, 10, 500)?.hits.len(), 2);
        actor.alias = "Teacher".into();
        assert_eq!(
            remember(&store, "main", "three", "明天上课", &actor)?,
            second
        );
        assert_eq!(label(&store, "main")?, "Teacher");
        store.update(second, "周末休息")?;
        assert_eq!(label(&store, "main")?, "Nori");
        assert!(store.search("Mina", None, 10, 500)?.hits.is_empty());
        assert!(store.delete(first)?);
        assert!(store.search("Nori", None, 10, 500)?.hits.is_empty());
        assert_eq!(label(&store, "\0other")?, "Nori");
        assert!(!store.db.prepare("PRAGMA foreign_key_check")?.exists([])?);
        Ok(())
    }

    #[test]
    fn bound_sender_cannot_be_replaced_or_exposed_as_a_name() -> Result<()> {
        let store = Store::open(Path::new(":memory:"), "main".into())?;
        let mut actor: Actor = serde_json::from_str(r#"{"provider":"source","account":"823991"}"#)?;
        actor.display_name = "用户８２３９９１".into();
        actor.alias = actor.account.clone();
        remember(&store, "main", "one", "今天散步", &actor)?;
        assert_eq!(label(&store, "main")?, "用户");
        assert!(!store.db.prepare("SELECT 1 FROM actor_names")?.exists([])?);
        actor.provider = "other".into();
        assert!(remember(&store, "main", "two", "新内容", &actor).is_err());
        actor.provider = "source".into();
        actor.account = "123456".into();
        assert!(remember(&store, "main", "one", "今天散步", &actor).is_err());
        assert!(remember(&store, "main", "two", "今天散步", &actor).is_err());
        assert_eq!(
            store
                .db
                .query_row("SELECT count(*) FROM memories", [], |r| r.get::<_, i64>(0))?,
            1
        );
        actor.account.clear();
        assert!(actor.validate().is_err());
        Ok(())
    }
}
