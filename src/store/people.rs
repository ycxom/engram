//! Administrative identities are a projection of stable endpoints and their links.
use super::{Store, namespace_bounds, normalized_content};
use crate::social::Binding;
use anyhow::{Result, ensure};
use rusqlite::{Transaction, TransactionBehavior, params};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

mod inference;
#[cfg(test)]
mod mention_tests;
pub(crate) mod profile;

const LIVE_EDGE: &str =
    "e.weight>0 AND e.confidence>0 AND (e.expires_at IS NULL OR e.expires_at>unixepoch())";

#[derive(Debug)]
pub(crate) struct PersonConflict;

impl std::fmt::Display for PersonConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("人物或关联不存在，或人物已经合并，请刷新后重试")
    }
}
impl std::error::Error for PersonConflict {}

fn identity(prefix: &str, key: &str) -> String {
    let hash = Sha256::digest(key.as_bytes());
    format!(
        "{prefix}_{:032x}",
        u128::from_be_bytes(hash[..16].try_into().unwrap())
    )
}

fn account_id(base: &str, provider: &str, account: &str) -> String {
    identity("a", &json!([base, provider, account]).to_string())
}

fn binding_id(base: &str, binding: &Binding) -> String {
    // The same binding id can be reassigned. Its full identity key excludes the display label.
    identity("b", &binding.key(base))
}

#[derive(Serialize, Ord, PartialOrd, Eq, PartialEq)]
struct Account {
    provider: String,
    account: String,
}

#[derive(Serialize)]
struct Link {
    id: i64,
    left: String,
    right: String,
    left_label: String,
    right_label: String,
}

#[derive(Default, Serialize)]
struct Person {
    id: String,
    label: String,
    recognized: bool,
    confirmed: bool,
    mention_count: i64,
    mention_methods: BTreeSet<String>,
    aliases: BTreeSet<String>,
    accounts: BTreeSet<Account>,
    bindings: BTreeSet<String>,
    nodes: Vec<i64>,
    first_seen: Option<i64>,
    last_seen: Option<i64>,
    scopes: BTreeSet<String>,
    memories: Vec<Value>,
    links: Vec<Link>,
    profile_targets: Vec<Value>,
    #[serde(skip)]
    priority: u8,
}

impl Person {
    fn standalone_mention(&self) -> bool {
        self.id.starts_with("n_") && self.nodes.len() == 1 && self.links.is_empty()
    }

    fn name(&mut self, label: &str, priority: u8) {
        if !label.trim().is_empty() {
            self.aliases.insert(label.to_owned());
            if self.label.is_empty() || priority >= self.priority {
                self.label = label.to_owned();
                self.priority = priority;
            }
        }
    }
}

struct Directory {
    roots: HashMap<String, String>,
    people: BTreeMap<String, Person>,
    labels: HashMap<String, String>,
}

// Only connect endpoints that still exist. Rebuild components from the surviving
// edges each time, so undoing one confirmation also undoes its transitive effects.
fn components(mut graph: BTreeMap<String, Vec<String>>, links: &[Link]) -> HashMap<String, String> {
    for link in links {
        if graph.contains_key(&link.left) && graph.contains_key(&link.right) {
            graph.get_mut(&link.left).unwrap().push(link.right.clone());
            graph.get_mut(&link.right).unwrap().push(link.left.clone());
        }
    }
    let mut roots = HashMap::new();
    while let Some((root, mut pending)) = graph.pop_first() {
        roots.insert(root.clone(), root.clone());
        while let Some(id) = pending.pop() {
            if let Some(neighbors) = graph.remove(&id) {
                roots.insert(id, root.clone());
                pending.extend(neighbors);
            }
        }
    }
    roots
}

impl Store {
    fn directory(&self) -> Result<Directory> {
        self.load_directory(true)
    }

    fn load_directory(&self, display: bool) -> Result<Directory> {
        let base = self.namespace();
        let (low, high) = namespace_bounds(base)?;
        let active = self.typed_active_on("m", "NULL", false);
        // 先枚举人物，再按主键核实节点和有效证据，避免对每个话题和记忆节点都检查边。
        let mut stmt = self.db.prepare(&format!(
            "SELECT n.id,CASE WHEN ?4 THEN n.namespace ELSE '' END,CASE WHEN NOT ?4 THEN '' WHEN a.node_id IS NULL THEN n.label ELSE coalesce((
                 SELECT l.label FROM actor_labels l JOIN graph_edges e ON e.id=l.edge_id
                 JOIN memories m ON m.id=e.memory_id AND m.revision=e.revision
                 WHERE l.node_id=n.id AND {LIVE_EDGE} AND {active}
                 ORDER BY l.is_alias DESC,l.id DESC LIMIT 1),'用户') END,t.token,coalesce(a.provider,p.provider),
                    coalesce(a.account,p.account),CASE WHEN ?4 THEN p.alias END,a.node_id IS NOT NULL,
                    CASE WHEN ?4 THEN EXISTS(SELECT 1 FROM actor_labels l JOIN graph_edges e ON e.id=l.edge_id
                      JOIN memories m ON m.id=e.memory_id AND m.revision=e.revision
                      WHERE l.node_id=n.id AND l.is_alias AND {LIVE_EDGE} AND {active}) ELSE 0 END,
                    t.confirmed
             FROM person_tokens t CROSS JOIN graph_nodes n ON n.id=t.node_id
             LEFT JOIN actors a ON a.node_id=n.id LEFT JOIN person_links p ON p.node_id=n.id
             WHERE (n.namespace=?1 OR (CAST(n.namespace AS BLOB)>=?2 AND CAST(n.namespace AS BLOB)<?3))
             AND EXISTS(SELECT 1 FROM graph_edges e JOIN memories m ON m.id=e.memory_id AND m.revision=e.revision
                 WHERE (e.source_id=n.id OR e.target_id=n.id) AND {LIVE_EDGE} AND {active})
             ORDER BY t.node_id"))?;
        let mut rows = stmt.query(params![base, low, high, display])?;
        let mut nodes = Vec::new();
        let mut graph = BTreeMap::<String, Vec<String>>::new();
        let mut labels = HashMap::new();
        while let Some(r) = rows.next()? {
            let account = match r.get::<_, Option<String>>(4)? {
                Some(provider) => Some(Account {
                    provider,
                    account: r.get(5)?,
                }),
                None => None,
            };
            let key = match &account {
                Some(a) => account_id(base, &a.provider, &a.account),
                None => r.get(3)?,
            };
            graph.entry(key.clone()).or_default();
            let label: String = r.get(2)?;
            if display {
                let endpoint = match &account {
                    Some(a) => format!("{label} · {} / {}", a.provider, a.account),
                    None => format!("{label} #{}", &key[2..6]),
                };
                labels.insert(key.clone(), endpoint);
            }
            nodes.push((
                key,
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                label,
                account,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, bool>(7)?,
                r.get::<_, bool>(8)?,
                r.get::<_, bool>(9)?,
            ));
        }
        // Group speakers need a revocable endpoint, not ownership of a shared
        // summary or an implicit link to another person in that conversation.
        let mut authors = self.db.prepare(&format!(
            "SELECT DISTINCT p.provider,p.account,b.profile_adapter,p.scene FROM profile_authors p
             JOIN memory_sources s ON s.seq=p.seq
             JOIN memory_batches b ON b.namespace=s.namespace AND b.batch_id=s.batch_id
             JOIN memories m ON m.id=b.memory_id AND m.namespace=b.namespace
             WHERE p.base=?1 AND b.multi_author=1 AND s.role='user' AND s.actor_node_id IS NULL
                AND m.kind='summary' AND p.revision=m.revision AND {active}"
        ))?;
        let mut rows = authors.query([base])?;
        let mut speakers = Vec::new();
        while let Some(r) = rows.next()? {
            let a = Account {
                provider: r.get(0)?,
                account: r.get(1)?,
            };
            let key = account_id(base, &a.provider, &a.account);
            graph.entry(key.clone()).or_default();
            if display {
                let label = format!("{} / {}", a.provider, a.account);
                labels.entry(key.clone()).or_insert_with(|| label.clone());
                speakers.push((
                    key,
                    a,
                    label,
                    match r.get_ref(2)?.as_str_or_null()? {
                        Some(adapter) => format!("{adapter} · {}", r.get_ref(3)?.as_str()?),
                        None => r.get(3)?,
                    },
                ));
            }
        }
        // An observed speaker has a profile endpoint but no searchable memory or
        // graph node. Only the current display name is needed for the directory.
        let mut observed = self.db.prepare_cached(
            "SELECT o.provider,o.account,coalesce((SELECT display_name FROM profile_observations n
               WHERE n.base=o.base AND n.provider=o.provider AND n.account=o.account AND n.display_name<>''
               ORDER BY seq DESC LIMIT 1),'') FROM profile_observations o
             WHERE o.base=?1 GROUP BY o.base,o.provider,o.account"
        )?;
        let mut rows = observed.query([base])?;
        while let Some(r) = rows.next()? {
            let a = Account {
                provider: r.get(0)?,
                account: r.get(1)?,
            };
            let key = account_id(base, &a.provider, &a.account);
            graph.entry(key.clone()).or_default();
            if display {
                let name = r.get_ref(2)?.as_str()?;
                let endpoint = format!("{} / {}", a.provider, a.account);
                let label = if name.is_empty() {
                    endpoint.clone()
                } else {
                    format!("{name} · {endpoint}")
                };
                if labels.get(&key).is_none_or(|old| old == &endpoint) {
                    labels.insert(key.clone(), label);
                }
                speakers.push((
                    key,
                    a,
                    if name.is_empty() {
                        endpoint
                    } else {
                        name.to_owned()
                    },
                    String::new(),
                ));
            }
        }
        let mut groups = HashMap::<&str, String>::new();
        for b in &self.settings.social.bindings {
            let key = binding_id(base, b);
            labels.insert(key.clone(), format!("{} · {}", b.label, b.id));
            graph.entry(key.clone()).or_default();
            if !b.person.trim().is_empty() {
                let first = groups.entry(&b.person).or_insert_with(|| key.clone());
                if first != &key {
                    graph.get_mut(first).unwrap().push(key.clone());
                    graph.get_mut(&key).unwrap().push(first.clone());
                }
            }
        }
        let links = self
            .db
            .prepare("SELECT id,left_id,right_id FROM people_links WHERE base=?1
                      UNION ALL SELECT -id,left_id,right_id FROM inferred_people WHERE base=?1 AND rejected=0 ORDER BY 1")?
            .query_map([base], |r| {
                let left: String = r.get(1)?;
                let right: String = r.get(2)?;
                Ok(Link {
                    id: r.get(0)?,
                    left_label: labels.get(&left).cloned().unwrap_or_default(),
                    right_label: labels.get(&right).cloned().unwrap_or_default(),
                    left,
                    right,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let roots = components(graph, &links);
        let mut people = BTreeMap::<String, Person>::new();
        for (key, a, label, scene) in speakers {
            let p = people.entry(roots[&key].clone()).or_default();
            p.name(&label, 0);
            p.accounts.insert(a);
            if !scene.is_empty() {
                p.scopes.insert(scene);
            }
        }
        for (key, node, ns, label, account, alias, actor, fixed, confirmed) in nodes {
            let p = people.entry(roots[&key].clone()).or_default();
            p.nodes.push(node);
            if !display {
                continue;
            }
            p.confirmed = confirmed;
            p.name(
                &label,
                if fixed {
                    4
                } else if actor && label != "用户" {
                    2
                } else {
                    1
                },
            );
            if let Some(a) = account {
                p.accounts.insert(a);
            }
            if let Some(alias) = alias {
                p.name(&alias, 5);
            }
            if let Some(raw) = ns.strip_prefix(crate::store::CONVERSATION_PREFIX)
                && let Ok(Value::Array(parts)) = serde_json::from_str(raw)
                && let (Some(Value::String(adapter)), Some(Value::String(chat))) =
                    (parts.get(1), parts.get(2))
            {
                p.scopes.insert(format!("{adapter} · {chat}"));
            }
        }
        for b in &self.settings.social.bindings {
            let p = people
                .entry(roots[&binding_id(base, b)].clone())
                .or_default();
            p.bindings.insert(b.id.clone());
            if !display {
                continue;
            }
            p.name(&b.label, 3);
            p.scopes
                .insert(format!("{} · {}", b.adapter, b.conversation));
        }
        if !display {
            return Ok(Directory {
                roots,
                people,
                labels,
            });
        }
        for link in links {
            if let (Some(l), Some(r)) = (roots.get(&link.left), roots.get(&link.right))
                && l == r
            {
                people.get_mut(l).unwrap().links.push(link);
            }
        }
        let mut counts = HashMap::<String, usize>::new();
        for p in people.values() {
            *counts.entry(normalized_content(&p.label)).or_default() += 1;
        }
        let mut used = HashSet::new();
        for (id, p) in &mut people {
            p.id = id.clone();
            // A token's confirmation survives a temporary merge but applies only on its own.
            p.confirmed = p.confirmed && p.standalone_mention();
            if counts[&normalized_content(&p.label)] > 1 {
                let mut end = 6;
                while !used.insert(format!("{}#{}", normalized_content(&p.label), &id[2..end])) {
                    end += 1;
                }
                p.label = format!("{} #{}", p.label, &id[2..end]);
            }
        }
        Ok(Directory {
            roots,
            people,
            labels,
        })
    }

    pub(crate) fn person_map(&self) -> Result<HashMap<i64, (String, String)>> {
        let mut map = HashMap::new();
        for p in self.directory()?.people.into_values() {
            for node in p.nodes {
                map.insert(node, (p.id.clone(), p.label.clone()));
            }
        }
        Ok(map)
    }

    pub(crate) fn account_person(&self, provider: &str, account: &str) -> Result<Option<String>> {
        Ok(self
            .directory()?
            .roots
            .remove(&account_id(self.namespace(), provider, account)))
    }

    pub(crate) fn binding_person(&self, id: &str) -> Result<Option<String>> {
        let Some(b) = self.settings.social.binding(id) else {
            return Ok(None);
        };
        Ok(self
            .directory()?
            .roots
            .remove(&binding_id(self.namespace(), b)))
    }

    pub(crate) fn people_link(&self, left: &str, right: &str) -> Result<Value> {
        let tx = Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        let directory = self.directory()?;
        ensure!(
            left != right
                && directory.people.contains_key(left)
                && directory.people.contains_key(right),
            PersonConflict
        );
        ensure!(
            [left, right]
                .iter()
                .all(|id| directory.people[*id].links.iter().all(|link| link.id > 0)),
            PersonConflict
        );
        tx.execute(
            "INSERT INTO people_links(base,left_id,right_id) VALUES(?1,?2,?3)",
            params![self.namespace(), left.min(right), left.max(right)],
        )?;
        tx.commit()?;
        Ok(json!({"ok":true}))
    }

    pub(crate) fn people_unlink(&self, id: i64) -> Result<Value> {
        if id < 0 {
            ensure!(
                self.db.execute(
                    "UPDATE inferred_people SET rejected=1 WHERE base=?1 AND id=?2 AND rejected=0",
                    params![self.namespace(), id.checked_neg()]
                )? == 1,
                PersonConflict
            );
            return Ok(json!({"ok":true}));
        }
        ensure!(
            self.db.execute(
                "DELETE FROM people_links WHERE base=?1 AND id=?2",
                params![self.namespace(), id]
            )? == 1,
            PersonConflict
        );
        Ok(json!({"ok":true}))
    }

    pub(crate) fn confirm_mentions(&self, ids: &[String], confirmed: bool) -> Result<Value> {
        ensure!((1..=100).contains(&ids.len()), PersonConflict);
        let tx = Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        let directory = self.directory()?;
        ensure!(
            ids.iter().all(|id| directory
                .people
                .get(id)
                .is_some_and(Person::standalone_mention)),
            PersonConflict
        );
        ensure!(
            tx.execute(
                "UPDATE person_tokens SET confirmed=?1 WHERE token IN (SELECT value FROM json_each(?2))",
                params![confirmed, serde_json::to_string(ids)?],
            )? == ids.len(),
            PersonConflict
        );
        tx.commit()?;
        Ok(json!({"ok":true}))
    }

    // A name match alone cannot establish authorship.
    fn person_evidence(&self) -> String {
        let active = self.typed_active_on("m", "NULL", false);
        let author = "a.node_id IS NOT NULL AND e.origin='auto' AND e.relation='mentioned_in' AND e.method IN ('legacy','actor')";
        format!("SELECT j.value AS person,m.id,m.created_at,m.last_seen_at,
                    ({author}) AS author,e.id AS edge,
                    CASE WHEN e.origin='livingmemory' THEN 'imported' WHEN {author} THEN 'actor'
                         WHEN e.method IN ('legacy','explicit','heuristic','semantic') THEN e.method END AS method
             FROM json_each(?1) j CROSS JOIN graph_edges e ON e.source_id=CAST(j.key AS INTEGER)
             JOIN memories m ON m.id=e.memory_id AND m.revision=e.revision
             LEFT JOIN actors a ON a.node_id=e.source_id
             WHERE e.relation IN ('mentioned_in','co_occurs_with')
             AND {LIVE_EDGE} AND {active}
             UNION ALL
             SELECT j.value,m.id,m.created_at,m.last_seen_at,0,NULL,
                    CASE WHEN e.origin='livingmemory' THEN 'imported' WHEN e.method='legacy' THEN 'legacy' END
             FROM json_each(?1) j CROSS JOIN graph_edges e ON e.target_id=CAST(j.key AS INTEGER)
             JOIN memories m ON m.id=e.memory_id AND m.revision=e.revision
             WHERE e.relation='co_occurs_with' AND {LIVE_EDGE} AND {active}
             UNION ALL
             SELECT json_extract(j.value,'$[0]'),m.id,m.created_at,m.last_seen_at,1,NULL,'actor'
             FROM json_each(?2) j CROSS JOIN memory_batches b ON b.namespace=json_extract(j.value,'$[1]')
             JOIN memories m ON m.id=b.memory_id AND m.namespace=b.namespace
             WHERE b.multi_author=0 AND m.kind='summary' AND {active} AND EXISTS (
                SELECT 1 FROM memory_sources s WHERE s.namespace=b.namespace AND s.batch_id=b.batch_id AND s.role='user')")
    }

    fn evidence_keys<'a>(
        &self,
        people: impl Iterator<Item = &'a Person>,
    ) -> Result<(String, String)> {
        let mut nodes = HashMap::new();
        let mut senders = Vec::new();
        for p in people {
            for node in &p.nodes {
                nodes.insert(node, &p.id);
            }
            for id in &p.bindings {
                if let Some(b) = self.settings.social.binding(id) {
                    senders.push((&p.id, b.namespace(self.namespace())));
                }
            }
        }
        Ok((
            serde_json::to_string(&nodes)?,
            serde_json::to_string(&senders)?,
        ))
    }

    fn evidence_status(&self, p: &Person) -> Result<(bool, bool)> {
        let (nodes, senders) = self.evidence_keys(std::iter::once(p))?;
        let mut stmt = self.db.prepare_cached(&self.person_evidence())?;
        let mut rows = stmt.query(params![nodes, senders])?;
        let mut known = false;
        while let Some(row) = rows.next()? {
            if row.get::<_, bool>(4)? {
                return Ok((true, true));
            }
            known = true;
        }
        Ok((false, known))
    }

    fn linked_status(&self, key: &str, direct: &Person) -> Result<(bool, bool)> {
        let status = self.evidence_status(direct)?;
        if status.0 {
            return Ok(status);
        }
        let mut check = self.db.prepare_cached(
            "SELECT 1 FROM people_links WHERE base=?1 AND (left_id=?2 OR right_id=?2)
             UNION ALL SELECT 1 FROM inferred_people WHERE base=?1 AND rejected=0 AND (left_id=?2 OR right_id=?2) LIMIT 1",
        )?;
        if check.exists(params![self.namespace(), key])? {
            let directory = self.load_directory(false)?;
            if let Some(root) = directory.roots.get(key) {
                return self.evidence_status(&directory.people[root]);
            }
        }
        Ok(status)
    }

    pub(crate) fn recognition(&self, provider: &str, account: &str) -> Result<(bool, bool)> {
        // Hold a single snapshot across node lookup and evidence verification:
        // a concurrent deletion could otherwise recycle a node id in between.
        let _snapshot = self
            .db
            .is_autocommit()
            .then(|| self.db.unchecked_transaction())
            .transpose()?;
        let base = self.namespace();
        let (low, high) = namespace_bounds(base)?;
        let mut stmt = self.db.prepare_cached(
            "SELECT id FROM graph_nodes WHERE id IN (
            SELECT node_id FROM actors WHERE provider=?1 AND account=?2 UNION ALL
            SELECT node_id FROM person_links WHERE provider=?1 AND account=?2)
            AND (namespace=?3 OR (CAST(namespace AS BLOB)>=?4 AND CAST(namespace AS BLOB)<?5))",
        )?;
        let nodes = stmt
            .query_map(params![provider, account, base, low, high], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if nodes.is_empty() {
            return Ok((false, false));
        }
        self.linked_status(
            &account_id(base, provider, account),
            &Person {
                nodes,
                ..Person::default()
            },
        )
    }

    pub(crate) fn people_with_profiles(&self) -> Result<Value> {
        let tx = self.db.unchecked_transaction()?;
        let mut directory = self.directory()?;
        self.populate_profiles(&mut directory)?;
        let mut people = directory.people;
        for p in people.values_mut() {
            p.recognized = !p.accounts.is_empty()
                || !p.bindings.is_empty()
                || p.links.iter().any(|link| link.id > 0)
                || p.confirmed
                || p.profile_targets
                    .iter()
                    .any(|target| target["profile"]["automatic"] == false);
        }
        let (nodes, senders) = self.evidence_keys(people.values())?;
        // Rank metadata first. Fetch a bounded preview only for the newest
        // memories per person, and keep all surviving name observations.
        let sql=format!("WITH evidence AS MATERIALIZED ({}), recent AS (
            SELECT person,id,min(created_at) OVER (PARTITION BY person) AS first_seen,
                max(last_seen_at) OVER (PARTITION BY person) AS last_seen,max(author) AS author,
                count(*) OVER (PARTITION BY person) AS mention_count,
                row_number() OVER (PARTITION BY person ORDER BY last_seen_at DESC,id DESC) AS rank
            FROM evidence GROUP BY person,id)
            SELECT r.person,r.id,r.first_seen,r.last_seen,r.author,m.kind,substr(m.content,1,96),m.namespace<>?3,r.rank,r.mention_count,NULL
            FROM recent r JOIN memories m ON m.id=r.id WHERE r.rank<=20
            UNION ALL
            SELECT DISTINCT e.person,NULL,NULL,NULL,NULL,NULL,l.label,NULL,NULL,NULL,NULL
            FROM evidence e JOIN actor_labels l ON l.edge_id=e.edge WHERE e.author
            UNION ALL
            SELECT DISTINCT person,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,method
            FROM evidence WHERE method IS NOT NULL
            ORDER BY 1,9",self.person_evidence());
        {
            let mut stmt = tx.prepare(&sql)?;
            let mut rows = stmt.query(params![nodes, senders, self.namespace()])?;
            while let Some(row) = rows.next()? {
                let p = people.get_mut(row.get_ref(0)?.as_str()?).unwrap();
                if let Some(method) = row.get_ref(10)?.as_str_or_null()? {
                    p.mention_methods.insert(method.to_owned());
                    continue;
                }
                let label = row.get_ref(6)?.as_str()?;
                if let Some(id) = row.get::<_, Option<i64>>(1)? {
                    p.first_seen = row.get(2)?;
                    p.last_seen = row.get(3)?;
                    p.mention_count = row.get(9)?;
                    let role = if row.get::<_, bool>(4)? {
                        "author"
                    } else {
                        "mention"
                    };
                    p.memories.push(json!({"id":id,"kind":row.get_ref(5)?.as_str()?,"role":role,"label":label,"scoped":row.get::<_,bool>(7)?}));
                } else {
                    p.aliases.insert(label.to_owned());
                }
            }
        }
        tx.commit()?;
        let mut profiles = people.into_values().collect::<Vec<_>>();
        profiles.sort_by_key(|p| std::cmp::Reverse(p.last_seen));
        Ok(
            json!({"people":profiles,"profile_settings":self.settings.profiles,
            "profile_model_enabled":self.settings.profile_model_enabled()}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{MemType, SourceMessage, Validity, actors::Actor};
    use std::path::Path;

    fn remember(store: &Store, ns: &str, text: &str, provider: Option<&str>) -> Result<i64> {
        let actor = provider.map(|provider| Actor {
            provider: provider.into(),
            account: "98765".into(),
            display_name: "小雨".into(),
            alias: String::new(),
        });
        Ok(store
            .remember_with_context(
                ns,
                text,
                text,
                &[SourceMessage {
                    occurred_at: None,
                    id: text.into(),
                    role: "user".into(),
                    content: text.into(),
                }],
                None,
                Validity::default(),
                MemType::Factual,
                actor.as_ref(),
            )?
            .0)
    }

    fn mention(store: &Store, memory: i64) -> Result<i64> {
        let node=store.db.query_row("INSERT INTO graph_nodes(namespace,kind,node_key,label) VALUES('base','person','old','小雨') RETURNING id",[],|r|r.get::<_,i64>(0))?;
        store.db.execute("INSERT INTO graph_edges(source_id,target_id,relation,origin,memory_id,revision,weight,confidence)
            SELECT ?1,n.id,'mentioned_in','livingmemory',m.id,m.revision,1,1 FROM graph_nodes n JOIN memories m ON n.memory_id=m.id WHERE m.id=?2",params![node,memory])?;
        Ok(node)
    }

    #[test]
    fn accounts_span_rooms_but_names_do_not_link_people() -> Result<()> {
        let mut s = Store::open(Path::new(":memory:"), "base".into())?;
        for room in ["a", "b"] {
            remember(
                &s,
                &format!("\0engram:{}", json!(["base", "qq", room, "bot", "98765"])),
                room,
                Some("qq"),
            )?;
        }
        remember(&s, "elsewhere", "other base", Some("qq"))?;
        let memory = remember(&s, "base", "提及", None)?;
        let node = mention(&s, memory)?;
        s.db.execute(
            "INSERT INTO person_links VALUES(?1,'other','98765','小雨','小雨')",
            [node],
        )?;
        let list = s.people_with_profiles()?;
        let people = list["people"].as_array().unwrap();
        assert_eq!(people.len(), 2);
        assert_ne!(people[0]["label"], people[1]["label"]);
        let author = people
            .iter()
            .find(|p| p["accounts"][0]["provider"] == "qq")
            .unwrap();
        assert_eq!(author["scopes"].as_array().unwrap().len(), 2);
        assert_eq!(author["memories"].as_array().unwrap().len(), 2);
        assert_eq!(author["memories"][0]["role"], "author");
        assert_eq!(author["recognized"], true);
        assert_eq!(author["confirmed"], false);
        assert_eq!(author["mention_methods"], json!(["actor"]));
        assert_eq!(s.recognition("other", "98765")?, (false, true));
        let a = s.account_person("qq", "98765")?.unwrap();
        let b = s.account_person("other", "98765")?.unwrap();
        s.people_link(&a, &b)?;
        assert_eq!(s.recognition("other", "98765")?, (true, true));
        assert!(s.people_link(&a, &b).is_err());
        let list = s.people_with_profiles()?;
        let link = &list["people"][0]["links"][0];
        assert_eq!(list["people"][0]["mention_count"], 3);
        assert_eq!(
            list["people"][0]["mention_methods"],
            json!(["actor", "imported"])
        );
        assert!(link["left_label"].as_str().unwrap().contains("98765"));
        let id = link["id"].as_i64().unwrap();
        s.namespace = "elsewhere".into();
        assert!(s.people_unlink(id).is_err());
        s.namespace = "base".into();
        s.people_unlink(id)?;
        assert_eq!(s.recognition("other", "98765")?, (false, true));
        s.db.execute("UPDATE graph_edges SET weight=0 WHERE source_id=?1", [node])?;
        assert_eq!(s.recognition("other", "98765")?, (false, false));
        assert!(!s.person_map()?.contains_key(&node));
        s.db.execute(
            "UPDATE graph_edges SET weight=1,expires_at=0 WHERE source_id=?1",
            [node],
        )?;
        assert_eq!(s.recognition("other", "98765")?, (false, false));
        assert!(!s.person_map()?.contains_key(&node));
        Ok(())
    }

    #[test]
    fn bounded_previews_keep_dates_and_verified_aliases() -> Result<()> {
        let mut s = Store::open(Path::new(":memory:"), "base".into())?;
        s.settings.social.bindings.push(serde_json::from_value(json!({"id":"b","label":"临时称呼","client":"bot","adapter":"wx","conversation":"private:1","persona":"bot","sender":"123"}))?);
        for i in 1..=22 {
            let actor = Actor {
                provider: "qq".into(),
                account: "98765".into(),
                display_name: format!("昵称{i}"),
                alias: if i == 1 {
                    "正式称呼".to_owned()
                } else {
                    String::new()
                },
            };
            let text = format!("第{i}条");
            let (id, _, _) = s.remember_with_context(
                "base",
                &text,
                &text,
                &[],
                None,
                Validity::default(),
                MemType::Factual,
                Some(&actor),
            )?;
            s.db.execute(
                "UPDATE memories SET created_at=?1,last_seen_at=?1 WHERE id=?2",
                params![i, id],
            )?;
        }
        let account = s.account_person("qq", "98765")?.unwrap();
        let binding = s.binding_person("b")?.unwrap();
        assert_ne!(binding, account);
        s.people_link(&account, &binding)?;
        assert_eq!(s.binding_person("b")?, Some(account));
        let list = s.people_with_profiles()?;
        let p = &list["people"][0];
        assert_eq!(p["memories"].as_array().unwrap().len(), 20);
        assert_eq!(p["mention_count"], 22);
        assert_eq!(p["first_seen"], 1);
        assert_eq!(p["last_seen"], 22);
        assert_eq!(p["label"], "正式称呼");
        assert!(p["aliases"].as_array().unwrap().contains(&json!("昵称1")));
        s.people_unlink(p["links"][0]["id"].as_i64().unwrap())?;
        assert_eq!(s.binding_person("b")?, Some(binding));
        Ok(())
    }

    #[test]
    fn binding_keys_and_node_generations_protect_reassignment() -> Result<()> {
        let mut s = Store::open(Path::new(":memory:"), "base".into())?;
        for id in ["a", "b"] {
            s.settings.social.bindings.push(serde_json::from_value(json!({"id":id,"label":"小雨","client":"bot","adapter":"qq","conversation":id,"persona":"bot","sender":"123","person":"friend"}))?);
        }
        remember(
            &s,
            &s.settings.social.bindings[1].namespace("base"),
            "发言",
            None,
        )?;
        assert_eq!(
            s.people_with_profiles()?["people"][0]["memories"][0]["role"],
            "author"
        );
        assert_eq!(s.binding_person("a")?, s.binding_person("b")?);
        let memory = remember(&s, "base", "提及", None)?;
        let node = mention(&s, memory)?;
        let unknown = s.person_map()?[&node].0.clone();
        let list = s.people_with_profiles()?;
        let imported = list["people"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == unknown)
            .unwrap();
        assert_eq!(imported["recognized"], false);
        assert_eq!(imported["mention_methods"], json!(["imported"]));
        let binding = s.binding_person("a")?.unwrap();
        s.people_link(&binding, &unknown)?;
        assert_eq!(
            s.people_with_profiles()?["people"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        for b in &mut s.settings.social.bindings {
            b.sender = "456".into();
        }
        assert_ne!(s.binding_person("a")?.as_ref(), Some(&binding));
        assert_eq!(
            s.people_with_profiles()?["people"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        for b in &mut s.settings.social.bindings {
            b.sender = "123".into();
        }
        s.db.execute("DELETE FROM graph_edges WHERE source_id=?1", [node])?;
        assert_eq!(mention(&s, memory)?, node);
        assert_ne!(s.person_map()?[&node].0, unknown);
        assert!(s.people_link(&binding, &unknown).is_err());
        assert!(!s.db.prepare("SELECT 1 FROM people_links")?.exists([])?);
        Ok(())
    }
}
