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
            5 => ensure!(
                !db.prepare("PRAGMA foreign_key_check")?.exists([])?,
                "foreign key violation during memory migration"
            ),
            _ => {}
        }
    }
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
            "SELECT batch_id,profile_adapter,multi_author FROM astrbot_batches ORDER BY batch_id",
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
        db.prepare("SELECT 1 FROM astrbot_batches WHERE memory_id=14 AND origin IS NULL")?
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
            "SELECT 1 FROM astrbot_source_fts f JOIN astrbot_sources s ON s.seq=f.rowid
         JOIN astrbot_batches b USING(namespace,batch_id) JOIN memories m ON m.id=b.memory_id
         WHERE astrbot_source_fts MATCH 'green' AND s.seq=91 AND s.content='green tea'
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
