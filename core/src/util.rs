//! Small time and path helpers.

use chrono::{Datelike, Local, NaiveDate, TimeZone};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MS_PER_DAY: i64 = 86_400_000;

/// Current unix time in milliseconds.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Local date path for image storage: `YYYY/MM/DD`.
pub fn local_date_path(ts_ms: i64) -> String {
    Local
        .timestamp_millis_opt(ts_ms)
        .single()
        .map(|dt| format!("{:04}/{:02}/{:02}", dt.year(), dt.month(), dt.day()))
        .unwrap_or_else(|| "1970/01/01".to_string())
}

/// Local day key used by the UI and the days endpoint: `YYYY-MM-DD`.
pub fn local_day_key(ts_ms: i64) -> String {
    Local
        .timestamp_millis_opt(ts_ms)
        .single()
        .map(|dt| format!("{:04}-{:02}-{:02}", dt.year(), dt.month(), dt.day()))
        .unwrap_or_else(|| "1970-01-01".to_string())
}

/// Convert a local `YYYY-MM-DD` day into a `[start, end)` millisecond range.
pub fn day_range_ms(day: &str) -> Option<(i64, i64)> {
    let date = NaiveDate::parse_from_str(day.trim(), "%Y-%m-%d").ok()?;
    let start = local_midnight_ms(date)?;
    let end = match date.succ_opt() {
        Some(next) => local_midnight_ms(next).unwrap_or(start + MS_PER_DAY),
        None => start + MS_PER_DAY,
    };
    if end <= start {
        Some((start, start + MS_PER_DAY))
    } else {
        Some((start, end))
    }
}

fn local_midnight_ms(date: NaiveDate) -> Option<i64> {
    let naive = date.and_hms_opt(0, 0, 0)?;
    Local
        .from_local_datetime(&naive)
        .earliest()
        .map(|dt| dt.timestamp_millis())
}

/// True when `ts_ms` falls inside the local day `YYYY-MM-DD`.
pub fn is_same_local_day(ts_ms: i64, day: &str) -> bool {
    local_day_key(ts_ms) == day
}

/// Join a stored relative image path onto the images dir, refusing absolute
/// paths, drive prefixes, parent traversal and other suspicious components.
pub fn safe_image_path(images_dir: &Path, rel: &str) -> Option<PathBuf> {
    if rel.trim().is_empty() {
        return None;
    }
    let path = Path::new(rel);
    if path.is_absolute() {
        return None;
    }
    for comp in path.components() {
        match comp {
            Component::Normal(part) => {
                if part.is_empty() {
                    return None;
                }
            }
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(images_dir.join(path))
}

/// Total size in bytes of all regular files under `dir` (non-recursive errors ignored).
pub fn dir_size_bytes(dir: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for entry in rd.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                stack.push(entry.path());
            } else if ft.is_file() {
                if let Ok(md) = entry.metadata() {
                    total = total.saturating_add(md.len());
                }
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn day_round_trip() {
        let (start, end) = day_range_ms("2026-02-03").expect("valid day");
        assert!(end > start);
        assert_eq!(local_day_key(start), "2026-02-03");
        assert_eq!(local_day_key(end - 1), "2026-02-03");
        assert_eq!(local_day_key(end), "2026-02-04");
        assert!(is_same_local_day(start + 12 * 3600 * 1000, "2026-02-03"));
    }

    #[test]
    fn bad_day_is_rejected() {
        assert!(day_range_ms("2026-13-40").is_none());
        assert!(day_range_ms("yesterday").is_none());
    }

    #[test]
    fn date_path_shape() {
        let ts = day_range_ms("2026-12-18").unwrap().0;
        assert_eq!(local_date_path(ts), "2026/12/18");
    }

    #[test]
    fn safe_image_path_blocks_traversal() {
        let base = Path::new("data/images");
        assert!(safe_image_path(base, "2026/12/18/1_0.webp").is_some());
        assert!(safe_image_path(base, "../secret.txt").is_none());
        assert!(safe_image_path(base, "2026/../../secret.txt").is_none());
        assert!(safe_image_path(base, "C:/Windows/win.ini").is_none());
        assert!(safe_image_path(base, "/etc/passwd").is_none());
        assert!(safe_image_path(base, "").is_none());
    }
}
