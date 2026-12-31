use super::*;
use crate::{embedding::encode_vector, settings::Settings, store::SearchOptions};
use std::{
    path::Path,
    sync::atomic::Ordering::Acquire,
    time::{Duration, Instant},
};

fn open(path: &Path, quantize: bool) -> Result<Store> {
    let mut settings = Settings::default();
    let v = &mut settings.vector;
    v.enabled = true;
    v.embed_on_write = false;
    v.model = "index-test".into();
    v.hnsw_threshold = 32;
    v.hnsw_ef = 96;
    v.top_k = 5;
    v.candidate_limit = 3;
    v.cache_mb = 1;
    v.quantize = quantize;
    Store::open_with(path, "test".into(), settings)
}

fn insert(store: &Store, number: usize, values: &[f32]) -> Result<i64> {
    let id = store.write(&format!("document {number}"), "fact", 0.6)?.id;
    store.db.execute(
        "INSERT INTO memory_vectors VALUES(?1,'index-test',?2,?3,42)",
        params![id, values.len() as i64, encode_vector(values)],
    )?;
    Ok(id)
}

fn search(store: &Store, vector: &[f32]) -> Result<Vec<i64>> {
    let q = SearchQuery::new("query", SearchOptions::default());
    q.embedding.set(Some(vector.to_vec())).unwrap();
    let VectorRoute::Ranked(hits) = store.vector_route(SearchScope::local("test"), None, &q)?
    else {
        panic!()
    };
    Ok(hits.into_iter().map(|c| c.memory.id).collect())
}

fn wait(store: &Store) {
    let start = Instant::now();
    while store.vectors.building.load(Acquire) {
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "index was not published"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn graph_snapshot_restore_corruption_and_incremental_updates() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("index.db");
    let query = [2., 0., 0.];
    let store = open(&path, true)?;
    let first = insert(&store, 0, &query)?;
    for i in 1..80 {
        insert(&store, i, &[0., 1., i as f32])?;
    }
    assert_eq!(search(&store, &query)?, [first]);
    wait(&store);
    assert_eq!(search(&store, &query)?, [first]);
    let stats = store.vector_stats();
    assert_eq!(stats["builds"], 1);
    assert_eq!(stats["hnsw_queries"], 1);
    assert_eq!(stats["recall_at_k"], 1.0);
    drop(store);
    let store = open(&path, true)?;
    assert_eq!(search(&store, &query)?, [first]);
    wait(&store);
    assert_eq!(store.vector_stats()["restores"], 1);
    drop(store);
    let file = temp
        .path()
        .read_dir()?
        .flatten()
        .map(|e| e.path())
        .find(|p| p.to_string_lossy().contains(".hnsw-"))
        .unwrap();
    let mut bytes = std::fs::read(&file)?;
    *bytes.last_mut().unwrap() ^= 1;
    std::fs::write(&file, bytes)?;
    let writer = open(&path, true)?;
    let reader = writer.open_report_reader()?.unwrap();
    assert_eq!(search(&reader, &query)?, [first]);
    wait(&writer);
    assert_eq!(writer.vector_stats()["builds"], 1);
    assert_eq!(writer.vector_stats()["restores"], 0);
    let second = insert(&writer, 100, &[3., 0., 0.])?;
    assert_eq!(search(&reader, &query)?, [second, first]);
    // Same timestamp, same ID. An external writer must invalidate cached scores.
    let other = rusqlite::Connection::open(&path)?;
    other.execute(
        "UPDATE memory_vectors SET vector=? WHERE memory_id=?",
        params![encode_vector(&[0., 1., 0.]), first],
    )?;
    assert_eq!(search(&reader, &query)?, [second]);
    other.execute(
        "UPDATE memories SET valid_until='2000-01-01' WHERE id=?",
        [second],
    )?;
    assert!(search(&reader, &query)?.is_empty());
    other.execute("UPDATE memories SET valid_until=NULL WHERE id=?", [second])?;
    assert_eq!(search(&reader, &query)?, [second]);
    assert!(writer.delete(second)?);
    assert!(search(&reader, &query)?.is_empty());
    assert_eq!(writer.vector_stats()["builds"], 1);
    assert_eq!(writer.vector_stats()["hnsw_queries"], 5);
    Ok(())
}

#[test]
fn oversized_matrix_streams_every_batch_and_preserves_order() -> Result<()> {
    let store = open(Path::new(":memory:"), false)?;
    let mut row = vec![0.; 8192];
    row[8191] = 9.;
    let id = insert(&store, 0, &row)?;
    let mut other = vec![0.; 8192];
    other[40] = 2.;
    for i in 1..40 {
        insert(&store, i, &other)?;
    }
    assert_eq!(search(&store, &row)?, [id]);
    assert_eq!(search(&store, &other)?, [40, 39, 38, 37, 36]);
    assert_eq!(store.vector_stats()["stream_queries"], 2);
    assert_eq!(store.vector_stats()["cache_bytes"], 0);
    Ok(())
}

#[test]
fn wal_snapshot_can_finish_after_a_newer_cache_is_published() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let store = open(&temp.path().join("view.db"), false)?;
    let reader = store.open_report_reader()?.unwrap();
    let first = insert(&store, 0, &[1., 2.])?;
    let snapshot = reader.db.unchecked_transaction()?;
    assert_eq!(search(&reader, &[1., 2.])?, [first]);
    let next = insert(&store, 1, &[1., 2.])?;
    assert_eq!(search(&store, &[1., 2.])?, [next, first]);
    assert_eq!(search(&reader, &[1., 2.])?, [first]);
    drop(snapshot);
    assert_eq!(search(&reader, &[1., 2.])?, [next, first]);
    store.update(first, "changed while vector writes disabled")?;
    assert_eq!(search(&reader, &[1., 2.])?, [next]);
    Ok(())
}

#[test]
fn collection_cache_rechecks_membership_revision_time_and_deletion() -> Result<()> {
    let store = open(Path::new(":memory:"), false)?;
    let id = insert(&store, 1, &[1., 0.])?;
    store.db.execute(
        "UPDATE memories SET logical_key='livingmemory/archive/atom/1' WHERE id=?",
        [id],
    )?;
    let recall = |name: &str| -> Result<Vec<i64>> {
        let collections = [name.to_owned()];
        let scope = SearchScope {
            collections: &collections,
            ..SearchScope::local("empty")
        };
        let q = SearchQuery::new("test", SearchOptions::default());
        q.embedding.set(Some(vec![1., 0.])).unwrap();
        let VectorRoute::Ranked(hits) = store.vector_route(scope, None, &q)? else {
            panic!()
        };
        Ok(hits.into_iter().map(|c| c.memory.id).collect())
    };
    assert!(recall("a")?.is_empty());
    store.db.execute(
        "INSERT INTO history_collections VALUES('a',?1,1,NULL)",
        [id],
    )?;
    assert_eq!(recall("a")?, [id]);
    assert!(recall("A")?.is_empty());
    store.db.execute(
        "UPDATE history_collections SET expires_at=unixepoch()-1",
        [],
    )?;
    assert!(recall("a")?.is_empty());
    store
        .db
        .execute("UPDATE history_collections SET expires_at=NULL", [])?;
    assert_eq!(recall("a")?, [id]);
    store
        .db
        .execute("UPDATE memories SET revision=revision+1 WHERE id=?", [id])?;
    assert!(recall("a")?.is_empty());
    store
        .db
        .execute("UPDATE history_collections SET memory_revision=2", [])?;
    assert_eq!(recall("a")?, [id]);
    store.db.execute("DELETE FROM history_collections", [])?;
    assert!(recall("a")?.is_empty());
    Ok(())
}

#[test]
fn replay_tracks_history_links_and_rebuilds_after_missing_changes() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let store = open(&temp.path().join("links.db"), false)?;
    let reader = store.open_report_reader()?.unwrap();
    let vector = [1., 0.];
    let id = insert(&store, 1, &vector)?;
    store.db.execute(
        "UPDATE memories SET logical_key='livingmemory/source/1' WHERE id=?",
        [id],
    )?;
    let sources = [String::from("source")];
    let recall = |linked| -> Result<Vec<i64>> {
        let scope = SearchScope {
            namespace: "empty",
            history_sources: &sources,
            all_history_sources: false,
            linked_scope: Some(linked),
            ..Default::default()
        };
        let q = SearchQuery::new("query", SearchOptions::default());
        q.embedding.set(Some(vector.to_vec())).unwrap();
        let VectorRoute::Ranked(hits) = reader.vector_route(scope, None, &q)? else {
            panic!()
        };
        Ok(hits.into_iter().map(|c| c.memory.id).collect())
    };
    assert!(recall("a")?.is_empty());
    store.db.execute(
        "INSERT INTO history_scope_links VALUES('import',?1,1,'a')",
        [id],
    )?;
    assert_eq!(recall("a")?, [id]);
    assert!(recall("b")?.is_empty());
    store
        .db
        .execute("UPDATE history_scope_links SET scope_key='b'", [])?;
    assert!(recall("a")?.is_empty());
    assert_eq!(recall("b")?, [id]);
    store
        .db
        .execute("UPDATE memories SET revision=2 WHERE id=?", [id])?;
    assert!(recall("b")?.is_empty());
    // Miss the relink entirely. Only another memory's changes remain in the log.
    store.db.execute_batch(
        "UPDATE history_scope_links SET memory_revision=2;
        WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<4100)
        INSERT INTO vector_changes(memory_id) SELECT 100+i FROM n;",
    )?;
    assert_eq!(
        store
            .db
            .query_row("SELECT count(*) FROM vector_changes", [], |r| r
                .get::<_, i64>(0))?,
        4096
    );
    assert_eq!(recall("b")?, [id]);
    store.db.execute("DELETE FROM history_scope_links", [])?;
    assert!(recall("b")?.is_empty());
    Ok(())
}

#[test]
fn incremental_top_k_matches_exact_scan_during_continuous_writes() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let store = open(&temp.path().join("updates.db"), false)?;
    let mut reader = store.open_report_reader()?.unwrap();
    reader.settings.vector.hnsw_threshold = 0;
    let query = [1., 0.];
    let q = SearchQuery::new("query", SearchOptions::default());
    for i in 0..96 {
        insert(&store, i, &[1., i as f32 / 100.])?;
    }
    for i in 0..64 {
        let id = (i * 17 % 96 + 1) as i64;
        match i % 4 {
            0 => {
                store.db.execute(
                    "UPDATE memory_vectors SET vector=? WHERE memory_id=?",
                    params![encode_vector(&[1., 0.]), id],
                )?;
            }
            1 => {
                store.db.execute(
                    "UPDATE memories SET valid_until='1990-01-01' WHERE id=?",
                    [id],
                )?;
            }
            2 => {
                insert(&store, i + 96, &[1., 0.])?;
            }
            _ => {
                store.delete(id)?;
            }
        }
        let filter = reader.vector_filter(SearchScope::local("test"), None, &q, 2)?;
        let streamed = reader.stream_vectors(&filter, &query, 1 << 20)?;
        assert_eq!(search(&reader, &query)?, streamed, "write {i}");
    }
    Ok(())
}

#[test]
fn upgrade_indexes_vectors_without_changing_the_original_bytes() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("upgrade.db");
    let db = rusqlite::Connection::open(&path)?;
    crate::database::reference_schema(&db, 17)?;
    db.execute("INSERT INTO memories(namespace,kind,content,normalized,terms,importance) VALUES ('test','fact','v','v','v',0.4)",[])?;
    let blob = encode_vector(&[2., 3., 4.]);
    db.execute(
        "INSERT INTO memory_vectors VALUES(1,'index-test',3,?1,0)",
        [&blob],
    )?;
    drop(db);
    let store = open(&path, false)?;
    assert_eq!(search(&store, &[2., 3., 4.])?, [1]);
    assert_eq!(
        store
            .db
            .query_row("SELECT vector FROM memory_vectors", [], |r| r
                .get::<_, Vec<u8>>(0))?,
        blob
    );
    assert_eq!(
        store
            .db
            .query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))?,
        "ok"
    );
    Ok(())
}
