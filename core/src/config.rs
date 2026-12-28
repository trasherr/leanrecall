//! Configuration model, defaults and path resolution.
//!
//! Config is TOML. Every field is optional and falls back to a sensible
//! default, so an empty file (or no file at all) is a valid configuration.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const APP_NAME: &str = "LeanRecall";
pub const DEFAULT_PORT: u16 = 8083;
pub const DB_FILE_NAME: &str = "leanrecall.db";
pub const TOKEN_FILE_NAME: &str = "token";
pub const IMAGES_DIR_NAME: &str = "images";
pub const LOGS_DIR_NAME: &str = "logs";

pub const DEFAULT_CAPTION_PROMPT: &str = "Describe the main objects, colors and scene in this screenshot in one or two factual sentences. Do not guess brand names or text you cannot clearly see.";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    pub server: ServerConfig,
    pub capture: CaptureConfig,
    pub gate: GateConfig,
    pub storage: StorageConfig,
    pub ocr: OcrConfig,
    pub caption: CaptionConfig,
    pub enrich: EnrichConfig,
    pub load_gate: LoadGateConfig,
}

impl Config {
    /// Clamp nonsensical values so a typo in config cannot make the daemon
    /// spin or write garbage.
    pub fn validate(&mut self) {
        if self.server.port == 0 {
            self.server.port = DEFAULT_PORT;
        }
        self.capture.interval_ms = self.capture.interval_ms.max(250);
        self.gate.tile_delta = self.gate.tile_delta.clamp(1, 64);
        self.gate.min_tiles_changed = self.gate.min_tiles_changed.max(1);
        if !self.storage.webp_quality.is_finite() {
            self.storage.webp_quality = 70.0;
        }
        self.storage.webp_quality = self.storage.webp_quality.clamp(10.0, 95.0);
        if self.storage.max_image_edge != 0 {
            self.storage.max_image_edge = self.storage.max_image_edge.clamp(320, 16384);
        }
        if self.caption.max_image_px < 64 {
            self.caption.max_image_px = 64;
        }
        if self.caption.model_name.trim().is_empty() {
            self.caption.model_name = "vlm".to_string();
        }
        if self.caption.max_tries == 0 {
            self.caption.max_tries = 2;
        }
        if self.enrich.batch_size == 0 {
            self.enrich.batch_size = 16;
        }
        if self.enrich.max_chars < 64 {
            self.enrich.max_chars = 64;
        }
        if self.enrich.max_tries == 0 {
            self.enrich.max_tries = 2;
        }
        if self.enrich.model_name.trim().is_empty() {
            self.enrich.model_name = "default".to_string();
        }
        self.load_gate.max_cpu_pct = self.load_gate.max_cpu_pct.clamp(1, 100);
        self.load_gate.max_gpu_pct = self.load_gate.max_gpu_pct.clamp(1, 100);
        self.load_gate.hysteresis_pct = self.load_gate.hysteresis_pct.min(100);
        self.load_gate.sample_s = self.load_gate.sample_s.clamp(1, 60);
        self.load_gate.pause_when_running = self
            .load_gate
            .pause_when_running
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    /// Loopback-only HTTP port for the UI and API.
    pub port: u16,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self { port: DEFAULT_PORT }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CaptureConfig {
    /// Delay between capture ticks.
    pub interval_ms: u64,
    /// Stop capturing after this long without user input. 0 disables the idle gate.
    pub idle_pause_ms: u64,
    /// Capture a frame anyway after this long without a kept frame (0 disables).
    pub force_every_s: u64,
    /// Capture every monitor instead of only the monitor holding the foreground window.
    pub all_monitors: bool,
    /// Start in the paused state (same as clicking Pause in the UI).
    pub pause_on_start: bool,
    /// Process names to never capture. Supports `*` wildcards; case-insensitive.
    pub denylist_apps: Vec<String>,
    /// Window-title substrings to never capture; case-insensitive.
    pub denylist_title_contains: Vec<String>,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            interval_ms: 2000,
            idle_pause_ms: 300_000,
            force_every_s: 600,
            all_monitors: false,
            pause_on_start: false,
            denylist_apps: default_deny_apps(),
            denylist_title_contains: default_deny_titles(),
        }
    }
}

fn default_deny_apps() -> Vec<String> {
    ["KeePass.exe", "KeePassXC.exe", "1Password.exe", "Bitwarden.exe", "LastPass.exe"]
        .iter()
        .map(|s| s.to_string())
        .collect()
}

fn default_deny_titles() -> Vec<String> {
    ["incognito", "inprivate", "private browsing", "private window"]
        .iter()
        .map(|s| s.to_string())
        .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GateConfig {
    /// Per-tile mean-luma delta (0-255) that counts as a changed tile.
    pub tile_delta: u8,
    /// Number of changed tiles needed before a frame is considered new.
    pub min_tiles_changed: usize,
}

impl Default for GateConfig {
    fn default() -> Self {
        Self { tile_delta: 6, min_tiles_changed: 2 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageConfig {
    /// Data directory. Empty means the OS local app-data dir (`%LOCALAPPDATA%\LeanRecall`).
    pub data_dir: String,
    /// Lossy WebP quality (10-95).
    pub webp_quality: f32,
    /// Delete screenshot images older than this many days (0 = keep forever).
    pub keep_images_days: u32,
    /// Longest edge in pixels for stored screenshots; larger frames are
    /// downscaled proportionally before WebP encoding (0 = keep native
    /// resolution). OCR still runs on the full-resolution capture.
    pub max_image_edge: u32,
    /// Delete all records (text, captions, vectors) older than this many days (0 = keep forever).
    pub keep_text_days: u32,
    /// Upper bound for the images directory; oldest images are removed first (0 = no cap).
    pub max_gb: f64,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            data_dir: String::new(),
            webp_quality: 70.0,
            keep_images_days: 30,
            max_image_edge: 1920,
            keep_text_days: 180,
            max_gb: 5.0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct OcrConfig {
    pub enabled: bool,
    /// `windows` (Windows.Media.Ocr) or `none`.
    pub backend: String,
    /// Optional BCP-47 language tag, e.g. `en-US`. Empty = user profile languages.
    pub language: String,
}

impl Default for OcrConfig {
    fn default() -> Self {
        Self { enabled: true, backend: "windows".to_string(), language: String::new() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CaptionConfig {
    pub enabled: bool,
    /// Let the daemon launch the caption worker when the user is idle on AC power.
    pub auto_spawn: bool,
    /// Command that starts the local inference server (llama-server by default).
    pub server_cmd: String,
    /// Extra arguments appended when starting the inference server.
    pub extra_args: Vec<String>,
    pub model_path: String,
    pub mmproj_path: String,
    /// Label stored on each caption. Only this model's captions are searched.
    pub model_name: String,
    /// Model name sent in the request body (optional). llama-server ignores it;
    /// Ollama's OpenAI-compatible endpoint requires it (e.g. `qwen2.5vl:3b`).
    /// `model_name` remains the label used for storage and search.
    pub model: String,
    pub port: u16,
    pub n_gpu_layers: u32,
    pub ctx: u32,
    /// If false, the worker assumes a server is already listening on `port`.
    pub manage_server: bool,
    pub server_start_timeout_s: u64,
    pub request_timeout_s: u64,
    pub max_per_hour: u32,
    pub max_image_px: u32,
    pub max_tokens: u32,
    /// Require at least this much user inactivity before running.
    pub idle_min_ms: u64,
    pub require_ac: bool,
    pub prompt: String,
    /// Frames with fewer OCR characters than this are "sparse".
    pub sparse_text_chars: usize,
    /// Frames with at least this many changed gate tiles are a "big change".
    pub big_change_tiles: usize,
    /// Apps whose mostly-image pages should be captioned.
    pub imagey_apps: Vec<String>,
    pub max_tries: u32,
}

impl Default for CaptionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            auto_spawn: true,
            server_cmd: "llama-server".to_string(),
            extra_args: Vec::new(),
            model_path: "models/vlm.gguf".to_string(),
            mmproj_path: "models/vlm-mmproj.gguf".to_string(),
            model_name: "vlm".to_string(),
            model: String::new(),
            port: 8089,
            n_gpu_layers: 0,
            ctx: 2048,
            manage_server: true,
            server_start_timeout_s: 120,
            request_timeout_s: 300,
            max_per_hour: 120,
            max_image_px: 768,
            max_tokens: 80,
            idle_min_ms: 120_000,
            require_ac: true,
            prompt: DEFAULT_CAPTION_PROMPT.to_string(),
            sparse_text_chars: 80,
            big_change_tiles: 12,
            imagey_apps: default_imagey_apps(),
            max_tries: 2,
        }
    }
}

fn default_imagey_apps() -> Vec<String> {
    [
        "chrome.exe",
        "msedge.exe",
        "firefox.exe",
        "brave.exe",
        "opera.exe",
        "vivaldi.exe",
        "arc.exe",
        "Photos.exe",
        "msedgewebview2.exe",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EnrichConfig {
    pub enabled: bool,
    pub auto_spawn: bool,
    /// OpenAI-compatible embeddings endpoint, e.g. `http://127.0.0.1:8090/v1/embeddings`.
    pub endpoint: String,
    /// Model name sent in the request body.
    pub model: String,
    /// Label stored with vectors; only vectors from this model label are searched.
    pub model_name: String,
    pub api_key: String,
    pub batch_size: usize,
    pub max_chars: usize,
    pub timeout_s: u64,
    pub idle_min_ms: u64,
    pub require_ac: bool,
    pub max_tries: u32,
}

impl Default for EnrichConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            auto_spawn: true,
            endpoint: "http://127.0.0.1:8090/v1/embeddings".to_string(),
            model: "text-embedding".to_string(),
            model_name: "default".to_string(),
            api_key: String::new(),
            batch_size: 16,
            max_chars: 2000,
            timeout_s: 120,
            idle_min_ms: 120_000,
            require_ac: true,
            max_tries: 2,
        }
    }
}

/// System-load gate for compute-heavy workers (`caption`, `enrich`).
///
/// Workers may start only while effective CPU and GPU utilization (total
/// system load minus LeanRecall's own processes) are below the limits, and
/// they stop once usage crosses the limit plus hysteresis. Usage is averaged
/// over `sample_s`; an unavailable GPU counter is ignored.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LoadGateConfig {
    pub enabled: bool,
    /// Start only while CPU usage is below this percent (1-100).
    pub max_cpu_pct: u8,
    /// Start only while GPU usage is below this percent (1-100).
    pub max_gpu_pct: u8,
    /// A running worker stops once usage rises above `max + hysteresis`
    /// (clamped to 100), preventing start/stop churn near the limit.
    pub hysteresis_pct: u8,
    /// Rolling-average window in seconds (1-60).
    pub sample_s: u64,
    /// Optional process names (case-insensitive, `*` and `?` wildcards) that
    /// suppress heavy workers while any matching process is running.
    pub pause_when_running: Vec<String>,
}

impl Default for LoadGateConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_cpu_pct: 30,
            max_gpu_pct: 30,
            hysteresis_pct: 10,
            sample_s: 5,
            pause_when_running: Vec::new(),
        }
    }
}

/// A loaded configuration plus where it came from, so relative paths can be
/// resolved consistently (the daemon passes the same file to its workers).
#[derive(Debug, Clone)]
pub struct LoadedConfig {
    pub cfg: Config,
    pub config_path: Option<PathBuf>,
    pub base_dir: PathBuf,
}

impl LoadedConfig {
    /// Load config from `explicit`, else `LEANRECALL_CONFIG`, else `./config.toml`
    /// if present, else built-in defaults.
    pub fn load(explicit: Option<&Path>) -> Result<Self> {
        let env_path = std::env::var_os("LEANRECALL_CONFIG").map(PathBuf::from);
        let default_candidate = {
            let p = PathBuf::from("config.toml");
            p.exists().then_some(p)
        };
        let candidate = explicit.map(Path::to_path_buf).or(env_path).or(default_candidate);

        match candidate {
            Some(p) => {
                let abs = std::fs::canonicalize(&p)
                    .with_context(|| format!("config file not found: {}", p.display()))?;
                let text = std::fs::read_to_string(&abs)
                    .with_context(|| format!("reading config {}", abs.display()))?;
                let mut cfg: Config = toml::from_str(&text)
                    .with_context(|| format!("parsing config {}", abs.display()))?;
                cfg.validate();
                let base_dir = abs
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
                Ok(Self { cfg, config_path: Some(abs), base_dir })
            }
            None => {
                let mut cfg = Config::default();
                cfg.validate();
                let base_dir = std::env::current_dir().unwrap_or_default();
                Ok(Self { cfg, config_path: None, base_dir })
            }
        }
    }

    /// Resolve a path from the config file relative to the config's directory.
    pub fn resolve(&self, p: &str) -> PathBuf {
        let path = PathBuf::from(p);
        if path.is_absolute() {
            path
        } else {
            self.base_dir.join(path)
        }
    }

    /// Resolve the data directory: CLI override, then `[storage].data_dir`,
    /// then the per-user local app-data directory.
    pub fn data_dir(&self, cli_override: Option<&Path>) -> PathBuf {
        if let Some(d) = cli_override {
            if d.is_absolute() {
                return d.to_path_buf();
            }
            return std::env::current_dir().unwrap_or_default().join(d);
        }
        let configured = self.cfg.storage.data_dir.trim();
        if !configured.is_empty() {
            return self.resolve(configured);
        }
        default_data_dir()
    }
}

pub fn default_data_dir() -> PathBuf {
    directories::BaseDirs::new()
        .map(|b| b.data_local_dir().join(APP_NAME))
        .unwrap_or_else(|| {
            std::env::current_dir()
                .unwrap_or_default()
                .join("leanrecall-data")
        })
}

/// All filesystem locations used by the daemon and workers.
#[derive(Debug, Clone)]
pub struct AppPaths {
    pub data_dir: PathBuf,
    pub db_path: PathBuf,
    pub images_dir: PathBuf,
    pub token_path: PathBuf,
    pub logs_dir: PathBuf,
    pub config_path: Option<PathBuf>,
    pub base_dir: PathBuf,
}

impl AppPaths {
    pub fn new(loaded: &LoadedConfig, data_dir_override: Option<&Path>) -> Self {
        let data_dir = loaded.data_dir(data_dir_override);
        Self {
            db_path: data_dir.join(DB_FILE_NAME),
            images_dir: data_dir.join(IMAGES_DIR_NAME),
            token_path: data_dir.join(TOKEN_FILE_NAME),
            logs_dir: data_dir.join(LOGS_DIR_NAME),
            data_dir,
            config_path: loaded.config_path.clone(),
            base_dir: loaded.base_dir.clone(),
        }
    }

    pub fn ensure_dirs(&self) -> Result<()> {
        std::fs::create_dir_all(&self.data_dir)
            .with_context(|| format!("creating data dir {}", self.data_dir.display()))?;
        std::fs::create_dir_all(&self.images_dir)
            .with_context(|| format!("creating images dir {}", self.images_dir.display()))?;
        Ok(())
    }

    pub fn resolve_base(&self, p: &str) -> PathBuf {
        let path = PathBuf::from(p);
        if path.is_absolute() {
            path
        } else {
            self.base_dir.join(path)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_valid() {
        let mut cfg = Config::default();
        cfg.validate();
        assert_eq!(cfg.server.port, DEFAULT_PORT);
        assert!(cfg.capture.interval_ms >= 250);
        assert!(cfg.caption.enabled);
        assert!(!cfg.enrich.enabled);
        assert_eq!(cfg.storage.webp_quality, 70.0);
        assert_eq!(cfg.storage.max_image_edge, 1920);
    }

    #[test]
    fn partial_toml_fills_defaults() {
        let cfg: Config = toml::from_str(
            r#"
            [storage]
            max_gb = 2.5
            keep_images_days = 7

            [caption]
            model_name = "qwen3-vl"
            "#,
        )
        .unwrap();
        assert_eq!(cfg.storage.max_gb, 2.5);
        assert_eq!(cfg.storage.keep_images_days, 7);
        assert_eq!(cfg.storage.keep_text_days, 180);
        assert_eq!(cfg.storage.max_image_edge, 1920);
        assert_eq!(cfg.caption.model_name, "qwen3-vl");
        assert_eq!(cfg.caption.port, 8089);
        assert_eq!(cfg.gate.min_tiles_changed, 2);
        assert_eq!(cfg.capture.denylist_apps.len(), 5);
        assert!(cfg.load_gate.enabled);
        assert_eq!(cfg.load_gate.max_cpu_pct, 30);
    }

    #[test]
    fn load_gate_config_parses_and_clamps() {
        let cfg: Config = toml::from_str(
            r#"
            [load_gate]
            enabled = true
            max_cpu_pct = 25
            max_gpu_pct = 200
            hysteresis_pct = 5
            sample_s = 0
            pause_when_running = [" blender.exe ", ""]
            "#,
        )
        .unwrap();
        let mut cfg = cfg;
        cfg.validate();
        assert!(cfg.load_gate.enabled);
        assert_eq!(cfg.load_gate.max_cpu_pct, 25);
        assert_eq!(cfg.load_gate.max_gpu_pct, 100);
        assert_eq!(cfg.load_gate.hysteresis_pct, 5);
        assert_eq!(cfg.load_gate.sample_s, 1);
        assert_eq!(cfg.load_gate.pause_when_running, vec!["blender.exe".to_string()]);
    }

    #[test]
    fn validate_clamps_bad_values() {
        let mut cfg = Config::default();
        cfg.capture.interval_ms = 1;
        cfg.storage.webp_quality = 400.0;
        cfg.storage.max_image_edge = 100;
        cfg.caption.model_name = "  ".into();
        cfg.server.port = 0;
        cfg.validate();
        assert_eq!(cfg.capture.interval_ms, 250);
        assert_eq!(cfg.storage.webp_quality, 95.0);
        assert_eq!(cfg.storage.max_image_edge, 320);
        cfg.storage.max_image_edge = 0;
        cfg.validate();
        assert_eq!(cfg.storage.max_image_edge, 0);
        assert_eq!(cfg.caption.model_name, "vlm");
        assert_eq!(cfg.server.port, DEFAULT_PORT);
    }

    #[test]
    fn relative_paths_resolve_against_config_dir() {
        let loaded = LoadedConfig {
            cfg: Config::default(),
            config_path: Some(PathBuf::from("/tmp/lean/config.toml")),
            base_dir: PathBuf::from("/tmp/lean"),
        };
        assert_eq!(loaded.resolve("models/vlm.gguf"), PathBuf::from("/tmp/lean/models/vlm.gguf"));
        assert_eq!(loaded.resolve("/abs/model.gguf"), PathBuf::from("/abs/model.gguf"));
    }
}
