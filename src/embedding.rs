//! OpenAI-compatible embedding client.
//!
//! Configuration is read strictly from [`EmbedderConfig`] fields; this module
//! never reads environment variables (project rule: config comes from files).

use std::time::Duration;

use serde_json::{Value, json};

use crate::settings::ApiFormat;

/// Provider abstraction so the store can be tested without network access.
pub trait EmbeddingProvider: Send + Sync {
    /// Embeds each text and returns one vector per input, in input order.
    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, String>;
}

impl EmbeddingProvider for EmbedderConfig {
    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, String> {
        self.embed_texts(texts)
    }
}

/// Default per-request timeout in seconds.
pub const DEFAULT_TIMEOUT_SECONDS: u64 = 30;
/// Default number of texts sent per request.
pub const DEFAULT_BATCH_SIZE: usize = 32;

/// Configuration for an OpenAI-compatible or Gemini native embeddings endpoint.
pub struct EmbedderConfig {
    /// Wire protocol (`openai` or `gemini`).
    pub api_format: ApiFormat,
    /// Service base URL; a trailing "/" is allowed but not required.
    pub base_url: String,
    /// API key; when empty no auth header is sent.
    pub api_key: String,
    /// Embedding model name.
    pub model: String,
    /// Optional output dimensionality (`dimensions` / `outputDimensionality` request parameter).
    pub dimensions: Option<usize>,
    /// Per-request timeout in seconds.
    pub timeout_seconds: u64,
    /// Number of texts per request batch.
    pub batch_size: usize,
}

impl EmbedderConfig {
    /// Builds a config with the default `openai` format, timeout (30 s) and batch size (32).
    pub fn new(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            api_format: ApiFormat::Openai,
            base_url: base_url.into(),
            api_key: api_key.into(),
            model: model.into(),
            dimensions: None,
            timeout_seconds: DEFAULT_TIMEOUT_SECONDS,
            batch_size: DEFAULT_BATCH_SIZE,
        }
    }

    /// Embeds texts in batches of `batch_size`, concatenating results in input
    /// order (within a batch items are reordered by the response `index`).
    pub fn embed_texts(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, String> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let url = match self.api_format {
            ApiFormat::Openai => endpoint_url(&self.base_url, "embeddings"),
            ApiFormat::Gemini => {
                crate::rerank::gemini_model_url(&self.base_url, &self.model, "batchEmbedContents")
            }
        };
        let mut out = Vec::with_capacity(texts.len());
        for batch in split_batches(texts, self.batch_size) {
            let body = match self.api_format {
                ApiFormat::Openai => build_embeddings_request(&self.model, self.dimensions, batch),
                ApiFormat::Gemini => {
                    build_gemini_batch_embed_request(&self.model, self.dimensions, batch)
                }
            };
            let resp = http_post_json(
                &url,
                &self.api_key,
                self.api_format,
                self.timeout_seconds,
                &body,
            )?;
            let parsed = match self.api_format {
                ApiFormat::Openai => parse_embeddings_response(&resp, batch.len())?,
                ApiFormat::Gemini => parse_gemini_batch_embed_response(&resp, batch.len())?,
            };
            out.extend(parsed);
        }
        Ok(out)
    }
}

/// Cosine similarity; returns 0.0 for zero vectors or mismatched lengths.
pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.is_empty() || a.len() != b.len() {
        return 0.0;
    }
    let mut dot = 0.0f32;
    let mut norm_a = 0.0f32;
    let mut norm_b = 0.0f32;
    for (x, y) in a.iter().zip(b.iter()) {
        dot += x * y;
        norm_a += x * x;
        norm_b += y * y;
    }
    if norm_a == 0.0 || norm_b == 0.0 {
        return 0.0;
    }
    dot / (norm_a.sqrt() * norm_b.sqrt())
}

/// Packs a vector into compact little-endian `f32` bytes for SQLite BLOB storage.
pub fn encode_vector(v: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(v.len() * 4);
    for x in v {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out
}

/// Unpacks little-endian `f32` bytes written by [`encode_vector`].
/// Trailing bytes that do not form a full `f32` are ignored.
pub fn decode_vector(b: &[u8]) -> Vec<f32> {
    b.chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

/// Builds the `/embeddings` request body (pure function, unit-testable).
pub fn build_embeddings_request(
    model: &str,
    dimensions: Option<usize>,
    texts: &[String],
) -> String {
    let mut body = json!({ "model": model, "input": texts });
    if let Some(dims) = dimensions {
        body["dimensions"] = json!(dims);
    }
    body.to_string()
}

/// Parses one batch's `/embeddings` response body: sorts `data` entries by
/// `index` and reassembles the embeddings. `expected` must equal the batch
/// size; indices must be a permutation of `0..expected`.
pub fn parse_embeddings_response(body: &str, expected: usize) -> Result<Vec<Vec<f32>>, String> {
    let value: Value =
        serde_json::from_str(body).map_err(|e| format!("invalid JSON response: {e}"))?;
    let data = value
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| "response is missing the data array".to_string())?;
    if data.len() != expected {
        return Err(format!(
            "response item count mismatch: expected {expected}, got {}",
            data.len()
        ));
    }
    let mut indexed: Vec<(usize, Vec<f32>)> = Vec::with_capacity(data.len());
    for (pos, item) in data.iter().enumerate() {
        let index = item
            .get("index")
            .and_then(Value::as_u64)
            .map(|v| v as usize)
            .ok_or_else(|| format!("item {pos} is missing a valid index"))?;
        let embedding = item
            .get("embedding")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("item {pos} is missing the embedding array"))?;
        let mut vector = Vec::with_capacity(embedding.len());
        for (dim, x) in embedding.iter().enumerate() {
            let x = x
                .as_f64()
                .ok_or_else(|| format!("item {pos} embedding value {dim} is not a number"))?;
            vector.push(x as f32);
        }
        if vector.is_empty() {
            return Err(format!("item {pos} has an empty embedding"));
        }
        indexed.push((index, vector));
    }
    indexed.sort_by_key(|(index, _)| *index);
    for (pos, (index, _)) in indexed.iter().enumerate() {
        if *index != pos {
            return Err(format!(
                "response indices are not a permutation of 0..{expected}"
            ));
        }
    }
    Ok(indexed.into_iter().map(|(_, vector)| vector).collect())
}

/// Builds a Gemini `:batchEmbedContents` request body.
pub fn build_gemini_batch_embed_request(
    model: &str,
    dimensions: Option<usize>,
    texts: &[String],
) -> String {
    let model_name = format!("models/{}", model.trim().trim_start_matches("models/"));
    let requests: Vec<Value> = texts
        .iter()
        .map(|text| {
            let mut item = json!({
                "model": model_name,
                "content": {"parts": [{"text": text}]}
            });
            if let Some(dims) = dimensions {
                item["outputDimensionality"] = json!(dims);
            }
            item
        })
        .collect();
    json!({ "requests": requests }).to_string()
}

/// Parses a Gemini `:batchEmbedContents` response body (`embeddings[i].values`).
pub fn parse_gemini_batch_embed_response(
    body: &str,
    expected: usize,
) -> Result<Vec<Vec<f32>>, String> {
    let value: Value =
        serde_json::from_str(body).map_err(|e| format!("invalid JSON response: {e}"))?;
    let embeddings = value
        .get("embeddings")
        .and_then(Value::as_array)
        .ok_or_else(|| "response is missing the embeddings array".to_string())?;
    if embeddings.len() != expected {
        return Err(format!(
            "response item count mismatch: expected {expected}, got {}",
            embeddings.len()
        ));
    }
    let mut out = Vec::with_capacity(embeddings.len());
    for (pos, item) in embeddings.iter().enumerate() {
        let values = item
            .get("values")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("item {pos} is missing the values array"))?;
        let mut vector = Vec::with_capacity(values.len());
        for (dim, x) in values.iter().enumerate() {
            let x = x
                .as_f64()
                .ok_or_else(|| format!("item {pos} embedding value {dim} is not a number"))?;
            vector.push(x as f32);
        }
        if vector.is_empty() {
            return Err(format!("item {pos} has an empty embedding"));
        }
        out.push(vector);
    }
    Ok(out)
}

/// Joins `base_url` (with or without a trailing "/") and an endpoint path.
fn endpoint_url(base_url: &str, path: &str) -> String {
    format!("{}/{}", base_url.trim_end_matches('/'), path)
}

/// Splits texts into batches of at most `batch_size` (0 is treated as 1).
fn split_batches(texts: &[String], batch_size: usize) -> Vec<&[String]> {
    texts.chunks(batch_size.max(1)).collect()
}

/// POSTs a JSON body with optional provider auth and returns the response body.
fn http_post_json(
    url: &str,
    api_key: &str,
    api_format: ApiFormat,
    timeout_seconds: u64,
    body: &str,
) -> Result<String, String> {
    let mut request = ureq::post(url)
        .set("Content-Type", "application/json")
        .timeout(Duration::from_secs(timeout_seconds));
    if !api_key.is_empty() {
        request = match api_format {
            ApiFormat::Openai => request.set("Authorization", &format!("Bearer {api_key}")),
            ApiFormat::Gemini => request.set("x-goog-api-key", api_key),
        };
    }
    match request.send_string(body) {
        Ok(resp) => resp
            .into_string()
            .map_err(|e| format!("failed to read response body: {e}")),
        Err(ureq::Error::Status(code, resp)) => {
            let detail = resp.into_string().unwrap_or_default();
            Err(format!("HTTP {code}: {detail}"))
        }
        Err(ureq::Error::Transport(t)) => Err(format!("HTTP request failed: {t}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_vec32(got: &[f32], want: &[f32]) {
        assert_eq!(got.len(), want.len(), "vector length mismatch");
        for (g, w) in got.iter().zip(want.iter()) {
            assert!(
                (g - w).abs() < 1e-6,
                "vector value mismatch: got {got:?}, want {want:?}"
            );
        }
    }

    #[test]
    fn build_request_without_dimensions() {
        let texts = vec!["a".to_string(), "b".to_string()];
        let body = build_embeddings_request("m3", None, &texts);
        let value: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(value["model"], "m3");
        assert_eq!(value["input"], json!(["a", "b"]));
        assert!(value.get("dimensions").is_none());
    }

    #[test]
    fn build_request_with_dimensions() {
        let texts = vec!["a".to_string()];
        let body = build_embeddings_request("m3", Some(64), &texts);
        let value: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(value["dimensions"], 64);
        assert_eq!(value["input"], json!(["a"]));
    }

    #[test]
    fn build_and_parse_gemini_batch_embed() {
        let texts = vec!["hello".to_string(), "world".to_string()];
        let body = build_gemini_batch_embed_request("text-embedding-004", Some(768), &texts);
        let value: Value = serde_json::from_str(&body).unwrap();
        let reqs = value["requests"].as_array().unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0]["model"], "models/text-embedding-004");
        assert_eq!(reqs[0]["content"]["parts"][0]["text"], "hello");
        assert_eq!(reqs[0]["outputDimensionality"], 768);

        let resp = r#"{"embeddings":[{"values":[0.1,0.2]},{"values":[0.3,0.4]}]}"#;
        let parsed = parse_gemini_batch_embed_response(resp, 2).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_vec32(&parsed[0], &[0.1, 0.2]);
        assert_vec32(&parsed[1], &[0.3, 0.4]);
        assert!(parse_gemini_batch_embed_response(resp, 1).is_err());
    }

    #[test]
    fn parse_response_reassembles_out_of_order_indices() {
        let fixture = r#"{"data":[
            {"embedding":[0.1,0.2],"index":1},
            {"embedding":[0.3,0.4],"index":0},
            {"embedding":[0.5,0.6],"index":2}
        ]}"#;
        let out = parse_embeddings_response(fixture, 3).unwrap();
        assert_eq!(out.len(), 3);
        assert_vec32(&out[0], &[0.3, 0.4]);
        assert_vec32(&out[1], &[0.1, 0.2]);
        assert_vec32(&out[2], &[0.5, 0.6]);
    }

    #[test]
    fn parse_response_rejects_bad_payloads() {
        assert!(parse_embeddings_response("not json", 1).is_err());
        assert!(parse_embeddings_response(r#"{"object":"list"}"#, 1).is_err());
        // count mismatch
        let short = r#"{"data":[{"embedding":[1.0],"index":0}]}"#;
        assert!(parse_embeddings_response(short, 2).is_err());
        // duplicate index is not a permutation of 0..2
        let dup = r#"{"data":[{"embedding":[1.0],"index":0},{"embedding":[2.0],"index":0}]}"#;
        assert!(parse_embeddings_response(dup, 2).is_err());
        // missing embedding
        let no_vec = r#"{"data":[{"index":0}]}"#;
        assert!(parse_embeddings_response(no_vec, 1).is_err());
        // empty embedding
        let empty = r#"{"data":[{"embedding":[],"index":0}]}"#;
        assert!(parse_embeddings_response(empty, 1).is_err());
    }

    #[test]
    fn split_batches_boundaries() {
        let texts: Vec<String> = (0..5).map(|i| i.to_string()).collect();
        let batches = split_batches(&texts, 2);
        assert_eq!(batches.len(), 3);
        assert_eq!(batches[0].len(), 2);
        assert_eq!(batches[1].len(), 2);
        assert_eq!(batches[2].len(), 1);

        let exact: Vec<String> = (0..4).map(|i| i.to_string()).collect();
        assert_eq!(split_batches(&exact, 2).len(), 2);

        let small: Vec<String> = (0..3).map(|i| i.to_string()).collect();
        assert_eq!(split_batches(&small, 10).len(), 1);
        // batch_size 0 is treated as 1
        assert_eq!(split_batches(&small, 0).len(), 3);

        let none: Vec<String> = Vec::new();
        assert!(split_batches(&none, 2).is_empty());
    }

    #[test]
    fn cosine_similarity_cases() {
        // orthogonal
        let z = cosine(&[1.0, 0.0], &[0.0, 1.0]);
        assert!(z.abs() < 1e-6, "orthogonal cosine should be 0, got {z}");
        // same direction
        let same = cosine(&[1.0, 2.0], &[2.0, 4.0]);
        assert!(
            (same - 1.0).abs() < 1e-6,
            "same direction should be 1, got {same}"
        );
        // opposite direction
        let opp = cosine(&[1.0, 0.0], &[-1.0, 0.0]);
        assert!((opp + 1.0).abs() < 1e-6, "opposite should be -1, got {opp}");
        // zero vector
        let zero = cosine(&[0.0, 0.0], &[1.0, 2.0]);
        assert!(zero.abs() < 1e-6, "zero vector should be 0, got {zero}");
        let zero_other = cosine(&[1.0, 2.0], &[0.0, 0.0]);
        assert!(zero_other.abs() < 1e-6);
        // mismatched lengths
        assert!(cosine(&[1.0], &[1.0, 2.0]).abs() < 1e-6);
    }

    #[test]
    fn encode_decode_roundtrip() {
        let v = vec![1.5f32, -2.25, 0.0, 7.25, f32::MIN_POSITIVE];
        let bytes = encode_vector(&v);
        assert_eq!(bytes.len(), v.len() * 4);
        let back = decode_vector(&bytes);
        assert_eq!(back.len(), v.len());
        for (a, b) in v.iter().zip(back.iter()) {
            assert_eq!(a.to_bits(), b.to_bits());
        }
    }

    #[test]
    fn encode_vector_is_little_endian() {
        // 1.0f32 == 0x3F800000
        assert_eq!(encode_vector(&[1.0]), vec![0x00, 0x00, 0x80, 0x3f]);
        // trailing partial bytes are ignored
        assert!(decode_vector(&[0x00, 0x00, 0x80]).is_empty());
    }
}
