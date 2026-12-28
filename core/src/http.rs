//! A tiny blocking HTTP/1.1 client for local model servers.
//!
//! The caption and embedding workers only ever talk to `http://127.0.0.1`
//! endpoints. Pulling in a full HTTP + TLS stack for that would add megabytes
//! to the binaries, so this module implements just enough: GET/POST, headers,
//! `Content-Length`, chunked responses and timeouts. HTTPS is rejected on
//! purpose - endpoints are expected to be local.

use anyhow::{anyhow, bail, Context, Result};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn json<T: serde::de::DeserializeOwned>(&self) -> Result<T> {
        serde_json::from_slice(&self.body)
            .with_context(|| format!("invalid JSON in HTTP {} response", self.status))
    }

    pub fn text_preview(&self) -> String {
        let end = self.body.len().min(400);
        String::from_utf8_lossy(&self.body[..end]).trim().to_string()
    }
}

/// POST a JSON value and parse a JSON response. Non-2xx status is an error.
pub fn post_json_value(
    url: &str,
    body: &serde_json::Value,
    bearer: Option<&str>,
    timeout: Duration,
) -> Result<serde_json::Value> {
    let payload = serde_json::to_vec(body).context("encoding JSON request body")?;
    let resp = request(
        "POST",
        url,
        &[("Content-Type", "application/json")],
        Some(&payload),
        bearer,
        timeout,
    )?;
    if !(200..300).contains(&resp.status) {
        bail!(
            "POST {} failed with HTTP {}: {}",
            redact_url(url),
            resp.status,
            resp.text_preview()
        );
    }
    resp.json()
        .with_context(|| format!("POST {} returned invalid JSON", redact_url(url)))
}

/// GET a URL, returning the HTTP status code (body discarded). Network errors are errors.
pub fn get_status(url: &str, bearer: Option<&str>, timeout: Duration) -> Result<u16> {
    let resp = request("GET", url, &[], None, bearer, timeout)?;
    Ok(resp.status)
}

/// Perform an HTTP request. `bearer` adds an `Authorization: Bearer` header.
pub fn request(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    bearer: Option<&str>,
    timeout: Duration,
) -> Result<HttpResponse> {
    let parsed = parse_http_url(url)?;
    let timeout = timeout.max(Duration::from_millis(50));
    let deadline = Instant::now() + timeout;

    let addrs: Vec<_> = (parsed.host.as_str(), parsed.port)
        .to_socket_addrs()
        .with_context(|| format!("resolving {}", parsed.host_port))?
        .collect();
    if addrs.is_empty() {
        bail!("no addresses resolved for {}", parsed.host_port);
    }

    let mut stream = None;
    let mut last_err = None;
    for addr in addrs {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match TcpStream::connect_timeout(&addr, remaining) {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let mut stream = stream.ok_or_else(|| {
        anyhow!(
            "could not connect to {}: {}",
            parsed.host_port,
            last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "timed out".to_string())
        )
    })?;
    let _ = stream.set_nodelay(true);
    let remaining = deadline
        .saturating_duration_since(Instant::now())
        .max(Duration::from_millis(50));
    stream.set_read_timeout(Some(remaining))?;
    stream.set_write_timeout(Some(remaining))?;

    let mut head = String::new();
    head.push_str(&format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nAccept: application/json\r\n",
        method, parsed.path_and_query, parsed.host_port
    ));
    if let Some(token) = bearer.filter(|t| !t.is_empty()) {
        if token.bytes().any(|b| b == b'\r' || b == b'\n') {
            bail!("invalid bearer token");
        }
        head.push_str(&format!("Authorization: Bearer {}\r\n", token));
    }
    for (name, value) in headers {
        if value.bytes().any(|b| b == b'\r' || b == b'\n') {
            bail!("invalid header value for {name}");
        }
        head.push_str(&format!("{}: {}\r\n", name, value));
    }
    if let Some(b) = body {
        head.push_str(&format!("Content-Length: {}\r\n", b.len()));
    }
    head.push_str("\r\n");

    stream
        .write_all(head.as_bytes())
        .and_then(|_| {
            if let Some(b) = body {
                stream.write_all(b)
            } else {
                Ok(())
            }
        })
        .and_then(|_| stream.flush())
        .with_context(|| format!("sending request to {}", parsed.host_port))?;
    // Do not half-close (shutdown write) here: llama-server treats the client
    // FIN as a disconnect, cancels the task and answers 200 with an empty
    // body. `Connection: close` + `Content-Length` already frame the request.

    read_response(&mut stream).with_context(|| format!("reading response from {}", parsed.host_port))
}

fn redact_url(url: &str) -> &str {
    // Only show scheme://host/path, drop userinfo/query just in case.
    url.split('?').next().unwrap_or(url)
}

struct ParsedUrl {
    host_port: String,
    host: String,
    port: u16,
    path_and_query: String,
}

fn parse_http_url(url: &str) -> Result<ParsedUrl> {
    let url = url.trim();
    let rest = if let Some(r) = url.strip_prefix("http://") {
        r
    } else if url.starts_with("https://") {
        bail!("https endpoints are not supported; use a local http:// server ({url})");
    } else if url.contains("://") {
        bail!("unsupported URL scheme in {url}");
    } else {
        bail!("endpoint must start with http:// ({url})");
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    if authority.is_empty() {
        bail!("missing host in {url}");
    }
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let end = stripped
            .find(']')
            .ok_or_else(|| anyhow!("invalid IPv6 host in {url}"))?;
        let host = &stripped[..end];
        let after = &stripped[end + 1..];
        let port = if let Some(p) = after.strip_prefix(':') {
            p.parse::<u16>().with_context(|| format!("invalid port in {url}"))?
        } else if after.is_empty() {
            80
        } else {
            bail!("invalid authority in {url}");
        };
        (host.to_string(), port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        let port = p.parse::<u16>().with_context(|| format!("invalid port in {url}"))?;
        (h.to_string(), port)
    } else {
        (authority.to_string(), 80)
    };
    if host.is_empty() {
        bail!("missing host in {url}");
    }
    Ok(ParsedUrl {
        host_port: authority.to_string(),
        host,
        port,
        path_and_query: path.to_string(),
    })
}

fn read_response(stream: &mut TcpStream) -> Result<HttpResponse> {
    let mut buf: Vec<u8> = Vec::with_capacity(4096);
    let header_end = loop {
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > 64 * 1024 {
            bail!("HTTP response headers too large");
        }
        if read_more(stream, &mut buf)? == 0 {
            bail!("connection closed before response headers were complete");
        }
    };

    let head = std::str::from_utf8(&buf[..header_end]).context("response headers are not UTF-8")?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let mut parts = status_line.split_whitespace();
    let _version = parts.next().unwrap_or("");
    let status: u16 = parts
        .next()
        .ok_or_else(|| anyhow!("malformed status line: {status_line:?}"))?
        .parse()
        .with_context(|| format!("malformed status line: {status_line:?}"))?;

    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else { continue };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim();
        if name == "content-length" {
            content_length = Some(
                value
                    .parse::<usize>()
                    .with_context(|| format!("invalid Content-Length: {value:?}"))?,
            );
        } else if name == "transfer-encoding" && value.to_ascii_lowercase().contains("chunked") {
            chunked = true;
        }
    }

    let body_start = header_end + 4;
    let body = if chunked {
        decode_chunked(stream, buf.split_off(body_start))?
    } else if let Some(len) = content_length {
        while buf.len() < body_start + len {
            if read_more(stream, &mut buf)? == 0 {
                bail!(
                    "connection closed early: got {} of {} body bytes",
                    buf.len().saturating_sub(body_start),
                    len
                );
            }
        }
        buf[body_start..body_start + len].to_vec()
    } else {
        // No framing headers: read until the server closes the connection.
        loop {
            if read_more(stream, &mut buf)? == 0 {
                break;
            }
        }
        buf[body_start..].to_vec()
    };

    Ok(HttpResponse { status, body })
}

fn decode_chunked(stream: &mut TcpStream, mut buf: Vec<u8>) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        let line_end = loop {
            if let Some(i) = find_subslice(&buf[pos..], b"\r\n") {
                break pos + i;
            }
            if buf.len() - pos > 1024 {
                bail!("invalid chunk size line");
            }
            if read_more(stream, &mut buf)? == 0 {
                bail!("unexpected end of chunked body while reading chunk size");
            }
        };
        let line = std::str::from_utf8(&buf[pos..line_end]).context("chunk size is not ASCII")?;
        let size_text = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16)
            .with_context(|| format!("invalid chunk size {size_text:?}"))?;
        pos = line_end + 2;
        if size == 0 {
            // Optional trailers until an empty line; ignore them.
            loop {
                let Some(i) = find_subslice(&buf[pos..], b"\r\n") else {
                    if read_more(stream, &mut buf)? == 0 {
                        break;
                    }
                    continue;
                };
                if i == 0 {
                    break;
                }
                pos += i + 2;
            }
            break;
        }
        while buf.len() < pos + size + 2 {
            if read_more(stream, &mut buf)? == 0 {
                bail!("unexpected end of chunked body while reading chunk data");
            }
        }
        out.extend_from_slice(&buf[pos..pos + size]);
        pos += size;
        if &buf[pos..pos + 2] != b"\r\n" {
            bail!("malformed chunk terminator");
        }
        pos += 2;
    }
    Ok(out)
}

fn read_more(stream: &mut TcpStream, buf: &mut Vec<u8>) -> Result<usize> {
    let mut tmp = [0u8; 8192];
    let n = stream.read(&mut tmp).context("socket read failed")?;
    if n > 0 {
        buf.extend_from_slice(&tmp[..n]);
    }
    Ok(n)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    /// One-shot HTTP server. Returns the bound port and a join handle yielding
    /// the raw request bytes the client sent.
    fn serve_once(response: Vec<u8>) -> (u16, thread::JoinHandle<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut req = Vec::new();
            let mut tmp = [0u8; 4096];
            let header_end;
            loop {
                let n = sock.read(&mut tmp).unwrap();
                assert!(n > 0, "client closed before sending headers");
                req.extend_from_slice(&tmp[..n]);
                if let Some(p) = find_subslice(&req, b"\r\n\r\n") {
                    header_end = p;
                    break;
                }
            }
            let head = String::from_utf8_lossy(&req[..header_end]).to_lowercase();
            let content_length = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            while req.len() < header_end + 4 + content_length {
                let n = sock.read(&mut tmp).unwrap();
                assert!(n > 0);
                req.extend_from_slice(&tmp[..n]);
            }
            sock.write_all(&response).unwrap();
            sock.flush().unwrap();
            req
        });
        (port, handle)
    }

    fn http_response(status: &str, extra_headers: &str, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{extra_headers}Connection: close\r\n\r\n{body}"
        )
        .into_bytes()
    }

    #[test]
    fn post_json_sends_body_and_auth_header() {
        let body = r#"{"choices":[{"message":{"content":"hi"}}]}"#;
        let resp = http_response("200 OK", &format!("Content-Length: {}\r\n", body.len()), body);
        let (port, handle) = serve_once(resp);
        let url = format!("http://127.0.0.1:{port}/v1/chat/completions");
        let out = post_json_value(
            &url,
            &serde_json::json!({"input": "hello"}),
            Some("secret-token"),
            Duration::from_secs(3),
        )
        .unwrap();
        assert_eq!(out["choices"][0]["message"]["content"], "hi");
        let raw = String::from_utf8(handle.join().unwrap()).unwrap();
        assert!(raw.starts_with("POST /v1/chat/completions HTTP/1.1\r\n"));
        assert!(raw.to_lowercase().contains("authorization: bearer secret-token"));
        assert!(raw.to_lowercase().contains("content-type: application/json"));
        assert!(raw.ends_with(r#"{"input":"hello"}"#));
    }

    #[test]
    fn chunked_response_is_reassembled() {
        let chunked = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        let (port, handle) = serve_once(chunked.as_bytes().to_vec());
        let resp = request("GET", &format!("http://127.0.0.1:{port}/health"), &[], None, None, Duration::from_secs(3)).unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"hello world");
        handle.join().unwrap();
    }

    #[test]
    fn non_2xx_reports_status_and_preview() {
        let body = r#"{"error":"model not loaded"}"#;
        let resp = http_response("503 Service Unavailable", &format!("Content-Length: {}\r\n", body.len()), body);
        let (port, handle) = serve_once(resp);
        let err = post_json_value(
            &format!("http://127.0.0.1:{port}/v1/embeddings"),
            &serde_json::json!({"input": ["x"]}),
            None,
            Duration::from_secs(3),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("503"), "{err}");
        assert!(err.contains("model not loaded"), "{err}");
        handle.join().unwrap();
    }

    #[test]
    fn get_status_reads_status_code() {
        let resp = http_response("200 OK", "Content-Length: 2\r\n", "ok");
        let (port, handle) = serve_once(resp);
        let code = get_status(&format!("http://127.0.0.1:{port}/health"), None, Duration::from_secs(3)).unwrap();
        assert_eq!(code, 200);
        handle.join().unwrap();
    }

    #[test]
    fn https_and_bad_schemes_are_rejected() {
        let err = request("GET", "https://example.com/x", &[], None, None, Duration::from_secs(1)).unwrap_err();
        assert!(err.to_string().contains("https"));
        assert!(parse_http_url("ftp://x/y").is_err());
        assert!(parse_http_url("127.0.0.1:8080/x").is_err());
        assert!(parse_http_url("http://127.0.0.1:99999/x").is_err());
    }

    #[test]
    fn parses_ipv6_and_default_ports() {
        let p = parse_http_url("http://[::1]:8089/v1/chat/completions").unwrap();
        assert_eq!(p.host, "::1");
        assert_eq!(p.port, 8089);
        assert_eq!(p.path_and_query, "/v1/chat/completions");
        let p = parse_http_url("http://127.0.0.1").unwrap();
        assert_eq!(p.port, 80);
        assert_eq!(p.path_and_query, "/");
    }

    #[test]
    fn connection_refused_is_an_error() {
        // Bind then drop to get a port that is (almost certainly) closed.
        let port = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let err = request("GET", &format!("http://127.0.0.1:{port}/health"), &[], None, None, Duration::from_millis(500));
        assert!(err.is_err());
    }
}
