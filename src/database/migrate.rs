use anyhow::{Result, ensure};
use rusqlite::{Connection, TransactionBehavior, params};

const BASELINE: u32 = 14;
const SCHEMA: &str = include_str!("schema.sql");
// Position n - 1 upgrades v(n - 1) to vn. Append future steps after the baseline.
const MIGRATIONS: &[&str] = &[
    include_str!("migrations/legacy/v01.sql"),
    include_str!("migrations/legacy/v02.sql"),
    include_str!("migrations/legacy/v03.sql"),
    include_str!("migrations/legacy/v04.sql"),
    include_str!("migrations/legacy/v05.sql"),
    include_str!("migrations/legacy/v06.sql"),
    include_str!("migrations/legacy/v07.sql"),
    include_str!("migrations/legacy/v08.sql"),
    include_str!("migrations/legacy/v09.sql"),
    include_str!("migrations/legacy/v10.sql"),
    include_str!("migrations/legacy/v11.sql"),
    include_str!("migrations/legacy/v12.sql"),
    include_str!("migrations/legacy/v13.sql"),
    include_str!("migrations/legacy/v14.sql"),
    include_str!("migrations/v15.sql"),
    include_str!("migrations/v16.sql"),
    include_str!("migrations/v17.sql"),
    include_str!("migrations/v18.sql"),
    include_str!("migrations/v19.sql"),
    include_str!("migrations/v20.sql"),
    include_str!("migrations/v21.sql"),
    include_str!("migrations/v22.sql"),
    include_str!("migrations/v23.sql"),
    include_str!("migrations/v24.sql"),
    include_str!("migrations/v25.sql"),
    include_str!("migrations/v26.sql"),
    include_str!("migrations/v27.sql"),
    include_str!("migrations/v28.sql"),
    include_str!("migrations/v29.sql"),
    include_str!("migrations/v30.sql"),
];
pub(crate) const SCHEMA_VERSION: u32 = MIGRATIONS.len() as u32;

fn version(db: &Connection) -> Result<u32> {
    Ok(db.pragma_query_value(None, "user_version", |row| row.get(0))?)
}

pub(crate) fn initialize(db: &mut Connection) -> Result<()> {
    db.pragma_update(None, "foreign_keys", false)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut current = version(&tx)?;
    ensure!(
        current <= SCHEMA_VERSION,
        "unsupported Engram database schema version {current}"
    );
    if current == 0 {
        ensure!(
            !tx.prepare("SELECT 1 FROM sqlite_schema WHERE name NOT GLOB 'sqlite_*'")?
                .exists([])?,
            "cannot initialize a non-empty unversioned database"
        );
        tx.execute_batch(SCHEMA)?;
        current = BASELINE;
        ensure!(version(&tx)? == current, "unexpected baseline version");
    }
    apply(&tx, current, SCHEMA_VERSION)?;
    tx.commit()?;
    db.pragma_update(None, "foreign_keys", true)?;
    Ok(())
}

// Reconstruct older backup schemas without ever executing SQL from the backup.
pub(crate) fn reference_schema(db: &Connection, target: u32) -> Result<()> {
    ensure!(
        target <= SCHEMA_VERSION,
        "unsupported schema version {target}"
    );
    db.pragma_update(None, "foreign_keys", false)?;
    apply(db, 0, target)
}

fn apply(db: &Connection, from: u32, target: u32) -> Result<()> {
    for next in from + 1..=target {
        db.execute_batch(MIGRATIONS[(next - 1) as usize])?;
        ensure!(version(db)? == next, "migration did not set version {next}");
        match next {
            4 => {
                let mut sources = db.prepare("SELECT seq, content FROM astrbot_sources")?;
                let mut insert =
                    db.prepare("INSERT INTO astrbot_source_fts(rowid, terms) VALUES (?1, ?2)")?;
                let mut rows = sources.query([])?;
                while let Some(row) = rows.next()? {
                    let seq: i64 = row.get(0)?;
                    let content = row.get_ref(1)?.as_str()?;
                    insert.execute(params![seq, crate::store::context_index(Some(content))])?;
                }
            }
            5 | 22..=30 => ensure!(
                !db.prepare("PRAGMA foreign_key_check")?.exists([])?,
                "foreign key violation during memory migration to v{next}"
            ),
            _ => {}
        }
    }
    Ok(())
}

#[test]
fn v30_does_not_infer_replies_from_existing_messages() -> Result<()> {
    let mut db = Connection::open_in_memory()?;
    reference_schema(&db, 29)?;
    db.execute_batch(
        "INSERT INTO memories(id,namespace,kind,content,normalized,terms,importance)
            VALUES(42,'room','summary','note','note','note',0.5);
         INSERT INTO memory_batches(namespace,batch_id,memory_id) VALUES('room','batch',42);
         INSERT INTO memory_sources(namespace,batch_id,message_id,role,content)
            VALUES('room','batch','m1','user','note');",
    )?;
    initialize(&mut db)?;
    initialize(&mut db)?;
    assert_eq!(version(&db)?, SCHEMA_VERSION);
    assert!(
        db.prepare("SELECT 1 FROM memory_sources WHERE namespace='room' AND message_id='m1'")?
            .exists([])?
    );
    assert!(!db.prepare("SELECT 1 FROM reply_activity")?.exists([])?);
    Ok(())
}

#[test]
fn v28_raises_profile_length_limits_and_preserves_rows() -> Result<()> {
    let mut db = Connection::open_in_memory()?;
    reference_schema(&db, 27)?;
    let hash = "a".repeat(64);
    db.execute(
        "INSERT INTO person_profiles(base,target_id,label,revision,personality,tone,automatic)
            VALUES('main','a_x','Alex','rev-1','quiet','warm',0)",
        [],
    )?;
    db.execute(
        "INSERT INTO person_profile_learning(base,target_id,provider,account,personality,tone,inconclusive_hash)
            VALUES('main','a_x','qq','123','brief','calm',?1)",
        [&hash],
    )?;

    initialize(&mut db)?;
    initialize(&mut db)?;
    assert_eq!(version(&db)?, SCHEMA_VERSION);
    assert!(
        db.prepare(
            "SELECT 1 FROM person_profiles p JOIN person_profile_learning l USING(base,target_id)
             WHERE p.target_id='a_x' AND p.revision='rev-1' AND p.personality='quiet' AND p.tone='warm'
               AND l.personality='brief' AND l.tone='calm' AND l.inconclusive_hash=?1"
        )?
        .exists([&hash])?
    );

    let ok = "字".repeat(2000);
    let over = "字".repeat(2001);
    assert_eq!(
        db.execute(
            "UPDATE person_profiles SET personality=?1, tone=?1 WHERE base='main' AND target_id='a_x'",
            [&ok],
        )?,
        1
    );
    assert_eq!(
        db.execute(
            "UPDATE person_profile_learning SET personality=?1, tone=?1 WHERE base='main' AND target_id='a_x'",
            [&ok],
        )?,
        1
    );
    assert!(
        db.execute(
            "UPDATE person_profiles SET personality=?1 WHERE base='main' AND target_id='a_x'",
            [&over],
        )
        .is_err()
    );
    assert!(
        db.execute(
            "UPDATE person_profile_learning SET tone=?1 WHERE base='main' AND target_id='a_x'",
            [&over],
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn v26_preserves_existing_people_and_only_suppresses_automatic_person_edges() -> Result<()> {
    let mut db = Connection::open_in_memory()?;
    reference_schema(&db, 25)?;
    db.execute_batch(
        "INSERT INTO memories(id,namespace,kind,content,normalized,terms,importance)
            VALUES(7,'room','summary','note','note','note',0.5);
         INSERT INTO graph_nodes(id,namespace,kind,node_key,label)
            VALUES(11,'room','person','p:a','A'),(12,'room','person','p:b','B'),
                  (13,'room','topic','t:c','C');
         INSERT INTO graph_edges(source_id,target_id,relation,origin,memory_id,revision,weight,confidence)
            SELECT 11,id,'mentioned_in','auto',7,1,1.5,0.8 FROM graph_nodes WHERE memory_id=7
            UNION ALL SELECT 11,12,'co_occurs_with','auto',7,1,1.5,0.8
            UNION ALL SELECT 11,id,'mentioned_in','livingmemory',7,1,1.5,0.8 FROM graph_nodes WHERE memory_id=7
            UNION ALL SELECT 13,id,'describes','auto',7,1,1.5,0.8 FROM graph_nodes WHERE memory_id=7;",
    )?;
    let token: String = db.query_row(
        "SELECT token FROM person_tokens WHERE node_id=11",
        [],
        |r| r.get(0),
    )?;

    initialize(&mut db)?;
    initialize(&mut db)?;
    assert_eq!(version(&db)?, SCHEMA_VERSION);
    assert!(!db.prepare("SELECT 1 FROM graph_entity_queue")?.exists([])?);
    assert!(
        db.prepare("SELECT 1 FROM person_tokens WHERE node_id=11 AND token=?1 AND confirmed=0")?
            .exists([token])?
    );
    assert_eq!(
        db.execute("UPDATE person_tokens SET confirmed=1 WHERE node_id=11", [])?,
        1
    );
    assert!(
        db.execute("UPDATE person_tokens SET confirmed=2", [])
            .is_err()
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM graph_edges WHERE method='legacy' AND suppressed_weight IS NULL
             AND weight=1.5 AND confidence=0.8",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        4
    );
    for method in [
        "explicit",
        "heuristic",
        "semantic",
        "topic",
        "cooccurrence",
        "actor",
    ] {
        assert_eq!(db.execute("UPDATE graph_edges SET method=?1", [method])?, 4);
    }
    for invalid in [
        "UPDATE graph_edges SET method='unknown'",
        "UPDATE graph_edges SET suppressed_weight=weight WHERE origin='auto' AND relation='mentioned_in'",
        "UPDATE graph_edges SET weight=0,suppressed_weight=0 WHERE relation='co_occurs_with'",
        "UPDATE graph_edges SET weight=0,suppressed_weight=weight WHERE origin='livingmemory'",
        "UPDATE graph_edges SET weight=0,suppressed_weight=weight WHERE relation='describes'",
    ] {
        assert!(db.execute(invalid, []).is_err(), "{invalid}");
    }
    assert_eq!(
        db.execute(
            "UPDATE graph_edges SET suppressed_weight=weight,weight=0
             WHERE origin='auto' AND relation IN ('mentioned_in','co_occurs_with')",
            []
        )?,
        2
    );
    assert_eq!(
        db.execute(
            "UPDATE graph_edges SET weight=suppressed_weight,suppressed_weight=NULL
             WHERE suppressed_weight=1.5 AND weight=0",
            []
        )?,
        2
    );
    Ok(())
}

#[test]
fn v26_queue_is_indexed_and_follows_memory_lifetime() -> Result<()> {
    let mut db = Connection::open_in_memory()?;
    initialize(&mut db)?;
    db.execute_batch(
        "INSERT INTO memories(id,namespace,kind,content,normalized,terms,importance,revision)
            VALUES(7,'room','summary','note','note','note',0.5,3);
         INSERT INTO graph_entity_queue(memory_id,revision) VALUES(7,3);",
    )?;
    assert!(
        db.prepare(
            "SELECT 1 FROM graph_entity_queue
         WHERE memory_id=7 AND revision=3 AND attempts=0 AND next_at=0"
        )?
        .exists([])?
    );
    assert_eq!(
        db.query_row(
            "SELECT group_concat(name,',') FROM
             (SELECT name FROM pragma_index_info('graph_entity_queue_due') ORDER BY seqno)",
            [],
            |r| r.get::<_, String>(0)
        )?,
        "next_at,memory_id"
    );
    for id in [7, 8] {
        assert!(
            db.execute(
                "INSERT INTO graph_entity_queue(memory_id,revision) VALUES(?1,4)",
                [id]
            )
            .is_err()
        );
    }
    db.execute("DELETE FROM memories WHERE id=7", [])?;
    assert!(!db.prepare("SELECT 1 FROM graph_entity_queue")?.exists([])?);
    assert!(!db.prepare("PRAGMA foreign_key_check")?.exists([])?);
    Ok(())
}

#[test]
fn v25_preserves_learning_state_and_restored_evidence() -> Result<()> {
    fn snapshot(db: &Connection, sql: &str) -> rusqlite::Result<Vec<Vec<rusqlite::types::Value>>> {
        let mut stmt = db.prepare(sql)?;
        let columns = stmt.column_count();
        stmt.query_map([], |row| (0..columns).map(|i| row.get(i)).collect())?
            .collect()
    }

    let mut db = Connection::open_in_memory()?;
    reference_schema(&db, 24)?;
    db.execute_batch(
        "PRAGMA foreign_keys=ON;
         INSERT INTO memories(id,namespace,kind,content,normalized,terms,importance)
            VALUES(7,'room','summary','summary','summary','summary',0.5);
         INSERT INTO memory_batches(namespace,batch_id,memory_id) VALUES('room','a',7),('room','b',7);
         WITH RECURSIVE ids(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ids WHERE n<12)
         INSERT INTO memory_sources(seq,namespace,batch_id,message_id,role,content)
            SELECT n,'room',CASE WHEN n=12 THEN 'b' ELSE 'a' END,n,'user','quote '||n FROM ids;
         INSERT INTO person_profiles(base,target_id,label,personality,tone)
            VALUES('base','a_x','X','',''),('base','b_y','Y','manual','');
         INSERT INTO person_profile_learning(rowid,base,target_id,provider,account,next_at,lease,failures,learned_at,personality,tone,enabled)
            VALUES(17,'base','a_x','qq','x',123,'busy',2,97,'quiet','warm',1),
                  (38,'base','b_y',NULL,NULL,456,NULL,1,NULL,'','',0);
         INSERT INTO profile_restored_evidence
            SELECT 'base','a_x',seq,7,1,printf('%064x',seq) FROM memory_sources;
         UPDATE person_profile_learning SET evidence=(
            SELECT json_group_array(json_array(seq,memory_id,revision,digest)) FROM profile_restored_evidence
         ) WHERE target_id='a_x';",
    )?;
    let queries = [
        "SELECT rowid,base,target_id,provider,account,next_at,lease,failures,learned_at,personality,tone,evidence,enabled
         FROM person_profile_learning ORDER BY rowid",
        "SELECT * FROM profile_restored_evidence ORDER BY seq",
    ];
    let before = queries
        .into_iter()
        .map(|sql| snapshot(&db, sql))
        .collect::<rusqlite::Result<Vec<_>>>()?;

    // v25 must keep all prior indexes and triggers. v26 intentionally replaces
    // graph_memory_change, so compare the v25 schema before upgrading further.
    let ddl = "SELECT name,sql FROM sqlite_schema WHERE type IN ('index','trigger') ORDER BY name";
    let original = snapshot(&db, ddl)?;
    db.pragma_update(None, "foreign_keys", false)?;
    apply(&db, 24, 25)?;
    assert_eq!(snapshot(&db, ddl)?, original);
    initialize(&mut db)?;
    initialize(&mut db)?;
    assert_eq!(version(&db)?, SCHEMA_VERSION);
    assert!(db.pragma_query_value(None, "foreign_keys", |row| row.get::<_, bool>(0))?);
    assert!(!db.prepare("PRAGMA foreign_key_check")?.exists([])?);
    assert_eq!(
        db.pragma_query_value(None, "integrity_check", |row| row.get::<_, String>(0))?,
        "ok"
    );
    for (sql, expected) in queries.into_iter().zip(before) {
        assert_eq!(snapshot(&db, sql)?, expected, "{sql}");
    }
    let confirmations = || {
        db.query_row("SELECT count(*) FROM profile_restored_evidence", [], |r| {
            r.get::<_, i64>(0)
        })
    };
    db.execute("UPDATE memory_sources SET content='edited' WHERE seq=1", [])?;
    assert_eq!(confirmations()?, 11);
    db.execute(
        "UPDATE memory_batches SET profile_sample=1 WHERE batch_id='a'",
        [],
    )?;
    assert_eq!(confirmations()?, 1);
    db.execute("DELETE FROM person_profiles WHERE target_id='a_x'", [])?;
    assert_eq!(confirmations()?, 0);
    Ok(())
}

#[test]
fn v25_accepts_up_to_96_references_and_defaults_to_an_empty_array() -> Result<()> {
    let mut db = Connection::open_in_memory()?;
    reference_schema(&db, 24)?;
    db.execute_batch(
        "INSERT INTO person_profiles(base,target_id,label,personality,tone)
            VALUES('base','a_old','X','',''),('base','a_new','Y','','');
         INSERT INTO person_profile_learning(base,target_id) VALUES('base','a_old');",
    )?;
    let update = "UPDATE person_profile_learning SET evidence=?1 WHERE target_id='a_old'";
    let evidence = |count| {
        let refs: Vec<_> = (1..=count)
            .map(|seq| (seq, 7, 1, format!("{seq:064x}")))
            .collect();
        serde_json::to_string(&refs)
    };
    assert!(db.execute(update, [evidence(13)?]).is_err());
    initialize(&mut db)?;
    assert_eq!(db.execute(update, [evidence(96)?])?, 1);
    assert!(db.execute(update, [evidence(97)?]).is_err());
    db.execute(
        "INSERT INTO person_profile_learning(base,target_id) VALUES('base','a_new')",
        [],
    )?;
    assert!(
        db.prepare(
            "SELECT 1 FROM person_profile_learning
         WHERE target_id='a_new' AND evidence='[]' AND enabled=1 AND inconclusive_hash IS NULL"
        )?
        .exists([])?
    );
    Ok(())
}

#[test]
fn v25_rejects_orphaned_restored_evidence_and_rolls_back() -> Result<()> {
    let mut db = Connection::open_in_memory()?;
    reference_schema(&db, 24)?;
    db.execute(
        "INSERT INTO profile_restored_evidence VALUES('base','a_missing',91,7,1,printf('%064x',1))",
        [],
    )?;
    let error = initialize(&mut db).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("foreign key violation during memory migration to v25")
    );
    assert_eq!(version(&db)?, 24);
    assert!(
        db.prepare("SELECT 1 FROM profile_restored_evidence WHERE seq=91")?
            .exists([])?
    );
    assert!(
        db.prepare(
            "SELECT 1 FROM sqlite_schema
         WHERE name='person_profile_learning' AND sql LIKE '%BETWEEN 0 AND 12%'"
        )?
        .exists([])?
    );
    Ok(())
}

#[test]
fn v23_changes_only_internal_keys_and_preserves_evidence_until_edit() -> Result<()> {
    let mut db = Connection::open_in_memory()?;
    reference_schema(&db, 22)?;
    let ns = "\0astrbot:[\"base\",\"astrbot:9\",\"群聊\",\"p\",\"7\"]";
    let owner = serde_json::json!(["client", ns, "astrbot:9"]).to_string();
    db.execute(
        "INSERT INTO memories(id,namespace,kind,content,normalized,terms,importance,logical_key,valid_from)
         VALUES(1,?1,'summary','a','a','a',0.5,'astrbot-batch/a','2020-01-01'),
               (2,?1,'summary','b','b','b',0.5,'astrbot-batch/b','2020-01-01'),
               (3,?1,'fact','custom','custom','custom',0.5,'memory-batch/b',NULL),
               (4,?1,'fact','keep','keep','keep',0.5,'astrbot-batch/c',NULL)", [ns])?;
    db.execute(
        "INSERT INTO astrbot_batches(namespace,batch_id,memory_id,origin,profile_sample)
         VALUES(?1,'a',1,?2,1),(?1,'b',2,NULL,0)",
        params![ns, owner],
    )?;
    db.execute(
        "INSERT INTO astrbot_sources(seq,namespace,batch_id,message_id,role,content)
         VALUES(91,?1,'a','1','user','astrbot-batch/a')",
        [ns],
    )?;
    db.execute(
        "INSERT INTO memory_feedback(memory_id,revision,owner,action,reason,source_seq,evidence_revision)
         VALUES(1,1,?1,'helpful','proof',91,1)", [&owner])?;
    db.execute(
        "INSERT INTO personal_record_versions(id,owner,kind,record_key,version,body)
         VALUES(1,?1,'fact','x',1,'{}')",
        [&owner],
    )?;
    db.execute_batch(
        "INSERT INTO personal_record_evidence VALUES(1,91,1,1);
         INSERT INTO room_terms VALUES('room',x'01','term',1,'meaning',91,1,1);
         INSERT INTO astrbot_source_fts(rowid,terms) VALUES(91,'marker');",
    )?;

    initialize(&mut db)?;
    initialize(&mut db)?;
    let current =
        crate::store::conversation_namespace("base", "astrbot:9", Some("群聊"), "p", Some("7"));
    let updated = serde_json::json!(["client", current, "astrbot:9"]).to_string();
    let keys = db
        .prepare("SELECT logical_key FROM memories WHERE namespace=?1 ORDER BY id")?
        .query_map([&current], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    assert_eq!(keys[0], "memory-batch/a");
    assert!(keys[1].starts_with("memory-batch/b/"));
    assert_eq!(&keys[2..], ["memory-batch/b", "astrbot-batch/c"]);
    assert!(
        db.prepare(
            "SELECT 1 FROM memory_sources s JOIN memory_batches b USING(namespace,batch_id)
         JOIN memory_source_fts f ON f.rowid=s.seq JOIN memory_feedback r ON r.source_seq=s.seq
         JOIN personal_record_versions p ON p.owner=r.owner JOIN room_terms t ON t.source_seq=s.seq
         WHERE s.seq=91 AND s.namespace=?1 AND b.origin=?2 AND r.owner=?2 AND r.reason='proof'
           AND p.body='{}' AND b.profile_sample=1 AND t.meaning='meaning' AND t.owner='room'
           AND s.content='astrbot-batch/a' AND memory_source_fts MATCH 'marker'"
        )?
        .exists(params![current, updated])?
    );
    assert!(
        !db.prepare("SELECT 1 FROM sqlite_schema WHERE lower(name) LIKE 'astrbot%'")?
            .exists([])?
    );
    db.execute(
        "UPDATE memory_sources SET content='edited' WHERE seq=91",
        [],
    )?;
    assert!(
        db.prepare(
            "SELECT 1 FROM memory_feedback r, personal_record_versions p, room_terms t
         WHERE r.source_seq IS NULL AND r.reason IS NULL AND p.body IS NULL
           AND t.source_seq IS NULL AND t.meaning IS NULL"
        )?
        .exists([])?
    );
    db.execute("DELETE FROM memory_batches WHERE batch_id='a'", [])?;
    assert!(!db.prepare("SELECT 1 FROM memory_source_fts")?.exists([])?);
    assert!(!db.prepare("PRAGMA foreign_key_check")?.exists([])?);
    Ok(())
}

#[test]
fn v21_upgrade_preserves_profiles_and_originals_without_selecting_samples() -> Result<()> {
    let mut db = Connection::open_in_memory()?;
    reference_schema(&db, 21)?;
    db.execute_batch(
        "INSERT INTO memories(id,namespace,kind,content,normalized,terms,importance)
            VALUES(7,'room','summary','summary','summary','summary',0.5);
         INSERT INTO astrbot_batches(namespace,batch_id,memory_id,profile_adapter,multi_author)
            VALUES('room','batch',7,'qq',1);
         INSERT INTO astrbot_sources(seq,namespace,batch_id,message_id,role,content)
            VALUES(91,'room','batch','1','user','original');
         INSERT INTO profile_authors(seq,base,provider,account,scene,revision)
            VALUES(91,'base','qq','x','group:42',1);
         INSERT INTO person_profiles(base,target_id,label,revision,personality,tone,clients,mcp,automatic)
            VALUES('base','a_x','X','rev','quiet','warm','[\"bot\"]',1,0),
                  ('base','a_y','Y','rev2','','','[]',0,1);
         INSERT INTO person_profile_learning(base,target_id,provider,account,next_at,personality,learned_at,evidence)
            VALUES('base','a_y','qq','y',123,'prior',99,'[[91,7,1,\"hash\"]]');
         INSERT INTO person_profile_exclusions(base,target_id) VALUES('base','a_z');",
    )?;
    initialize(&mut db)?;
    assert_eq!(version(&db)?, SCHEMA_VERSION);
    assert!(!db.prepare("PRAGMA foreign_key_check")?.exists([])?);
    assert!(
        !db.prepare(
            "SELECT 1 FROM pragma_table_info('person_profiles') WHERE name IN ('clients','mcp')"
        )?
        .exists([])?
    );
    assert!(
        db.prepare(
            "SELECT 1 FROM person_profiles WHERE target_id='a_x' AND revision='rev'
        AND personality='quiet' AND tone='warm' AND automatic=0"
        )?
        .exists([])?
    );
    assert!(db.prepare("SELECT 1 FROM person_profiles p JOIN person_profile_learning l USING(base,target_id)
        WHERE p.target_id='a_y' AND p.automatic=1 AND p.revision='rev2' AND l.enabled=1 AND l.next_at=123
        AND l.personality='prior' AND l.learned_at=99 AND json_extract(l.evidence,'$[0][0]')=91")?.exists([])?);
    assert!(
        db.prepare("SELECT 1 FROM person_profile_exclusions WHERE target_id='a_z'")?
            .exists([])?
    );
    assert!(db.prepare("SELECT 1 FROM memory_batches b JOIN memory_sources s USING(namespace,batch_id)
        JOIN profile_authors p USING(seq) WHERE b.profile_sample=0 AND b.profile_adapter='qq' AND b.multi_author=1
        AND p.account='x' AND s.content='original'")?.exists([])?);
    db.execute("DELETE FROM person_profiles WHERE target_id='a_y'", [])?;
    db.execute("DELETE FROM memory_batches", [])?;
    assert!(
        !db.prepare("SELECT 1 FROM person_profile_learning")?
            .exists([])?
    );
    assert!(!db.prepare("SELECT 1 FROM profile_authors")?.exists([])?);
    Ok(())
}

#[test]
fn v22_foreign_key_failure_rolls_back_the_entire_upgrade() -> Result<()> {
    let mut db = Connection::open_in_memory()?;
    reference_schema(&db, 21)?;
    db.execute(
        "INSERT INTO person_profile_learning(base,target_id) VALUES('base','a_missing')",
        [],
    )?;
    let error = initialize(&mut db).unwrap_err();
    assert!(error.to_string().contains("foreign key violation"));
    assert_eq!(version(&db)?, 21);
    assert!(
        db.prepare("SELECT clients,mcp FROM person_profiles")
            .is_ok()
    );
    assert!(
        !db.prepare(
            "SELECT 1 FROM pragma_table_info('astrbot_batches') WHERE name='profile_sample'"
        )?
        .exists([])?
    );
    Ok(())
}

#[test]
fn v20_upgrade_keeps_original_adapters_without_guessing_speakers() -> Result<()> {
    let mut db = Connection::open_in_memory()?;
    reference_schema(&db, 20)?;
    let ns = "\0astrbot:[\"base\",\"bot:99\",\"group:42\",\"p\",\"user\"]";
    db.execute(
        "INSERT INTO memories(id,namespace,kind,content,normalized,terms,importance)
        VALUES(7,?1,'summary','test','test','test',0.5)",
        [ns],
    )?;
    let personal = serde_json::json!([
        "client", ns, "actual", "group:42", "p", "user", "bot:99", null, "demo", "user"
    ]);
    let room = serde_json::json!([
        "room", "client", "base", "shared", "bot:99", "group:42", "p"
    ]);
    db.execute(
        "INSERT INTO astrbot_batches(namespace,batch_id,memory_id,origin)
        VALUES(?1,'one',7,?2),(?1,'many',7,?3),(?1,'old',7,NULL)",
        params![ns, personal.to_string(), room.to_string()],
    )?;
    initialize(&mut db)?;
    let batches = db
        .prepare(
            "SELECT batch_id,profile_adapter,multi_author FROM memory_batches ORDER BY batch_id",
        )?
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, bool>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    assert_eq!(
        batches,
        [
            ("many".into(), Some("shared".into()), true),
            ("old".into(), None, false),
            ("one".into(), Some("actual".into()), false),
        ]
    );
    assert!(!db.prepare("SELECT 1 FROM profile_authors")?.exists([])?);
    assert!(!db.prepare("PRAGMA foreign_key_check")?.exists([])?);
    Ok(())
}

#[test]
fn v19_upgrade_does_not_assign_authorship_or_manufacture_trends() -> Result<()> {
    let mut db = Connection::open_in_memory()?;
    reference_schema(&db, 19)?;
    db.execute_batch(
        "INSERT INTO memories(id,namespace,kind,content,normalized,terms,importance)
            VALUES(14,'chat','summary','test','test','test',0.5);
         INSERT INTO astrbot_batches(namespace,batch_id,memory_id) VALUES('chat','prior',14);
         INSERT INTO relationship_states(owner,familiarity,affinity,trust,recent_mood,interaction_count,last_interaction_at,revision)
            VALUES('client',10,5,30,-20,3,1700000000,3);",
    )?;
    initialize(&mut db)?;
    assert!(
        db.prepare("SELECT 1 FROM memory_batches WHERE memory_id=14 AND origin IS NULL")?
            .exists([])?
    );
    assert!(
        db.prepare(
            "SELECT 1 FROM relationship_states WHERE owner='client' AND revision=3 AND trust=30"
        )?
        .exists([])?
    );
    for table in [
        "relationship_daily",
        "relationship_events",
        "conversation_policy",
        "episode_followups",
    ] {
        assert!(!db.prepare(&format!("SELECT 1 FROM {table}"))?.exists([])?);
    }
    assert!(!db.prepare("PRAGMA foreign_key_check")?.exists([])?);
    Ok(())
}

#[test]
fn v16_upgrade_keeps_profiles_and_sources_without_guessing_event_metadata() -> Result<()> {
    let mut db = Connection::open_in_memory()?;
    reference_schema(&db, 16)?;
    db.execute_batch(
        "INSERT INTO memories(id,namespace,kind,content,normalized,terms,importance,revision)
           VALUES(42,'room','summary','tea','tea','tea',0.5,3);
         INSERT INTO astrbot_batches(namespace,batch_id,memory_id) VALUES('room','batch',42);
         INSERT INTO astrbot_sources(seq,namespace,batch_id,message_id,role,content)
           VALUES(91,'room','batch','m1','user','green tea');
         INSERT INTO astrbot_source_fts(rowid,terms) VALUES(91,'green tea');
         INSERT INTO person_profiles(base,target_id,label,personality,tone,clients,mcp)
           VALUES('base','a_demo','speaker','quiet','brief','[\"demo\"]',0);
         INSERT INTO person_profile_learning(base,target_id,next_at) VALUES('base','a_demo',123);",
    )?;
    initialize(&mut db)?;
    assert_eq!(version(&db)?, SCHEMA_VERSION);
    assert!(
        db.prepare(
            "SELECT 1 FROM memory_source_fts f JOIN memory_sources s ON s.seq=f.rowid
         JOIN memory_batches b USING(namespace,batch_id) JOIN memories m ON m.id=b.memory_id
         WHERE memory_source_fts MATCH 'green' AND s.seq=91 AND s.content='green tea'
            AND s.actor_node_id IS NULL AND s.occurred_at IS NULL AND m.id=42 AND m.revision=3
            AND b.profile_adapter IS NULL AND b.multi_author=0 AND NOT EXISTS(SELECT 1 FROM profile_authors)",
        )?
        .exists([])?
    );
    assert!(
        db.prepare(
            "SELECT 1 FROM person_profiles p JOIN person_profile_learning l USING(base,target_id)
         WHERE p.target_id='a_demo' AND p.tone='brief' AND l.next_at=123 AND p.automatic=0",
        )?
        .exists([])?
    );
    assert!(!db.prepare("PRAGMA foreign_key_check")?.exists([])?);
    Ok(())
}
