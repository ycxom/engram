use std::{
    fs,
    path::Path,
    process::{Command, Output, Stdio},
};

use anyhow::{Result, ensure};
use rusqlite::Connection;
use tempfile::{TempDir, tempdir_in};

fn test_directory() -> Result<TempDir> {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR"));
    fs::create_dir_all(root)?;
    Ok(tempdir_in(root)?)
}

fn cli(dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_engram"));
    cmd.current_dir(dir).env("TOKIO_WORKER_THREADS", "1");
    cmd
}

fn success(output: Output) -> Result<()> {
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn setup(dir: &Path, version: usize) -> Result<Connection> {
    fs::write(
        dir.join("engram.json"),
        r#"{"db":"live.sqlite3","namespace":"alpha"}"#,
    )?;
    let db = Connection::open(dir.join("live.sqlite3"))?;
    db.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; PRAGMA foreign_keys=OFF;",
    )?;
    let legacy = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/database/migrations/legacy");
    for step in 1..=version {
        let migration = fs::read_to_string(legacy.join(format!("v{step:02}.sql")))?;
        db.execute_batch(
            &migration
                .replace("\r\n", "\n")
                .replace('\n', "\r\n          "),
        )?;
    }
    db.execute_batch("PRAGMA foreign_keys=ON;
        BEGIN;
        INSERT INTO memories(id,namespace,kind,content,normalized,terms,importance,logical_key) VALUES
            (41,'alpha','summary','first','first','first',0.5,'timeline'),
            (82,'beta','fact','private','private','private',0.8,'timeline');
        UPDATE memories SET content='second',terms='second',normalized='second',revision=2 WHERE id=41;
        INSERT INTO astrbot_batches VALUES('alpha','batch-7',41);
        INSERT INTO astrbot_sources(seq,namespace,batch_id,message_id,role,content) VALUES(777,'alpha','batch-7','msg-9','user','evidence');
        INSERT INTO astrbot_source_fts(rowid,terms) VALUES(777,'evidence');
        COMMIT;")?;
    if version == 6 {
        db.execute_batch(
            "UPDATE memories SET valid_from='2025-02-01', valid_until='2025-03-01' WHERE id=41;",
        )?;
    }
    Ok(db)
}

#[test]
fn online_backup_restores_one_committed_snapshot_with_stable_ids_and_provenance() -> Result<()> {
    for version in [5, 6] {
        let dir = test_directory()?;
        let live = setup(dir.path(), version)?;
        // Keep the writer open with newer, uncommitted rows in WAL. A checkpoint or
        // copying only the database file cannot produce the expected committed state.
        live.execute_batch("BEGIN IMMEDIATE; UPDATE memories SET content='pending',revision=3 WHERE id=41;
            INSERT INTO memories(namespace,kind,content,normalized,terms,importance) VALUES('alpha','fact','pending','pending','pending',1);")?;
        success(
            cli(dir.path())
                .args(["backup", "--output", "snapshot.sqlite3"])
                .output()?,
        )?;
        live.execute_batch("COMMIT;")?;
        fs::create_dir(dir.path().join("restored"))?;
        let restore_args = ["restore", "--input", "snapshot.sqlite3", "--to", "restored"];
        let mut a = cli(dir.path())
            .args(restore_args)
            .stderr(Stdio::null())
            .spawn()?;
        let mut b = cli(dir.path())
            .args(restore_args)
            .stderr(Stdio::null())
            .spawn()?;
        assert_ne!(a.wait()?.success(), b.wait()?.success());
        assert_eq!(fs::read_dir(dir.path().join("restored"))?.count(), 1);
        let db = Connection::open(dir.path().join("restored/engram.sqlite3"))?;
        let query = |sql: &str| db.query_row(sql, [], |r| r.get::<_, i64>(0));
        assert_eq!(query("PRAGMA user_version")?, version as i64);
        if version == 6 {
            assert_eq!(
                query(
                    "SELECT id FROM memories WHERE valid_from='2025-02-01' AND valid_until='2025-03-01'"
                )?,
                41
            );
        }
        assert_eq!(query("SELECT count(*) FROM memories")?, 2);
        assert_eq!(
            query(
                "SELECT id FROM memories WHERE namespace='alpha' AND logical_key='timeline' AND content='second' AND revision=2"
            )?,
            41
        );
        assert_eq!(
            query(
                "SELECT id FROM memories WHERE namespace='beta' AND logical_key='timeline' AND content='private'"
            )?,
            82
        );
        assert_eq!(
            query("SELECT memory_id FROM memory_versions WHERE content='first' AND revision=1")?,
            41
        );
        assert_eq!(
            query(
                "SELECT b.memory_id FROM astrbot_sources s JOIN astrbot_batches b USING(namespace,batch_id) WHERE s.seq=777 AND s.message_id='msg-9' AND s.role='user' AND s.content='evidence' AND s.namespace='alpha' AND s.batch_id='batch-7'"
            )?,
            41
        );
        assert_eq!(
            query(
                "SELECT rowid FROM astrbot_source_fts WHERE astrbot_source_fts MATCH 'evidence'"
            )?,
            777
        );
        assert_eq!(
            query("SELECT rowid FROM memory_fts WHERE memory_fts MATCH 'second'")?,
            41
        );
        assert_eq!(
            live.query_row("SELECT revision FROM memories WHERE id=41", [], |r| r
                .get::<_, i64>(0))?,
            3
        );
        assert!(
            !cli(dir.path())
                .args(["backup", "--output", "snapshot.sqlite3"])
                .output()?
                .status
                .success()
        );
    }
    Ok(())
}

#[test]
fn committed_writes_continue_while_copying_a_live_database() -> Result<()> {
    let dir = test_directory()?;
    let live = setup(dir.path(), 6)?;
    let mut backup = cli(dir.path())
        .args(["backup", "--output", "snapshot"])
        .spawn()?;
    let mut commits = 0;
    let exit = loop {
        // A revision and its application-level evidence must appear together.
        live.execute_batch("BEGIN IMMEDIATE;
            UPDATE memories SET revision=revision+1 WHERE id=41;
            INSERT INTO astrbot_sources(namespace,batch_id,message_id,role,content)
            SELECT 'alpha','batch-7',printf('rev-%d',revision),'user','update' FROM memories WHERE id=41;
            COMMIT;")?;
        commits += 1;
        if let Some(exit) = backup.try_wait()? {
            break exit;
        }
    };
    ensure!(exit.success(), "online backup exited with {exit}");
    let db = Connection::open(dir.path().join("snapshot"))?;
    let (revision, evidence, history): (i64, i64, i64) = db.query_row(
        "SELECT revision, (SELECT count(*) FROM astrbot_sources WHERE message_id LIKE 'rev-%'),
         (SELECT count(*) FROM memory_versions WHERE memory_id=41) FROM memories WHERE id=41",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    assert_eq!(revision, evidence + 2);
    assert_eq!(revision, history + 1);
    assert!((2..=2 + commits).contains(&revision));
    Ok(())
}

#[test]
fn refuses_invalid_snapshots_and_preserves_existing_files() -> Result<()> {
    let dir = test_directory()?;
    let live = setup(dir.path(), 5)?;
    let restore = |source: &str| -> Result<String> {
        let result = cli(dir.path())
            .args(["restore", "--input", source, "--to", "restore"])
            .output()?;
        ensure!(!result.status.success(), "unexpectedly restored {source}");
        Ok(String::from_utf8_lossy(&result.stderr).to_string())
    };
    fs::create_dir(dir.path().join("restore"))?;
    fs::write(dir.path().join("restore/existing"), b"unchanged")?;
    assert!(restore("live.sqlite3")?.contains("must be empty"));
    assert_eq!(fs::read(dir.path().join("restore/existing"))?, b"unchanged");
    fs::remove_file(dir.path().join("restore/existing"))?;
    fs::write(dir.path().join("corrupt"), b"truncated SQLite input")?;
    restore("corrupt")?;
    let fake = Connection::open(dir.path().join("fake"))?;
    fake.execute_batch("PRAGMA user_version=5; CREATE TABLE memories(id INTEGER PRIMARY KEY)")?;
    assert!(restore("fake")?.contains("does not match Engram"));
    live.execute_batch("PRAGMA user_version=999;")?;
    assert!(restore("live.sqlite3")?.contains("unsupported"));
    live.execute_batch(
        "PRAGMA user_version=5; PRAGMA ignore_check_constraints=ON; UPDATE memories SET importance=2 WHERE id=41;",
    )?;
    assert!(restore("live.sqlite3")?.contains("integrity check failed"));
    live.execute_batch(
        "UPDATE memories SET importance=1 WHERE id=41; PRAGMA foreign_keys=OFF; DELETE FROM astrbot_batches;",
    )?;
    assert!(restore("live.sqlite3")?.contains("foreign key"));
    assert_eq!(fs::read_dir(dir.path().join("restore"))?.count(), 0);
    assert!(
        !cli(dir.path())
            .args(["backup", "--output", "bad-backup"])
            .output()?
            .status
            .success()
    );
    assert!(!dir.path().join("bad-backup").exists());
    Ok(())
}
