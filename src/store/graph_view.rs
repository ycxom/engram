//! 管理端关系图。先在一个只读快照内核实端点与证据，再在内存中分组、取样。

use std::collections::{HashMap, VecDeque};

use anyhow::{Result, ensure};
use rusqlite::{Connection, Transaction, params};
use serde_json::{Value, json};

use super::{Store, normalized_content};

struct Node {
    // 视图中记忆用正的 memories.id，实体用负的 graph_nodes.id。
    id: i64,
    graph_id: Option<i64>,
    person_id: Option<String>,
    kind: String,
    label: String,
    weight: f64,
    // 0 未命中、1 子串命中或未搜索、2 完整命中。
    hit: u8,
    links: Vec<(usize, f64)>,
}

struct Edge {
    from: usize,
    to: usize,
    relation: String,
    origin: String,
    method: String,
    memory_id: i64,
    evidence_ids: Vec<i64>,
    weight: f64,
    confidence: f64,
}

impl Edge {
    fn key(&self) -> (usize, usize, &str) {
        (
            self.from.min(self.to),
            self.from.max(self.to),
            &self.relation,
        )
    }

    fn strength(&self) -> f64 {
        self.weight * self.confidence
    }
}

impl Store {
    #[cfg(test)]
    pub(crate) fn graph_view(&self, q: &str, kind: Option<&str>, limit: usize) -> Result<Value> {
        self.graph_in(
            self.db.unchecked_transaction()?,
            self.namespace(),
            q,
            kind,
            limit,
        )
    }

    pub(crate) fn admin_graph(
        &self,
        actor: Option<i64>,
        q: &str,
        kind: Option<&str>,
        limit: usize,
    ) -> Result<Value> {
        let (low, high) = super::namespace_bounds(self.namespace())?;
        let tx = self.db.unchecked_transaction()?;
        let mut stmt=self.db.prepare("SELECT a.node_id,a.namespace,n.label FROM actors a JOIN graph_nodes n ON n.id=a.node_id
            WHERE CAST(a.namespace AS BLOB)>=?1 AND CAST(a.namespace AS BLOB)<?2 ORDER BY n.label,a.node_id")?;
        let mut rows = stmt.query(params![low, high])?;
        let mut scopes = Vec::new();
        let mut selected = actor.is_none().then(|| self.namespace().to_owned());
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            let ns = row.get_ref(1)?.as_str()?;
            let Some(key) = ns.strip_prefix(crate::store::CONVERSATION_PREFIX) else {
                continue;
            };
            let Ok([base, adapter, conversation, persona, sender]) =
                serde_json::from_str::<[String; 5]>(key)
            else {
                continue;
            };
            if base != self.namespace() {
                continue;
            }
            if actor == Some(id) {
                selected = Some(ns.to_owned());
            }
            scopes.push(json!({"id":id,"label":row.get::<_,String>(2)?,"adapter":adapter,"conversation":conversation,"persona":persona,"sender":sender}));
        }
        let mut graph = match selected {
            Some(ns) => self.graph_in(tx, &ns, q, kind, limit)?,
            None => json!({"nodes":[],"edges":[],"total_nodes":0,"total_edges":0}),
        };
        graph["actor_scopes"] = Value::Array(scopes);
        Ok(graph)
    }

    fn graph_in(
        &self,
        tx: Transaction<'_>,
        namespace: &str,
        q: &str,
        kind: Option<&str>,
        limit: usize,
    ) -> Result<Value> {
        ensure!((1..=2000).contains(&limit), "limit must be 1–2000");
        let kind = kind.map(str::trim).filter(|s| !s.is_empty());
        let raw = q.trim();
        let q = normalized_content(raw);
        let mut nodes = self.graph_nodes(namespace, &q, raw)?;
        let mut edges = read_edges(&tx, namespace, &nodes)?;
        let people = self.person_map()?;
        tx.commit()?;
        merge_people(&mut nodes, &mut edges, &people, &q);

        // 相同关系按最强证据的方向和权重计度，保留其余证据的记忆编号。
        edges.sort_unstable_by(|a, b| {
            a.key()
                .cmp(&b.key())
                .then_with(|| b.strength().total_cmp(&a.strength()))
                .then_with(|| (a.origin != "livingmemory").cmp(&(b.origin != "livingmemory")))
                .then_with(|| a.memory_id.cmp(&b.memory_id))
                .then_with(|| a.from.cmp(&b.from))
        });
        edges.dedup_by(|extra, kept| {
            if extra.key() != kept.key() {
                return false;
            }
            if extra.memory_id != kept.memory_id {
                kept.evidence_ids.push(extra.memory_id);
            }
            true
        });
        for e in &edges {
            nodes[e.from].links.push((e.to, e.strength()));
            nodes[e.to].links.push((e.from, e.strength()));
        }
        let total_nodes = nodes
            .iter()
            .filter(|n| n.id > 0 || !n.links.is_empty())
            .count();
        let total_edges = edges.len();
        let groups = communities(&mut nodes);
        let selected = sample(&nodes, &groups, kind, !q.is_empty(), limit);
        let mut visible = vec![false; nodes.len()];
        for &i in &selected {
            visible[i] = true;
        }
        edges.retain(|e| visible[e.from] && visible[e.to]);
        let edges = limit_edges(edges, nodes.len(), limit * 4);
        let mut degree = vec![0; nodes.len()];
        let mut view_edges = Vec::with_capacity(edges.len());
        for mut e in edges {
            degree[e.from] += 1;
            degree[e.to] += 1;
            let mut edge = json!({
                "from": nodes[e.from].id, "to": nodes[e.to].id,
                "relation": e.relation, "origin": e.origin, "memory_id": e.memory_id,
                "weight": e.weight, "confidence": e.confidence, "method": e.method,
            });
            if !e.evidence_ids.is_empty() {
                e.evidence_ids.push(e.memory_id);
                e.evidence_ids.sort_unstable();
                e.evidence_ids.dedup();
                edge["evidence_ids"] = json!(e.evidence_ids);
            }
            view_edges.push(edge);
        }
        let mut labels = HashMap::new();
        let mut view_nodes = Vec::with_capacity(selected.len());
        for i in selected {
            let n = &nodes[i];
            // 单独放置可见子图里的孤立点，避免给它们虚构社区关系。
            let group = if degree[i] == 0 {
                nodes.len()
            } else {
                groups[i]
            };
            let next = labels.len();
            let community = *labels.entry(group).or_insert(next);
            view_nodes.push(json!({
                "id": n.id, "kind": n.kind, "label": n.label, "weight": n.weight,
                "person_id": n.person_id,
                "degree": degree[i], "community": community, "memory_id": (n.id > 0).then_some(n.id),
            }));
        }
        let mut graph = json!({ "total_nodes": total_nodes, "total_edges": total_edges });
        graph["nodes"] = Value::Array(view_nodes);
        graph["edges"] = Value::Array(view_edges);
        Ok(graph)
    }

    fn graph_nodes(&self, namespace: &str, q: &str, raw: &str) -> Result<Vec<Node>> {
        // 只读取正文前缀，搜索则使用完整的规范化正文。保留尚未建图的有效记忆。
        // 限定浏览器可精确表示的正整数。实体用部分索引，避免扫描所有空间的 NULL memory_id。
        let active = self.typed_active_on("m", "NULL", false);
        let mut statement = self.db.prepare(&format!(
            "SELECT m.id, n.id, m.kind, substr(m.content, 1, 49), m.importance, m.reinforcement,
                    CASE WHEN ?2 = '' THEN 1 WHEN m.normalized = ?2 THEN 2 ELSE instr(m.normalized, ?2) > 0 END
             FROM memories m LEFT JOIN graph_nodes n ON n.memory_id = m.id AND n.namespace = m.namespace
             WHERE m.namespace = ?1 AND m.id BETWEEN 1 AND 9007199254740991 AND {active}
             UNION ALL
             SELECT -id, id, kind, label, 0, 0,
                CASE WHEN ?2='' THEN 1
                WHEN p.normalized_alias=?2 OR p.account=?3 THEN 2
                WHEN instr(p.normalized_alias,?2)>0 THEN 1
                WHEN node_key GLOB 'actor:*' AND
                (EXISTS(SELECT 1 FROM actors WHERE node_id=graph_nodes.id AND account=?3)
                OR EXISTS(SELECT 1 FROM actor_labels an JOIN graph_edges e ON e.id=an.edge_id AND e.source_id=an.node_id
                  JOIN memories m ON m.id=e.memory_id AND e.revision=m.revision AND m.namespace=?1
                  WHERE an.node_id=graph_nodes.id AND an.name=?2 AND {active}
                    AND e.relation='mentioned_in' AND e.origin='auto' AND e.weight>0 AND e.confidence>0
                    AND (e.expires_at IS NULL OR e.expires_at>unixepoch()))) THEN 2 ELSE 0 END
             FROM graph_nodes INDEXED BY graph_entities
             LEFT JOIN person_links p ON p.node_id=graph_nodes.id
             WHERE namespace = ?1 AND memory_id IS NULL AND id BETWEEN 1 AND 9007199254740991"
        ))?;
        let mut nodes = Vec::new();
        let mut rows = statement.query(params![namespace, q, raw])?;
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            let text = row.get_ref(3)?.as_str()?.trim();
            let mut hit = row.get(6)?;
            if id < 0 && !q.is_empty() {
                let label = normalized_content(text);
                hit = std::cmp::max(hit, u8::from(label.contains(q)) + u8::from(label == q));
            }
            let mut chars = text.chars();
            let mut label: String = chars.by_ref().take(48).collect();
            if chars.next().is_some() {
                label.push('…');
            }
            let importance = row.get::<_, f64>(4)?;
            let reinforcement = row.get::<_, f64>(5)?.max(0.0);
            nodes.push(Node {
                id,
                graph_id: row.get(1)?,
                person_id: None,
                kind: row.get(2)?,
                label,
                weight: 1.0 + importance * reinforcement.ln_1p(),
                hit,
                links: Vec::new(),
            });
        }
        // 固定局部移动和浮点累加的次序，不依赖 SQLite 的访问计划。
        nodes.sort_unstable_by_key(|n| n.id);
        Ok(nodes)
    }
}

fn merge_people(
    nodes: &mut [Node],
    edges: &mut Vec<Edge>,
    people: &HashMap<i64, (String, String)>,
    q: &str,
) {
    // 只有本空间有效边的端点才可贡献搜索命中或成为代表。节点按视图 ID 升序，
    // 逆序取第一个可用的人物，沿用最小的原始 graph_nodes.id。
    let mut redirect = vec![None; nodes.len()];
    for e in edges.iter() {
        redirect[e.from] = Some(e.from);
        redirect[e.to] = Some(e.to);
    }
    let mut representatives = HashMap::new();
    for (i, target) in redirect.iter_mut().enumerate().rev() {
        if target.is_none() || nodes[i].kind != "person" {
            continue;
        }
        let Some((person_id, name)) = people.get(&-nodes[i].id) else {
            continue;
        };
        let representative = *representatives.entry(person_id).or_insert(i);
        if representative != i {
            *target = Some(representative);
            nodes[representative].hit = nodes[representative].hit.max(nodes[i].hit);
            continue;
        }
        let node = &mut nodes[i];
        node.person_id = Some(person_id.clone());
        node.label.clone_from(name);
        if !q.is_empty() {
            let label = normalized_content(name);
            node.hit = node
                .hit
                .max(u8::from(label.contains(q)) + u8::from(label == q));
        }
    }
    edges.retain_mut(|e| {
        e.from = redirect[e.from].unwrap();
        e.to = redirect[e.to].unwrap();
        e.from != e.to
    });
}

fn read_edges(db: &Connection, namespace: &str, nodes: &[Node]) -> Result<Vec<Edge>> {
    let mut memories = HashMap::new();
    let mut graph = HashMap::new();
    for (i, n) in nodes.iter().enumerate() {
        if n.id > 0 {
            memories.insert(n.id, i);
        }
        if let Some(id) = n.graph_id {
            graph.insert(id, i);
        }
    }
    // 两路均从当前空间的记忆出发，走 (memory_id) / (from_id, to_id) 索引。
    // 无 IN 变量列表、排序或临时表。manual 单独建立时数据库中的阅读权重为 0。
    let mut statement = db.prepare(
        "SELECT e.source_id, e.target_id, e.relation, e.origin, e.memory_id, e.weight,
                CASE WHEN t.confirmed=1 AND e.relation='mentioned_in' THEN 1.0 ELSE e.confidence END,
                CASE WHEN e.origin='vector' THEN 'vector'
                     WHEN t.confirmed=1 AND e.relation='mentioned_in' THEN 'confirmed'
                     WHEN e.origin='livingmemory' THEN 'imported'
                     WHEN e.method='legacy' AND EXISTS(SELECT 1 FROM actors WHERE node_id=e.source_id) THEN 'actor'
                     ELSE e.method END
         FROM memories m JOIN graph_edges e ON e.memory_id = m.id AND e.revision = m.revision
         LEFT JOIN person_tokens t ON t.node_id=e.source_id
         WHERE m.namespace = ?1 AND e.weight > 0 AND e.confidence > 0
           AND (e.expires_at IS NULL OR e.expires_at > unixepoch())
         UNION ALL
         SELECT r.from_id, r.to_id, CASE WHEN r.manual THEN 'manual' ELSE 'read' END,
                 NULL, r.from_id, CASE WHEN r.manual THEN max(r.weight, 1.0) ELSE r.weight END, 1.0,
                 CASE WHEN r.manual THEN 'manual' ELSE 'read' END
         FROM memories m JOIN memory_relations r ON r.from_id = m.id WHERE m.namespace = ?1",
    )?;
    let mut rows = statement.query([namespace])?;
    let mut edges = Vec::new();
    while let Some(row) = rows.next()? {
        let origin: Option<String> = row.get(3)?;
        let indices = if origin.is_some() { &graph } else { &memories };
        let (Some(&from), Some(&to)) = (
            indices.get(&row.get::<_, i64>(0)?),
            indices.get(&row.get::<_, i64>(1)?),
        ) else {
            continue;
        };
        let memory_id = row.get(4)?;
        // 实体之间的边也必须有一条当前空间里仍然有效的证据。
        if from == to || !memories.contains_key(&memory_id) {
            continue;
        }
        let relation: String = row.get(2)?;
        let edge = Edge {
            from,
            to,
            origin: origin.unwrap_or_else(|| relation.clone()),
            method: row.get(7)?,
            relation,
            memory_id,
            evidence_ids: Vec::new(),
            weight: row.get(5)?,
            confidence: row.get(6)?,
        };
        if edge.strength().is_finite() && edge.strength() > 0.0 {
            edges.push(edge);
        }
    }
    Ok(edges)
}

/// 多层 Louvain 分群。合并社区时保留内部边对度数的贡献，只需重建跨社区的邻接表。
fn communities(nodes: &mut [Node]) -> Vec<usize> {
    // 高频人物的共现边容易把独立话题拉到一起。对两端对称降权，保留原边供展示与检索。
    let scale: Vec<f64> = nodes
        .iter()
        .map(|n| {
            if n.kind == "person" && n.links.len() > 8 {
                (8.0 / n.links.len() as f64).sqrt()
            } else {
                1.0
            }
        })
        .collect();
    let mut links = Vec::with_capacity(nodes.len());
    let mut degree = Vec::with_capacity(nodes.len());
    for (i, node) in nodes.iter_mut().enumerate() {
        let weighted: Vec<_> = node
            .links
            .iter()
            .map(|&(j, w)| (j, w * scale[i] * scale[j]))
            .collect();
        let d: f64 = weighted.iter().map(|p| p.1).sum();
        links.push(weighted);
        degree.push(d);
        node.weight += d.ln_1p();
        node.links
            .sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    }
    let total: f64 = degree.iter().sum();
    let mut groups: Vec<_> = (0..nodes.len()).collect();
    for _ in 0..5 {
        let partition = local_move(&links, &degree, total);
        if partition.iter().enumerate().all(|(i, &g)| i == g) {
            break;
        }
        for g in &mut groups {
            *g = partition[*g];
        }
        let mut merged = vec![Vec::new(); nodes.len()];
        let mut volume = vec![0.0; nodes.len()];
        for (i, adjacent) in links.iter().enumerate() {
            let g = partition[i];
            volume[g] += degree[i];
            for &(j, w) in adjacent {
                if g != partition[j] {
                    merged[g].push((partition[j], w));
                }
            }
        }
        links = merged;
        degree = volume;
    }
    groups
}

/// 移出当前节点，按 k(i,C) - k(i) * volume(C) / 2m 比较相邻社区，严格提升才移动。
fn local_move(links: &[Vec<(usize, f64)>], degree: &[f64], total: f64) -> Vec<usize> {
    let mut volume = degree.to_vec();
    let mut group: Vec<_> = (0..links.len()).collect();
    let mut weights = vec![0.0; links.len()];
    let mut neighbors = Vec::new();
    for _ in 0..16 {
        let mut moved = false;
        for (i, adjacent) in links.iter().enumerate() {
            if adjacent.is_empty() || degree[i] == 0.0 {
                continue;
            }
            let old = group[i];
            volume[old] -= degree[i];
            for &(j, w) in adjacent {
                let c = group[j];
                if weights[c] == 0.0 {
                    neighbors.push(c);
                }
                weights[c] += w;
            }
            let mut best = old;
            let gain = |c: usize| weights[c] - (degree[i] / total) * volume[c];
            for &c in &neighbors {
                if gain(c) > gain(best) + 1e-12 * degree[i] {
                    best = c;
                }
            }
            for c in neighbors.drain(..) {
                weights[c] = 0.0;
            }
            group[i] = best;
            volume[best] += degree[i];
            moved |= best != old;
        }
        if !moved {
            break;
        }
    }
    group
}

fn sample(
    nodes: &[Node],
    groups: &[usize],
    kind: Option<&str>,
    search: bool,
    limit: usize,
) -> Vec<usize> {
    let matches = |n: &Node| n.hit > 0 && kind.is_none_or(|k| n.kind == k);
    let mut ranked: Vec<_> = (0..nodes.len())
        .filter(|&i| {
            let n = &nodes[i];
            matches(n) && (n.id > 0 || !n.links.is_empty())
        })
        .collect();
    ranked.sort_unstable_by(|&i, &j| {
        let (a, b) = (&nodes[i], &nodes[j]);
        b.hit
            .cmp(&a.hit)
            .then_with(|| a.links.is_empty().cmp(&b.links.is_empty()))
            .then_with(|| b.weight.total_cmp(&a.weight))
            .then_with(|| b.id.cmp(&a.id))
    });

    // 总览先为若干代表社区各留一个中心和最强邻居，其余预算优先沿边扩展。
    // 有筛选时尽量覆盖不同命中项，只有命中的节点能展开，避免超出一跳。
    let filtered = search || kind.is_some();
    let mut seeds = Vec::new();
    let mut represented = vec![false; nodes.len()];
    for &i in &ranked {
        if !filtered && represented[groups[i]] {
            continue;
        }
        if let Some(&(j, _)) = nodes[i].links.first() {
            represented[groups[i]] = true;
            seeds.extend([i, j]);
        } else if nodes[i].hit == 2 {
            seeds.push(i);
        } else {
            break;
        }
        if seeds.len() + 2 > limit || (!filtered && seeds.len() >= 2 * limit.isqrt()) {
            break;
        }
    }
    let mut selected = Vec::new();
    let mut seen = vec![false; nodes.len()];
    let mut seeds = seeds.into_iter();
    let mut remaining = ranked.into_iter();
    let mut frontier = VecDeque::<std::slice::Iter<'_, (usize, f64)>>::new();
    while selected.len() < limit {
        // 每轮每个中心只补一个最强的未选邻居，避免单个高频人物占满视图。
        let next = seeds
            .next()
            .or_else(|| {
                while let Some(mut links) = frontier.pop_front() {
                    if let Some(&(j, _)) = links.find(|(j, _)| !seen[*j]) {
                        frontier.push_back(links);
                        return Some(j);
                    }
                }
                None
            })
            .or_else(|| remaining.next());
        let Some(i) = next else { break };
        if !seen[i] {
            seen[i] = true;
            selected.push(i);
            if matches(&nodes[i]) {
                frontier.push_back(nodes[i].links.iter());
            }
        }
    }
    selected
}

/// 密集子图先保留最大生成森林，再用最强的剩余边补足预算，避免截断桥接边。
fn limit_edges(mut edges: Vec<Edge>, count: usize, limit: usize) -> Vec<Edge> {
    fn root(parent: &mut [usize], mut i: usize) -> usize {
        while parent[i] != i {
            parent[i] = parent[parent[i]];
            i = parent[i];
        }
        i
    }
    edges.sort_unstable_by(|a, b| {
        b.strength()
            .total_cmp(&a.strength())
            .then_with(|| a.key().cmp(&b.key()))
    });
    if edges.len() <= limit {
        return edges;
    }
    let mut parent: Vec<_> = (0..count).collect();
    let mut tree = Vec::new();
    let mut rest = Vec::new();
    for e in edges {
        let a = root(&mut parent, e.from);
        let b = root(&mut parent, e.to);
        if a != b {
            parent[a] = b;
            tree.push(e);
        } else if rest.len() < limit {
            rest.push(e);
        }
    }
    tree.extend(rest.into_iter().take(limit - tree.len()));
    tree
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn graph_search_uses_whole_text_and_expands_only_the_matched_center() -> Result<()> {
        let store = Store::open(Path::new(":memory:"), "main".into())?;
        // 实体与正文的原始行号有意相同，确保视图中的 ID 始终互异。
        store.db.execute("INSERT INTO graph_nodes(namespace,kind,node_key,label) VALUES ('main','person','p','Ａlpha')", [])?;
        let first = store
            .write(&format!("{}PAY%_LOAD", "记".repeat(70)), "fact", 0.5)?
            .id;
        let second = store.write("乙", "summary", 0.5)?.id;
        let third = store.write("丙", "message", 0.5)?.id;
        store.db.execute(
            "INSERT INTO graph_edges(source_id,target_id,relation,origin,memory_id,revision,weight,confidence)
             SELECT p.id, n.id, 'mentioned_in', 'livingmemory', n.memory_id, 1,
                    CASE n.memory_id WHEN ?1 THEN 3 ELSE 1 END, 0.9
             FROM graph_nodes p, graph_nodes n WHERE p.node_key='p' AND n.memory_id IN (?1,?2)",
            params![first, second],
        )?;
        assert!(store.set_related(first, third, true)?);
        assert!(store.record_read(second, "s")?);
        assert!(store.record_read(third, "s")?);

        let people = store.graph_view("ALp", Some("person"), 2)?;
        assert_eq!(people["total_nodes"], 4);
        assert_eq!(people["total_edges"], 4);
        assert_eq!(people["nodes"][0]["id"], -1);
        assert!(people["nodes"][0]["memory_id"].is_null());
        assert_eq!(people["nodes"][1]["id"], first);
        assert_eq!(people["nodes"][1]["degree"], 1);
        assert_eq!(people["edges"][0]["memory_id"], first);
        let facts = store.graph_view("%_load", Some("fact"), 20)?;
        assert_eq!(facts["nodes"].as_array().unwrap().len(), 3);
        assert_eq!(facts["nodes"][0]["label"], format!("{}…", "记".repeat(48)));
        assert_eq!(facts["edges"][1]["origin"], "manual");
        assert_eq!(facts["edges"][1]["weight"], 1.0);
        let all = store.graph_view("", Some(""), 2000)?;
        assert!(
            all["edges"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["relation"] == "read" && e["memory_id"] == second)
        );
        assert_eq!(store.graph_view("%lo", None, 10)?["nodes"], json!([]));
        assert!(store.graph_view("", None, 0).is_err());
        assert!(store.graph_view("", None, 2001).is_err());
        Ok(())
    }

    #[test]
    fn graph_uses_the_strongest_current_evidence_and_hides_orphans() -> Result<()> {
        let mut store = Store::open(Path::new(":memory:"), "main".into())?;
        for i in 1..=7 {
            store.write(&format!("正文{i}"), "fact", 0.5)?;
        }
        store.namespace = "other".into();
        let hidden = store.write("其他空间", "fact", 0.5)?.id;
        store.namespace = "main".into();
        store.db.execute(
            "INSERT INTO memory_relations(from_id,to_id,manual) VALUES (1,?1,1),(1,5,1)",
            [hidden],
        )?;
        store.db.execute_batch(
            "INSERT INTO graph_nodes(namespace,kind,node_key,label)
                 VALUES ('main','person','p','甲'),('main','person','q','乙'),('main','topic','r','孤儿');
             INSERT INTO graph_edges(source_id,target_id,relation,origin,memory_id,revision,weight,confidence)
             SELECT p.id, q.id, 'co_occurs_with', 'livingmemory', m.id, m.revision, m.id, 1
             FROM graph_nodes p, graph_nodes q, memories m
             WHERE p.node_key='p' AND q.node_key='q' AND m.namespace='main';
             UPDATE graph_edges SET revision=0 WHERE memory_id=3;
             UPDATE graph_edges SET expires_at=unixepoch()-1 WHERE memory_id=4;
             UPDATE memories SET valid_until='2000-01-01' WHERE id=5;
             UPDATE memories SET valid_from='2999-01-01' WHERE id=6;
             UPDATE memories SET superseded_at='2000-01-01' WHERE id=7;",
        )?;
        let graph = store.graph_view("", None, 20)?;
        assert_eq!(graph["total_nodes"], 6);
        assert_eq!(graph["total_edges"], 1);
        assert_eq!(graph["edges"][0]["memory_id"], 2);
        assert_eq!(graph["nodes"][0]["kind"], "person");
        assert_ne!(
            graph["nodes"][0]["community"],
            graph["nodes"][2]["community"]
        );
        assert_eq!(store.graph_view("孤儿", None, 10)?["nodes"], json!([]));
        store
            .db
            .execute("UPDATE graph_edges SET expires_at=unixepoch()", [])?;
        let isolated = store.graph_view("", None, 20)?;
        assert_eq!(isolated["total_nodes"], 4);
        assert_eq!(isolated["edges"], json!([]));
        Ok(())
    }

    #[test]
    fn graph_merges_only_active_local_people_by_identity() -> Result<()> {
        let store = Store::open(Path::new(":memory:"), "main".into())?;
        store.write("第一份证据", "fact", 0.5)?;
        store.write("第二份证据", "fact", 0.5)?;
        store.db.execute_batch(
            "INSERT INTO graph_nodes(id,namespace,kind,node_key,label) VALUES
             (10,'main','person','old','过期名字'),(11,'main','person','one','原名'),
             (12,'main','person','two','旧称'),(13,'main','person','other','原名'),
             (14,'elsewhere','person','foreign','外部名字');
             INSERT INTO person_links SELECT id,'test',CASE id WHEN 13 THEN 'B2' ELSE 'A1' END,'同名','同名'
             FROM graph_nodes WHERE kind='person';
             INSERT INTO graph_edges(source_id,target_id,relation,origin,memory_id,revision,weight,confidence)
             VALUES (11,12,'co_occurs_with','auto',1,1,1,1),
                    (11,13,'co_occurs_with','auto',1,1,1,1),
                    (13,12,'co_occurs_with','livingmemory',2,1,2,1),
                    (10,13,'co_occurs_with','auto',2,1,1,1);
             UPDATE graph_edges SET expires_at=0 WHERE source_id=10;
             INSERT INTO graph_edges(source_id,target_id,relation,origin,memory_id,revision,weight,confidence)
             SELECT memory_id+10,id,'mentioned_in','auto',memory_id,1,1,1 FROM graph_nodes WHERE memory_id IN (1,2);",
        )?;
        let graph = store.graph_view("旧称", Some("person"), 20)?;
        assert_eq!(graph["total_nodes"], 4);
        assert_eq!(graph["total_edges"], 3);
        let person = &graph["nodes"][0];
        assert_eq!(person["id"], -11);
        assert!(person["person_id"].is_string());
        assert_eq!(person["degree"], 3);
        assert_eq!(graph["edges"][0]["from"], -13);
        assert_eq!(graph["edges"][0]["to"], -11);
        assert_eq!(graph["edges"][0]["memory_id"], 2);
        assert_eq!(graph["edges"][0]["evidence_ids"], json!([1, 2]));
        assert_eq!(store.graph_view("A1", None, 20)?, graph);
        let other = store.graph_view("B2", None, 20)?;
        assert_eq!(other["nodes"][0]["id"], -13);
        assert_ne!(other["nodes"][0]["person_id"], person["person_id"]);
        for query in ["过期名字", "外部名字"] {
            assert_eq!(store.graph_view(query, None, 20)?["nodes"], json!([]));
        }
        Ok(())
    }

    #[test]
    fn graph_keeps_actor_conversations_separate_for_one_person() -> Result<()> {
        use crate::store::{MemType, Validity, actors::Actor};

        let store = Store::open(Path::new(":memory:"), "main".into())?;
        let actor: Actor = serde_json::from_value(json!({
            "provider":"test", "account":"A1", "display_name":"原名"
        }))?;
        for room in ["room1", "room2"] {
            let ns = format!("\0engram:{}", json!(["main", "test", room, "bot", "A1"]));
            store.remember_with_context(
                &ns,
                "batch",
                room,
                &[],
                None,
                Validity::default(),
                MemType::Factual,
                Some(&actor),
            )?;
        }
        let main = store.admin_graph(None, "", None, 20)?;
        assert_eq!(main["nodes"], json!([]));
        let scopes = main["actor_scopes"].as_array().unwrap();
        assert_eq!(scopes.len(), 2);
        let mut people = Vec::new();
        for scope in scopes {
            let id = scope["id"].as_i64().unwrap();
            let graph = store.admin_graph(Some(id), "A1", Some("person"), 20)?;
            assert_eq!(graph["total_nodes"], 2);
            assert_eq!(graph["nodes"][0]["id"], -id);
            assert_eq!(graph["nodes"][1]["label"], scope["conversation"]);
            people.push(graph["nodes"][0]["person_id"].as_str().unwrap().to_owned());
        }
        assert_eq!(people[0], people[1]);
        Ok(())
    }

    #[test]
    fn graph_separates_weighted_communities_and_samples_both_sides() -> Result<()> {
        let store = Store::open(Path::new(":memory:"), "main".into())?;
        for i in 1..=6 {
            store.write(&i.to_string(), "fact", 0.5)?;
        }
        // 同一连通分量中两组三角形，之间仅有弱关联。
        store.db.execute_batch(
            "INSERT INTO memory_relations(from_id,to_id,weight) VALUES
             (1,2,2),(2,3,2),(3,1,2),(4,5,1),(5,6,1),(6,4,1),(3,4,0.1);",
        )?;
        let graph = store.graph_view("", None, 4)?;
        assert_eq!(graph, store.graph_view("", None, 4)?);
        let nodes = graph["nodes"].as_array().unwrap();
        assert_eq!(nodes.len(), 4);
        assert_eq!(nodes[0]["community"], nodes[1]["community"]);
        assert_eq!(nodes[2]["community"], nodes[3]["community"]);
        assert_ne!(nodes[0]["community"], nodes[2]["community"]);
        assert_eq!(graph["edges"].as_array().unwrap().len(), 3);
        Ok(())
    }

    #[test]
    fn graph_budgets_dense_edges_without_dropping_a_weak_bridge() -> Result<()> {
        let store = Store::open(Path::new(":memory:"), "main".into())?;
        store.db.execute_batch(
            "WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<318)
             INSERT INTO memories(id,namespace,kind,content,normalized,terms,importance)
             SELECT i,'main','fact',i,i,'',0.5 FROM ids;
             INSERT INTO memory_relations(from_id,to_id,weight)
             SELECT a.id,b.id,1 FROM memories a, memories b WHERE a.id<b.id AND b.id<318;
             INSERT INTO memory_relations(from_id,to_id,weight) VALUES (317,318,0.1);",
        )?;
        let graph = store.graph_view("", None, 318)?;
        assert_eq!(graph["total_edges"], 50_087);
        assert_eq!(graph["edges"].as_array().unwrap().len(), 318 * 4);
        let nodes = graph["nodes"].as_array().unwrap();
        assert_eq!(nodes.len(), 318);
        assert!(nodes.iter().any(|n| n["id"] == 318 && n["degree"] == 1));
        Ok(())
    }
}
