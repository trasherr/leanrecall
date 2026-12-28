//! SQLite storage: schema, migrations, frame insertion, caption/embedding
//! queues and small queries shared by the daemon, workers and server.
//!
//! Journal mode is WAL with `synchronous=NORMAL`, which keeps writes cheap
//! while remaining crash-safe for a local history tool. One transaction is
//! used per kept frame.

use crate::config::EnrichConfig;
use anyhow::{Context, Result};
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

pub const SCHEMA_VERSION: i64 = 1;
pub const FTS_TOKENIZERS: &str = "unicode61 remove_diacritics 2";

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS meta (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS frames (
  id            INTEGER PRIMARY KEY,
  ts            INTEGER NOT NULL,
  monitor       INTEGER NOT NULL DEFAULT 0,
  path          TEXT,
  app           TEXT NOT NULL DEFAULT '',
  title         TEXT NOT NULL DEFAULT '',
  text_hash     BLOB NOT NULL,
  text_len      INTEGER NOT NULL DEFAULT 0,
  tiles_changed INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS frames_ts ON frames(ts);

-- Tokenizer keeps characters common in error codes, paths and URLs so exact
-- strings like 0x80070005, ERR_CONNECTION_REFUSED or C:\path\file.rs survive.
CREATE VIRTUAL TABLE IF NOT EXISTS frame_fts USING fts5(
  text, app, title,
  tokenize = "unicode61 remove_diacritics 2 tokenchars '_-.:/\\'"
);

CREATE TABLE IF NOT EXISTS embed_queue (
  frame_id INTEGER PRIMARY KEY,
  state    INTEGER NOT NULL DEFAULT 0,
  tries    INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS embed_queue_state ON embed_queue(state);

CREATE TABLE IF NOT EXISTS embeddings (
  frame_id INTEGER PRIMARY KEY,
  model    TEXT NOT NULL,
  dim      INTEGER NOT NULL,
  vec      BLOB NOT NULL,
  ts       INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS embeddings_model ON embeddings(model);

CREATE TABLE IF NOT EXISTS caption_queue (
  frame_id   INTEGER PRIMARY KEY,
  priority   INTEGER NOT NULL DEFAULT 0,
  state      INTEGER NOT NULL DEFAULT 0,
  tries      INTEGER NOT NULL DEFAULT 0,
  created_ts INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS caption_queue_state ON caption_queue(state, priority DESC);

CREATE TABLE IF NOT EXISTS captions (
  frame_id INTEGER NOT NULL,
  model    TEXT NOT NULL,
  caption  TEXT NOT NULL,
  ts       INTEGER NOT NULL,
  PRIMARY KEY (frame_id, model)
);
CREATE INDEX IF NOT EXISTS captions_model ON captions(model);

CREATE VIRTUAL TABLE IF NOT EXISTS caption_fts USING fts5(
  caption,
  model UNINDEXED,
  frame_id UNINDEXED,
  tokenize = "unicode61 remove_diacritics 2"
);
"#;

/// Open (or create) the database and run migrations.
pub fn open_db(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)
        .with_context(|| format!("opening database {}", path.display()))?;
    configure_and_migrate(conn)
}

/// In-memory database with the same schema, for tests.
pub fn open_memory_db() -> Result<Connection> {
    let conn = Connection::open_in_memory().context("opening in-memory database")?;
    configure_and_migrate(conn)
}

fn configure_and_migrate(conn: Connection) -> Result<Connection> {
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA temp_store = MEMORY;",
    )
    .context("configuring SQLite pragmas")?;
    migrate(&conn)?;
    Ok(conn)
}

fn migrate(conn: &Connection) -> Result<()> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version > SCHEMA_VERSION {
        anyhow::bail!(
            "database schema version {version} is newer than this build supports ({SCHEMA_VERSION})"
        );
    }
    conn.execute_batch(SCHEMA_SQL).context("creating schema")?;

    // Upgrade from the early sketch schema (frames without triage columns,
    // embed_queue without tries).
    ensure_column(conn, "frames", "text_len", "INTEGER NOT NULL DEFAULT 0")?;
    ensure_column(conn, "frames", "tiles_changed", "INTEGER NOT NULL DEFAULT 0")?;
    ensure_column(conn, "embed_queue", "tries", "INTEGER NOT NULL DEFAULT 0")?;

    if version < SCHEMA_VERSION {
        conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    }
    Ok(())
}

fn ensure_column(conn: &Connection, table: &str, column: &str, decl: &str) -> Result<()> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let mut exists = false;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name == column {
            exists = true;
            break;
        }
    }
    drop(rows);
    drop(stmt);
    if !exists {
        conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {decl}"))?;
    }
    Ok(())
}

/// blake3 hash of OCR text, stored in `frames.text_hash`.
pub fn text_hash(text: &str) -> [u8; 32] {
    *blake3::hash(text.as_bytes()).as_bytes()
}

/// A frame that passed the gate/force logic and should be persisted.
pub struct FrameRecord<'a> {
    pub ts: i64,
    pub monitor: i64,
    /// Relative image path (under the images dir) or None if the image was lost.
    pub path: Option<&'a str>,
    pub app: &'a str,
    pub title: &'a str,
    pub text_hash: [u8; 32],
    /// OCR text; only inserted into FTS when `index_text` is true.
    pub text: &'a str,
    pub text_len: usize,
    pub tiles_changed: usize,
    /// False when OCR text is identical to the previous kept frame (dedupe).
    pub index_text: bool,
    /// Set when caption triage decided to queue this frame.
    pub caption_priority: Option<i32>,
}

/// Insert a frame plus its FTS row, embed job and caption job in one transaction.
pub fn insert_frame(conn: &mut Connection, rec: &FrameRecord<'_>) -> Result<i64> {
    let tx = conn.transaction().context("starting frame transaction")?;
    tx.execute(
        "INSERT INTO frames(ts, monitor, path, app, title, text_hash, text_len, tiles_changed)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            rec.ts,
            rec.monitor,
            rec.path,
            rec.app,
            rec.title,
            rec.text_hash.as_slice(),
            rec.text_len as i64,
            rec.tiles_changed as i64,
        ],
    )
    .context("inserting frame row")?;
    let id = tx.last_insert_rowid();

    if rec.index_text {
        tx.execute(
            "INSERT INTO frame_fts(rowid, text, app, title) VALUES (?1, ?2, ?3, ?4)",
            params![id, rec.text, rec.app, rec.title],
        )
        .context("inserting OCR text into FTS")?;
        if !rec.text.trim().is_empty() {
            tx.execute("INSERT OR IGNORE INTO embed_queue(frame_id) VALUES (?1)", params![id])
                .context("queueing frame for embeddings")?;
        }
    }

    if let Some(priority) = rec.caption_priority {
        tx.execute(
            "INSERT OR IGNORE INTO caption_queue(frame_id, priority, state, created_ts)
             VALUES (?1, ?2, 0, ?3)",
            params![id, priority, rec.ts],
        )
        .context("queueing frame for caption")?;
    }

    tx.commit().context("committing frame transaction")?;
    Ok(id)
}

#[derive(Debug, Clone)]
pub struct CaptionJob {
    pub frame_id: i64,
    pub path: String,
}

/// Highest-priority pending caption job (newest first among equal priority).
pub fn next_caption_job(conn: &Connection) -> Result<Option<CaptionJob>> {
    let row = conn
        .query_row(
            "SELECT q.frame_id, f.path
             FROM caption_queue q
             JOIN frames f ON f.id = q.frame_id
             WHERE q.state = 0
             ORDER BY q.priority DESC, q.frame_id DESC
             LIMIT 1",
            [],
            |r| {
                let frame_id: i64 = r.get(0)?;
                let path: Option<String> = r.get(1)?;
                Ok(CaptionJob { frame_id, path: path.unwrap_or_default() })
            },
        )
        .optional()?;
    Ok(row)
}

/// Store a caption, refresh caption FTS and mark the queue row done.
pub fn save_caption(
    conn: &mut Connection,
    frame_id: i64,
    model: &str,
    caption: &str,
    ts: i64,
) -> Result<()> {
    let tx = conn.transaction().context("starting caption transaction")?;
    tx.execute(
        "INSERT OR REPLACE INTO captions(frame_id, model, caption, ts) VALUES (?1, ?2, ?3, ?4)",
        params![frame_id, model, caption, ts],
    )?;
    tx.execute(
        "DELETE FROM caption_fts WHERE frame_id = ?1 AND model = ?2",
        params![frame_id, model],
    )?;
    tx.execute(
        "INSERT INTO caption_fts(caption, model, frame_id) VALUES (?1, ?2, ?3)",
        params![caption, model, frame_id],
    )?;
    tx.execute(
        "UPDATE caption_queue SET state = 1, tries = tries + 1 WHERE frame_id = ?1",
        params![frame_id],
    )?;
    tx.commit()?;
    Ok(())
}

/// Record a failed caption attempt. The job stays pending until `max_tries` is
/// reached; then it is parked in state 2 (skipped) so a poison frame cannot
/// wedge the queue. Returns the new try count.
pub fn record_caption_failure(conn: &Connection, frame_id: i64, max_tries: u32) -> Result<u32> {
    let max_tries = max_tries.max(1) as i64;
    conn.execute(
        "UPDATE caption_queue
         SET tries = tries + 1,
             state = CASE WHEN tries + 1 >= ?2 THEN 2 ELSE 0 END
         WHERE frame_id = ?1",
        params![frame_id, max_tries],
    )?;
    let tries: i64 = conn
        .query_row("SELECT tries FROM caption_queue WHERE frame_id = ?1", params![frame_id], |r| r.get(0))
        .optional()?
        .unwrap_or(0);
    Ok(tries as u32)
}

/// Drop a caption job without generating a caption (e.g. its image is gone).
pub fn skip_caption_job(conn: &Connection, frame_id: i64) -> Result<()> {
    conn.execute(
        "UPDATE caption_queue SET state = 2, tries = tries + 1 WHERE frame_id = ?1",
        params![frame_id],
    )?;
    Ok(())
}

pub fn caption_pending_count(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row("SELECT COUNT(*) FROM caption_queue WHERE state = 0", [], |r| r.get(0))?)
}

/// Captions created in the trailing hour (across models) for the hourly cap.
pub fn captions_last_hour(conn: &Connection, now_ms: i64) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM captions WHERE ts > ?1",
        params![now_ms - 3_600_000],
        |r| r.get(0),
    )?)
}

pub fn caption_for_frame(conn: &Connection, frame_id: i64, model: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT caption FROM captions WHERE frame_id = ?1 AND model = ?2",
            params![frame_id, model],
            |r| r.get(0),
        )
        .optional()?)
}

pub fn caption_count(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row("SELECT COUNT(*) FROM captions", [], |r| r.get(0))?)
}

#[derive(Debug, Clone)]
pub struct EmbedJob {
    pub frame_id: i64,
    pub text: String,
}

/// Pending embedding jobs, newest frames first, text truncated to `max_chars`.
pub fn next_embed_jobs(conn: &Connection, limit: usize, max_chars: usize) -> Result<Vec<EmbedJob>> {
    let mut stmt = conn.prepare(
        "SELECT q.frame_id, t.text
         FROM embed_queue q
         JOIN frame_fts t ON t.rowid = q.frame_id
         WHERE q.state = 0
         ORDER BY q.frame_id DESC
         LIMIT ?1",
    )?;
    let max_chars = max_chars.max(1);
    let rows = stmt.query_map(params![limit.max(1) as i64], |r| {
        let frame_id: i64 = r.get(0)?;
        let text: String = r.get(1)?;
        Ok((frame_id, text))
    })?;
    let mut jobs = Vec::new();
    for row in rows {
        let (frame_id, text) = row?;
        let truncated: String = text.chars().take(max_chars).collect();
        jobs.push(EmbedJob { frame_id, text: truncated });
    }
    Ok(jobs)
}

/// Store an embedding vector and mark the queue row done.
pub fn save_embedding(
    conn: &mut Connection,
    frame_id: i64,
    model: &str,
    vec: &[f32],
    ts: i64,
) -> Result<()> {
    let blob = crate::embeddings::encode_vec(vec);
    let tx = conn.transaction()?;
    tx.execute(
        "INSERT OR REPLACE INTO embeddings(frame_id, model, dim, vec, ts) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![frame_id, model, vec.len() as i64, blob, ts],
    )?;
    tx.execute(
        "UPDATE embed_queue SET state = 1, tries = tries + 1 WHERE frame_id = ?1",
        params![frame_id],
    )?;
    tx.commit()?;
    Ok(())
}

/// Record a failed embed attempt; parks the job in state 2 after `max_tries`.
pub fn record_embed_failure(conn: &Connection, frame_id: i64, max_tries: u32) -> Result<u32> {
    let max_tries = max_tries.max(1) as i64;
    conn.execute(
        "UPDATE embed_queue
         SET tries = tries + 1,
             state = CASE WHEN tries + 1 >= ?2 THEN 2 ELSE 0 END
         WHERE frame_id = ?1",
        params![frame_id, max_tries],
    )?;
    let tries: i64 = conn
        .query_row("SELECT tries FROM embed_queue WHERE frame_id = ?1", params![frame_id], |r| r.get(0))
        .optional()?
        .unwrap_or(0);
    Ok(tries as u32)
}

/// Park a job immediately (e.g. empty text or missing frame).
pub fn skip_embed_job(conn: &Connection, frame_id: i64) -> Result<()> {
    conn.execute(
        "UPDATE embed_queue SET state = 2, tries = tries + 1 WHERE frame_id = ?1",
        params![frame_id],
    )?;
    Ok(())
}

pub fn embed_pending_count(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row("SELECT COUNT(*) FROM embed_queue WHERE state = 0", [], |r| r.get(0))?)
}

pub fn embedding_count(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row("SELECT COUNT(*) FROM embeddings", [], |r| r.get(0))?)
}

pub fn count_frames(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row("SELECT COUNT(*) FROM frames", [], |r| r.get(0))?)
}

pub fn update_frame_path(conn: &Connection, frame_id: i64, path: Option<&str>) -> Result<()> {
    conn.execute("UPDATE frames SET path = ?1 WHERE id = ?2", params![path, frame_id])?;
    Ok(())
}

/// Remove a set of frames and every derived row (FTS, captions, vectors, queues).
pub fn delete_frames(conn: &mut Connection, ids: &[i64]) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let placeholders = std::iter::repeat("?").take(ids.len()).collect::<Vec<_>>().join(",");
    let tx = conn.transaction().context("starting delete transaction")?;
    tx.execute(
        &format!("DELETE FROM frame_fts WHERE rowid IN ({placeholders})"),
        params_from_iter(ids.iter().copied()),
    )?;
    tx.execute(
        &format!("DELETE FROM caption_fts WHERE frame_id IN ({placeholders})"),
        params_from_iter(ids.iter().copied()),
    )?;
    for table in ["captions", "caption_queue", "embed_queue", "embeddings"] {
        tx.execute(
            &format!("DELETE FROM {table} WHERE frame_id IN ({placeholders})"),
            params_from_iter(ids.iter().copied()),
        )?;
    }
    tx.execute(
        &format!("DELETE FROM frames WHERE id IN ({placeholders})"),
        params_from_iter(ids.iter().copied()),
    )?;
    tx.commit()?;
    Ok(())
}

/// Look up vector candidates for cosine ranking. Returns `(frame_id, vector)`.
pub fn load_embeddings(
    conn: &Connection,
    model: &str,
) -> Result<Vec<(i64, Vec<f32>)>> {
    let mut stmt = conn.prepare("SELECT frame_id, vec FROM embeddings WHERE model = ?1")?;
    let rows = stmt.query_map(params![model], |r| {
        let id: i64 = r.get(0)?;
        let blob: Vec<u8> = r.get(1)?;
        Ok((id, blob))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, blob) = row?;
        if let Some(v) = crate::embeddings::decode_vec(&blob) {
            out.push((id, v));
        }
    }
    Ok(out)
}

/// Run `VACUUM` (cannot run inside a transaction). Callers should only invoke
/// this when the daemon is idle.
pub fn vacuum(conn: &Connection) -> Result<()> {
    conn.execute_batch("VACUUM;")?;
    Ok(())
}

/// `PRAGMA wal_checkpoint(TRUNCATE)` and `PRAGMA optimize`, ignoring busy errors.
pub fn checkpoint(conn: &Connection) -> Result<()> {
    let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    let _ = conn.execute_batch("PRAGMA optimize;");
    Ok(())
}

/// Parse a settings flag from the `meta` table.
pub fn get_meta(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| r.get(0))
        .optional()?)
}

pub fn set_meta(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO meta(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

/// Helper: ids that exist among `ids` (used by tests and diagnostics).
pub fn existing_frame_ids(conn: &Connection, ids: &[i64]) -> Result<HashSet<i64>> {
    let mut out = HashSet::new();
    for id in ids {
        let found: Option<i64> = conn
            .query_row("SELECT id FROM frames WHERE id = ?1", params![id], |r| r.get(0))
            .optional()?;
        if let Some(id) = found {
            out.insert(id);
        }
    }
    Ok(out)
}

/// Keep the unused import warning away when the enrich feature is compiled
/// without the worker (the struct is referenced by tests/config docs).
#[allow(dead_code)]
fn _enrich_config_is_part_of_core(_cfg: &EnrichConfig) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn record<'a>(ts: i64, text: &'a str) -> FrameRecord<'a> {
        FrameRecord {
            ts,
            monitor: 1,
            path: Some("2026/12/18/a.webp"),
            app: "Code.exe",
            title: "main.rs - Visual Studio Code",
            text_hash: text_hash(text),
            text,
            text_len: text.chars().count(),
            tiles_changed: 5,
            index_text: true,
            caption_priority: None,
        }
    }

    #[test]
    fn schema_initialises_and_fts_tokenizes_code_strings() {
        let mut conn = open_memory_db().unwrap();
        let text = "Error 0x80070005 at C:\\path\\file.rs: ERR_CONNECTION_REFUSED from db-helper";
        let id = insert_frame(&mut conn, &record(1_700_000_000_000, text)).unwrap();
        assert!(id > 0);

        for term in ["0x80070005", "C:\\path\\file.rs", "ERR_CONNECTION_REFUSED", "db-helper"] {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM frame_fts WHERE frame_fts MATCH ?1",
                    params![format!("\"{term}\"*")],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(count, 1, "term {term} should match");
        }

        // App/title are indexed too, and a term that does not exist matches nothing.
        let by_app: i64 = conn
            .query_row("SELECT COUNT(*) FROM frame_fts WHERE frame_fts MATCH '\"Code.exe\"'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(by_app, 1);
        let none: i64 = conn
            .query_row("SELECT COUNT(*) FROM frame_fts WHERE frame_fts MATCH '\"missing_token\"'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(none, 0);
    }

    #[test]
    fn insert_frame_fans_out_to_queues() {
        let mut conn = open_memory_db().unwrap();
        let mut rec = record(1000, "hello world");
        rec.caption_priority = Some(3);
        let id = insert_frame(&mut conn, &rec).unwrap();

        assert_eq!(embed_pending_count(&conn).unwrap(), 1);
        assert_eq!(caption_pending_count(&conn).unwrap(), 1);
        let job = next_caption_job(&conn).unwrap().unwrap();
        assert_eq!(job.frame_id, id);
        assert_eq!(job.path, "2026/12/18/a.webp");
        let emb = next_embed_jobs(&conn, 10, 2000).unwrap();
        assert_eq!(emb.len(), 1);
        assert_eq!(emb[0].text, "hello world");
    }

    #[test]
    fn deduped_frames_skip_fts_but_are_still_stored() {
        let mut conn = open_memory_db().unwrap();
        let first = record(1000, "same text");
        insert_frame(&mut conn, &first).unwrap();

        let mut second = record(2000, "same text");
        second.index_text = false; // daemon sets this on text-hash dedupe
        let second_id = insert_frame(&mut conn, &second).unwrap();

        let frames = count_frames(&conn).unwrap();
        assert_eq!(frames, 2);
        let fts_rows: i64 = conn.query_row("SELECT COUNT(*) FROM frame_fts", [], |r| r.get(0)).unwrap();
        assert_eq!(fts_rows, 1);
        let queued: i64 = conn.query_row("SELECT COUNT(*) FROM embed_queue", [], |r| r.get(0)).unwrap();
        assert_eq!(queued, 1, "deduped frame must not enqueue embeddings");
        assert!(second_id > 0);
    }

    #[test]
    fn empty_text_is_indexed_for_title_but_not_embedded() {
        let mut conn = open_memory_db().unwrap();
        let mut rec = record(1000, "");
        rec.title = "Blue shoes - Shop";
        rec.caption_priority = Some(3);
        insert_frame(&mut conn, &rec).unwrap();
        let fts: i64 = conn
            .query_row("SELECT COUNT(*) FROM frame_fts WHERE frame_fts MATCH '\"Blue\"'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fts, 1);
        assert_eq!(embed_pending_count(&conn).unwrap(), 0);
        assert_eq!(caption_pending_count(&conn).unwrap(), 1);
    }

    #[test]
    fn pending_jobs_prioritise_priority_then_newest() {
        let mut conn = open_memory_db().unwrap();
        let mut low = record(1000, "a");
        low.caption_priority = Some(1);
        let low_id = insert_frame(&mut conn, &low).unwrap();
        let mut high = record(1500, "b");
        high.caption_priority = Some(3);
        let high_id = insert_frame(&mut conn, &high).unwrap();
        let mut high2 = record(2000, "c");
        high2.caption_priority = Some(3);
        let high2_id = insert_frame(&mut conn, &high2).unwrap();

        assert_eq!(next_caption_job(&conn).unwrap().unwrap().frame_id, high2_id);
        save_caption(&mut conn, high2_id, "vlm", "a cat", 2100).unwrap();
        assert_eq!(next_caption_job(&conn).unwrap().unwrap().frame_id, high_id);
        skip_caption_job(&conn, high_id).unwrap();
        assert_eq!(next_caption_job(&conn).unwrap().unwrap().frame_id, low_id);
        assert_eq!(caption_pending_count(&conn).unwrap(), 1);
    }

    #[test]
    fn caption_failures_park_after_max_tries() {
        let mut conn = open_memory_db().unwrap();
        let mut rec = record(1000, "x");
        rec.caption_priority = Some(2);
        let id = insert_frame(&mut conn, &rec).unwrap();
        assert_eq!(record_caption_failure(&conn, id, 2).unwrap(), 1);
        assert_eq!(caption_pending_count(&conn).unwrap(), 1);
        assert_eq!(record_caption_failure(&conn, id, 2).unwrap(), 2);
        assert_eq!(caption_pending_count(&conn).unwrap(), 0);
        let state: i64 = conn.query_row("SELECT state FROM caption_queue WHERE frame_id=?1", params![id], |r| r.get(0)).unwrap();
        assert_eq!(state, 2);
    }

    #[test]
    fn hourly_caption_cap_count() {
        let mut conn = open_memory_db().unwrap();
        let now = 10_000_000_000i64;
        let mut rec = record(now, "text");
        rec.caption_priority = Some(1);
        let id = insert_frame(&mut conn, &rec).unwrap();
        save_caption(&mut conn, id, "vlm", "caption", now - 1000).unwrap();
        assert_eq!(captions_last_hour(&conn, now).unwrap(), 1);
        assert_eq!(captions_last_hour(&conn, now + 3_600_001).unwrap(), 0);
    }

    #[test]
    fn embeddings_roundtrip_and_counts() {
        let mut conn = open_memory_db().unwrap();
        let id = insert_frame(&mut conn, &record(1000, "some text")).unwrap();
        save_embedding(&mut conn, id, "embed-a", &[0.5, 0.5, 0.5], 2000).unwrap();
        assert_eq!(embed_pending_count(&conn).unwrap(), 0);
        assert_eq!(embedding_count(&conn).unwrap(), 1);
        let loaded = load_embeddings(&conn, "embed-a").unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].0, id);
        assert_eq!(loaded[0].1, vec![0.5, 0.5, 0.5]);
        assert!(load_embeddings(&conn, "other-model").unwrap().is_empty());
    }

    #[test]
    fn embed_failures_park_after_max_tries() {
        let mut conn = open_memory_db().unwrap();
        let id = insert_frame(&mut conn, &record(1000, "some text")).unwrap();
        assert_eq!(record_embed_failure(&conn, id, 2).unwrap(), 1);
        assert_eq!(embed_pending_count(&conn).unwrap(), 1);
        assert_eq!(record_embed_failure(&conn, id, 2).unwrap(), 2);
        assert_eq!(embed_pending_count(&conn).unwrap(), 0);
    }

    #[test]
    fn delete_frames_removes_every_derived_row() {
        let mut conn = open_memory_db().unwrap();
        let mut rec = record(1000, "important error code 0x1234");
        rec.caption_priority = Some(1);
        let id = insert_frame(&mut conn, &rec).unwrap();
        save_caption(&mut conn, id, "vlm", "a screenshot", 1100).unwrap();
        save_embedding(&mut conn, id, "embed-a", &[1.0, 0.0], 1200).unwrap();

        delete_frames(&mut conn, &[id]).unwrap();
        for (table, col) in [
            ("frames", "id"),
            ("frame_fts", "rowid"),
            ("caption_fts", "frame_id"),
            ("captions", "frame_id"),
            ("caption_queue", "frame_id"),
            ("embed_queue", "frame_id"),
            ("embeddings", "frame_id"),
        ] {
            let n: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM {table} WHERE {col} = ?1"), params![id], |r| r.get(0))
                .unwrap();
            assert_eq!(n, 0, "{table} should be empty for deleted frame");
        }
    }

    #[test]
    fn meta_roundtrip() {
        let conn = open_memory_db().unwrap();
        assert_eq!(get_meta(&conn, "last_vacuum").unwrap(), None);
        set_meta(&conn, "last_vacuum", "123").unwrap();
        set_meta(&conn, "last_vacuum", "456").unwrap();
        assert_eq!(get_meta(&conn, "last_vacuum").unwrap().as_deref(), Some("456"));
    }
}
