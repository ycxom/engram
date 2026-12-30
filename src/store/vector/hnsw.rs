//! 确定性 HNSW。图只持有向量序号，向量、来源选择和最终精排由调用者负责。

use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashSet};

const M: usize = 16;
const EF_CONSTRUCTION: usize = 96;
const EMPTY: u32 = u32::MAX;
// 更改层高算法、度数或布局时递增版本。
const MAGIC: &[u8; 4] = b"HW01";

// SplitMix64，每升一层概率 1/M。层高和入口可重建，不信任磁盘传来的层数或偏移。
fn height(id: u32) -> usize {
    let mut x = u64::from(id) + 0x9e37_79b9_7f4a_7c15;
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    ((x ^ (x >> 31)).trailing_zeros() / M.ilog2()) as usize
}

// 底层邻接表连续存储，只有晋升的少数节点需要额外分配。
struct Node {
    base: [u32; 2 * M],
    upper: Box<[[u32; M]]>,
}

impl Node {
    fn row(&self, level: usize) -> &[u32] {
        if level == 0 {
            &self.base
        } else {
            &self.upper[level - 1]
        }
    }

    fn row_mut(&mut self, level: usize) -> &mut [u32] {
        if level == 0 {
            &mut self.base
        } else {
            &mut self.upper[level - 1]
        }
    }
}

#[derive(Clone, Copy)]
struct Hit {
    score: f32,
    id: u32,
}

impl Ord for Hit {
    fn cmp(&self, other: &Self) -> Ordering {
        self.score
            .total_cmp(&other.score)
            .then_with(|| other.id.cmp(&self.id))
    }
}
impl PartialOrd for Hit {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl PartialEq for Hit {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for Hit {}

#[derive(Default)]
pub(super) struct Hnsw {
    nodes: Vec<Node>,
    entry: u32,
    upper_rows: usize,
}

impl Hnsw {
    fn push(&mut self, id: u32) {
        let levels = height(id);
        if levels > height(self.entry) {
            self.entry = id;
        }
        self.upper_rows += levels;
        self.nodes.push(Node {
            base: [EMPTY; 2 * M],
            upper: vec![[EMPTY; M]; levels].into_boxed_slice(),
        });
    }

    pub(super) fn build(count: usize, score: impl Fn(usize, usize) -> f32) -> Self {
        let Ok(n) = u32::try_from(count) else {
            return Self::default();
        };
        let mut graph = Self {
            nodes: Vec::with_capacity(count),
            ..Self::default()
        };
        let mut seen = vec![0usize; count];
        let mut generation = 0;
        let mut pool = Vec::with_capacity(2 * M + 1);
        for id in 0..n {
            let at = |j: usize| score(id as usize, j);
            let top = height(id).min(height(graph.entry));
            if id == 0 {
                graph.push(id);
                continue;
            }
            let mut start = graph.descend(top, &at);
            graph.push(id);
            for level in (0..=top).rev() {
                generation += 1;
                let candidates = graph.layer(start, level, EF_CONSTRUCTION, &at, |j| {
                    std::mem::replace(&mut seen[j as usize], generation) != generation
                });
                start = candidates[0];
                let chosen = select(&candidates, M, &score);
                graph.nodes[id as usize].row_mut(level)[..M].copy_from_slice(&chosen[..M]);
                for other in chosen.into_iter().take_while(|&j| j != EMPTY) {
                    let row = graph.nodes[other as usize].row_mut(level);
                    if let Some(slot) = row.iter_mut().find(|j| **j == EMPTY) {
                        *slot = id;
                    } else {
                        // 满表时对旧邻居和新反向边一起做多样性剪枝。
                        pool.clear();
                        pool.extend(row.iter().copied().chain([id]).map(|j| Hit {
                            score: score(other as usize, j as usize),
                            id: j,
                        }));
                        pool.sort_unstable_by(|a, b| b.cmp(a));
                        let keep = select(&pool, row.len(), &score);
                        row.copy_from_slice(&keep[..row.len()]);
                    }
                }
            }
        }
        // 大量重复向量会导致新节点的反向边全部被剪掉。在底层度数上限内
        // 保留一个按序号前进的环，从任一入口都可收集到 min(ef, n) 个结果。
        if n > 1 {
            for id in 0..n {
                let row = &mut graph.nodes[id as usize].base;
                let next = (id + 1) % n;
                if !row.contains(&next) {
                    let slot = row
                        .iter()
                        .position(|&j| j == EMPTY)
                        .unwrap_or(row.len() - 1);
                    row[slot] = next;
                }
            }
        }
        graph
    }

    pub(super) fn search(&self, ef: usize, score: impl Fn(usize) -> f32) -> Vec<usize> {
        let ef = ef.min(self.nodes.len());
        if ef == 0 {
            return Vec::new();
        }
        let mut seen = HashSet::with_capacity(ef);
        self.layer(self.descend(0, &score), 0, ef, &score, |j| seen.insert(j))
            .into_iter()
            .map(|h| h.id as usize)
            .collect()
    }

    fn neighbors(&self, id: u32, level: usize) -> impl Iterator<Item = u32> + '_ {
        self.nodes[id as usize]
            .row(level)
            .iter()
            .copied()
            .take_while(|&j| j != EMPTY)
    }

    fn descend(&self, stop: usize, score: &impl Fn(usize) -> f32) -> Hit {
        let mut best = Hit {
            id: self.entry,
            score: score(self.entry as usize),
        };
        for level in (stop + 1..=height(self.entry)).rev() {
            // 只接受严格改进，等分环路按序号收敛。
            for _ in 0..self.nodes.len() {
                let from = best.id;
                for id in self.neighbors(from, level) {
                    best = best.max(Hit {
                        score: score(id as usize),
                        id,
                    });
                }
                if from == best.id {
                    break;
                }
            }
        }
        best
    }

    // 两个堆分别给出尚未扩展的最优节点、当前结果中最差的节点。
    fn layer(
        &self,
        start: Hit,
        level: usize,
        ef: usize,
        score: &impl Fn(usize) -> f32,
        mut visit: impl FnMut(u32) -> bool,
    ) -> Vec<Hit> {
        let mut frontier = BinaryHeap::from([start]);
        let mut best = BinaryHeap::from([Reverse(start)]);
        visit(start.id);
        while let Some(hit) = frontier.pop() {
            if best.len() == ef && hit < best.peek().unwrap().0 {
                break;
            }
            for id in self.neighbors(hit.id, level) {
                if !visit(id) {
                    continue;
                }
                let next = Hit {
                    score: score(id as usize),
                    id,
                };
                if best.len() < ef || next > best.peek().unwrap().0 {
                    frontier.push(next);
                    best.push(Reverse(next));
                    if best.len() > ef {
                        best.pop();
                    }
                }
            }
            // 限制长路径上已经被结果集淘汰、但仍在候选堆中的旧节点。
            if frontier.len() > ef.saturating_mul(2) {
                frontier.retain(|h| *h >= best.peek().unwrap().0);
            }
        }
        best.into_sorted_vec()
            .into_iter()
            .map(|Reverse(h)| h)
            .collect()
    }

    pub(super) fn bytes(&self) -> usize {
        size_of::<Self>()
            + self.nodes.capacity() * size_of::<Node>()
            + self.upper_rows * size_of::<[u32; M]>()
    }

    pub(super) fn encode(&self) -> Vec<u8> {
        let mut data = Vec::with_capacity(8 + (self.nodes.len() * 2 + self.upper_rows) * M * 4);
        data.extend_from_slice(MAGIC);
        data.extend_from_slice(&(self.nodes.len() as u32).to_le_bytes());
        for node in &self.nodes {
            for level in 0..=node.upper.len() {
                for id in node.row(level) {
                    data.extend_from_slice(&id.to_le_bytes());
                }
            }
        }
        data
    }

    pub(super) fn decode(data: &[u8], count: usize) -> Option<Self> {
        let n = u32::try_from(count).ok()?;
        let rows = data.strip_prefix(MAGIC)?.strip_prefix(&n.to_le_bytes())?;
        if rows.len() < count.checked_mul(2 * M * 4)? {
            return None;
        }
        let mut words = rows.chunks_exact(4);
        if !words.remainder().is_empty() {
            return None;
        }
        // 第二高节点覆盖的每一层都有至少两个节点，不能有空邻接表。
        let (mut tallest, mut second) = (0, 0);
        for id in 0..n {
            let h = height(id);
            second = second.max(tallest.min(h));
            tallest = tallest.max(h);
        }
        let mut graph = Self::default();
        graph.nodes.try_reserve_exact(count).ok()?;
        for id in 0..n {
            graph.push(id);
            for level in 0..=height(id) {
                let row = graph.nodes[id as usize].row_mut(level);
                for i in 0..row.len() {
                    let j = u32::from_le_bytes(words.next()?.try_into().ok()?);
                    if j != EMPTY
                        && (j >= n
                            || j == id
                            || (i > 0 && row[i - 1] == EMPTY)
                            || row[..i].contains(&j)
                            || (level > 0 && height(j) < level))
                    {
                        return None;
                    }
                    row[i] = j;
                }
                if level == 0 && n > 1 && !row.contains(&((id + 1) % n)) {
                    return None;
                }
                if level > 0 && level <= second && row[0] == EMPTY {
                    return None;
                }
            }
        }
        words.next().is_none().then_some(graph)
    }
}

// HNSW 启发式选邻：跳过距离已选节点更近的候选，保留不同方向的连边。
fn select(hits: &[Hit], limit: usize, score: &impl Fn(usize, usize) -> f32) -> [u32; 2 * M] {
    let mut out = [EMPTY; 2 * M];
    let mut len = 0;
    for hit in hits {
        if out[..len]
            .iter()
            .all(|&j| score(hit.id as usize, j as usize) <= hit.score)
        {
            out[len] = hit.id;
            len += 1;
            if len == limit {
                break;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recall_against_exact_top_ten() {
        const N: usize = 2048;
        const QUERIES: usize = 48;
        let mut seed = 42u64;
        let points: Vec<_> = (0..N + QUERIES)
            .map(|_| {
                let mut point = [0.0f32; 48];
                for x in &mut point {
                    seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                    *x = (seed >> 32) as i32 as f32 / i32::MAX as f32;
                }
                let norm = point.iter().map(|x| x * x).sum::<f32>().sqrt();
                point.map(|x| x / norm)
            })
            .collect();
        let dot = |i: usize, j: usize| {
            points[i]
                .iter()
                .zip(&points[j])
                .map(|(a, b)| a * b)
                .sum::<f32>()
        };
        let graph = Hnsw::build(N, dot);
        assert!(height(graph.entry) >= 2);
        let mut hits = 0;
        let mut calls = 0;
        for q in N..N + QUERIES {
            let scores: Vec<_> = (0..N).map(|i| dot(q, i)).collect();
            let mut exact: Vec<_> = (0..N).collect();
            exact.sort_unstable_by(|&a, &b| scores[b].total_cmp(&scores[a]).then(a.cmp(&b)));
            let count = std::cell::Cell::new(0);
            let found = graph.search(80, |i| {
                count.set(count.get() + 1);
                scores[i]
            });
            calls += count.get();
            assert_eq!(found.len(), 80);
            hits += found[..10]
                .iter()
                .filter(|id| exact[..10].contains(id))
                .count();
        }
        eprintln!(
            "Recall@10 {hits}/{}, scores {calls}/{}, bytes {}",
            QUERIES * 10,
            QUERIES * N,
            graph.bytes()
        );
        assert!(hits * 100 >= 95 * QUERIES * 10);
        assert!(calls < QUERIES * N);
    }

    #[test]
    fn deterministic_roundtrip_and_limits() {
        for n in [0, 1, 2, 128] {
            let score = |a: usize, b: usize| -(a.abs_diff(b) as f32);
            let graph = Hnsw::build(n, score);
            let data = graph.encode();
            assert_eq!(data, Hnsw::build(n, score).encode());
            let loaded = Hnsw::decode(&data, n).unwrap();
            assert_eq!(loaded.encode(), data);
            assert_eq!(loaded.bytes(), graph.bytes());
            assert!(loaded.search(0, |_| panic!()).is_empty());
            assert_eq!(
                loaded.search(usize::MAX, |i| i as f32),
                (0..n).rev().collect::<Vec<_>>()
            );
            // 平分和正常的双向环路也必须收敛。
            assert_eq!(loaded.search(10, |_| 0.0), graph.search(10, |_| 0.0));
        }
    }

    #[test]
    fn duplicate_vectors_stay_reachable_after_pruning() {
        let graph = Hnsw::build(256, |_, _| 1.0);
        let loaded = Hnsw::decode(&graph.encode(), 256).unwrap();
        assert_eq!(loaded.search(200, |_| 1.0), (0..200).collect::<Vec<_>>());
        assert_eq!(loaded.search(256, |_| 1.0).len(), 256);
    }

    #[test]
    fn rejects_bad_header_truncation_and_bad_edges() {
        let data = Hnsw::build(3, |_, _| 1.0).encode();
        for len in 0..data.len() {
            assert!(Hnsw::decode(&data[..len], 3).is_none());
        }
        assert!(Hnsw::decode(&data, usize::MAX).is_none());
        assert!(Hnsw::decode(&data, 2).is_none());
        let mut bad = data.clone();
        bad[0] ^= 1;
        assert!(Hnsw::decode(&bad, 3).is_none());
        bad = data.clone();
        bad.extend_from_slice(&[0; 4]);
        assert!(Hnsw::decode(&bad, 3).is_none());
        // 节点 0 原来的邻居为 [1,2]，覆盖第一项制造自环、重复、越界、空隙。
        for id in [0, 2, 3, EMPTY] {
            bad = data.clone();
            bad[8..12].copy_from_slice(&id.to_le_bytes());
            assert!(Hnsw::decode(&bad, 3).is_none());
        }
        bad = data.clone();
        bad[8..16].fill(0xff);
        assert!(Hnsw::decode(&bad, 3).is_none());
        let first = (0..128).find(|&i| height(i) > 0).unwrap() as usize;
        let mut bad = Hnsw::build(first + 1, |_, _| 0.0).encode();
        let offset = 8 + (first + 1) * 2 * M * 4;
        bad[offset..offset + 4].copy_from_slice(&0u32.to_le_bytes());
        assert!(Hnsw::decode(&bad, first + 1).is_none());
        let mut bad = Hnsw::build(128, |_, _| 1.0).encode();
        bad[offset..offset + M * 4].fill(0xff);
        assert!(Hnsw::decode(&bad, 128).is_none());
    }
}
