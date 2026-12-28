//! Shared daemon state used by the HTTP server, capture thread, janitor and
//! worker supervisor.

use leanrecall_core::config::{AppPaths, Config, LoadedConfig};
use rusqlite::Connection;
use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

pub struct Shared {
    pub loaded: LoadedConfig,
    pub cfg: Config,
    pub paths: AppPaths,
    pub token: String,
    pub started_ms: i64,
    pub paused: AtomicBool,
    pub shutdown: AtomicBool,
    pub capture: Mutex<CaptureRuntime>,
    pub storage: Mutex<StorageStats>,
    pub workers: Mutex<WorkerView>,
    pub load_gate: Mutex<LoadGateView>,
    pub db: Mutex<Connection>,
}

impl Shared {
    pub fn new(
        loaded: LoadedConfig,
        cfg: Config,
        paths: AppPaths,
        token: String,
        db: Connection,
    ) -> Arc<Self> {
        let paused = cfg.capture.pause_on_start;
        let capture = CaptureRuntime {
            state: if paused { "paused".into() } else { "starting".into() },
            ocr_backend: cfg.ocr.backend.clone(),
            ..Default::default()
        };
        Arc::new(Self {
            loaded,
            cfg,
            paths,
            token,
            started_ms: leanrecall_core::util::now_ms(),
            paused: AtomicBool::new(paused),
            shutdown: AtomicBool::new(false),
            capture: Mutex::new(capture),
            storage: Mutex::new(StorageStats::default()),
            workers: Mutex::new(WorkerView::default()),
            load_gate: Mutex::new(LoadGateView::default()),
            db: Mutex::new(db),
        })
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
    }

    pub fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::Relaxed)
    }

    pub fn set_capture_state(&self, state: &str) {
        if let Ok(mut c) = self.capture.lock() {
            c.state = state.to_string();
        }
    }

    pub fn update_workers(&self, f: impl FnOnce(&mut WorkerView)) {
        if let Ok(mut w) = self.workers.lock() {
            f(&mut w);
        }
    }

    pub fn set_load_gate(&self, view: LoadGateView) {
        if let Ok(mut g) = self.load_gate.lock() {
            *g = view;
        }
    }
}

/// Live capture-loop status shown in the UI and `/api/status`.
#[derive(Debug, Clone, Serialize)]
pub struct CaptureRuntime {
    /// starting | capturing | paused | idle | locked | denied | error
    pub state: String,
    pub last_frame_ts: Option<i64>,
    pub last_app: String,
    pub last_error: Option<String>,
    /// windows | none | unavailable | unknown
    pub ocr_backend: String,
    pub last_tiles_changed: usize,
    /// Duration of the last OCR call in milliseconds.
    pub last_ocr_ms: Option<u64>,
    /// Frames kept by this daemon process.
    pub kept_frames: u64,
    /// App matching the denylist when `state == "denied"`.
    pub denied_reason: Option<String>,
}

impl Default for CaptureRuntime {
    fn default() -> Self {
        Self {
            state: "starting".into(),
            last_frame_ts: None,
            last_app: String::new(),
            last_error: None,
            ocr_backend: "unknown".into(),
            last_tiles_changed: 0,
            last_ocr_ms: None,
            kept_frames: 0,
            denied_reason: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct StorageStats {
    pub images_bytes: u64,
    pub images_files: u64,
    pub db_bytes: u64,
    pub frames: i64,
}

/// Worker supervisor view: one slot per optional worker.
#[derive(Debug, Clone, Serialize, Default)]
pub struct WorkerView {
    pub caption: WorkerSlotView,
    pub enrich: WorkerSlotView,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkerSlotView {
    /// disabled | manual | running | cooldown | backoff | waiting | capped |
    /// busy | starting
    pub status: String,
    pub running: bool,
    pub runs: u64,
    pub last_start_ts: Option<i64>,
    pub last_exit_ts: Option<i64>,
    pub last_exit_code: Option<i32>,
    pub last_error: Option<String>,
    pub next_try_ts: Option<i64>,
}

/// Latest system-load gate reading and decision, shown in `/api/status` and
/// as a tooltip in the UI.
#[derive(Debug, Clone, Serialize, Default)]
pub struct LoadGateView {
    pub enabled: bool,
    /// A full `sample_s` rolling window has been measured.
    pub ready: bool,
    pub busy: bool,
    pub reason: Option<String>,
    /// Effective CPU/GPU usage with LeanRecall's own processes subtracted.
    pub cpu_pct: Option<f32>,
    pub gpu_pct: Option<f32>,
    /// Raw system CPU/GPU usage before subtracting own processes.
    pub cpu_total_pct: Option<f32>,
    pub gpu_total_pct: Option<f32>,
    pub max_cpu_pct: u8,
    pub max_gpu_pct: u8,
    pub hysteresis_pct: u8,
    pub sample_s: u64,
}

impl Default for WorkerSlotView {
    fn default() -> Self {
        Self {
            status: "starting".into(),
            running: false,
            runs: 0,
            last_start_ts: None,
            last_exit_ts: None,
            last_exit_code: None,
            last_error: None,
            next_try_ts: None,
        }
    }
}
