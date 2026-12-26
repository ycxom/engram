//! 记忆星云图。选择覆盖最多节点的同一向量空间投影，缺少向量时按 id 稳定布局。

use std::collections::HashMap;

use anyhow::{Result, ensure};
use rusqlite::{OptionalExtension, params};

use super::{NebulaEdge, NebulaGraph, NebulaNode, Store};
use crate::embedding::decode_vector;

const NODE_LIMIT: usize = 4_000;
const EDGE_LIMIT: usize = 6_000;
const POWER_ITERATIONS: usize = 32;
/// 投影点落在半径 0.85 以内，外圈留给没有向量的记忆。
const PROJECTION_RADIUS: f64 = 0.85;

impl Store {
    /// 与详情一样仅展示当前命名空间。优先保留重要度与强化次数高的记忆。
    pub fn nebula_graph(&self, kind: Option<&str>, limit: usize) -> Result<NebulaGraph> {
        ensure!((1..=NODE_LIMIT).contains(&limit), "limit must be 1–4000");
        // 保证节点、边和投影向量来自同一版记忆。
        let _snapshot = self.db.unchecked_transaction()?;
        let mut statement = self.db.prepare(
            "SELECT id, kind, content, importance * (1 + reinforcement) AS weight, mem_type, created_at
             FROM memories WHERE namespace = ?1 AND (?2 IS NULL OR kind = ?2)
             ORDER BY weight DESC, id DESC LIMIT ?3",
        )?;
        let mut nodes = statement
            .query_map(params![self.namespace, kind, limit as i64], |row| {
                Ok(NebulaNode {
                    id: row.get(0)?,
                    kind: row.get(1)?,
                    label: memory_label(row.get_ref(2)?.as_str()?),
                    x: 0.0,
                    y: 0.0,
                    weight: row.get(3)?,
                    degree: 0,
                    mem_type: row.get(4)?,
                    created_at: row.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut kinds: Vec<_> = nodes.iter().map(|node| node.kind.clone()).collect();
        kinds.sort_unstable();
        kinds.dedup();
        let mut edges = Vec::new();
        let mut model = String::new();
        if !nodes.is_empty() {
            let indices: HashMap<_, _> = nodes
                .iter()
                .enumerate()
                .map(|(i, node)| (node.id, i))
                .collect();
            // JSON 数组只占一个绑定参数，两个端点都筛选后再做全局排序和截断。
            let ids = serde_json::to_string(&nodes.iter().map(|node| node.id).collect::<Vec<_>>())?;
            let mut statement = self.db.prepare(
                "WITH selected AS (SELECT value FROM json_each(?1))
                 SELECT from_id, to_id, weight, manual FROM memory_relations
                 WHERE from_id IN selected AND to_id IN selected
                 ORDER BY manual DESC, weight DESC, from_id, to_id LIMIT ?2",
            )?;
            let mut rows = statement.query(params![ids, EDGE_LIMIT as i64])?;
            while let Some(row) = rows.next()? {
                let edge = NebulaEdge {
                    from: row.get(0)?,
                    to: row.get(1)?,
                    weight: row.get(2)?,
                    manual: row.get(3)?,
                };
                nodes[indices[&edge.from]].degree += 1;
                nodes[indices[&edge.to]].degree += 1;
                edges.push(edge);
            }
            let projected = self.nebula_projection(&ids, nodes.len(), &mut model)?;
            for node in &mut nodes {
                (node.x, node.y) = projected
                    .get(&node.id)
                    .copied()
                    .unwrap_or_else(|| hash_position(node.id, !projected.is_empty()));
            }
        }
        Ok(NebulaGraph {
            namespaces: i64::from(!nodes.is_empty()),
            nodes,
            edges,
            model,
            kinds,
        })
    }

    fn nebula_projection(
        &self,
        ids: &str,
        count: usize,
        model: &mut String,
    ) -> Result<HashMap<i64, (f64, f64)>> {
        let settings = &self.settings.vector;
        if count < 2 {
            return Ok(HashMap::new());
        }
        // 更换嵌入模型后历史向量仍可单独用于可视化。同等覆盖率优先当前模型。
        let space = self.db.query_row(
            "SELECT model, dimensions FROM memory_vectors WHERE memory_id IN (SELECT value FROM json_each(?1))
             AND dimensions > 0 AND length(vector) = 4 * dimensions AND model <> ''
             AND (model <> ?2 OR ?3 IS NULL OR dimensions = ?3)
             GROUP BY model, dimensions ORDER BY count(*) DESC, model = ?2 DESC, model, dimensions LIMIT 1",
            params![ids, settings.model, settings.dimensions.map(i64::try_from).transpose()?],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        ).optional()?;
        let Some((selected, dim)) = space else {
            return Ok(HashMap::new());
        };
        // 按节点顺序逐个命中 (memory_id, model) 主键，避免排序向量 BLOB。
        let mut statement = self.db.prepare(
            "SELECT memory_id, vector FROM json_each(?1) AS selected
             CROSS JOIN memory_vectors AS v WHERE v.memory_id = selected.value AND v.model = ?2 AND dimensions = ?3 AND length(vector) = 4 * dimensions",
        )?;
        let mut rows = statement.query(params![ids, selected, dim])?;
        let mut items = Vec::with_capacity(count);
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            let blob = row.get_ref(1)?.as_blob()?;
            let mut vector: Vec<_> = decode_vector(blob).into_iter().map(f64::from).collect();
            if normalize(&mut vector) {
                items.push((id, vector));
            }
        }
        // 同一模型也可能切换输出维度。仅当同维有效向量覆盖至少一半节点时投影。
        let n = items.len();
        if n < 2 || n * 2 < count {
            return Ok(HashMap::new());
        }
        items.sort_unstable_by_key(|&(id, _)| id);
        let points = project(items);
        if !points.is_empty() {
            *model = selected;
        }
        Ok(points)
    }
}

/// 输入为按 id 排序的同维单位向量，固定累加顺序以保证重复查询结果稳定。
fn project(mut items: Vec<(i64, Vec<f64>)>) -> HashMap<i64, (f64, f64)> {
    let mut mean = vec![0.0; items[0].1.len()];
    for (_, vector) in &items {
        for (sum, value) in mean.iter_mut().zip(vector) {
            *sum += value;
        }
    }
    for value in &mut mean {
        *value /= items.len() as f64;
    }
    for (_, vector) in &mut items {
        for (value, center) in vector.iter_mut().zip(&mean) {
            *value -= center;
        }
    }
    let first = dominant_axis(&items, &[]);
    let second = dominant_axis(&items, &first);
    let mut points = HashMap::with_capacity(items.len());
    let mut scale = 0.0_f64;
    for (id, vector) in items {
        let (x, y) = (dot(&vector, &first), dot(&vector, &second));
        scale = scale.max(x.hypot(y));
        points.insert(id, (x, y));
    }
    if scale <= 1e-12 {
        return HashMap::new();
    }
    for (x, y) in points.values_mut() {
        *x *= PROJECTION_RADIUS / scale;
        *y *= PROJECTION_RADIUS / scale;
    }
    points
}

/// 不构造协方差矩阵，直接对中心化数据反复计算 Xᵀ(Xv)。
fn dominant_axis(items: &[(i64, Vec<f64>)], exclude: &[f64]) -> Vec<f64> {
    let dim = items[0].1.len();
    // 两个方向使用不同初值，避免第一轴收敛到初值时第二轴消失。
    let mut axis: Vec<f64> = (0..dim)
        .map(|index| splitmix((index + exclude.len()) as u64) - 0.5)
        .collect();
    orthogonalize(&mut axis, exclude);
    normalize(&mut axis);
    let mut next = vec![0.0; dim];
    for _ in 0..POWER_ITERATIONS {
        next.fill(0.0);
        for (_, vector) in items {
            let projection = dot(vector, &axis);
            for (sum, value) in next.iter_mut().zip(vector) {
                *sum += value * projection;
            }
        }
        orthogonalize(&mut next, exclude);
        // 秩不足时不要把正交化的舍入残差放大成虚假的第二轴。
        if !normalize(&mut next) {
            return vec![0.0; dim];
        }
        let converged = dot(&next, &axis).abs() > 1.0 - 1e-9;
        std::mem::swap(&mut axis, &mut next);
        if converged {
            break;
        }
    }
    axis
}

fn dot(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

fn orthogonalize(vector: &mut [f64], against: &[f64]) {
    if !against.is_empty() {
        let projection = dot(vector, against);
        for (value, base) in vector.iter_mut().zip(against) {
            *value -= projection * base;
        }
    }
}

fn normalize(vector: &mut [f64]) -> bool {
    let norm = dot(vector, vector).sqrt();
    if !norm.is_finite() || norm <= 1e-12 {
        return false;
    }
    for value in vector {
        *value /= norm;
    }
    true
}

fn hash_position(id: i64, outer_ring: bool) -> (f64, f64) {
    let angle = splitmix(id as u64) * std::f64::consts::TAU;
    let second = splitmix((id as u64).wrapping_mul(31).wrapping_add(7));
    let radius = if outer_ring {
        PROJECTION_RADIUS + (1.0 - PROJECTION_RADIUS) * second
    } else {
        second.sqrt()
    };
    (radius * angle.cos(), radius * angle.sin())
}

/// splitmix64：把整数散列成 [0, 1) 上的均匀小数。
fn splitmix(seed: u64) -> f64 {
    let mut z = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^= z >> 31;
    (z >> 11) as f64 / (1u64 << 53) as f64
}

fn memory_label(content: &str) -> String {
    let mut chars = content.lines().next().unwrap_or_default().trim().chars();
    let mut label: String = chars.by_ref().take(24).collect();
    if chars.next().is_some() {
        label.push('…');
    }
    label
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::embedding::encode_vector;
    use std::path::Path;

    #[test]
    fn graph_matches_detail_and_counts_only_visible_edges() -> Result<()> {
        let mut store = Store::open(Path::new(":memory:"), "main".into())?;
        let a = store.write("甲\n第二行", "fact", 0.9)?.id;
        let b = store.write("乙", "summary", 0.7)?.id;
        store.namespace = "\0astrbot:[\"main\",\"adapter\",\"room\",\"persona\"]".into();
        let hidden = store.write("丙", "fact", 1.0)?.id;
        store.namespace = "main".into();
        store.db.execute("INSERT INTO memory_relations(from_id, to_id, weight, manual) VALUES (?1, ?2, 0, 1), (?1, ?3, 1, 0), (?2, ?1, 2, 0)", params![a, b, hidden])?;
        let graph = store.nebula_graph(None, 10)?;
        assert_eq!(graph.namespaces, 1);
        assert_eq!(graph.kinds, ["fact", "summary"]);
        assert_eq!(graph.nodes.len(), 2);
        assert_eq!(graph.nodes[0].label, "甲");
        assert_eq!(graph.edges.len(), 2);
        assert!(graph.edges[0].manual);
        for node in graph.nodes {
            assert!(store.get(node.id)?.is_some());
            assert_eq!(node.degree, 2);
            assert_eq!((node.x, node.y), hash_position(node.id, false));
        }
        let filtered = store.nebula_graph(Some("fact"), 10)?;
        assert_eq!(filtered.nodes.len(), 1);
        assert_eq!(filtered.nodes[0].degree, 0);
        assert!(filtered.edges.is_empty());
        assert_eq!(store.nebula_graph(None, 1)?.kinds, ["fact"]);
        assert_eq!(store.nebula_graph(Some("message"), 1)?.namespaces, 0);
        assert!(store.nebula_graph(None, 0).is_err());
        assert!(store.nebula_graph(None, NODE_LIMIT + 1).is_err());
        Ok(())
    }

    #[test]
    fn projection_uses_only_compatible_vectors_and_propagates_sql_errors() -> Result<()> {
        let mut store = Store::open(Path::new(":memory:"), "main".into())?;
        store.settings.vector.model = "new".into();
        for (i, v) in [
            vec![1., 0.],
            vec![0., 1.],
            vec![-1., 0.],
            vec![f32::NAN, 1.],
            vec![0.; 2],
            vec![1.; 3],
        ]
        .iter()
        .enumerate()
        {
            let id = store.write(&format!("point {i}"), "fact", 0.5)?.id;
            store.db.execute(
                "INSERT INTO memory_vectors VALUES (?1, 'new', ?2, ?3, 1), (?1, 'old', 2, ?4, 1)",
                params![
                    id,
                    v.len() as i64,
                    encode_vector(v),
                    encode_vector(&[1., 0.])
                ],
            )?;
        }
        store.db.execute(
            "DELETE FROM memory_vectors WHERE model='old' AND memory_id=6",
            [],
        )?;
        let graph = store.nebula_graph(None, 10)?;
        assert_eq!(graph.model, "new");
        assert_eq!(
            serde_json::to_string(&graph)?,
            serde_json::to_string(&store.nebula_graph(None, 10)?)?
        );
        for node in graph.nodes {
            let radius = node.x.hypot(node.y);
            assert!(radius <= 1.0);
            if node.id <= 3 {
                assert!(radius <= PROJECTION_RADIUS + 1e-12);
            } else {
                assert_eq!((node.x, node.y), hash_position(node.id, true));
            }
        }
        store.settings.vector.model = "old".into();
        assert!(store.nebula_graph(None, 10)?.model.is_empty());
        store.settings.vector.model = "unindexed".into();
        assert_eq!(store.nebula_graph(None, 10)?.model, "new");
        store.settings.vector.model = "new".into();
        store.db.execute(
            "UPDATE memory_vectors SET dimensions = 3 WHERE memory_id = 1",
            [],
        )?;
        assert!(store.nebula_graph(None, 10)?.model.is_empty());
        store.db.execute("DROP TABLE memory_vectors", [])?;
        assert!(store.nebula_graph(None, 10).is_err());
        Ok(())
    }
}
