//! Derived relationships. Entity names are local search labels, never account identities.
use super::*;
use crate::embedding::{cosine, decode_vector};
use crate::settings::EntityMode;

pub(crate) mod quality;
pub(crate) mod semantic;

const MAX_ENTITIES: usize = 16;
const MAX_PEOPLE: usize = 5;
const MIN_COSINE: f32 = 0.86;

const VERBS: [&str; 8] = [
    "喜欢",
    "偏好",
    "爱好是",
    "正在学习",
    "负责",
    "参与",
    " likes ",
    " prefers ",
];

// A short subject is not evidence of a person. Only opt-in heuristics may
// consider the familiar nickname form, never a free-form noun phrase.
fn nickname(label: &str) -> bool {
    let mut chars = label.chars();
    matches!(chars.next(), Some('小' | '阿' | '老'))
        && chars.next().is_some_and(|c| {
            "赵钱孙李周吴郑王冯陈褚卫蒋沈韩杨朱秦尤许何吕施张孔曹严华金魏陶谢邹喻柏窦章云苏潘葛范彭郎鲁韦昌马苗方俞任袁柳鲍史唐费薛雷贺倪汤罗毕郝邬安常傅齐康伍余顾孟黄萧姚邵汪祁毛禹狄米贝戴宋庞熊纪舒屈祝董梁杜阮蓝季贾路江颜郭梅林徐高夏蔡田叶刘丁胡肖万卢钟曾廖邓程冉于易樊段白龙侯邱黎赖陆武石明红刚强芳玲杰丽雨雪伟宇青雅乐文海燕晨辉哲峰敏萍蕾涵亮娜".contains(c)
        }) && chars.next().is_none()
}

fn verb_parts(text: &str) -> Option<(&str, &str)> {
    VERBS
        .iter()
        .filter_map(|verb| text.split_once(verb))
        .min_by_key(|(before, _)| before.len())
}

fn mention_name<'a>(word: &'a str, following: &str) -> &'a str {
    if let Some((name, _)) = verb_parts(word) {
        return name;
    }
    // A conjunction between adjacent @mentions is punctuation for extraction.
    // Preserve ordinary names ending in the same characters (e.g. 大和).
    if following.trim_start().starts_with('@') {
        for link in ["以及", "和", "与", "跟", "及"] {
            if let Some(name) = word.strip_suffix(link)
                && name.chars().count() >= 2
            {
                return name;
            }
        }
    }
    word
}

#[derive(Clone, Copy, PartialEq)]
enum EvidenceKind {
    Explicit,
    Heuristic,
    Semantic,
    Topic,
}

impl EvidenceKind {
    fn source(self) -> (&'static str, f64) {
        match self {
            Self::Explicit => ("explicit", 0.85),
            Self::Heuristic => ("heuristic", 0.3),
            Self::Semantic => ("semantic", 0.65),
            Self::Topic => ("topic", 0.85),
        }
    }
}

use EvidenceKind::*;

#[derive(Default)]
struct Entities {
    people: BTreeMap<String, (String, EvidenceKind)>,
    topics: BTreeMap<String, (String, EvidenceKind)>,
}

impl Entities {
    fn add(&mut self, source: EvidenceKind, raw: &str) {
        let person = source != Topic;
        if (source != Explicit && self.people.len() + self.topics.len() >= MAX_ENTITIES)
            || (person && self.people.len() >= MAX_PEOPLE)
        {
            return;
        }
        let label = raw.trim().trim_matches(['@', '#', '《', '》']).trim();
        let limit = if person { 24 } else { 40 };
        if !(2..=limit).contains(&label.chars().count())
            || !label.chars().any(char::is_alphabetic)
            || !label
                .chars()
                .all(|c| c.is_alphanumeric() || " _-.+·".contains(c))
        {
            return;
        }
        let key = normalized_content(label);
        if matches!(
            key.as_str(),
            "用户"
                | "助手"
                | "对方"
                | "自己"
                | "大家"
                | "我们"
                | "他们"
                | "你们"
                | "user"
                | "assistant"
                | "system"
        ) {
            return;
        }
        let entries = if person {
            &mut self.people
        } else {
            &mut self.topics
        };
        entries
            .entry(key)
            .or_insert_with(|| (label.to_string(), source));
        if self.people.len() + self.topics.len() > MAX_ENTITIES {
            self.topics.pop_last();
        }
    }
}

fn extract(content: &str, guess: bool) -> Entities {
    let mut entities = Entities::default();
    let text = content.nfkc().collect::<String>();
    for (index, mark) in text.match_indices(['@', '#', '《']) {
        let rest = &text[index + mark.len()..];
        if mark == "《" {
            if let Some((end, _)) = rest.char_indices().take(41).find(|(_, c)| *c == '》') {
                entities.add(Topic, &rest[..end]);
            }
        } else if !text[..index].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_') {
            // An email address is not a mention. A closing hashtag is not a new tag.
            let word = rest
                .split(|c: char| !c.is_alphanumeric() && !"_-".contains(c))
                .next()
                .unwrap_or("");
            if mark == "@" {
                entities.add(Explicit, mention_name(word, &rest[word.len()..]));
            } else {
                entities.add(Topic, word);
            }
        }
    }
    let mut candidates = Vec::new();
    for line in text.split(['\n', '。', '!', '?', ';', ',', '、']) {
        let line = line.trim();
        let (prefix, body) = line.split_once(':').unwrap_or(("", line));
        match prefix.trim() {
            "人物" | "姓名" | "昵称" | "联系人" => {
                entities.add(Explicit, verb_parts(body).map_or(body, |(name, _)| name));
            }
            "主题" | "话题" | "项目" | "标签" => entities.add(Topic, body),
            _ => (),
        }
        if let Some((who, topic)) = verb_parts(body) {
            if guess && prefix.is_empty() && who.split('和').all(|part| nickname(part.trim())) {
                candidates.extend(who.split('和').map(str::trim));
            }
            if topic.trim().chars().count() <= 16 {
                entities.add(Topic, topic);
            }
        }
    }
    // Explicit names always win, independent of the order of sentences.
    for candidate in candidates {
        entities.add(Heuristic, candidate);
    }
    entities
}

impl Store {
    /// Runs inside the write transaction. Imported records have their own
    /// verified, session-scoped graph. Never send those records for reanalysis.
    pub(super) fn index_entities(
        &self,
        namespace: &str,
        memory: &Memory,
        attributed: bool,
    ) -> Result<()> {
        if memory.key.starts_with("livingmemory/") {
            return Ok(());
        }
        let mode = self.settings.entity_mode;
        let guess = mode == EntityMode::Heuristic
            && !attributed
            && !self
                .db
                .prepare_cached(
                    "SELECT 1 FROM memory_actors WHERE memory_id=?1 UNION ALL
             SELECT 1 FROM memory_batches WHERE memory_id=?1 AND multi_author=1",
                )?
                .exists([memory.id])?;
        let entities = extract(&memory.content, guess);
        index(&self.db, namespace, memory.id, memory.revision, entities)?;
        if mode == EntityMode::Semantic {
            self.db.execute(
                "INSERT INTO graph_entity_queue(memory_id,revision) VALUES(?1,?2)
                 ON CONFLICT(memory_id) DO UPDATE SET revision=excluded.revision,attempts=0,next_at=0
                 WHERE revision<>excluded.revision",
                params![memory.id, memory.revision],
            )?;
        }
        Ok(())
    }
}

fn index_semantic(
    db: &Connection,
    namespace: &str,
    id: i64,
    revision: i64,
    text: &str,
    names: &[String],
) -> Result<()> {
    // Bound the combined number of people across the synchronous and model paths.
    let mut existing = db.prepare_cached(
        "SELECT n.node_key FROM graph_edges e JOIN graph_nodes n ON n.id=e.source_id
         WHERE e.memory_id=?1 AND e.origin='auto' AND e.relation='mentioned_in' AND n.node_key GLOB 'auto:person:*'"
    )?;
    let keys = existing
        .query_map([id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<HashSet<_>>>()?;
    let mut entities = Entities::default();
    for name in names {
        if keys.len() + entities.people.len() >= MAX_PEOPLE {
            break;
        }
        let label = name.trim();
        if label.starts_with(['@', '#', '《'])
            || label.ends_with('》')
            || !text.contains(label)
            || keys.contains(&format!("auto:person:{}", normalized_content(label)))
        {
            continue;
        }
        entities.add(Semantic, label);
    }
    index(db, namespace, id, revision, entities)
}

fn index(
    db: &Connection,
    namespace: &str,
    memory_id: i64,
    revision: i64,
    entities: Entities,
) -> Result<()> {
    if entities.people.is_empty() && entities.topics.is_empty() {
        return Ok(());
    }
    let target = db.query_row(
        "SELECT id FROM graph_nodes WHERE memory_id=?1",
        [memory_id],
        |r| r.get::<_, i64>(0),
    )?;
    let mut node = db.prepare_cached(
        "INSERT INTO graph_nodes(namespace,kind,node_key,label) VALUES (?1,?2,?3,?4)
         ON CONFLICT(namespace,node_key) DO UPDATE SET label=graph_nodes.label RETURNING id",
    )?;
    let mut edge = db.prepare_cached(
        "INSERT INTO graph_edges(source_id,target_id,relation,origin,memory_id,revision,weight,confidence,method)
         VALUES (?1,?2,?3,'auto',?4,?5,1,?6,?7) ON CONFLICT DO NOTHING",
    )?;
    let mut people = Vec::<i64>::new();
    for (kind, relation, labels) in [
        ("person", "mentioned_in", entities.people),
        ("topic", "describes", entities.topics),
    ] {
        for (name, (label, source)) in labels {
            let key = format!("auto:{kind}:{name}");
            let id: i64 = node.query_row(params![namespace, kind, key, label], |r| r.get(0))?;
            let (method, confidence) = source.source();
            edge.execute(params![
                id, target, relation, memory_id, revision, confidence, method
            ])?;
            if source == Explicit {
                for &other in &people {
                    edge.execute(params![
                        id.min(other),
                        id.max(other),
                        "co_occurs_with",
                        memory_id,
                        revision,
                        0.7,
                        "cooccurrence"
                    ])?;
                }
                people.push(id);
            }
        }
    }
    Ok(())
}

/// Match complete names, never partial handles or every overlapping Han bigram.
pub(super) fn query_labels(query: &str) -> Vec<String> {
    let normalized = normalized_content(query);
    let mut names: Vec<_> = normalized
        .split(|c: char| !c.is_alphanumeric() && !"_-.".contains(c))
        .filter(|s| (2..=64).contains(&s.chars().count()))
        .take(32)
        .map(str::to_owned)
        .collect();
    // Latin handles are commonly written without spaces inside Chinese questions.
    for word in normalized
        .split(|c: char| !c.is_ascii_alphanumeric() && !"_-".contains(c))
        .take(32)
    {
        if (2..=64).contains(&word.len())
            && word.chars().any(|c| c.is_ascii_alphabetic())
            && !names.iter().any(|s| s == word)
        {
            names.push(word.to_owned());
        }
    }
    if normalized.chars().count() <= 64 && !names.contains(&normalized) {
        names.push(normalized);
    }
    names
}

/// Only direct entity-to-memory evidence. The outer query checks access against
/// the same memory revision, in the same SQLite snapshot as full-text search.
/// Each node votes for one matched name. Aliases, duplicate edges and homonyms
/// cannot multiply the same evidence. Additional names contribute at most 0.25.
pub(super) const ENTITY_MATCHES: &str = "
    WITH names AS MATERIALIZED (SELECT value FROM json_each(:labels)),
    aliases(node, name) AS (
        SELECT id, lower(label) FROM graph_nodes INDEXED BY graph_entities
        WHERE namespace IN (:local,:base) AND memory_id IS NULL AND node_key NOT GLOB 'actor:*'
          AND label COLLATE NOCASE IN names
        UNION ALL SELECT node_id, CASE WHEN normalized_alias IN names THEN normalized_alias ELSE account END
          FROM person_links WHERE normalized_alias IN names OR account IN names
        UNION ALL SELECT node_id, account FROM actors WHERE namespace=:local AND account IN names
        UNION ALL SELECT a.node_id, an.name FROM actors a JOIN actor_names an ON an.node_id=a.node_id
          JOIN memories am ON am.id=an.memory_id
          WHERE a.namespace=:local AND am.namespace=:local AND {active_name} AND an.name IN names
    ), nodes AS (
        SELECT node, min(name) AS name FROM aliases WHERE :labels IS NOT NULL GROUP BY node
    ), direct AS (
        SELECT e.memory_id AS evidence, e.revision AS evidence_version, n.namespace AS space,
               max(min(e.weight,1.0) * CASE WHEN p.confirmed=1 THEN 1.0 ELSE e.confidence END) AS confidence
        FROM nodes CROSS JOIN graph_nodes n ON n.id=nodes.node
          LEFT JOIN person_tokens p ON p.node_id=n.id
          CROSS JOIN graph_edges e ON e.source_id=n.id
          JOIN graph_nodes t ON t.id=e.target_id AND t.memory_id=e.memory_id AND t.namespace=n.namespace
        WHERE n.memory_id IS NULL AND (n.namespace=:local OR ((:all_sources OR :sources IS NOT NULL OR :collections IS NOT NULL) AND n.namespace=:base))
          AND (e.expires_at IS NULL OR e.expires_at > unixepoch())
          AND e.relation IN ('mentioned_in','describes') AND e.weight>0 AND e.confidence>0
        GROUP BY e.memory_id,e.revision,n.namespace,nodes.name
    )
    SELECT evidence, evidence_version, space,
           0.7 * max(confidence) + 0.25 * min(max(confidence), sum(confidence)-max(confidence)) AS strength,
           count(*) AS labels_matched
    FROM direct GROUP BY evidence,evidence_version,space";

impl Store {
    /// A bounded local comparison on write, using vectors already stored. These
    /// are display hints only. They never expand access or seed graph retrieval.
    pub(super) fn index_similarity(&self, memory: &Memory, vector: &[f32]) -> Result<()> {
        if memory.key.starts_with("livingmemory/") {
            return Ok(());
        }
        let tx = Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        let Some((source, namespace)) = tx
            .query_row(
                "SELECT n.id,m.namespace FROM graph_nodes n JOIN memories m ON m.id=n.memory_id
             WHERE m.id=?1 AND m.revision=?2",
                params![memory.id, memory.revision],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?
        else {
            return Ok(());
        };
        let active = self.typed_active_on("m", "NULL", false);
        let mut best = Vec::new();
        {
            let mut stmt = tx.prepare(&format!(
                "SELECT n.id,v.vector FROM memories m INDEXED BY memories_namespace_id
                 CROSS JOIN graph_nodes n ON n.memory_id=m.id
                 CROSS JOIN memory_vectors v ON v.memory_id=m.id AND v.model=?2
                 WHERE m.namespace=?1 AND m.id<>?3 AND v.dimensions=?4 AND {active}
                   AND (m.logical_key IS NULL OR m.logical_key NOT GLOB 'livingmemory/*')
                 ORDER BY m.id DESC LIMIT 512"
            ))?;
            let mut rows = stmt.query(params![
                namespace,
                self.settings.vector.model,
                memory.id,
                vector.len() as i64
            ])?;
            while let Some(row) = rows.next()? {
                let candidate = decode_vector(row.get_ref(1)?.as_blob()?);
                let score = cosine(vector, &candidate);
                if score.is_finite() && score >= MIN_COSINE {
                    best.push((row.get::<_, i64>(0)?, score.min(1.0)));
                }
            }
        }
        best.sort_by(|a, b| b.1.total_cmp(&a.1));
        tx.execute(
            "DELETE FROM graph_edges WHERE origin='vector' AND memory_id=?1",
            [memory.id],
        )?;
        for (target, similarity) in best.into_iter().take(3) {
            tx.execute(
                "INSERT INTO graph_edges(source_id,target_id,relation,origin,memory_id,revision,weight,confidence)
                 VALUES (?1,?2,'similar','vector',?3,?4,?5,?5)",
                params![source,target,memory.id,memory.revision,similarity],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn count(db: &Connection, query: &str) -> i64 {
        db.query_row(query, [], |row| row.get(0)).unwrap()
    }

    #[test]
    fn verb_subjects_are_not_people_and_only_explicit_names_cooccur() -> Result<()> {
        let mut s = Store::open(Path::new(":memory:"), "main".into())?;
        for mode in [EntityMode::Strict, EntityMode::Heuristic] {
            s.settings.entity_mode = mode;
            for text in [
                "同时参与使用/维护某服务",
                "另外负责运维",
                "平时比较喜欢摄影",
                "新设备偏好静音",
                "这个模块负责检索",
                "同时参与维护，另外负责部署",
            ] {
                s.write(text, "fact", 0.5)?;
            }
            assert!(
                s.people_with_profiles()?["people"]
                    .as_array()
                    .unwrap()
                    .is_empty()
            );
        }
        let mentions = "SELECT count(*) FROM graph_edges WHERE relation='mentioned_in'";
        let pairs = "SELECT count(*) FROM graph_edges WHERE relation='co_occurs_with'";
        assert_eq!(count(&s.db, pairs), 0);
        s.settings.entity_mode = EntityMode::Strict;
        s.write("小林和小周喜欢登山", "fact", 0.5)?;
        assert_eq!(count(&s.db, mentions), 0);
        s.settings.entity_mode = EntityMode::Heuristic;
        s.write(
            "小林和小周喜欢登山。@小周喜欢徒步。姓名：小雨。#海边",
            "fact",
            0.5,
        )?;
        assert_eq!(count(&s.db, mentions), 3);
        assert_eq!(count(&s.db, pairs), 1);
        assert_eq!(
            count(
                &s.db,
                "SELECT count(*) FROM graph_edges WHERE method='heuristic' AND confidence=0.30"
            ),
            1
        );
        assert_eq!(
            count(
                &s.db,
                "SELECT count(*) FROM graph_edges WHERE method='explicit' AND confidence=0.85"
            ),
            2
        );
        assert_eq!(
            count(
                &s.db,
                "SELECT count(*) FROM graph_nodes WHERE kind='topic' AND label IN ('登山','海边','徒步','摄影','静音')"
            ),
            5
        );
        let speaker = actors::Actor {
            provider: "demo".into(),
            account: "id".into(),
            display_name: "user".into(),
            alias: String::new(),
        };
        s.remember_with_context(
            "main",
            "batch",
            "小许喜欢摄影，联系 @小苏",
            &[],
            None,
            Validity::default(),
            MemType::Factual,
            Some(&speaker),
        )?;
        assert_eq!(
            count(&s.db, "SELECT count(*) FROM graph_nodes WHERE label='小许'"),
            0
        );
        assert_eq!(
            count(
                &s.db,
                "SELECT count(*) FROM graph_edges WHERE method='actor' AND confidence=1"
            ),
            1
        );
        assert_eq!(count(&s.db, pairs), 1);
        assert_eq!(count(&s.db, mentions), 5);
        assert_eq!(count(&s.db, "SELECT count(*) FROM graph_entity_queue"), 0);
        Ok(())
    }

    #[test]
    fn entities_share_only_their_namespace_and_follow_the_original() -> Result<()> {
        let store = Store::open(Path::new(":memory:"), "main".into())?;
        let text = "@Nori 和 @Kira 读了《星图》 #阅读";
        let a = store.write(text, "summary", 0.4)?;
        store.write(text, "summary", 0.4)?;
        let b = store.write("@nori #阅读", "fact", 0.5)?;
        let (other, _) = store.remember("\0engram:other", "chat", "@Nori #阅读", &[])?;
        let nodes = || {
            count(
                &store.db,
                "SELECT count(*) FROM graph_nodes WHERE memory_id IS NULL",
            )
        };
        let edges = || count(&store.db, "SELECT count(*) FROM graph_edges");
        assert_eq!((nodes(), edges()), (6, 9));
        assert_eq!(
            count(
                &store.db,
                "SELECT count(*) FROM graph_edges WHERE relation='co_occurs_with'"
            ),
            1
        );
        assert!(store.db.execute(
            "INSERT INTO graph_edges(source_id,target_id,relation,origin,memory_id,revision,weight,confidence)
             SELECT a.id,b.id,'mentioned_in','auto',?1,1,1,1 FROM graph_nodes a,graph_nodes b
             WHERE a.kind='person' AND a.namespace='main' AND b.memory_id=?1 LIMIT 1",[other]
        ).is_err());
        store.update(a.id, "新正文")?;
        assert_eq!((nodes(), edges()), (4, 4));
        let version = store.list_versions(a.id, 2, None)?.unwrap().items[0].id;
        store.restore_version(a.id, version)?;
        assert_eq!((nodes(), edges()), (6, 9));
        assert!(store.delete(a.id)? && store.delete(b.id)?);
        assert_eq!((nodes(), edges()), (2, 2));
        assert!(
            store
                .forget_batch("\0engram:other", "chat")?
                .summary_deleted
        );
        assert_eq!((nodes(), edges()), (0, 0));
        Ok(())
    }

    #[test]
    fn multiple_direct_labels_outrank_a_single_label_before_candidate_limit() -> Result<()> {
        let mut settings = Settings::default();
        settings.search.candidate_limit = 1;
        let store = Store::open_with(Path::new(":memory:"), "main".into(), settings)?;
        let both = store.write("@Nori #Orion 周末集合", "fact", 0.5)?;
        let single = store.write("@Nori #Nori 晚上聚会", "fact", 0.5)?;
        // Model an imported note whose labels do not appear in the indexed text.
        store
            .db
            .execute("UPDATE graph_nodes SET label='Mika' WHERE label='Nori'", [])?;
        store.db.execute(
            "UPDATE graph_nodes SET label='Vega' WHERE label='Orion'",
            [],
        )?;
        let search =
            |q: &str| -> Result<i64> { Ok(store.search(q, None, 1, 100)?.hits[0].memory.id()) };
        assert_eq!(search("Mika Mika")?, single.id);
        assert_eq!(search("Mika Vega")?, both.id);
        store.db.execute("UPDATE graph_edges SET expires_at=unixepoch()-1 WHERE source_id IN (SELECT id FROM graph_nodes WHERE label='Vega')", [])?;
        assert_eq!(search("Mika Vega")?, single.id);
        Ok(())
    }

    #[test]
    fn graph_recall_checks_sources_revision_date_and_strict_mode() -> Result<()> {
        let store = Store::open(Path::new(":memory:"), "main".into())?;
        let memory = store
            .write_keyed(
                "livingmemory/Old/atom/1",
                None,
                "周末去野餐",
                "fact",
                0.9,
                Some("休假"),
            )?
            .ok()
            .unwrap();
        store.db.execute("INSERT INTO graph_nodes(namespace,node_key,kind,label) VALUES ('main','old:1','person','Nori')",[])?;
        store.db.execute(
            "INSERT INTO graph_edges(source_id,target_id,relation,origin,memory_id,revision,weight,confidence)
             SELECT a.id,b.id,'mentioned_in','livingmemory',?1,?2,1,0.9 FROM graph_nodes a,graph_nodes b
             WHERE a.node_key='old:1' AND b.memory_id=?1",params![memory.id,memory.revision]
        )?;
        let matched = store.search("Nori", None, 10, 100)?;
        assert_eq!(matched.hits.len(), 1);
        assert_eq!(matched.hits[0].matched_field, "graph");
        assert_eq!(matched.hits[0].snippet, "周末去野餐");
        assert!(
            store
                .search("Nori", Some("summary"), 10, 100)?
                .hits
                .is_empty()
        );
        assert!(
            store
                .search("Nori ticket321", None, 10, 100)?
                .hits
                .is_empty()
        );
        assert!(
            store
                .search_in_mode(
                    "main",
                    "Nori",
                    None,
                    10,
                    100,
                    SearchOptions {
                        strict: true,
                        ..Default::default()
                    }
                )?
                .hits
                .is_empty()
        );
        assert!(store.search("Nori", None, 10, 1)?.budget_truncated);
        let recall = |source: &str, link| {
            store.search_in_scope(
                SearchScope {
                    namespace: "\0engram:chat",
                    history_sources: &[source.to_owned()],
                    all_history_sources: false,
                    linked_scope: link,
                    ..Default::default()
                },
                &SearchQuery::new("请问Nori的计划", SearchOptions::default()),
                Some("summary"),
                10,
                100,
            )
        };
        assert!(recall("Other", None)?.hits.is_empty());
        assert_eq!(recall("Old", None)?.hits.len(), 1);
        assert!(recall("Old", Some("only"))?.hits.is_empty());
        let expand = |source: &str, link| {
            store.get_in_scope(
                SearchScope {
                    namespace: "\0engram:chat",
                    history_sources: &[source.to_owned()],
                    all_history_sources: false,
                    linked_scope: link,
                    ..Default::default()
                },
                memory.id,
                None,
            )
        };
        assert!(expand("Old", Some("only"))?.is_none());
        store.db.execute(
            "INSERT INTO history_scope_links VALUES ('i',?1,?2,'only')",
            params![memory.id, memory.revision],
        )?;
        assert_eq!(recall("Old", Some("only"))?.hits.len(), 1);
        assert!(recall("Old", Some("other"))?.hits.is_empty());
        assert!(expand("Old", Some("only"))?.is_some());
        assert!(expand("Old", Some("other"))?.is_none());
        assert!(expand("Other", Some("only"))?.is_none());
        store
            .db
            .execute("UPDATE graph_edges SET expires_at = unixepoch()-1", [])?;
        assert!(recall("Old", None)?.hits.is_empty());
        assert_eq!(store.graph_view("Nori", None, 10)?["total_edges"], 0);
        store
            .db
            .execute("UPDATE graph_edges SET expires_at = NULL", [])?;
        store.db.execute(
            "UPDATE memories SET valid_until='2001-01-01' WHERE id=?1",
            [memory.id],
        )?;
        assert!(recall("Old", None)?.hits.is_empty());
        store.db.execute(
            "UPDATE memories SET valid_until=NULL WHERE id=?1",
            [memory.id],
        )?;
        store.update(memory.id, "周末休息")?;
        assert!(recall("Old", None)?.hits.is_empty());
        assert!(expand("Old", Some("only"))?.is_none());
        assert!(expand("Old", None)?.is_some());
        assert_eq!(count(&store.db, "SELECT count(*) FROM graph_edges"), 0);
        Ok(())
    }

    #[test]
    fn consecutive_mentions_exclude_conjunctions_and_take_priority_over_tags() {
        for text in [
            "@小林和@小周",
            "@小林与 @小周",
            "@小林以及@小周喜欢摄影",
            "@小林跟@小周",
        ] {
            let labels = extract(text, false);
            assert_eq!(
                labels.people.into_keys().collect::<Vec<_>>(),
                ["小周", "小林"],
                "{text}"
            );
        }
        let tags = (0..MAX_ENTITIES)
            .map(|i| format!("#topic{i} "))
            .collect::<String>();
        let labels = extract(&format!("{tags}@小林和@小周。姓名：张三"), false);
        assert_eq!(labels.people.len(), 3);
        assert_eq!(labels.topics.len(), MAX_ENTITIES - 3);
        assert!(extract("@大和 今天到场", false).people.contains_key("大和"));
    }

    #[test]
    fn labels_are_bounded_and_do_not_create_global_identities() {
        let text = "a@example.net\n用户：我喜欢阅读。小明和小红喜欢咖啡。话题：夜游";
        assert!(extract(text, false).people.is_empty());
        let data = extract(text, true);
        assert_eq!(
            data.people.keys().cloned().collect::<Vec<_>>(),
            ["小明", "小红"]
        );
        assert!(data.topics.contains_key("咖啡") && data.topics.contains_key("夜游"));
        let many = extract(
            &(0..100)
                .map(|i| format!("@person{i} #topic{i} "))
                .collect::<String>(),
            false,
        );
        assert!(
            many.people.len() <= MAX_PEOPLE
                && many.people.len() + many.topics.len() <= MAX_ENTITIES
        );
    }
}
