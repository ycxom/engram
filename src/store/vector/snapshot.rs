//! A bounded set of discardable sidecars, never a second authority for vector data.
use super::{Metrics, hnsw::Hnsw, matrix::Matrix};
use sha2::{Digest, Sha256};
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::atomic::Ordering::Relaxed,
};

pub(super) fn path(db: Option<&str>, key: &[u8; 32]) -> Option<PathBuf> {
    db.filter(|s| !s.is_empty())
        .map(|s| PathBuf::from(format!("{s}.hnsw-{:x}", key[0] % 8)))
}

fn load(path: &Path, id: &[u8; 32], count: usize) -> Option<Hnsw> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut header = [0; 64];
    file.read_exact(&mut header).ok()?;
    if &header[..32] != id {
        return None;
    }
    let bound = count.checked_mul(320)?.checked_add(4096)?;
    let mut data = Vec::new();
    file.take(bound as u64 + 1).read_to_end(&mut data).ok()?;
    if data.len() > bound || Sha256::digest(&data)[..] != header[32..] {
        return None;
    }
    Hnsw::decode(&data, count)
}

fn save(path: &Path, id: &[u8; 32], graph: &Hnsw) -> std::io::Result<()> {
    let data = graph.encode();
    let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")))?;
    file.write_all(id)?;
    file.write_all(&Sha256::digest(&data))?;
    file.write_all(&data)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

pub(super) fn build(matrix: &Matrix, path: Option<&Path>, metrics: &Metrics) -> Hnsw {
    let target = path.map(|path| (path, matrix.fingerprint()));
    if let Some((path, id)) = &target
        && let Some(graph) = load(path, id, matrix.keys.len())
    {
        metrics.restores.fetch_add(1, Relaxed);
        return graph;
    }
    let graph = matrix.build();
    if let Some((path, id)) = target
        && save(path, &id, &graph).is_err()
    {
        crate::diagnostics::record(
            "WARN",
            "向量索引",
            "无法保存 HNSW 缓存，继续使用内存索引".into(),
        );
    }
    metrics.builds.fetch_add(1, Relaxed);
    graph
}
