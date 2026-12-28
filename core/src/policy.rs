//! Capture privacy filters and caption triage policy.

use crate::config::{CaptionConfig, CaptureConfig};

/// Case-insensitive wildcard match supporting `*` (any sequence) and `?`.
pub fn wildcard_match_ci(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let t: Vec<char> = text.to_lowercase().chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut match_ti = 0usize;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            match_ti = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            match_ti += 1;
            ti = match_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn file_name_of(app: &str) -> &str {
    app.rsplit(['\\', '/']).next().unwrap_or(app)
}

/// True when the foreground app or window title matches the privacy denylist.
pub fn is_denied(cfg: &CaptureConfig, app: &str, title: &str) -> bool {
    let app_name = file_name_of(app);
    if !app_name.is_empty()
        && cfg
            .denylist_apps
            .iter()
            .any(|p| !p.trim().is_empty() && wildcard_match_ci(p.trim(), app_name))
    {
        return true;
    }
    let title_lc = title.to_lowercase();
    cfg.denylist_title_contains
        .iter()
        .map(|s| s.trim().to_lowercase())
        .any(|needle| !needle.is_empty() && title_lc.contains(&needle))
}

/// Decide whether a stored frame should be queued for an AI caption and how
/// urgently. Returns `None` for text-heavy pages where OCR is enough.
///
/// Rules (from the plan):
/// 1. sparse OCR text + image-oriented app -> priority 3 (likely photo/product page)
/// 2. sparse OCR text + large visual change        -> priority 2
/// 3. large visual change + image-oriented app     -> priority 1
/// 4. otherwise                                    -> not queued
pub fn caption_priority(
    cfg: &CaptionConfig,
    text_len: usize,
    tiles_changed: usize,
    app: &str,
    _title: &str,
) -> Option<i32> {
    let sparse = text_len < cfg.sparse_text_chars;
    let big = tiles_changed >= cfg.big_change_tiles;
    let app_name = file_name_of(app);
    let imagey = !app_name.is_empty()
        && cfg
            .imagey_apps
            .iter()
            .any(|a| !a.trim().is_empty() && wildcard_match_ci(a.trim(), app_name));
    match (sparse, big, imagey) {
        (true, _, true) => Some(3),
        (true, true, _) => Some(2),
        (_, true, true) => Some(1),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcard_matching() {
        assert!(wildcard_match_ci("chrome.exe", "Chrome.exe"));
        assert!(wildcard_match_ci("*bank*", "MyBankApp.exe"));
        assert!(wildcard_match_ci("keepass?.exe", "KeePass2.exe"));
        assert!(!wildcard_match_ci("keepass.exe", "KeePassXC.exe"));
        assert!(wildcard_match_ci("*", "anything"));
        assert!(wildcard_match_ci("a*b*c", "aXXbYYc"));
        assert!(!wildcard_match_ci("a*b*c", "aXXbYY"));
    }

    #[test]
    fn denylist_apps_and_titles() {
        let cfg = CaptureConfig::default();
        assert!(is_denied(&cfg, "KeePassXC.exe", "My Vault"));
        assert!(is_denied(&cfg, r"C:\Program Files\1Password\1Password.exe", "1Password"));
        assert!(is_denied(&cfg, "chrome.exe", "New Tab - InPrivate"));
        assert!(is_denied(&cfg, "firefox.exe", "Private Browsing"));
        assert!(!is_denied(&cfg, "Code.exe", "main.rs - Visual Studio Code"));
        assert!(!is_denied(&cfg, "chrome.exe", "Rust documentation"));
    }

    #[test]
    fn denylist_respects_custom_entries() {
        let mut cfg = CaptureConfig::default();
        cfg.denylist_apps = vec!["*bank*.exe".into()];
        cfg.denylist_title_contains = vec!["Payroll".into()];
        assert!(is_denied(&cfg, "MyBankApp.exe", "Home"));
        assert!(is_denied(&cfg, "notepad.exe", "2026 Payroll - Notepad"));
        assert!(!is_denied(&cfg, "notepad.exe", "notes.txt"));
    }

    #[test]
    fn caption_triage_follows_plan_rules() {
        let cfg = CaptionConfig::default(); // sparse<80, big>=12
        // sparse + imagey -> 3
        assert_eq!(caption_priority(&cfg, 10, 2, "chrome.exe", ""), Some(3));
        // sparse + big (non-imagey) -> 2
        assert_eq!(caption_priority(&cfg, 10, 30, "Code.exe", ""), Some(2));
        // big + imagey (text-heavy) -> 1
        assert_eq!(caption_priority(&cfg, 500, 30, "msedge.exe", ""), Some(1));
        // text-heavy in a browser: OCR is enough
        assert_eq!(caption_priority(&cfg, 500, 3, "chrome.exe", ""), None);
        // static sparse frame: nothing interesting
        assert_eq!(caption_priority(&cfg, 10, 2, "Code.exe", ""), None);
        // empty text on desktop with big change -> 2
        assert_eq!(caption_priority(&cfg, 0, 12, "explorer.exe", ""), Some(2));
        // app comparison is case-insensitive and ignores paths
        assert_eq!(caption_priority(&cfg, 0, 0, r"C:\x\Chrome.exe", ""), Some(3));
    }
}
