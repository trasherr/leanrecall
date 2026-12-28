//! Exact-string FTS5 search, hybrid OCR + caption fusion (reciprocal rank
//! fusion) and the optional vector fallback.

use crate::config::EnrichConfig;
use crate::embeddings::{self, MIN_COSINE};
use anyhow::Result;
use rusqlite::types::Value;
use rusqlite::params_from_iter;
use serde::Serialize;
use std::collections::HashMap;

const RRF_K: f64 = 60.0;
const SNIPPET_START: &str = "\u{1}";
const SNIPPET_END: &str = "\u{2}";
const SNIPPET_ELLIPSIS: &str = "…";
const SNIPPET_TOKENS: i64 = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchMode {
    All,
    Text,
    Visual,
}

impl SearchMode {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "all" => Some(Self::All),
            "text" | "ocr" => Some(Self::Text),
            "visual" | "caption" | "captions" => Some(Self::Visual),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Text => "text",
            Self::Visual => "visual",
        }
    }
}

#[derive(Debug, Clone)]
pub struct SearchRequest {
    pub q: String,
    pub mode: SearchMode,
    pub from: Option<i64>,
    pub to: Option<i64>,
    pub app: Option<String>,
    pub limit: usize,
}

impl SearchRequest {
    pub fn new(q: impl Into<String>) -> Self {
        Self {
            q: q.into(),
            mode: SearchMode::All,
            from: None,
            to: None,
            app: None,
            limit: 50,
        }
    }
}

/// Vector fallback configuration, derived from `[enrich]`.
#[derive(Debug, Clone)]
pub struct VectorConfig {
    pub endpoint: String,
    pub model: String,
    pub stored_model: String,
    pub api_key: String,
    /// Short timeout used for query-time embedding (seconds).
    pub timeout_s: u64,
}

impl VectorConfig {
    pub fn from_enrich(cfg: &EnrichConfig, query_timeout_s: u64) -> Self {
        Self {
            endpoint: cfg.endpoint.clone(),
            model: cfg.model.clone(),
            stored_model: cfg.model_name.clone(),
            api_key: cfg.api_key.clone(),
            timeout_s: query_timeout_s.max(1),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SearchOptions {
    /// Captions from this model are searched (and shown).
    pub caption_model: String,
    pub vector: Option<VectorConfig>,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self { caption_model: "vlm".to_string(), vector: None }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchResult {
    pub id: i64,
    pub ts: i64,
    pub app: String,
    pub title: String,
    pub has_image: bool,
    /// HTML-escaped excerpt; matched terms are wrapped in `<b>...</b>`.
    pub snippet: String,
    /// Full AI caption when a caption matched (or the frame already has one).
    pub caption: Option<String>,
    /// `ocr`, `caption` and/or `semantic`.
    pub sources: Vec<String>,
    pub score: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchResponse {
    pub q: String,
    pub mode: String,
    /// True when the AND query returned few hits and OR expansion was merged in.
    pub expanded: bool,
    /// True when the vector fallback produced at least one semantic hit.
    pub vector_used: bool,
    pub results: Vec<SearchResult>,
}

/// Split a user query into terms. Quoted phrases stay together, bare words are
/// separate terms. Terms that contain no letters/digits are dropped because
/// they carry no FTS signal.
pub fn parse_terms(q: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;

    fn flush(cur: &mut String, terms: &mut Vec<String>) {
        let t = cur.trim().to_string();
        cur.clear();
        if t.chars().any(|c| c.is_alphanumeric()) {
            terms.push(t);
        }
    }

    for ch in q.chars() {
        match ch {
            '"' => {
                if in_quotes {
                    flush(&mut cur, &mut terms);
                    in_quotes = false;
                } else {
                    // Flush a bare token before the quote starts, then begin phrase.
                    flush(&mut cur, &mut terms);
                    in_quotes = true;
                }
            }
            c if c.is_whitespace() && !in_quotes => flush(&mut cur, &mut terms),
            c if c.is_control() => {}
            c => cur.push(c),
        }
    }
    flush(&mut cur, &mut terms);
    terms
}

/// Quote a term for FTS5 and make it a prefix query. Prefix matching keeps
/// exact strings working even when the tokenizer keeps trailing punctuation
/// (e.g. `C:\path\file.rs:` tokenizes as one token because `:` is a tokenchar).
fn quote_term(term: &str) -> String {
    format!("\"{}\"*", term.replace('"', "\"\""))
}

/// Build FTS5 MATCH expressions: strict AND and fallback OR.
pub fn match_expressions(terms: &[String]) -> (String, String) {
    let quoted: Vec<String> = terms.iter().map(|t| quote_term(t)).collect();
    (quoted.join(" AND "), quoted.join(" OR "))
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// Convert a raw SQLite `snippet()` result (with \x01/\x02 markers) into safe
/// HTML with `<b>` highlights. All other characters are escaped, so OCR text
/// containing HTML cannot inject markup into the UI.
pub fn render_snippet(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 16);
    for ch in raw.chars() {
        match ch {
            '\u{1}' => out.push_str("<b>"),
            '\u{2}' => out.push_str("</b>"),
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            '\n' | '\r' | '\t' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Escape plain text and truncate to `max_chars` characters for unhighlighted
/// snippets (vector fallback hits).
pub fn plain_snippet(text: &str, max_chars: usize) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = cleaned.trim();
    let mut out = String::new();
    for (i, ch) in trimmed.chars().enumerate() {
        if i >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    escape_html(&out)
}

fn append_frame_filters(sql: &mut String, values: &mut Vec<Value>, from: Option<i64>, to: Option<i64>, app: Option<&str>) {
    if let Some(from) = from {
        sql.push_str(" AND f.ts >= ?");
        values.push(Value::Integer(from));
    }
    if let Some(to) = to {
        sql.push_str(" AND f.ts < ?");
        values.push(Value::Integer(to));
    }
    if let Some(app) = app.map(str::trim).filter(|a| !a.is_empty()) {
        sql.push_str(" AND f.app = ? COLLATE NOCASE");
        values.push(Value::Text(app.to_string()));
    }
}

#[derive(Debug, Clone)]
struct RawHit {
    id: i64,
    ts: i64,
    app: String,
    title: String,
    has_image: bool,
    snippet: String,
    caption: Option<String>,
}

fn ocr_hits(
    conn: &rusqlite::Connection,
    match_expr: &str,
    from: Option<i64>,
    to: Option<i64>,
    app: Option<&str>,
    limit: usize,
) -> Result<Vec<RawHit>> {
    let mut sql = String::from(
        "SELECT f.id, f.ts, f.app, f.title, (f.path IS NOT NULL) AS has_image,
                snippet(frame_fts, -1, ?, ?, ?, ?) AS snip
         FROM frame_fts JOIN frames f ON f.id = frame_fts.rowid
         WHERE frame_fts MATCH ?",
    );
    let mut values: Vec<Value> = vec![
        Value::Text(SNIPPET_START.to_string()),
        Value::Text(SNIPPET_END.to_string()),
        Value::Text(SNIPPET_ELLIPSIS.to_string()),
        Value::Integer(SNIPPET_TOKENS),
        Value::Text(match_expr.to_string()),
    ];
    append_frame_filters(&mut sql, &mut values, from, to, app);
    sql.push_str(" ORDER BY bm25(frame_fts), f.ts DESC LIMIT ?");
    values.push(Value::Integer(limit as i64));

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(values.iter()), |r| {
        Ok(RawHit {
            id: r.get(0)?,
            ts: r.get(1)?,
            app: r.get(2)?,
            title: r.get(3)?,
            has_image: r.get::<_, i64>(4)? != 0,
            snippet: r.get(5)?,
            caption: None,
        })
    })?;
    let mut hits = Vec::new();
    for row in rows {
        hits.push(row?);
    }
    Ok(hits)
}

fn caption_hits(
    conn: &rusqlite::Connection,
    match_expr: &str,
    caption_model: &str,
    from: Option<i64>,
    to: Option<i64>,
    app: Option<&str>,
    limit: usize,
) -> Result<Vec<RawHit>> {
    let mut sql = String::from(
        "SELECT f.id, f.ts, f.app, f.title, (f.path IS NOT NULL) AS has_image,
                snippet(caption_fts, 0, ?, ?, ?, ?) AS snip,
                (SELECT c.caption FROM captions c
                  WHERE c.frame_id = caption_fts.frame_id AND c.model = caption_fts.model) AS full_caption
         FROM caption_fts JOIN frames f ON f.id = caption_fts.frame_id
         WHERE caption_fts MATCH ? AND caption_fts.model = ?",
    );
    let mut values: Vec<Value> = vec![
        Value::Text(SNIPPET_START.to_string()),
        Value::Text(SNIPPET_END.to_string()),
        Value::Text(SNIPPET_ELLIPSIS.to_string()),
        Value::Integer(SNIPPET_TOKENS),
        Value::Text(match_expr.to_string()),
        Value::Text(caption_model.to_string()),
    ];
    append_frame_filters(&mut sql, &mut values, from, to, app);
    sql.push_str(" ORDER BY bm25(caption_fts), f.ts DESC LIMIT ?");
    values.push(Value::Integer(limit as i64));

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(values.iter()), |r| {
        Ok(RawHit {
            id: r.get(0)?,
            ts: r.get(1)?,
            app: r.get(2)?,
            title: r.get(3)?,
            has_image: r.get::<_, i64>(4)? != 0,
            snippet: r.get(5)?,
            caption: r.get(6)?,
        })
    })?;
    let mut hits = Vec::new();
    for row in rows {
        hits.push(row?);
    }
    Ok(hits)
}

struct WeightedList<'a> {
    weight: f64,
    source: &'a str,
    hits: Vec<RawHit>,
}

struct Fused {
    id: i64,
    ts: i64,
    app: String,
    title: String,
    has_image: bool,
    score: f64,
    /// (weight, raw snippet with markers or already-rendered plain flag)
    snippet: Option<(f64, String)>,
    caption: Option<String>,
    sources: Vec<String>,
}

impl Fused {
    fn add_source(&mut self, src: &str) {
        if !self.sources.iter().any(|s| s == src) {
            self.sources.push(src.to_string());
        }
    }
}

fn add_rrf(map: &mut HashMap<i64, Fused>, order: &mut Vec<i64>, hit: &RawHit, source: &str, weight: f64, rank: usize) {
    let entry = map.entry(hit.id).or_insert_with(|| {
        order.push(hit.id);
        Fused {
            id: hit.id,
            ts: hit.ts,
            app: hit.app.clone(),
            title: hit.title.clone(),
            has_image: hit.has_image,
            score: 0.0,
            snippet: None,
            caption: None,
            sources: Vec::new(),
        }
    });
    entry.score += weight / (RRF_K + rank as f64 + 1.0);
    entry.add_source(source);
    if hit.caption.is_some() && entry.caption.is_none() {
        entry.caption = hit.caption.clone();
    }
    let replace = match &entry.snippet {
        None => true,
        Some((existing_weight, _)) => weight > *existing_weight,
    };
    if replace {
        entry.snippet = Some((weight, hit.snippet.clone()));
    }
}

fn fuse(lists: &[WeightedList<'_>]) -> Vec<Fused> {
    let mut map: HashMap<i64, Fused> = HashMap::new();
    let mut order: Vec<i64> = Vec::new();
    for list in lists {
        for (rank, hit) in list.hits.iter().enumerate() {
            add_rrf(&mut map, &mut order, hit, list.source, list.weight, rank);
        }
    }
    let mut out: Vec<Fused> = order.into_iter().filter_map(|id| map.remove(&id)).collect();
    sort_fused(&mut out);
    out
}

fn sort_fused(items: &mut [Fused]) {
    items.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.ts.cmp(&a.ts))
            .then_with(|| b.id.cmp(&a.id))
    });
}

struct VectorHit {
    id: i64,
    ts: i64,
    app: String,
    title: String,
    has_image: bool,
    cosine: f32,
    caption: Option<String>,
    ocr_text: Option<String>,
}

fn vector_hits(
    conn: &rusqlite::Connection,
    qvec: &[f32],
    stored_model: &str,
    caption_model: &str,
    from: Option<i64>,
    to: Option<i64>,
    app: Option<&str>,
    limit: usize,
) -> Result<Vec<VectorHit>> {
    // Stream vectors one at a time and keep only ids + scores in memory.
    let mut sql = String::from(
        "SELECT e.frame_id, e.vec
         FROM embeddings e JOIN frames f ON f.id = e.frame_id
         WHERE e.model = ?",
    );
    let mut values: Vec<Value> = vec![Value::Text(stored_model.to_string())];
    append_frame_filters(&mut sql, &mut values, from, to, app);

    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(params_from_iter(values.iter()))?;
    let mut scored: Vec<(f32, i64)> = Vec::new();
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let blob: Vec<u8> = row.get(1)?;
        let Some(vec) = embeddings::decode_vec(&blob) else { continue };
        let cos = embeddings::cosine(qvec, &vec);
        if cos >= MIN_COSINE {
            scored.push((cos, id));
        }
    }
    drop(rows);
    drop(stmt);

    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal).then_with(|| b.1.cmp(&a.1)));
    scored.truncate(limit);

    let mut out = Vec::with_capacity(scored.len());
    for (cos, id) in scored {
        let detail = conn.query_row(
            "SELECT f.id, f.ts, f.app, f.title, (f.path IS NOT NULL),
                    (SELECT caption FROM captions c WHERE c.frame_id = f.id AND c.model = ?2),
                    (SELECT text FROM frame_fts WHERE rowid = f.id)
             FROM frames f WHERE f.id = ?1",
            rusqlite::params![id, caption_model],
            |r| {
                Ok(VectorHit {
                    id: r.get(0)?,
                    ts: r.get(1)?,
                    app: r.get(2)?,
                    title: r.get(3)?,
                    has_image: r.get::<_, i64>(4)? != 0,
                    cosine: cos,
                    caption: r.get(5)?,
                    ocr_text: r.get(6)?,
                })
            },
        );
        if let Ok(hit) = detail {
            out.push(hit);
        }
    }
    Ok(out)
}

fn fuse_vectors(merged: &mut Vec<Fused>, hits: Vec<VectorHit>, weight: f64) -> bool {
    if hits.is_empty() {
        return false;
    }
    let mut index_by_id: HashMap<i64, usize> = merged.iter().enumerate().map(|(i, f)| (f.id, i)).collect();
    for (rank, hit) in hits.into_iter().enumerate() {
        let bonus = weight / (RRF_K + rank as f64 + 1.0);
        if let Some(&idx) = index_by_id.get(&hit.id) {
            let entry = &mut merged[idx];
            entry.score += bonus;
            entry.add_source("semantic");
            if entry.caption.is_none() {
                entry.caption = hit.caption;
            }
            continue;
        }
        let summary = hit
            .caption
            .clone()
            .or_else(|| hit.ocr_text.clone())
            .unwrap_or_else(|| format!("{} - {}", hit.app, hit.title));
        let snippet = format!("{}{}", PLAIN_MARKER, plain_snippet(&summary, 180));
        let mut sources = vec!["semantic".to_string()];
        // Keep sources deduped by construction for new entries.
        sources.dedup();
        index_by_id.insert(hit.id, merged.len());
        merged.push(Fused {
            id: hit.id,
            ts: hit.ts,
            app: hit.app,
            title: hit.title,
            has_image: hit.has_image,
            score: bonus * (1.0 + hit.cosine as f64 * 0.1),
            snippet: Some((weight, snippet)),
            caption: hit.caption,
            sources,
        });
    }
    // Re-rank: existing ordering changes only by added RRF bonuses.
    sort_fused(merged);
    true
}

/// Prefix that marks a snippet as already-rendered plain HTML (not raw FTS
/// markers). Control characters are stripped from OCR text, so this can never
/// collide with real data.
const PLAIN_MARKER: &str = "\u{3}";

/// Run a search: FTS on OCR text and/or AI captions, fused with reciprocal
/// rank fusion, then an optional semantic fallback against stored embeddings.
pub fn run_search(
    conn: &rusqlite::Connection,
    req: &SearchRequest,
    opts: &SearchOptions,
) -> Result<SearchResponse> {
    let q = req.q.trim().to_string();
    let limit = req.limit.clamp(1, 200);
    let mut resp = SearchResponse {
        q: q.clone(),
        mode: req.mode.as_str().to_string(),
        expanded: false,
        vector_used: false,
        results: Vec::new(),
    };

    let terms = parse_terms(&q);
    let from = req.from;
    let to = req.to;
    let app = req.app.as_deref().map(str::trim).filter(|a| !a.is_empty());

    let mut merged: Vec<Fused> = Vec::new();
    if !terms.is_empty() {
        let (and_expr, or_expr) = match_expressions(&terms);
        let want_ocr = req.mode != SearchMode::Visual;
        let want_caption = req.mode != SearchMode::Text;
        let caption_model = opts.caption_model.as_str();

        let ocr_and = if want_ocr { ocr_hits(conn, &and_expr, from, to, app, limit)? } else { Vec::new() };
        let cap_and = if want_caption { caption_hits(conn, &and_expr, caption_model, from, to, app, limit)? } else { Vec::new() };

        let unique_and: std::collections::HashSet<i64> = ocr_and
            .iter()
            .chain(cap_and.iter())
            .map(|h| h.id)
            .collect();

        let mut lists: Vec<WeightedList<'_>> = Vec::new();
        if !ocr_and.is_empty() {
            lists.push(WeightedList { weight: 1.0, source: "ocr", hits: ocr_and });
        }
        if !cap_and.is_empty() {
            lists.push(WeightedList { weight: 1.0, source: "caption", hits: cap_and });
        }

        // OR expansion when the strict query is too narrow (natural-language
        // caption queries rarely contain every word verbatim).
        if terms.len() >= 2 && unique_and.len() < limit.min(5) {
            let ocr_or = if want_ocr { ocr_hits(conn, &or_expr, from, to, app, limit)? } else { Vec::new() };
            let cap_or = if want_caption { caption_hits(conn, &or_expr, caption_model, from, to, app, limit)? } else { Vec::new() };
            if !ocr_or.is_empty() || !cap_or.is_empty() {
                resp.expanded = true;
            }
            if !ocr_or.is_empty() {
                lists.push(WeightedList { weight: 0.55, source: "ocr", hits: ocr_or });
            }
            if !cap_or.is_empty() {
                lists.push(WeightedList { weight: 0.55, source: "caption", hits: cap_or });
            }
        }

        merged = fuse(&lists);

        // Optional semantic fallback when lexical search is thin.
        if let Some(vcfg) = &opts.vector {
            if req.mode != SearchMode::Visual && merged.len() < limit.min(5) {
                let e_cfg = EnrichConfig {
                    endpoint: vcfg.endpoint.clone(),
                    model: vcfg.model.clone(),
                    api_key: vcfg.api_key.clone(),
                    timeout_s: vcfg.timeout_s.max(1),
                    ..Default::default()
                };
                match embeddings::embed_query(&e_cfg, &q) {
                    Ok(qvec) => match vector_hits(
                        conn,
                        &qvec,
                        &vcfg.stored_model,
                        &opts.caption_model,
                        from,
                        to,
                        app,
                        limit,
                    ) {
                        Ok(hits) => {
                            if fuse_vectors(&mut merged, hits, 0.8) {
                                resp.vector_used = true;
                            }
                        }
                        Err(e) => tracing::debug!(error = %e, "vector search failed"),
                    },
                    Err(e) => tracing::debug!(error = %e, "query embedding unavailable; using text search only"),
                }
            }
        }
    }

    // Safety: cap RRF scores to a sane JSON number (they are tiny fractions).
    merged.truncate(limit);
    resp.results = merged
        .into_iter()
        .map(|f| {
            let snippet = match f.snippet {
                Some((_, s)) if s.starts_with(PLAIN_MARKER) => s[PLAIN_MARKER.len()..].to_string(),
                Some((_, s)) => render_snippet(&s),
                None => String::new(),
            };
            SearchResult {
                id: f.id,
                ts: f.ts,
                app: f.app,
                title: f.title,
                has_image: f.has_image,
                snippet,
                caption: f.caption,
                sources: f.sources,
                score: f.score,
            }
        })
        .collect();
    Ok(resp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{self, insert_frame, open_memory_db, save_caption, save_embedding, FrameRecord, EmbedJob};
    use rusqlite::Connection;

    const NOW: i64 = 1_800_000_000_000;

    fn rec<'a>(ts: i64, app: &'a str, title: &'a str, text: &'a str) -> FrameRecord<'a> {
        FrameRecord {
            ts,
            monitor: 1,
            path: Some("2026/12/18/x.webp"),
            app,
            title,
            text_hash: db::text_hash(text),
            text,
            text_len: text.chars().count(),
            tiles_changed: 3,
            index_text: true,
            caption_priority: None,
        }
    }

    fn add_frame(conn: &mut Connection, ts: i64, app: &str, title: &str, text: &str) -> i64 {
        insert_frame(conn, &rec(ts, app, title, text)).unwrap()
    }

    #[test]
    fn parse_terms_handles_quotes_and_punctuation() {
        assert_eq!(parse_terms("blue shoes"), vec!["blue", "shoes"]);
        assert_eq!(parse_terms("\"blue shoes\""), vec!["blue shoes"]);
        assert_eq!(parse_terms("  ERR_CONNECTION_REFUSED  "), vec!["ERR_CONNECTION_REFUSED"]);
        assert_eq!(parse_terms("C:\\path\\file.rs"), vec!["C:\\path\\file.rs"]);
        assert_eq!(parse_terms("!!! ??? ..."), Vec::<String>::new());
        assert_eq!(parse_terms("error \"connection refused\""), vec!["error", "connection refused"]);
        assert_eq!(parse_terms("unclosed \"phrase here"), vec!["unclosed", "phrase here"]);
    }

    #[test]
    fn match_expressions_quote_every_term() {
        let terms = vec!["NOT".to_string(), "a\"b".to_string()];
        let (and, or) = match_expressions(&terms);
        assert_eq!(and, "\"NOT\"* AND \"a\"\"b\"*");
        assert_eq!(or, "\"NOT\"* OR \"a\"\"b\"*");
    }

    #[test]
    fn snippet_rendering_escapes_html_and_highlights() {
        let raw = format!("run {SNIPPET_START}<script>{SNIPPET_END} & C:\\x");
        let rendered = render_snippet(&raw);
        assert_eq!(rendered, "run <b>&lt;script&gt;</b> &amp; C:\\x");
        assert!(!rendered.contains("<script>"));
        assert_eq!(plain_snippet("a\nb & <c>", 100), "a b &amp; &lt;c&gt;");
        assert_eq!(plain_snippet("abcdefghi", 4), "abcd…");
    }

    #[test]
    fn exact_string_search_ranks_and_highlights() {
        let mut conn = open_memory_db().unwrap();
        let id1 = add_frame(&mut conn, NOW - 3000, "Code.exe", "main.rs", "Error 0x80070005 at C:\\path\\file.rs");
        let id2 = add_frame(&mut conn, NOW - 2000, "chrome.exe", "Network", "ERR_CONNECTION_REFUSED while loading page");
        let id3 = add_frame(&mut conn, NOW - 1000, "Code.exe", "notes", "nothing relevant here");

        for (q, expected) in [
            ("0x80070005", id1),
            ("C:\\path\\file.rs", id1),
            ("ERR_CONNECTION_REFUSED", id2),
        ] {
            let resp = run_search(&conn, &SearchRequest::new(q), &SearchOptions::default()).unwrap();
            assert_eq!(resp.results.len(), 1, "query {q}");
            assert_eq!(resp.results[0].id, expected, "query {q}");
            assert!(resp.results[0].snippet.contains("<b>"), "highlight for {q}: {}", resp.results[0].snippet);
            assert_eq!(resp.results[0].sources, vec!["ocr"]);
            assert!(resp.results[0].has_image);
        }
        let _ = id3;

        // HTML in OCR text must not leak into the snippet.
        let xss = add_frame(&mut conn, NOW, "chrome.exe", "x", "<img src=x onerror=alert(1)> payload_unique");
        let resp = run_search(&conn, &SearchRequest::new("payload_unique"), &SearchOptions::default()).unwrap();
        assert_eq!(resp.results[0].id, xss);
        assert!(!resp.results[0].snippet.contains("<img"));
        assert!(resp.results[0].snippet.contains("&lt;img"));
    }

    #[test]
    fn app_title_are_searchable_and_filters_apply() {
        let mut conn = open_memory_db().unwrap();
        let id1 = add_frame(&mut conn, NOW - 5000, "Code.exe", "Visual Studio Code - main.rs", "fn main() {}");
        let id2 = add_frame(&mut conn, NOW - 1000, "chrome.exe", "Rust docs", "fn main() { println! }");

        let mut req = SearchRequest::new("main");
        req.app = Some("Code.exe".into());
        let resp = run_search(&conn, &req, &SearchOptions::default()).unwrap();
        assert_eq!(resp.results.len(), 1);
        assert_eq!(resp.results[0].id, id1);

        // title match
        let resp = run_search(&conn, &SearchRequest::new("Visual"), &SearchOptions::default()).unwrap();
        assert_eq!(resp.results[0].id, id1);

        // time range [from, to)
        let mut req = SearchRequest::new("main");
        req.from = Some(NOW - 2000);
        let resp = run_search(&conn, &req, &SearchOptions::default()).unwrap();
        assert_eq!(resp.results.len(), 1);
        assert_eq!(resp.results[0].id, id2);
    }

    #[test]
    fn multi_word_query_expands_to_or_and_reports_it() {
        let mut conn = open_memory_db().unwrap();
        let id = add_frame(&mut conn, NOW, "Code.exe", "t", "the blue running shoes are on the shelf");
        // Both terms are present, but the strict query still has fewer than 5
        // hits, so the weighted OR expansion also runs (same frame, extra score).
        let resp = run_search(&conn, &SearchRequest::new("blue shoes"), &SearchOptions::default()).unwrap();
        assert!(resp.expanded);
        assert_eq!(resp.results.len(), 1);
        assert_eq!(resp.results[0].id, id);

        let resp = run_search(&conn, &SearchRequest::new("blue sneakers"), &SearchOptions::default()).unwrap();
        assert!(resp.expanded, "OR fallback should run when AND has too few hits");
        assert_eq!(resp.results.len(), 1);
        assert_eq!(resp.results[0].id, id);
    }

    #[test]
    fn phrase_query_is_strict() {
        let mut conn = open_memory_db().unwrap();
        let a = add_frame(&mut conn, NOW - 1000, "a.exe", "a", "blue running shoes");
        let _b = add_frame(&mut conn, NOW, "b.exe", "b", "shoes that are blue");
        let resp = run_search(&conn, &SearchRequest::new("\"blue shoes\""), &SearchOptions::default()).unwrap();
        assert!(resp.results.is_empty(), "phrase should not match non-adjacent words");
        assert_eq!(a, 1);
        let resp = run_search(&conn, &SearchRequest::new("\"blue running shoes\""), &SearchOptions::default()).unwrap();
        assert_eq!(resp.results.len(), 1);
        assert_eq!(resp.results[0].id, a);
    }

    #[test]
    fn hybrid_search_merges_ocr_and_caption_hits_with_sources() {
        let mut conn = open_memory_db().unwrap();
        let ocr_id = add_frame(&mut conn, NOW - 3000, "Code.exe", "terminal", "fatal error 0x80070005 access denied");
        let cap_id = add_frame(&mut conn, NOW - 1000, "chrome.exe", "Shop", "");
        save_caption(&mut conn, cap_id, "vlm", "A photo of bright blue shoes on a wooden table", NOW).unwrap();
        let other_cap = add_frame(&mut conn, NOW - 500, "chrome.exe", "other", "");
        save_caption(&mut conn, other_cap, "other-model", "blue shoes from a different model", NOW).unwrap();

        let opts = SearchOptions { caption_model: "vlm".into(), vector: None };
        let resp = run_search(&conn, &SearchRequest::new("blue shoes"), &opts).unwrap();
        assert_eq!(resp.results.len(), 1, "only active model captions are searched");
        assert_eq!(resp.results[0].id, cap_id);
        assert!(resp.results[0].sources.contains(&"caption".to_string()));
        assert!(resp.results[0].snippet.contains("<b>blue</b>"));
        assert!(resp.results[0].caption.as_deref().unwrap().contains("blue shoes"));

        // Query matching both sources returns both, ranked by RRF.
        let both = add_frame(&mut conn, NOW - 2000, "chrome.exe", "page", "blue shoes listed in cart");
        let resp = run_search(&conn, &SearchRequest::new("blue shoes"), &opts).unwrap();
        let ids: Vec<i64> = resp.results.iter().map(|r| r.id).collect();
        assert!(ids.contains(&cap_id) && ids.contains(&both) && ids.contains(&ocr_id) == false);
        let both_hit = resp.results.iter().find(|r| r.id == both).unwrap();
        assert!(both_hit.sources.contains(&"ocr".to_string()));
        assert!(!both_hit.sources.contains(&"caption".to_string()));
        let cap_hit = resp.results.iter().find(|r| r.id == cap_id).unwrap();
        assert!(cap_hit.sources.contains(&"caption".to_string()));
        assert!(cap_hit.caption.as_deref().unwrap().contains("blue shoes"));
    }

    #[test]
    fn mode_filters_sources() {
        let mut conn = open_memory_db().unwrap();
        let ocr_id = add_frame(&mut conn, NOW - 3000, "Code.exe", "t", "alpha beta");
        let cap_id = add_frame(&mut conn, NOW - 1000, "chrome.exe", "t", "");
        save_caption(&mut conn, cap_id, "vlm", "alpha beta in a caption", NOW).unwrap();
        let opts = SearchOptions::default();

        let mut req = SearchRequest::new("alpha");
        req.mode = SearchMode::Text;
        let ids: Vec<i64> = run_search(&conn, &req, &opts).unwrap().results.iter().map(|r| r.id).collect();
        assert_eq!(ids, vec![ocr_id]);

        req.mode = SearchMode::Visual;
        let ids: Vec<i64> = run_search(&conn, &req, &opts).unwrap().results.iter().map(|r| r.id).collect();
        assert_eq!(ids, vec![cap_id]);

        req.mode = SearchMode::All;
        let ids: Vec<i64> = run_search(&conn, &req, &opts).unwrap().results.iter().map(|r| r.id).collect();
        assert_eq!(ids.len(), 2);
        assert!(ids.contains(&ocr_id) && ids.contains(&cap_id));
    }

    #[test]
    fn recaptioning_with_new_model_does_not_duplicate_fts() {
        let mut conn = open_memory_db().unwrap();
        let id = add_frame(&mut conn, NOW, "chrome.exe", "t", "");
        save_caption(&mut conn, id, "model-a", "red bicycle leaning on a wall", NOW).unwrap();
        save_caption(&mut conn, id, "model-a", "red bicycle leaning on a brick wall", NOW + 1).unwrap();
        let rows: i64 = conn.query_row("SELECT COUNT(*) FROM caption_fts", [], |r| r.get(0)).unwrap();
        assert_eq!(rows, 1);
        let opts_a = SearchOptions { caption_model: "model-a".into(), vector: None };
        let resp = run_search(&conn, &SearchRequest::new("brick"), &opts_a).unwrap();
        assert_eq!(resp.results.len(), 1, "old caption is replaced");
        let resp = run_search(&conn, &SearchRequest::new("bicycle"), &opts_a).unwrap();
        assert_eq!(resp.results.len(), 1);

        save_caption(&mut conn, id, "model-b", "blue bicycle", NOW + 2).unwrap();
        // FTS rows are keyed by (frame, model), so model-b does not clobber model-a.
        let resp = run_search(&conn, &SearchRequest::new("brick"), &opts_a).unwrap();
        assert_eq!(resp.results.len(), 1);
        let resp = run_search(&conn, &SearchRequest::new("brick"), &SearchOptions { caption_model: "model-b".into(), vector: None }).unwrap();
        assert!(resp.results.is_empty());
        let opts_b = SearchOptions { caption_model: "model-b".into(), vector: None };
        let resp = run_search(&conn, &SearchRequest::new("blue"), &opts_b).unwrap();
        assert_eq!(resp.results.len(), 1);
        let rows: i64 = conn.query_row("SELECT COUNT(*) FROM caption_fts", [], |r| r.get(0)).unwrap();
        assert_eq!(rows, 2);
    }

    #[test]
    fn vector_fallback_adds_semantic_hit_when_fts_is_thin() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::thread;
        use std::time::Duration;

        let mut conn = open_memory_db().unwrap();
        let near = add_frame(&mut conn, NOW - 1000, "chrome.exe", "Shop", "");
        let far = add_frame(&mut conn, NOW - 500, "Code.exe", "t", "unrelated text");
        // Stored vectors: near = [1,0,0] (cosine 1 with query), far = [0,1,0] (cosine 0)
        save_embedding(&mut conn, near, "embed-a", &[1.0, 0.0, 0.0], NOW).unwrap();
        save_embedding(&mut conn, far, "embed-a", &[0.0, 1.0, 0.0], NOW).unwrap();
        save_caption(&mut conn, near, "vlm", "shoes in a shop window", NOW).unwrap();

        // Fake embedding endpoint returning [1,0,0] for the query.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut req = Vec::new();
            let mut tmp = [0u8; 2048];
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
            let body = r#"{"data":[{"index":0,"embedding":[1.0,0.0,0.0]}]}"#;
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
            let _ = sock.write_all(resp.as_bytes());
        });

        let opts = SearchOptions {
            caption_model: "vlm".into(),
            vector: Some(VectorConfig {
                endpoint: format!("http://127.0.0.1:{port}/v1/embeddings"),
                model: "embed-test".into(),
                stored_model: "embed-a".into(),
                api_key: String::new(),
                timeout_s: 3,
            }),
        };
        let resp = run_search(&conn, &SearchRequest::new("x"), &opts).unwrap();
        assert!(resp.vector_used);
        assert_eq!(resp.results.len(), 1);
        assert_eq!(resp.results[0].id, near);
        assert!(resp.results[0].sources.contains(&"semantic".to_string()));
        assert!(resp.results[0].snippet.contains("shoes in a shop window"));
        assert!(resp.results[0].caption.is_some());
        let _ = handle.join();
    }

    #[test]
    fn vector_fallback_unavailable_is_silent() {
        let mut conn = open_memory_db().unwrap();
        let id = add_frame(&mut conn, NOW, "a.exe", "t", "hello world");
        save_embedding(&mut conn, id, "embed-a", &[1.0, 0.0], NOW).unwrap();
        let opts = SearchOptions {
            caption_model: "vlm".into(),
            vector: Some(VectorConfig {
                endpoint: "http://127.0.0.1:1/v1/embeddings".into(),
                model: "x".into(),
                stored_model: "embed-a".into(),
                api_key: String::new(),
                timeout_s: 1,
            }),
        };
        let resp = run_search(&conn, &SearchRequest::new("goodbye"), &opts).unwrap();
        assert!(!resp.vector_used);
        assert!(resp.results.is_empty());
    }

    #[test]
    fn empty_query_returns_empty() {
        let conn = open_memory_db().unwrap();
        let resp = run_search(&conn, &SearchRequest::new("   "), &SearchOptions::default()).unwrap();
        assert!(resp.results.is_empty());
        let resp = run_search(&conn, &SearchRequest::new("!!!"), &SearchOptions::default()).unwrap();
        assert!(resp.results.is_empty());
    }

    #[test]
    fn limit_is_respected() {
        let mut conn = open_memory_db().unwrap();
        for i in 0..10 {
            add_frame(&mut conn, NOW + i, "a.exe", "t", "common token error_shared");
        }
        let mut req = SearchRequest::new("error_shared");
        req.limit = 3;
        let resp = run_search(&conn, &req, &SearchOptions::default()).unwrap();
        assert_eq!(resp.results.len(), 3);
        // newest first when scores tie
        assert!(resp.results[0].ts > resp.results[1].ts);
    }

    #[test]
    fn embed_jobs_use_frame_text() {
        let mut conn = open_memory_db().unwrap();
        let id = add_frame(&mut conn, NOW, "a.exe", "t", "abcdefghij");
        let jobs: Vec<EmbedJob> = db::next_embed_jobs(&conn, 5, 4).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].frame_id, id);
        assert_eq!(jobs[0].text, "abcd");
    }
}
