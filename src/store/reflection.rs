//! Read-only review suggestions. No embedding, model call, or mutation of the evidence.
use std::{
    collections::{BTreeMap, HashSet},
    sync::LazyLock,
};

use anyhow::Result;
use regex::Regex;
use rusqlite::{Statement, params};
use serde_json::{Value, json};

use super::{Store, normalized_content, valid_history_source};

const WINDOW: i64 = 4096;
const LIMIT: i64 = 512;
const MAX_BYTES: i64 = 8192;
const PER_KIND: usize = 6;
const PER_GROUP: usize = 5;

struct Evidence {
    id: i64,
    at: i64,
    snippet: String,
    text: String,
    scope: String,
    entities: Vec<(i64, String)>,
}

impl Store {
    pub(crate) fn reflection(&self) -> Result<Value> {
        let _snapshot = self.db.unchecked_transaction()?;
        let active = self.typed_active_on("m", "NULL", false);
        // Imports arrive in batches by type, not time. Bound the index walk *before*
        // checking validity, then sort only IDs/timestamps, never the full bodies.
        let mut query = self.db.prepare(&format!(
            "WITH recent AS MATERIALIZED (
               SELECT id FROM memories INDEXED BY memories_namespace_id
               WHERE namespace=?1 AND id BETWEEN 1 AND 9007199254740991
               ORDER BY id DESC LIMIT ?2
             ), selected AS MATERIALIZED (
               SELECT m.id, m.created_at FROM recent r CROSS JOIN memories m ON m.id=r.id
               WHERE octet_length(m.content)<=?3 AND m.namespace=?1 AND {active}
                 AND (m.logical_key IS NULL OR (octet_length(m.logical_key)<=1024 AND
                   (m.logical_key NOT GLOB 'livingmemory/*' OR EXISTS (
                     SELECT 1 FROM graph_edges WHERE memory_id=m.id))))
               ORDER BY m.created_at DESC, m.id DESC LIMIT ?4
             )
             SELECT m.id, m.created_at, m.revision, m.logical_key, m.content
             FROM selected s CROSS JOIN memories m ON m.id=s.id"
        ))?;
        // Bound the adjacency list even if every edge has expired. Never infer a
        // historical session from a partial set of edges on an oversized hub.
        let mut edges = self.db.prepare(
            "WITH links AS MATERIALIZED (
               SELECT * FROM graph_edges INDEXED BY graph_edges_memory
               WHERE memory_id=?1 ORDER BY id LIMIT 33
             )
             SELECT n.id, n.kind, CASE WHEN octet_length(n.node_key)<=2048 THEN n.node_key ELSE '' END,
                    CASE WHEN octet_length(n.label)<=160 THEN n.label ELSE '' END, e.origin
             FROM links e CROSS JOIN graph_nodes n ON n.id=e.source_id
               CROSS JOIN graph_nodes t ON t.id=e.target_id AND t.memory_id=?1
             WHERE (SELECT count(*) FROM links)<=32 AND e.revision=?2
                AND e.relation IN ('mentioned_in','describes') AND e.weight>0 AND e.confidence>0
                AND (e.method NOT IN ('heuristic','semantic') OR EXISTS(
                     SELECT 1 FROM person_tokens WHERE node_id=e.source_id AND confirmed=1))
                AND (e.expires_at IS NULL OR e.expires_at>unixepoch())
               AND n.namespace=?3 AND t.namespace=?3 AND n.memory_id IS NULL",
        )?;
        let mut rows = query.query(params![self.namespace(), WINDOW, MAX_BYTES, LIMIT])?;
        let mut records = Vec::new();
        while let Some(row) = rows.next()? {
            let id = row.get(0)?;
            let revision: i64 = row.get(2)?;
            let key = row.get_ref(3)?.as_str_or_null()?.unwrap_or_default();
            let body = row.get_ref(4)?.as_str()?.trim();
            let text = normalized_content(body)
                .trim_end_matches(['。', '.', '!'])
                .trim_end()
                .to_owned();
            if text.is_empty() {
                continue;
            }
            let Some((scope, entities)) =
                direct_links(&mut edges, self.namespace(), id, revision, key, &text)?
            else {
                continue;
            };
            let mut chars = body.chars();
            let mut snippet = chars.by_ref().take(120).collect::<String>();
            if chars.next().is_some() {
                snippet.push('…');
            }
            records.push(Evidence {
                id,
                at: row.get(1)?,
                snippet,
                text,
                scope,
                entities,
            });
        }
        records.sort_unstable_by_key(|m| std::cmp::Reverse((m.at, m.id)));
        Ok(json!({"scanned": records.len(), "limit": LIMIT, "groups": groups(&records)}))
    }
}

type Links = (String, Vec<(i64, String)>);

fn direct_links(
    edges: &mut Statement<'_>,
    namespace: &str,
    id: i64,
    revision: i64,
    key: &str,
    text: &str,
) -> Result<Option<Links>> {
    let source = if let Some(rest) = key.strip_prefix("livingmemory/") {
        let Some((source, tail)) = rest.split_once('/') else {
            return Ok(None);
        };
        if !valid_history_source(source) || tail.is_empty() {
            return Ok(None);
        }
        Some(source)
    } else {
        None
    };
    let mut scope = String::new();
    let mut entities = Vec::new();
    let mut links = edges.query(params![id, revision, namespace])?;
    while let Some(row) = links.next()? {
        let origin = row.get_ref(4)?.as_str()?;
        if let Some(source) = source {
            // import_graph.py scopes each node by source, persona and original room.
            let node = row.get_ref(2)?.as_str()?;
            let Some((session, _)) = node
                .strip_prefix("livingmemory:")
                .and_then(|s| s.strip_prefix(source))
                .and_then(|s| s.strip_prefix(':'))
                .and_then(|s| s.split_once(':'))
            else {
                return Ok(None);
            };
            if origin != "livingmemory"
                || session.len() != 64
                || !session.bytes().all(|c| c.is_ascii_hexdigit())
            {
                return Ok(None);
            }
            let current = format!("{source}:{session}");
            if !scope.is_empty() && scope != current {
                return Ok(None);
            }
            scope = current;
        } else if origin != "auto" {
            continue;
        }
        let label = row.get_ref(3)?.as_str()?.trim();
        if !(2..=40).contains(&label.chars().count()) || !label.chars().any(char::is_alphabetic) {
            continue;
        }
        let name = normalized_content(label);
        if !text.contains(&name)
            || matches!(
                name.as_str(),
                "用户"
                    | "助手"
                    | "大家"
                    | "自己"
                    | "我们"
                    | "他们"
                    | "对方"
                    | "群聊"
                    | "聊天"
                    | "user"
                    | "assistant"
                    | "system"
            )
        {
            continue;
        }
        let kind = if row.get_ref(1)?.as_str()? == "person" {
            "人物"
        } else {
            "主题"
        };
        entities.push((row.get(0)?, format!("{kind} · {label}")));
    }
    Ok((source.is_none() || !scope.is_empty()).then_some((scope, entities)))
}

// Match a complete, short statement. Different likes can coexist; only opposite
// polarity on the same object or a changed single-valued field warrants review.
fn claim(text: &str) -> Option<(String, &'static str, &str)> {
    static PREFERENCE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"^(@?[\p{Han}a-z0-9_.-]{1,12}?) *(?:现在|目前|最近)? *",
            r"(不再喜欢|不喜欢|讨厌|喜欢|偏好|偏爱| dislikes | likes ) *",
            r"([\p{Han}a-z0-9_+#.-][\p{Han}a-z0-9 _+#.-]{0,31}?)了?$"
        ))
        .unwrap()
    });
    static FIELD: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"^(@?[\p{Han}a-z0-9_.-]{1,12}?)(?:的)?(昵称|生日|现居地|出生地|常住地|时区) *",
            r"(?:是|为|:|=) *([\p{Han}a-z0-9_+.-][\p{Han}a-z0-9 _+.-]{0,31})$"
        ))
        .unwrap()
    });
    if text.len() > 180 {
        return None;
    }
    if let Some(c) = PREFERENCE.captures(text) {
        let who = &c[1];
        if who.ends_with(['不', '没', '很', '更', '也', '最', '都', '说', '问']) {
            return None;
        }
        let value = match c[2].trim() {
            "不再喜欢" | "不喜欢" | "讨厌" | "dislikes" => "negative",
            _ => "positive",
        };
        return Some((
            format!("{who} 对「{}」的偏好", &c[3]),
            "同一对象的偏好表述相反，请按时间核对是否改变了喜好。",
            value,
        ));
    }
    let c = FIELD.captures(text)?;
    Some((
        format!("{}的{}", &c[1], &c[2]),
        "同一人的这项信息有不同记录，请核对时间及原文，确认哪个值仍然有效。",
        c.get(3)?.as_str(),
    ))
}

struct Group<'a> {
    title: String,
    reason: &'static str,
    items: Vec<&'a Evidence>,
}

fn append(output: &mut Vec<Value>, kind: &str, mut candidates: Vec<Group<'_>>) {
    candidates.retain(|g| g.items.len() >= 2);
    candidates.sort_by_key(|g| std::cmp::Reverse((g.items.len(), g.items[0].at, g.items[0].id)));
    let mut seen = HashSet::new();
    for group in candidates
        .into_iter()
        .filter(|g| seen.insert(g.items.iter().map(|m| m.id).collect::<Vec<_>>()))
        .take(PER_KIND)
    {
        let items = group
            .items
            .iter()
            .rev()
            .map(|m| json!({"id":m.id, "at":m.at, "snippet":m.snippet}))
            .collect::<Vec<_>>();
        output
            .push(json!({"kind":kind, "title":group.title, "reason":group.reason, "items":items}));
    }
}

fn groups(records: &[Evidence]) -> Vec<Value> {
    let mut duplicates = BTreeMap::new();
    let mut claims = BTreeMap::new();
    let mut episodes = BTreeMap::new();
    for m in records {
        let scope = m.scope.as_str();
        if m.text
            .chars()
            .filter(|c| c.is_alphanumeric())
            .take(4)
            .count()
            == 4
        {
            duplicates
                .entry((scope, m.text.as_str()))
                .or_insert_with(Vec::new)
                .push(m);
        }
        if let Some((title, reason, value)) = claim(&m.text) {
            claims
                .entry((scope, title, reason))
                .or_insert_with(Vec::new)
                .push((value, m));
        }
        for (node, label) in &m.entities {
            episodes
                .entry((scope, node, label))
                .or_insert_with(Vec::new)
                .push(m);
        }
    }
    let mut output = Vec::new();
    append(
        &mut output,
        "duplicate",
        duplicates
            .into_values()
            .filter(|items| items.len() >= 2)
            .map(|mut items| {
                items.truncate(PER_GROUP);
                Group {
                    title: items[0].snippet.chars().take(30).collect(),
                    reason: "统一字符形式、大小写、空白和句末标点后，完整正文相同。请核对是否需要保留多份。",
                    items,
                }
            })
            .collect(),
    );
    append(
        &mut output,
        "conflict",
        claims
            .into_iter()
            .filter(|(_, values)| values.len() >= 2)
            .map(|((_, title, reason), values)| {
                let mut seen = HashSet::new();
                let items = values
                    .into_iter()
                    .filter_map(|(v, m)| seen.insert(v).then_some(m))
                    .take(PER_GROUP)
                    .collect();
                Group {
                    title,
                    reason,
                    items,
                }
            })
            .collect(),
    );
    append(
        &mut output,
        "episode",
        episodes
            .into_iter()
            .filter(|(_, records)| records.len() >= 2)
            .map(|((_, _, label), records)| {
                let mut texts = HashSet::new();
                let mut last = None;
                let items = records
                    .into_iter()
                    .filter(|m| {
                        if last == Some(m.at) || !texts.insert(m.text.as_str()) {
                            return false;
                        }
                        last = Some(m.at);
                        true
                    })
                    .take(PER_GROUP)
                    .collect();
                Group {
                    title: label.clone(),
                    reason: "这些记录在不同时间直接关联同一图谱节点，原文也出现了该名称。可按时间回看事情的进展。",
                    items,
                }
            })
            .collect(),
    );
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn review(report: &Value, kind: &str) -> Vec<Vec<i64>> {
        report["groups"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|g| g["kind"] == kind)
            .map(|g| {
                g["items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|i| i["id"].as_i64().unwrap())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn local_report_is_read_only_and_uses_whole_statements() -> Result<()> {
        let store = Store::open(Path::new(":memory:"), "base".into())?;
        let add = |text: &str| store.write(text, "fact", 0.5).map(|m| m.id);
        let first = add("周五  ＲＵＳＴ 读书会。")?;
        let second = add("周五 rust 读书会")?;
        let likes = add("小林喜欢乌龙茶")?;
        add("小林喜欢咖啡")?;
        add("小王讨厌乌龙茶")?;
        add("小林不喜欢咖啡吗？")?;
        let changed = add("小林现在不再喜欢乌龙茶了。")?;
        let old = add("小林的现居地：南京")?;
        let new = add("小林现居地是杭州")?;
        let prefix = "很长的开头".repeat(100);
        add(&format!("{prefix}甲"))?;
        add(&format!("{prefix}乙"))?;
        store.db.execute("UPDATE memories SET created_at=id", [])?;
        store.db.pragma_update(None, "query_only", true)?;
        let report = store.reflection()?;
        assert_eq!(report, store.reflection()?);
        assert_eq!(review(&report, "duplicate"), [vec![first, second]]);
        assert_eq!(
            review(&report, "conflict"),
            [vec![old, new], vec![likes, changed]]
        );
        assert_eq!(
            claim("nori likes tea").unwrap().0,
            claim("nori dislikes tea").unwrap().0
        );
        Ok(())
    }

    #[test]
    fn episodes_require_live_direct_evidence_at_distinct_times() -> Result<()> {
        let store = Store::open(Path::new(":memory:"), "base".into())?;
        let mut ids = Vec::new();
        for i in 0..8 {
            ids.push(
                store
                    .write(&format!("#星图 第{i}次观测"), "summary", 0.5)?
                    .id,
            );
        }
        store.remember("\0engram:other", "foreign", "#星图 另一会话", &[])?;
        store.db.execute_batch(
            "UPDATE memories SET created_at=id;
            UPDATE memories SET created_at=1 WHERE id=2;
            UPDATE memories SET superseded_at='2000-01-01' WHERE id=4;
            UPDATE memories SET valid_from='2999-01-01' WHERE id=5;
            UPDATE memories SET valid_until='2000-01-01' WHERE id=6;
            UPDATE graph_edges SET expires_at=0 WHERE memory_id=7;
            UPDATE graph_edges SET revision=99 WHERE memory_id=8;",
        )?;
        let report = store.reflection()?;
        assert_eq!(report["scanned"], 5);
        assert_eq!(review(&report, "episode"), [vec![ids[1], ids[2]]]);
        assert!(!report.to_string().contains("另一会话"));
        Ok(())
    }

    #[test]
    fn imported_scopes_never_mix_rooms_sources_or_local_content() -> Result<()> {
        let store = Store::open(Path::new(":memory:"), "base".into())?;
        let body = "小林喜欢乌龙茶";
        store.write(body, "fact", 0.5)?;
        let imported = |i: i64, source: &str, room: &str, text: &str| -> Result<i64> {
            let key = format!("livingmemory/{source}/atom/{i}");
            let m = store
                .write_keyed(&key, None, text, "fact", 0.5, None)?
                .unwrap();
            let node = format!("livingmemory:{source}:{}:person:7", room.repeat(64));
            store.db.execute(
                "INSERT OR IGNORE INTO graph_nodes(namespace,kind,node_key,label)
                VALUES ('base','person',?1,'小林')",
                [&node],
            )?;
            store.db.execute("INSERT INTO graph_edges(source_id,target_id,relation,origin,memory_id,revision,weight,confidence)
                SELECT p.id,t.id,'mentioned_in','livingmemory',?1,?2,1,0.8 FROM graph_nodes p,graph_nodes t
                WHERE p.node_key=?3 AND t.memory_id=?1", params![m.id,m.revision,node])?;
            Ok(m.id)
        };
        let a = imported(1, "Old", "a", body)?;
        imported(2, "Old", "b", body)?;
        imported(3, "Other", "a", body)?;
        let b = imported(4, "Old", "a", body)?;
        let c = imported(5, "Old", "a", "小林不喜欢乌龙茶")?;
        imported(6, "Old", "x", body)?;
        store
            .write_keyed("livingmemory/Old/atom/7", None, body, "fact", 0.5, None)?
            .unwrap();
        store.db.execute("UPDATE memories SET created_at=id", [])?;
        let report = store.reflection()?;
        assert_eq!(report["scanned"], 6);
        assert_eq!(review(&report, "duplicate"), [vec![a, b]]);
        assert_eq!(review(&report, "conflict"), [vec![b, c]]);
        assert_eq!(review(&report, "episode"), [vec![b, c]]);
        Ok(())
    }

    #[test]
    fn bounds_analysis_and_output_even_with_unusable_recent_rows() -> Result<()> {
        let store = Store::open(Path::new(":memory:"), "base".into())?;
        store.db.execute("WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<=?1)
            INSERT INTO memories(namespace,kind,logical_key,content,normalized,terms,importance,created_at)
            SELECT 'base','fact','k/'||i,'相同活动记录'||(i%10),'','',0.5,i FROM seq", [LIMIT])?;
        let report = store.reflection()?;
        assert_eq!(report["scanned"], LIMIT);
        let duplicates = review(&report, "duplicate");
        assert_eq!(duplicates.len(), PER_KIND);
        assert!(duplicates.iter().all(|items| items.len() == PER_GROUP));
        store.db.execute("WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<?1)
            INSERT INTO memories(namespace,kind,logical_key,content,normalized,terms,importance)
            SELECT 'base','message','livingmemory/Old/message/'||i,'无图谱历史消息','','',0.5 FROM seq", [WINDOW-1])?;
        assert_eq!(store.reflection()?["scanned"], 1);
        store.db.execute(
            "INSERT INTO memories(namespace,kind,content,normalized,terms,importance)
            VALUES('base','fact',?1,'','',0.5)",
            ["x".repeat(MAX_BYTES as usize + 1)],
        )?;
        assert_eq!(store.reflection()?["scanned"], 0);
        Ok(())
    }
}
