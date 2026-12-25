use std::{ffi::OsString, fs, path::Path, time::Duration};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, backup::Backup};
use tempfile::{NamedTempFile, tempdir_in};

use crate::database::{SCHEMA_VERSION, reference_schema};

/// Compare the actual tables, indexes and triggers to Engram's migrations before
/// interpreting any schema objects from the supplied database.
fn schema(db: &Connection) -> Result<Vec<(String, String, String)>> {
    let mut stmt = db.prepare(
        "SELECT type, name, sql FROM sqlite_schema WHERE sql IS NOT NULL
         AND name NOT IN ('sqlite_stat1', 'sqlite_stat4') ORDER BY type, name",
    )?;
    Ok(stmt
        .query_map([], |r| {
            // SQLite retains indentation from older inline migrations as well
            // as the checkout's line endings. Engram DDL has no multiline literals.
            let ddl = r
                .get::<_, String>(2)?
                .lines()
                .map(str::trim)
                .collect::<Vec<_>>()
                .join("\n");
            Ok((r.get(0)?, r.get(1)?, ddl))
        })?
        .collect::<rusqlite::Result<_>>()?)
}

#[test]
fn fresh_and_upgraded_databases_match_all_supported_snapshots() -> Result<()> {
    let mut fresh = Connection::open_in_memory()?;
    crate::database::initialize(&mut fresh)?;
    validate(&fresh)?;
    let expected = schema(&fresh)?;
    for start in 1..=SCHEMA_VERSION {
        let mut db = Connection::open_in_memory()?;
        reference_schema(&db, start)?;
        if start >= 5 {
            validate(&db)?;
        }
        crate::database::initialize(&mut db)?;
        assert_eq!(schema(&db)?, expected, "upgrading v{start}");
        assert_eq!(
            db.query_row("SELECT highest FROM deleted_key_revision", [], |r| r
                .get::<_, i64>(0))?,
            0
        );
        assert!(db.pragma_query_value(None, "foreign_keys", |r| r.get::<_, bool>(0))?);
    }
    assert_eq!(
        fresh.query_row("SELECT highest FROM deleted_key_revision", [], |r| r
            .get::<_, i64>(0))?,
        0
    );
    Ok(())
}

fn validate(db: &Connection) -> Result<()> {
    let version: u32 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
    ensure!(
        (5..=SCHEMA_VERSION).contains(&version),
        "unsupported Engram backup schema version {version}"
    );
    let reference = Connection::open_in_memory()?;
    reference_schema(&reference, version)?;
    ensure!(
        schema(db)? == schema(&reference)?,
        "database schema does not match Engram v{version}"
    );
    let integrity: String = db.pragma_query_value(None, "integrity_check", |r| r.get(0))?;
    ensure!(
        integrity == "ok",
        "SQLite integrity check failed: {integrity}"
    );
    ensure!(
        !db.prepare("PRAGMA foreign_key_check")?.exists([])?,
        "SQLite foreign key check failed"
    );
    Ok(())
}

fn check_output(output: &Path) -> Result<()> {
    let name = output
        .file_name()
        .context("expected an output filename")?
        .to_string_lossy()
        .to_ascii_lowercase();
    for suffix in ["-wal", "-shm", "-journal"] {
        ensure!(
            !name.ends_with(suffix),
            "output must not be a SQLite sidecar"
        );
        let mut sidecar = OsString::from(output);
        sidecar.push(suffix);
        ensure!(
            fs::symlink_metadata(sidecar).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
            "output has an existing or inaccessible SQLite sidecar"
        );
    }
    ensure!(
        fs::symlink_metadata(output).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
        "output already exists or is inaccessible: {}",
        output.display()
    );
    Ok(())
}

fn copy_snapshot(source: &Path, stage: &Path) -> Result<NamedTempFile> {
    let mut src = Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("open snapshot source {}", source.display()))?;
    src.busy_timeout(Duration::from_secs(5))?;
    // Pin the WAL snapshot across backup steps even when writers commit between them.
    let read_tx = src.transaction()?;
    read_tx.query_row("SELECT count(*) FROM sqlite_schema", [], |_| Ok(()))?;
    let temporary = NamedTempFile::new_in(stage)?;
    {
        let mut dest =
            Connection::open_with_flags(temporary.path(), OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        Backup::new(&read_tx, &mut dest)?.run_to_completion(256, Duration::ZERO, None)?;
        read_tx.commit()?;
        validate(&dest)?;
        let mode: String = dest.query_row("PRAGMA journal_mode=DELETE", [], |r| r.get(0))?;
        ensure!(
            mode == "delete",
            "snapshot requires a standalone rollback-mode database"
        );
        dest.close().map_err(|(_, err)| err)?;
    }
    temporary.as_file().sync_all()?;
    Ok(temporary)
}

fn publish(temporary: NamedTempFile, output: &Path) -> Result<()> {
    check_output(output)?;
    temporary
        .persist_noclobber(output)
        .with_context(|| format!("publish snapshot {}", output.display()))?;
    Ok(())
}

pub fn snapshot(source: &Path, output: &Path) -> Result<()> {
    check_output(output)?;
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let stage = tempdir_in(parent)?;
    publish(copy_snapshot(source, stage.path())?, output)
}

pub fn restore(source: &Path, dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    ensure!(
        fs::symlink_metadata(dir)?.is_dir(),
        "restore destination must be a directory"
    );
    // Atomic reservation serializes restores. An interrupted reservation keeps
    // future invocations from mistaking an incomplete destination for an empty one.
    let stage = dir.join(".engram-restore");
    fs::create_dir(&stage).context("reserve restore destination")?;
    let result = (|| -> Result<()> {
        let check_empty = || -> Result<()> {
            for entry in fs::read_dir(dir)? {
                ensure!(entry?.path() == stage, "restore destination must be empty");
            }
            Ok(())
        };
        check_empty()?;
        let temporary = copy_snapshot(source, &stage)?;
        check_empty()?;
        publish(temporary, &dir.join("engram.sqlite3"))
    })();
    let cleanup = fs::remove_dir(&stage);
    result?;
    cleanup?;
    Ok(())
}
