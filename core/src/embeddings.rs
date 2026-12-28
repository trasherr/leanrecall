//! Embeddings: a small client for OpenAI-compatible `/v1/embeddings`
//! endpoints, plus vector encoding and cosine similarity for the optional
//! semantic-search fallback. No ML runtime is ever loaded in the daemon.

use crate::config::EnrichConfig;
use crate::http;
use anyhow::{anyhow, bail, Result};
use serde_json::json;
use std::time::Duration;

fn bearer(cfg: &EnrichConfig) -> Option<&str> {
    let key = cfg.api_key.trim();
    (!key.is_empty()).then_some(key)
}

/// Embed a batch of texts using the configured endpoint. The returned vectors
/// are in the same order as `texts`.
pub fn embed_texts(cfg: &EnrichConfig, texts: &[String]) -> Result<Vec<Vec<f32>>> {
    if texts.is_empty() {
        return Ok(Vec::new());
    }
    let endpoint = cfg.endpoint.trim();
    if endpoint.is_empty() {
        bail!("[enrich].endpoint is empty");
    }
    let mut body = json!({ "input": texts });
    if !cfg.model.trim().is_empty() {
        body["model"] = json!(cfg.model.trim());
    }
    let timeout = Duration::from_secs(cfg.timeout_s.max(1));
    let resp = http::post_json_value(endpoint, &body, bearer(cfg), timeout)?;

    let data = resp
        .get("data")
        .and_then(|d| d.as_array())
        .ok_or_else(|| anyhow!("embedding response has no 'data' array"))?;

    let mut indexed: Vec<(usize, Vec<f32>)> = Vec::with_capacity(data.len());
    for (pos, item) in data.iter().enumerate() {
        let idx = item.get("index").and_then(|v| v.as_u64()).map(|v| v as usize).unwrap_or(pos);
        let arr = item
            .get("embedding")
            .and_then(|e| e.as_array())
            .ok_or_else(|| anyhow!("embedding response item {pos} has no 'embedding' array"))?;
        let mut vec = Vec::with_capacity(arr.len());
        for v in arr {
            let f = v
                .as_f64()
                .ok_or_else(|| anyhow!("embedding response item {pos} contains a non-number"))?;
            vec.push(f as f32);
        }
        if vec.is_empty() {
            bail!("embedding response item {pos} is empty");
        }
        indexed.push((idx, vec));
    }
    indexed.sort_by_key(|(i, _)| *i);

    if indexed.len() != texts.len() {
        bail!(
            "embedding endpoint returned {} vectors for {} inputs",
            indexed.len(),
            texts.len()
        );
    }
    let dim = indexed[0].1.len();
    if indexed.iter().any(|(_, v)| v.len() != dim) {
        bail!("embedding endpoint returned inconsistent vector dimensions");
    }
    Ok(indexed.into_iter().map(|(_, v)| v).collect())
}

/// Embed a single query string.
pub fn embed_query(cfg: &EnrichConfig, text: &str) -> Result<Vec<f32>> {
    let mut vecs = embed_texts(cfg, &[text.to_string()])?;
    vecs.pop().ok_or_else(|| anyhow!("embedding endpoint returned no vector"))
}

/// Encode a vector as little-endian f32 bytes for SQLite BLOB storage.
pub fn encode_vec(v: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(v.len() * 4);
    for f in v {
        out.extend_from_slice(&f.to_le_bytes());
    }
    out
}

/// Decode a BLOB written by [`encode_vec`]. Returns `None` for malformed data.
pub fn decode_vec(bytes: &[u8]) -> Option<Vec<f32>> {
    if bytes.len() % 4 != 0 || bytes.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4);
    for chunk in bytes.chunks_exact(4) {
        out.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
    }
    Some(out)
}

/// Cosine similarity. Returns 0 on dimension mismatch or zero vectors.
pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let mut dot = 0.0f32;
    let mut na = 0.0f32;
    let mut nb = 0.0f32;
    for (x, y) in a.iter().zip(b.iter()) {
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    if na <= 0.0 || nb <= 0.0 {
        return 0.0;
    }
    dot / (na.sqrt() * nb.sqrt())
}

/// Minimum cosine similarity for a vector-only hit to be included.
pub const MIN_COSINE: f32 = 0.25;

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn vector_roundtrip_and_cosine() {
        let v = vec![0.25f32, -1.5, 3.0, 0.0];
        let bytes = encode_vec(&v);
        assert_eq!(bytes.len(), 16);
        assert_eq!(decode_vec(&bytes).unwrap(), v);
        assert!(decode_vec(&[1, 2, 3]).is_none());
        assert!((cosine(&[1.0, 0.0], &[1.0, 0.0]) - 1.0).abs() < 1e-6);
        assert!((cosine(&[1.0, 0.0], &[0.0, 1.0])).abs() < 1e-6);
        assert!((cosine(&[1.0, 1.0], &[2.0, 2.0]) - 1.0).abs() < 1e-6);
        assert_eq!(cosine(&[1.0], &[1.0, 2.0]), 0.0);
        assert_eq!(cosine(&[], &[]), 0.0);
    }

    fn cfg_for(port: u16) -> EnrichConfig {
        EnrichConfig {
            enabled: true,
            endpoint: format!("http://127.0.0.1:{port}/v1/embeddings"),
            model: "test-embed".into(),
            timeout_s: 3,
            ..Default::default()
        }
    }

    fn spawn_embedding_server(body: String) -> (u16, thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut req = Vec::new();
            let mut tmp = [0u8; 4096];
            let header_end = loop {
                let n = sock.read(&mut tmp).unwrap();
                assert!(n > 0);
                req.extend_from_slice(&tmp[..n]);
                if let Some(p) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                    break p;
                }
            };
            let head = String::from_utf8_lossy(&req[..header_end]).to_lowercase();
            let cl = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            while req.len() < header_end + 4 + cl {
                let n = sock.read(&mut tmp).unwrap();
                assert!(n > 0);
                req.extend_from_slice(&tmp[..n]);
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(response.as_bytes()).unwrap();
            String::from_utf8_lossy(&req[header_end + 4..]).to_string()
        });
        (port, handle)
    }

    #[test]
    fn embed_texts_parses_and_orders_by_index() {
        let body = r#"{"data":[{"index":1,"embedding":[0.0,1.0]},{"index":0,"embedding":[1.0,0.0]}],"model":"test-embed"}"#;
        let (port, handle) = spawn_embedding_server(body.to_string());
        let cfg = cfg_for(port);
        let vecs = embed_texts(&cfg, &["a".to_string(), "b".to_string()]).unwrap();
        assert_eq!(vecs, vec![vec![1.0, 0.0], vec![0.0, 1.0]]);
        let sent = handle.join().unwrap();
        let sent_json: serde_json::Value = serde_json::from_str(&sent).unwrap();
        assert_eq!(sent_json["input"], json!(["a", "b"]));
        assert_eq!(sent_json["model"], json!("test-embed"));
    }

    #[test]
    fn embed_texts_rejects_count_mismatch() {
        let body = r#"{"data":[{"index":0,"embedding":[1.0]}]}"#;
        let (port, handle) = spawn_embedding_server(body.to_string());
        let cfg = cfg_for(port);
        let err = embed_texts(&cfg, &["a".into(), "b".into()]).unwrap_err().to_string();
        assert!(err.contains("1 vectors for 2 inputs"), "{err}");
        handle.join().unwrap();
    }

    #[test]
    fn embed_query_works() {
        let body = r#"{"data":[{"index":0,"embedding":[0.5,-0.5]}]}"#;
        let (port, handle) = spawn_embedding_server(body.to_string());
        let q = embed_query(&cfg_for(port), "blue shoes").unwrap();
        assert_eq!(q, vec![0.5, -0.5]);
        handle.join().unwrap();
    }
}
