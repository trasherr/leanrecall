//! Retention janitor: age-based image expiry, size cap enforcement, text
//! expiry and database maintenance. Kept in `core` so it can be tested against
//! temporary directories without starting the daemon.

use crate::config::StorageConfig;
use crate::db;
use crate::util::{self, MS_PER_DAY};
use anyhow::Result;
use rusqlite::{params, Connection};
use serde::Serialize;
use std::path::Path;

#[derive(Debug, Clone)]
pub struct RetentionPolicy {
    /// Remove screenshot files older than this many days (0 = never).
    pub keep_images_days: u32,
    /// Remove frames (and their text, captions, vectors) older than this many days (0 = never).
    pub keep_text_days: u32,
    /// Cap for the images directory in GiB (0 = no cap).
    pub max_gb: f64,
}

impl From<&StorageConfig> for RetentionPolicy {
    fn from(s: &StorageConfig) -> Self {
        Self {
            keep_images_days: s.keep_images_days,
            keep_text_days: s.keep_text_days,
            max_gb: s.max_gb,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct RetentionReport {
    /// Frames whose image path was detached because of age.
    pub images_expired: u64,
    /// Frames fully deleted (text + metadata) because of age.
    pub frames_expired: u64,
    /// Images removed to satisfy `max_gb`.
    pub size_trimmed_images: u64,
    /// Actual image files removed from disk.
    pub files_removed: u64,
    pub bytes_freed: u64,
    pub vacuumed: bool,
}

fn remove_image(images_dir: &Path, rel: &str) -> (bool, u64) {
    let Some(abs) = util::safe_image_path(images_dir, rel) else {
        return (false, 0);
    };
    match std::fs::symlink_metadata(&abs) {
        Ok(md) if md.is_file() => {
            let len = md.len();
            if std::fs::remove_file(&abs).is_ok() {
                (true, len)
            } else {
                (false, 0)
            }
        }
        _ => (false, 0),
    }
}

/// Apply retention rules. `allow_vacuum` should only be true while the user is
/// idle; VACUUM rewrites the whole database and can take a moment.
pub fn run_retention(
    conn: &mut Connection,
    images_dir: &Path,
    policy: &RetentionPolicy,
    now_ms: i64,
    allow_vacuum: bool,
) -> Result<RetentionReport> {
    let mut report = RetentionReport::default();

    // 1. Age out images while keeping OCR text and metadata.
    if policy.keep_images_days > 0 {
        let cutoff = now_ms - i64::from(policy.keep_images_days) * MS_PER_DAY;
        loop {
            let rows: Vec<(i64, String)> = {
                let mut stmt = conn.prepare(
                    "SELECT id, path FROM frames
                     WHERE path IS NOT NULL AND ts < ?1
                     ORDER BY ts ASC LIMIT 500",
                )?;
                let mapped = stmt.query_map(params![cutoff], |r| Ok((r.get(0)?, r.get(1)?)))?;
                let mut out = Vec::new();
                for row in mapped {
                    out.push(row?);
                }
                out
            };
            if rows.is_empty() {
                break;
            }
            for (id, rel) in rows {
                let (removed, bytes) = remove_image(images_dir, &rel);
                if removed {
                    report.files_removed += 1;
                    report.bytes_freed += bytes;
                }
                report.images_expired += 1;
                db::update_frame_path(conn, id, None)?;
            }
        }
    }

    // 2. Enforce the images directory size cap, oldest first.
    if policy.max_gb > 0.0 && policy.max_gb.is_finite() {
        let cap = (policy.max_gb * 1024.0 * 1024.0 * 1024.0) as u64;
        let mut size = util::dir_size_bytes(images_dir);
        while size > cap {
            let rows: Vec<(i64, String)> = {
                let mut stmt = conn.prepare(
                    "SELECT id, path FROM frames
                     WHERE path IS NOT NULL
                     ORDER BY ts ASC LIMIT 200",
                )?;
                let mapped = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
                let mut out = Vec::new();
                for row in mapped {
                    out.push(row?);
                }
                out
            };
            if rows.is_empty() {
                break;
            }
            let mut removed_any = false;
            for (id, rel) in rows {
                if size <= cap {
                    break;
                }
                let (removed, bytes) = remove_image(images_dir, &rel);
                if removed {
                    size = size.saturating_sub(bytes);
                    report.files_removed += 1;
                    report.bytes_freed += bytes;
                    report.size_trimmed_images += 1;
                    removed_any = true;
                    db::update_frame_path(conn, id, None)?;
                } else {
                    // File already missing: detach it so it is not retried forever.
                    db::update_frame_path(conn, id, None)?;
                }
            }
            if !removed_any {
                // Remaining paths point at missing files; stop if the directory
                // (possibly containing untracked files) still exceeds the cap.
                break;
            }
        }
    }

    // 3. Age out frames entirely (text, captions, vectors and any remaining image).
    if policy.keep_text_days > 0 {
        let cutoff = now_ms - i64::from(policy.keep_text_days) * MS_PER_DAY;
        loop {
            let rows: Vec<(i64, Option<String>)> = {
                let mut stmt = conn.prepare(
                    "SELECT id, path FROM frames WHERE ts < ?1 ORDER BY ts ASC LIMIT 500",
                )?;
                let mapped = stmt.query_map(params![cutoff], |r| Ok((r.get(0)?, r.get(1)?)))?;
                let mut out = Vec::new();
                for row in mapped {
                    out.push(row?);
                }
                out
            };
            if rows.is_empty() {
                break;
            }
            let mut ids = Vec::with_capacity(rows.len());
            for (id, path) in rows {
                if let Some(rel) = path {
                    let (removed, bytes) = remove_image(images_dir, &rel);
                    if removed {
                        report.files_removed += 1;
                        report.bytes_freed += bytes;
                    }
                }
                ids.push(id);
            }
            db::delete_frames(conn, &ids)?;
            report.frames_expired += ids.len() as u64;
        }
    }

    // 4. Maintenance.
    db::checkpoint(conn)?;
    if allow_vacuum {
        db::vacuum(conn)?;
        report.vacuumed = true;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{count_frames, insert_frame, open_memory_db, save_caption, FrameRecord, SCHEMA_VERSION};
    use crate::search::{run_search, SearchOptions, SearchRequest};

    const DAY: i64 = MS_PER_DAY;
    const NOW: i64 = 1_800_000_000_000;

    fn write_image(dir: &Path, rel: &str, bytes: usize) {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, vec![b'x'; bytes]).unwrap();
    }

    fn add(conn: &mut Connection, ts: i64, rel: &str, bytes: usize, images: &Path) -> i64 {
        write_image(images, rel, bytes);
        let text = format!("frame_payload_{ts}_token");
        let rec = FrameRecord {
            ts,
            monitor: 1,
            path: Some(rel),
            app: "Code.exe",
            title: "t",
            text_hash: db::text_hash(&text),
            text: &text,
            text_len: text.len(),
            tiles_changed: 3,
            index_text: true,
            caption_priority: Some(1),
        };
        insert_frame(conn, &rec).unwrap()
    }

    #[test]
    fn images_expire_but_text_survives() {
        let tmp = tempfile::tempdir().unwrap();
        let images = tmp.path();
        let mut conn = open_memory_db().unwrap();
        let old_id = add(&mut conn, NOW - 10 * DAY, "2026/01/01/old.webp", 100, images);
        let new_id = add(&mut conn, NOW - DAY / 2, "2026/12/18/new.webp", 100, images);

        let policy = RetentionPolicy { keep_images_days: 7, keep_text_days: 180, max_gb: 0.0 };
        let report = run_retention(&mut conn, images, &policy, NOW, false).unwrap();

        assert_eq!(report.images_expired, 1);
        assert_eq!(report.files_removed, 1);
        assert_eq!(report.frames_expired, 0);
        assert!(!images.join("2026/01/01/old.webp").exists());
        assert!(images.join("2026/12/18/new.webp").exists());

        let old_path: Option<String> = conn.query_row("SELECT path FROM frames WHERE id=?1", params![old_id], |r| r.get(0)).unwrap();
        assert!(old_path.is_none());
        let new_path: Option<String> = conn.query_row("SELECT path FROM frames WHERE id=?1", params![new_id], |r| r.get(0)).unwrap();
        assert!(new_path.is_some());
        // OCR text remains searchable after the image is gone.
        let resp = run_search(&conn, &SearchRequest::new(format!("frame_payload_{}_token", NOW - 10 * DAY)), &SearchOptions::default()).unwrap();
        assert_eq!(resp.results.len(), 1);
        assert_eq!(resp.results[0].id, old_id);
        assert!(!resp.results[0].has_image);
    }

    #[test]
    fn text_expiry_removes_frames_captions_fts_and_files() {
        let tmp = tempfile::tempdir().unwrap();
        let images = tmp.path();
        let mut conn = open_memory_db().unwrap();
        let old_id = add(&mut conn, NOW - 40 * DAY, "old/old.webp", 100, images);
        save_caption(&mut conn, old_id, "vlm", "unique caption xylophone", NOW - 39 * DAY).unwrap();
        let keep_id = add(&mut conn, NOW - DAY, "new/new.webp", 100, images);

        let policy = RetentionPolicy { keep_images_days: 0, keep_text_days: 30, max_gb: 0.0 };
        let report = run_retention(&mut conn, images, &policy, NOW, false).unwrap();

        assert_eq!(report.frames_expired, 1);
        assert!(!images.join("old/old.webp").exists());
        assert!(images.join("new/new.webp").exists());
        assert_eq!(count_frames(&conn).unwrap(), 1);
        for (table, col) in [
            ("frame_fts", "rowid"),
            ("caption_fts", "frame_id"),
            ("captions", "frame_id"),
            ("caption_queue", "frame_id"),
            ("embed_queue", "frame_id"),
        ] {
            let n: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM {table} WHERE {col}=?1"), params![old_id], |r| r.get(0))
                .unwrap();
            assert_eq!(n, 0, "{table} still has rows for expired frame");
        }
        let resp = run_search(&conn, &SearchRequest::new("xylophone"), &SearchOptions::default()).unwrap();
        assert!(resp.results.is_empty());
        let resp = run_search(&conn, &SearchRequest::new(format!("frame_payload_{}_token", NOW - DAY)), &SearchOptions::default()).unwrap();
        assert_eq!(resp.results.len(), 1);
        assert_eq!(resp.results[0].id, keep_id);
    }

    #[test]
    fn size_cap_removes_oldest_images_first() {
        let tmp = tempfile::tempdir().unwrap();
        let images = tmp.path();
        let mut conn = open_memory_db().unwrap();
        let oldest = add(&mut conn, NOW - 3 * DAY, "a.webp", 1000, images);
        let middle = add(&mut conn, NOW - 2 * DAY, "b.webp", 1000, images);
        let newest = add(&mut conn, NOW - DAY, "c.webp", 1000, images);

        // Cap of ~2200 bytes: one file must be removed to get from 3000 to 2000.
        let cap_gb = 2200.0 / (1024.0 * 1024.0 * 1024.0);
        let policy = RetentionPolicy { keep_images_days: 0, keep_text_days: 0, max_gb: cap_gb };
        let report = run_retention(&mut conn, images, &policy, NOW, false).unwrap();

        assert_eq!(report.size_trimmed_images, 1);
        assert_eq!(report.files_removed, 1);
        assert!(!images.join("a.webp").exists());
        assert!(images.join("b.webp").exists());
        assert!(images.join("c.webp").exists());
        let oldest_path: Option<String> = conn.query_row("SELECT path FROM frames WHERE id=?1", params![oldest], |r| r.get(0)).unwrap();
        assert!(oldest_path.is_none());
        for id in [middle, newest] {
            let p: Option<String> = conn.query_row("SELECT path FROM frames WHERE id=?1", params![id], |r| r.get(0)).unwrap();
            assert!(p.is_some());
        }
    }

    #[test]
    fn missing_files_and_unsafe_paths_are_tolerated() {
        let tmp = tempfile::tempdir().unwrap();
        let images = tmp.path().join("images");
        std::fs::create_dir_all(&images).unwrap();
        let mut conn = open_memory_db().unwrap();
        let missing = insert_frame(
            &mut conn,
            &FrameRecord {
                ts: NOW - 10 * DAY,
                monitor: 1,
                path: Some("does/not/exist.webp"),
                app: "a.exe",
                title: "t",
                text_hash: db::text_hash("missing"),
                text: "missing",
                text_len: 7,
                tiles_changed: 1,
                index_text: true,
                caption_priority: None,
            },
        )
        .unwrap();
        // A malicious/legacy relative path must never escape the images dir.
        let unsafe_id = insert_frame(
            &mut conn,
            &FrameRecord {
                ts: NOW - 10 * DAY,
                monitor: 1,
                path: Some("../../outside.txt"),
                app: "a.exe",
                title: "t",
                text_hash: db::text_hash("unsafe"),
                text: "unsafe",
                text_len: 6,
                tiles_changed: 1,
                index_text: true,
                caption_priority: None,
            },
        )
        .unwrap();
        let outside = tmp.path().join("outside.txt");
        std::fs::write(&outside, b"keep me").unwrap();

        let policy = RetentionPolicy { keep_images_days: 1, keep_text_days: 0, max_gb: 0.0 };
        let report = run_retention(&mut conn, &images, &policy, NOW, false).unwrap();
        assert_eq!(report.images_expired, 2);
        assert!(outside.exists(), "path traversal must not delete files outside images dir");
        assert_eq!(count_frames(&conn).unwrap(), 2, "images expired, text kept");
        let _ = (missing, unsafe_id);
    }

    #[test]
    fn zero_policy_keeps_everything() {
        let tmp = tempfile::tempdir().unwrap();
        let images = tmp.path();
        let mut conn = open_memory_db().unwrap();
        let _ = add(&mut conn, NOW - 400 * DAY, "ancient.webp", 5000, images);
        let policy = RetentionPolicy { keep_images_days: 0, keep_text_days: 0, max_gb: 0.0 };
        let report = run_retention(&mut conn, images, &policy, NOW, false).unwrap();
        assert_eq!(report.files_removed, 0);
        assert_eq!(count_frames(&conn).unwrap(), 1);
        assert!(images.join("ancient.webp").exists());
        assert!(SCHEMA_VERSION >= 1);
    }

    #[test]
    fn vacuum_flag_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let images = tmp.path();
        let mut conn = open_memory_db().unwrap();
        let _ = add(&mut conn, NOW, "x.webp", 10, images);
        let policy = RetentionPolicy { keep_images_days: 0, keep_text_days: 0, max_gb: 0.0 };
        let report = run_retention(&mut conn, images, &policy, NOW, true).unwrap();
        assert!(report.vacuumed);
    }
}
