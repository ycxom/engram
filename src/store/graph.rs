//! Derived relationships. Entity names are local search labels, never account identities.
use super::*;
use crate::embedding::{cosine, decode_vector};

const MAX_ENTITIES: usize = 16;
const MAX_PEOPLE: usize = 5;
const MIN_COSINE: f32 = 0.86;

#[derive(Default)]
struct Entities {
    people: BTreeMap<String, String>,
    topics: BTreeMap<String, String>,
}

impl Entities {
    fn add(&mut self, person: bool, raw: &str) {
        if self.people.len() + self.topics.len() >= MAX_ENTITIES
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
        entries.entry(key).or_insert_with(|| label.to_string());
    }
}

fn extract(content: &str) -> Entities {
    let mut entities = Entities::default();
    let text = content.nfkc().collect::<String>();
    for (index, mark) in text.match_indices(['@', '#', '《']) {
        let rest = &text[index + mark.len()..];
        if mark == "《" {
            if let Some((end, _)) = rest.char_indices().take(41).find(|(_, c)| *c == '》') {
                entities.add(false, &rest[..end]);
            }
        } else if !text[..index].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_') {
            // An email address is not a mention. A closing hashtag is not a new tag.
            let word = rest
                .split(|c: char| !c.is_alphanumeric() && !"_-".contains(c))
                .next()
                .unwrap_or("");
            entities.add(mark == "@", word);
        }
    }
    for line in text.split(['\n', '。', '!', '?', ';', ',', '、']) {
        let line = line.trim();
        let (prefix, body) = line.split_once(':').unwrap_or(("", line));
        match prefix.trim() {
            "人物" | "姓名" | "昵称" | "联系人" => entities.add(true, body),
            "主题" | "话题" | "项目" | "标签" => entities.add(false, body),
            _ => (),
        }
        for verb in [
            "喜欢",
            "偏好",
            "爱好是",
            "正在学习",
            "负责",
            "参与",
            " likes ",
            " prefers ",
        ] {
            if let Some((who, topic)) = body.split_once(verb) {
                let who = who.trim();
                if who.chars().count() <= 12 && !who.ends_with(['不', '也', '很', '更', '最', '都'])
                {
                    for person in who.split('和') {
                        entities.add(true, person);
                    }
                }
                if topic.trim().chars().count() <= 16 {
                    entities.add(false, topic);
                }
                break;
            }
        }
    }
    entities
}

/// Runs in the memory write transaction. Imported records get their own verified,
/// source-scoped keys from the offline importer, never a namespace-wide alias.
pub(super) fn index_entities(db: &Connection, namespace: &str, memory: &Memory) -> Result<()> {
    if memory.key.starts_with("livingmemory/") {
        return Ok(());
    }
    let entities = extract(&memory.content);
    if entities.people.is_empty() && entities.topics.is_empty() {
        return Ok(());
    }
    let target = db.query_row(
        "SELECT id FROM graph_nodes WHERE memory_id=?1",
        [memory.id],
        |r| r.get::<_, i64>(0),
    )?;
    let mut node = db.prepare_cached(
        "INSERT INTO graph_nodes(namespace,kind,node_key,label) VALUES (?1,?2,?3,?4)
         ON CONFLICT(namespace,node_key) DO UPDATE SET label=graph_nodes.label RETURNING id",
    )?;
    let mut edge = db.prepare_cached(
        "INSERT INTO graph_edges(source_id,target_id,relation,origin,memory_id,revision,weight,confidence)
         VALUES (?1,?2,?3,'auto',?4,?5,1,?6) ON CONFLICT DO NOTHING",
    )?;
    let mut people = Vec::<i64>::new();
    for (kind, relation, labels) in [
        ("person", "mentioned_in", entities.people),
        ("topic", "describes", entities.topics),
    ] {
        for (name, label) in labels {
            let key = format!("auto:{kind}:{name}");
            let id: i64 = node.query_row(params![namespace, kind, key, label], |r| r.get(0))?;
            edge.execute(params![
                id,
                target,
                relation,
                memory.id,
                memory.revision,
                0.85
            ])?;
            if kind == "person" {
                for &other in &people {
                    edge.execute(params![
                        id.min(other),
                        id.max(other),
                        "co_occurs_with",
                        memory.id,
                        memory.revision,
                        0.7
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
               max(min(e.weight,1.0) * e.confidence) AS confidence
        FROM nodes CROSS JOIN graph_nodes n ON n.id=nodes.node
          CROSS JOIN graph_edges e ON e.source_id=n.id
          JOIN graph_nodes t ON t.id=e.target_id AND t.memory_id=e.memory_id AND t.namespace=n.namespace
        WHERE n.memory_id IS NULL AND (n.namespace=:local OR ((:all_sources OR :grants IS NOT NULL) AND n.namespace=:base))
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
    fn entities_share_only_their_namespace_and_follow_the_original() -> Result<()> {
        let store = Store::open(Path::new(":memory:"), "main".into())?;
        let text = "@Nori 和 @Kira 读了《星图》 #阅读";
        let a = store.write(text, "summary", 0.4)?;
        store.write(text, "summary", 0.4)?;
        let b = store.write("@nori #阅读", "fact", 0.5)?;
        let (other, _) = store.remember("\0astrbot:other", "chat", "@Nori #阅读", &[])?;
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
                .forget_batch("\0astrbot:other", "chat")?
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
    fn graph_recall_checks_grants_revision_date_and_strict_mode() -> Result<()> {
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
                    namespace: "\0astrbot:chat",
                    history_sources: &[source.to_owned()],
                    all_history_sources: false,
                    linked_scope: link,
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
            store.get_granted(
                SearchScope {
                    namespace: "\0astrbot:chat",
                    history_sources: &[source.to_owned()],
                    all_history_sources: false,
                    linked_scope: link,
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
    fn labels_are_bounded_and_do_not_create_global_identities() {
        let data = extract("a@example.net\n用户：我喜欢阅读。小明和小红喜欢咖啡。话题：夜游");
        assert_eq!(
            data.people.keys().cloned().collect::<Vec<_>>(),
            ["小明", "小红"]
        );
        assert!(data.topics.contains_key("咖啡") && data.topics.contains_key("夜游"));
        let many = extract(
            &(0..100)
                .map(|i| format!("@person{i} #topic{i} "))
                .collect::<String>(),
        );
        assert!(
            many.people.len() <= MAX_PEOPLE
                && many.people.len() + many.topics.len() <= MAX_ENTITIES
        );
    }
}
