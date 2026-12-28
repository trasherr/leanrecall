//! The capture loop. Runs on a dedicated OS thread because screen capture, OS
//! OCR and SQLite are all blocking. Each tick:
//!
//! 1. apply manual pause, lock, idle and denylist gates (before any pixels are read);
//! 2. capture the active monitor (or all monitors when configured);
//! 3. run the cheap change gate against the last kept frame per monitor;
//! 4. if changed or forced, OCR, dedupe the text hash, encode WebP, write the
//!    image and insert the frame + FTS + queue rows in one SQLite transaction.

use crate::capture::{capture_shots, downscale_to_max_edge, encode_webp, write_atomic};
use crate::gate::Gate;
use crate::ocr::OcrHandle;
use crate::state::Shared;
use leanrecall_core::config::Config;
use leanrecall_core::{db, platform, policy, util};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub fn run_capture(shared: Arc<Shared>) {
    let cfg: Config = shared.cfg.clone();
    let mut conn = match db::open_db(&shared.paths.db_path) {
        Ok(conn) => conn,
        Err(e) => {
            mark_error(&shared, format!("opening database for capture: {e:#}"));
            return;
        }
    };

    let mut ocr = OcrHandle::spawn(&cfg.ocr);
    let init_res = ocr.wait_init();
    let backend_label = ocr.backend().to_string();
    if let Ok(mut c) = shared.capture.lock() {
        c.ocr_backend = backend_label.clone();
    }
    if let Err(e) = &init_res {
        tracing::warn!(error = %e, "OCR is not available; frames will be stored without OCR text");
        if let Ok(mut c) = shared.capture.lock() {
            c.last_error = Some(format!("OCR unavailable: {e}"));
        }
    } else if backend_label == "windows" {
        tracing::info!("Windows OCR engine ready");
    } else {
        tracing::info!("OCR disabled by configuration");
    }

    let mut gates: HashMap<i64, Gate> = HashMap::new();
    let mut last_text_hash: HashMap<i64, [u8; 32]> = HashMap::new();
    let mut last_kept: HashMap<i64, Instant> = HashMap::new();

    let interval = Duration::from_millis(cfg.capture.interval_ms.max(250));
    let mut next_tick = Instant::now();

    loop {
        sleep_until(next_tick, &shared);
        if shared.is_shutdown() {
            break;
        }
        let tick_start = Instant::now();
        next_tick = tick_start + interval;

        // 1. Gates evaluated before reading any screen content.
        if shared.is_paused() {
            mark_state(&shared, "paused", None);
            continue;
        }
        if platform::session_locked() {
            mark_state(&shared, "locked", None);
            continue;
        }
        if cfg.capture.idle_pause_ms > 0 && platform::idle_ms() >= cfg.capture.idle_pause_ms {
            mark_state(&shared, "idle", None);
            continue;
        }
        let fg = platform::foreground_info();
        if policy::is_denied(&cfg.capture, &fg.app, &fg.title) {
            let reason = if fg.app.trim().is_empty() {
                "title matched privacy filter".to_string()
            } else {
                format!("{} matched privacy filter", fg.app)
            };
            mark_state(&shared, "denied", Some(reason));
            continue;
        }

        // 2. Capture.
        let shots = match capture_shots(&cfg.capture, &fg) {
            Ok(shots) => shots,
            Err(e) => {
                mark_error(&shared, format!("screen capture failed: {e:#}"));
                continue;
            }
        };

        let mut tick_error: Option<String> = None;
        let mut kept_any = false;

        for shot in shots {
            let monitor = shot.monitor;
            let gate = gates
                .entry(monitor)
                .or_insert_with(|| Gate::from_config(&cfg.gate));
            let eval = gate.evaluate(&shot.image);
            let force = cfg.capture.force_every_s > 0
                && last_kept
                    .get(&monitor)
                    .map(|t| t.elapsed() >= Duration::from_secs(cfg.capture.force_every_s))
                    .unwrap_or(false);
            if !eval.changed && !force {
                continue;
            }

            // 3. OCR (blocking call into the dedicated OCR thread).
            let ocr_start = Instant::now();
            let text_result = ocr.recognize(&shot.image);
            let ocr_ms = ocr_start.elapsed().as_millis() as u64;
            let text = match text_result {
                Ok(t) => t.trim().to_string(),
                Err(e) => {
                    tick_error = Some(format!("OCR failed: {e}"));
                    String::new()
                }
            };
            let text_len = text.chars().count();
            let th = db::text_hash(&text);
            let text_same = last_text_hash.get(&monitor) == Some(&th);
            let index_text = !text_same;

            // 4. Caption triage (integer comparisons only; no model in the daemon).
            let caption_priority = if cfg.caption.enabled {
                policy::caption_priority(&cfg.caption, text_len, eval.tiles_changed, &fg.app, &fg.title)
            } else {
                None
            };

            // 5. Downscale for storage (if configured) and atomically write the
            // screenshot. OCR and change detection above used the full-res frame.
            let ts = util::now_ms();
            let date_path = util::local_date_path(ts);
            let file_name = format!("{ts}_{monitor}.webp");
            let rel_path = format!("{date_path}/{file_name}");
            let abs_path = shared.paths.images_dir.join(&date_path).join(&file_name);
            let resized = downscale_to_max_edge(&shot.image, cfg.storage.max_image_edge);
            let stored_image = resized.as_ref().unwrap_or(&shot.image);
            let mut written: Option<(String, u64)> = None;
            match encode_webp(stored_image, cfg.storage.webp_quality)
                .and_then(|bytes| {
                    let len = bytes.len() as u64;
                    write_atomic(&abs_path, &bytes)?;
                    Ok(len)
                }) {
                Ok(len) => written = Some((rel_path, len)),
                Err(e) => {
                    // Keep the text/metadata even if the image could not be saved.
                    tick_error = Some(format!("saving screenshot failed: {e:#}"));
                    tracing::warn!(error = %e, "could not save screenshot; keeping OCR text without image");
                }
            }

            // 6. One transaction for the frame, FTS row and queues.
            let rec = db::FrameRecord {
                ts,
                monitor,
                path: written.as_ref().map(|(p, _)| p.as_str()),
                app: &fg.app,
                title: &fg.title,
                text_hash: th,
                text: &text,
                text_len,
                tiles_changed: eval.tiles_changed,
                index_text,
                caption_priority,
            };
            match db::insert_frame(&mut conn, &rec) {
                Ok(frame_id) => {
                    gate.commit(&eval);
                    last_text_hash.insert(monitor, th);
                    last_kept.insert(monitor, Instant::now());
                    kept_any = true;
                    if let Some((_, len)) = &written {
                        if let Ok(mut st) = shared.storage.lock() {
                            st.images_bytes = st.images_bytes.saturating_add(*len);
                            st.images_files += 1;
                        }
                    }
                    tracing::debug!(
                        frame_id,
                        monitor,
                        tiles = eval.tiles_changed,
                        forced = force && !eval.changed,
                        text_len,
                        index_text,
                        caption_priority,
                        ocr_ms,
                        "kept frame"
                    );
                    if let Ok(mut c) = shared.capture.lock() {
                        c.last_frame_ts = Some(ts);
                        c.last_app = fg.app.clone();
                        c.last_tiles_changed = eval.tiles_changed;
                        c.last_ocr_ms = Some(ocr_ms);
                        c.kept_frames += 1;
                        c.denied_reason = None;
                    }
                }
                Err(e) => {
                    tick_error = Some(format!("database insert failed: {e:#}"));
                    tracing::warn!(error = %e, "failed to store frame");
                    if let Some((_, len)) = &written {
                        // The image file exists but no row references it; remove it.
                        let _ = std::fs::remove_file(&abs_path);
                        let _ = len;
                    }
                }
            }
        }

        if let Ok(mut c) = shared.capture.lock() {
            c.state = "capturing".to_string();
            c.denied_reason = None;
            if tick_error.is_some() {
                c.last_error = tick_error.take();
            } else if kept_any || c.ocr_backend != "unavailable" {
                c.last_error = None;
            }
        }
        if let Some(err) = tick_error {
            tracing::warn!("{err}");
        }
    }
}

fn sleep_until(deadline: Instant, shared: &Shared) {
    loop {
        if shared.is_shutdown() {
            return;
        }
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        let remaining = deadline - now;
        std::thread::sleep(remaining.min(Duration::from_millis(100)));
    }
}

fn mark_state(shared: &Shared, state: &str, denied_reason: Option<String>) {
    if let Ok(mut c) = shared.capture.lock() {
        if c.state != state {
            tracing::debug!(from = %c.state, to = state, "capture state changed");
        }
        c.state = state.to_string();
        c.denied_reason = denied_reason;
    }
}

fn mark_error(shared: &Shared, msg: String) {
    tracing::warn!("{msg}");
    if let Ok(mut c) = shared.capture.lock() {
        c.state = "error".to_string();
        c.last_error = Some(msg);
    }
}
