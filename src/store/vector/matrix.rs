//! Dense normalized rows. A compact graph keeps only i8 rows and their scales.
use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};

use super::hnsw::Hnsw;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Key {
    pub id: i64,
    pub stamp: i64,
}

pub(super) struct Matrix {
    pub keys: Vec<Key>,
    pub dims: usize,
    data: Vec<f32>,
    pub packed: Option<Quantized>,
}

pub(super) fn normalize(values: &mut [f32]) {
    let norm = values
        .iter()
        .map(|&v| f64::from(v).powi(2))
        .sum::<f64>()
        .sqrt();
    if norm != 0.0 {
        for v in values {
            *v = (f64::from(*v) / norm) as f32;
        }
    }
}

// Independent accumulators let LLVM use packed multiply/add on x86-64 and ARM64
// without fast-math or requiring an architecture-specific runtime feature.
#[inline]
fn dot(a: &[f32], b: &[f32]) -> f32 {
    let (a, tail_a) = a.as_chunks::<16>();
    let (b, tail_b) = b.as_chunks::<16>();
    let mut sums = [0.0; 16];
    for (x, y) in a.iter().zip(b) {
        for j in 0..16 {
            sums[j] += x[j] * y[j];
        }
    }
    let tail = tail_a.iter().zip(tail_b).map(|(x, y)| x * y).sum::<f32>();
    (sums.into_iter().sum::<f32>() + tail).clamp(-1.0, 1.0)
}

impl Matrix {
    pub fn new(dims: usize, rows: usize) -> Self {
        Self {
            keys: Vec::with_capacity(rows),
            dims,
            data: Vec::with_capacity(rows * dims),
            packed: None,
        }
    }

    pub fn compact(dims: usize, rows: usize) -> Self {
        Self {
            keys: Vec::with_capacity(rows),
            dims,
            data: Vec::with_capacity(dims), // one reusable scratch row
            packed: Some(Quantized {
                data: Vec::with_capacity(rows * dims),
                scales: Vec::with_capacity(rows),
            }),
        }
    }

    pub fn push(&mut self, key: Key, blob: &[u8]) -> Result<()> {
        ensure!(blob.len() == self.dims * 4, "invalid stored vector length");
        let start = self.data.len();
        self.data.extend(
            blob.as_chunks::<4>()
                .0
                .iter()
                .copied()
                .map(f32::from_le_bytes),
        );
        let row = &mut self.data[start..];
        ensure!(
            row.iter().all(|v| v.is_finite()),
            "non-finite stored vector"
        );
        normalize(row);
        if let Some(q) = &mut self.packed {
            q.scales.push(pack(&mut q.data, row));
            self.data.clear();
        }
        self.keys.push(key);
        Ok(())
    }

    pub fn clear(&mut self) {
        debug_assert!(self.packed.is_none());
        self.keys.clear();
        self.data.clear();
    }

    pub fn bytes(&self) -> usize {
        self.data.capacity() * size_of::<f32>()
            + self.keys.capacity() * size_of::<Key>()
            + self.packed.as_ref().map_or(0, Quantized::bytes)
    }

    fn row(&self, i: usize) -> &[f32] {
        &self.data[i * self.dims..(i + 1) * self.dims]
    }

    pub fn build(&self) -> Hnsw {
        if let Some(q) = &self.packed {
            let row = |i: usize| &q.data[i * self.dims..(i + 1) * self.dims];
            return Hnsw::build(self.keys.len(), |i, j| {
                dot_i8(row(i), row(j)) * q.scales[i] * q.scales[j]
            });
        }
        Hnsw::build(self.keys.len(), |i, j| dot(self.row(i), self.row(j)))
    }

    // Two backups may have the same IDs and clock. Bind the graph to its actual rows.
    pub fn fingerprint(&self) -> [u8; 32] {
        let mut digest = Sha256::new();
        digest.update(self.dims.to_le_bytes());
        digest.update([self.packed.is_some() as u8]);
        for key in &self.keys {
            digest.update(key.id.to_le_bytes());
            digest.update(key.stamp.to_le_bytes());
        }
        let mut buf = Vec::with_capacity(8192);
        if let Some(q) = &self.packed {
            for chunk in q.data.chunks(8192) {
                buf.clear();
                buf.extend(chunk.iter().map(|&x| x as u8));
                digest.update(&buf);
            }
        }
        let floats = self.packed.as_ref().map_or(&self.data, |q| &q.scales);
        for chunk in floats.chunks(2048) {
            buf.clear();
            for v in chunk {
                buf.extend_from_slice(&v.to_le_bytes());
            }
            digest.update(&buf);
        }
        digest.finalize().into()
    }

    #[inline]
    pub fn score(&self, i: usize, query: &[f32]) -> f32 {
        dot(self.row(i), query)
    }
}

pub(super) struct Quantized {
    data: Vec<i8>,
    scales: Vec<f32>,
}

fn pack(data: &mut Vec<i8>, row: &[f32]) -> f32 {
    let scale = row.iter().fold(0f32, |s, &v| s.max(v.abs())) / 127.0;
    let factor = if scale == 0.0 { 0.0 } else { scale.recip() };
    data.extend(row.iter().map(|&v| (v * factor).round() as i8));
    scale
}

#[inline]
fn dot_i8(a: &[i8], b: &[i8]) -> f32 {
    // 8192 * 127^2 fits in i32.
    a.iter()
        .zip(b)
        .map(|(&x, &y)| i32::from(x) * i32::from(y))
        .sum::<i32>() as f32
}

impl Quantized {
    pub fn bytes(&self) -> usize {
        self.data.capacity() + self.scales.capacity() * 4
    }

    pub fn scorer(&self, query: &[f32]) -> impl Fn(usize) -> f32 + '_ {
        let mut q = Vec::with_capacity(query.len());
        let scale = pack(&mut q, query);
        move |i| {
            let start = i * q.len();
            dot_i8(&self.data[start..start + q.len()], &q) * self.scales[i] * scale
        }
    }
}
