//! Hourly maintenance: run retention (expire old images/text, enforce the
//! image-directory size cap), checkpoint the WAL and occasionally VACUUM while
//! the user is idle. Also refreshes the cached storage footprint shown by the UI.

use crate::state::{Shared, StorageStats};
use leanrecall_core::retention::{run_retention, RetentionPolicy};
use leanrecall_core::{db, platform, util};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const HOUR_MS: i64 = 3_600_000;
const VACUUM_EVERY_MS: i64 = 7 * 24 * HOUR_MS;
const LAST_VACUUM_KEY: &str = "last_vacuum_ms";

pub fn run_janitor(shared: Arc<Shared>) {
    let mut conn = match db::open_db(&shared.paths.db_path) {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(error = %e, "janitor could not open the database; retention disabled");
            return;
        }
    };
    let mut next_run = util::now_ms(); // run once at startup

    loop {
        if shared.is_shutdown() {
            break;
        }
        let now = util::now_ms();
        if now >= next_run {
            run_once(&shared, &mut conn, now);
            refresh_storage(&shared, &conn);
            next_run = util::now_ms() + HOUR_MS;
        }
        for _ in 0..5 {
            if shared.is_shutdown() {
                return;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

fn run_once(shared: &Shared, conn: &mut rusqlite::Connection, now: i64) {
    let policy = RetentionPolicy::from(&shared.cfg.storage);
    let last_vacuum: i64 = db::get_meta(conn, LAST_VACUUM_KEY)
        .ok()
        .flatten()
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);
    let idle_long_enough = platform::idle_ms() >= 60_000;
    let allow_vacuum = idle_long_enough
        && !platform::session_locked()
        && platform::on_ac_power()
        && now.saturating_sub(last_vacuum) >= VACUUM_EVERY_MS;

    match run_retention(conn, &shared.paths.images_dir, &policy, now, allow_vacuum) {
        Ok(report) => {
            if report.vacuumed {
                let _ = db::set_meta(conn, LAST_VACUUM_KEY, &now.to_string());
            }
            if report.frames_expired > 0
                || report.images_expired > 0
                || report.size_trimmed_images > 0
                || report.vacuumed
            {
                tracing::info!(
                    images_expired = report.images_expired,
                    frames_expired = report.frames_expired,
                    size_trimmed_images = report.size_trimmed_images,
                    files_removed = report.files_removed,
                    bytes_freed = report.bytes_freed,
                    vacuumed = report.vacuumed,
                    "retention pass complete"
                );
            }
        }
        Err(e) => tracing::warn!(error = %e, "retention pass failed"),
    }
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn count_files(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut count = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        match entry.file_type() {
            Ok(ft) if ft.is_dir() => count += count_files(&path),
            Ok(ft) if ft.is_file() => count += 1,
            _ => {}
        }
    }
    count
}

/// Recompute the footprint shown in `/api/status` and the UI sidebar.
pub fn refresh_storage(shared: &Shared, conn: &rusqlite::Connection) {
    let images_bytes = util::dir_size_bytes(&shared.paths.images_dir);
    let images_files = count_files(&shared.paths.images_dir);
    let db_path = &shared.paths.db_path;
    let db_bytes = file_len(db_path) + file_len(&with_suffix(db_path, "-wal"));
    let frames = db::count_frames(conn).unwrap_or(0);
    if let Ok(mut st) = shared.storage.lock() {
        *st = StorageStats {
            images_bytes,
            images_files,
            db_bytes,
            frames,
        };
    }
}
