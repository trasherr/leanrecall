//! LeanRecall caption worker.
//!
//! Small optional helper that turns image-only frames into short text
//! descriptions using a local, OpenAI-compatible vision-language model
//! (`llama-server` by default). It only runs while the user has been idle and
//! (by default) on AC power, so the daemon itself never loads a model.
//!
//! Exit codes: 0 when there is nothing to do or a privacy/power gate closed,
//! non-zero on inference/server errors so the daemon backs off and retries.

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine as _;
use image::ImageEncoder as _;
use leanrecall_core::config::{AppPaths, CaptionConfig, LoadedConfig, DEFAULT_CAPTION_PROMPT};
use leanrecall_core::load::{self, GateStage, LoadMonitor};
use leanrecall_core::{db, http, platform, util};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tracing_subscriber::EnvFilter;

const HELP: &str = "\
LeanRecall caption worker

USAGE:
    caption [--config <PATH>] [--data-dir <PATH>]

Reads [caption] from the config, then captions pending image-only frames while
the user is idle. Normally started automatically by leanrecalld.

OPTIONS:
    -c, --config <PATH>      TOML config file (default: $LEANRECALL_CONFIG or ./config.toml)
        --data-dir <PATH>    Override the data directory
    -h, --help               Print this help
    -V, --version            Print the version
";

#[derive(Debug, Default)]
struct Cli {
    config: Option<PathBuf>,
    data_dir: Option<PathBuf>,
    help: bool,
    version: bool,
}

fn parse_cli<I: IntoIterator<Item = String>>(args: I) -> std::result::Result<Cli, String> {
    let mut cli = Cli::default();
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(v.to_string())),
            _ => (arg.clone(), None),
        };
        let mut value = |name: &str| -> std::result::Result<String, String> {
            if let Some(v) = inline.clone() {
                if v.is_empty() {
                    return Err(format!("{name} requires a value"));
                }
                return Ok(v);
            }
            it.next()
                .filter(|v| !v.is_empty())
                .ok_or_else(|| format!("{name} requires a value"))
        };
        match flag.as_str() {
            "-h" | "--help" => cli.help = true,
            "-V" | "--version" => cli.version = true,
            "-c" | "--config" => cli.config = Some(PathBuf::from(value("--config")?)),
            "--data-dir" => cli.data_dir = Some(PathBuf::from(value("--data-dir")?)),
            other => return Err(format!("unknown argument '{other}'")),
        }
    }
    Ok(cli)
}

fn init_logging() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_ansi(false)
        .try_init();
}

fn main() {
    let cli = match parse_cli(std::env::args().skip(1)) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("caption: {e}\n\nTry 'caption --help' for usage.");
            std::process::exit(2);
        }
    };
    if cli.help {
        print!("{HELP}");
        return;
    }
    if cli.version {
        println!("caption {}", leanrecall_core::VERSION);
        return;
    }
    init_logging();
    if let Err(e) = run(cli) {
        tracing::error!(error = %format!("{e:#}"), "caption worker failed");
        std::process::exit(1);
    }
}

// ---------------------------------------------------------------------------
// Gating
// ---------------------------------------------------------------------------

enum Gate {
    Open,
    Closed(String),
}

fn check_gates(cfg: &CaptionConfig) -> Gate {
    if platform::session_locked() {
        return Gate::Closed("session is locked".into());
    }
    let idle = platform::idle_ms();
    if idle < cfg.idle_min_ms {
        return Gate::Closed(format!(
            "user is active (idle {}ms < idle_min_ms {}ms)",
            idle, cfg.idle_min_ms
        ));
    }
    if cfg.require_ac && !platform::on_ac_power() {
        return Gate::Closed("on battery power (require_ac = true)".into());
    }
    Gate::Open
}

fn hourly_cap_reached(conn: &rusqlite::Connection, cfg: &CaptionConfig, now: i64) -> Result<bool> {
    if cfg.max_per_hour == 0 {
        return Ok(false);
    }
    let last_hour = db::captions_last_hour(conn, now)?;
    Ok(last_hour >= i64::from(cfg.max_per_hour))
}

// ---------------------------------------------------------------------------
// Managed inference server
// ---------------------------------------------------------------------------

fn health_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/health")
}

/// A local server is usable when it answers `/health` with 2xx, or with 404
/// (some OpenAI-compatible servers do not implement `/health` but are up).
fn health_ok(code: u16) -> bool {
    (200..300).contains(&code) || code == 404
}

struct ServerGuard {
    child: Option<Child>,
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn start_server(cfg: &CaptionConfig, paths: &AppPaths) -> Result<ServerGuard> {
    let cmd_name = cfg.server_cmd.trim();
    if cmd_name.is_empty() {
        bail!("[caption].server_cmd is empty; cannot start the inference server");
    }
    let model = paths.resolve_base(&cfg.model_path);
    if !model.is_file() {
        bail!(
            "caption model file not found: {} (set [caption].model_path)",
            model.display()
        );
    }
    let mut args: Vec<std::ffi::OsString> = Vec::new();
    args.push("-m".into());
    args.push(model.as_os_str().to_os_string());
    if !cfg.mmproj_path.trim().is_empty() {
        let mmproj = paths.resolve_base(&cfg.mmproj_path);
        if !mmproj.is_file() {
            bail!(
                "caption multimodal projector not found: {} (set [caption].mmproj_path)",
                mmproj.display()
            );
        }
        args.push("--mmproj".into());
        args.push(mmproj.into_os_string());
    }
    args.push("--host".into());
    args.push("127.0.0.1".into());
    args.push("--port".into());
    args.push(cfg.port.to_string().into());
    args.push("-c".into());
    args.push(cfg.ctx.to_string().into());
    args.push("-ngl".into());
    args.push(cfg.n_gpu_layers.to_string().into());
    for extra in &cfg.extra_args {
        args.push(extra.into());
    }

    let mut cmd = Command::new(cmd_name);
    cmd.args(&args).stdin(Stdio::null());
    let _ = std::fs::create_dir_all(&paths.logs_dir);
    let log_path = paths.logs_dir.join("caption-server.log");
    match std::fs::OpenOptions::new().create(true).append(true).open(&log_path) {
        Ok(file) => {
            let err_file = file.try_clone().ok();
            cmd.stdout(Stdio::from(file));
            match err_file {
                Some(f) => {
                    cmd.stderr(Stdio::from(f));
                }
                None => {
                    cmd.stderr(Stdio::null());
                }
            }
        }
        Err(_) => {
            cmd.stdout(Stdio::null());
            cmd.stderr(Stdio::null());
        }
    }
    platform::hide_console_window(&mut cmd);

    let mut child = cmd
        .spawn()
        .with_context(|| format!("starting inference server '{cmd_name}'"))?;
    tracing::info!(
        server = cmd_name,
        port = cfg.port,
        model = %model.display(),
        "waiting for the caption inference server to become ready"
    );

    let deadline =
        Instant::now() + Duration::from_secs(cfg.server_start_timeout_s.clamp(5, 3600));
    let mut last_problem: String;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                bail!(
                    "inference server exited before becoming ready ({status}); see logs/caption-server.log"
                );
            }
            Ok(None) => {}
            Err(e) => bail!("could not poll inference server process: {e}"),
        }
        match http::get_status(&health_url(cfg.port), None, Duration::from_secs(2)) {
            Ok(code) if health_ok(code) => {
                tracing::info!(port = cfg.port, "caption inference server is ready");
                return Ok(ServerGuard { child: Some(child) });
            }
            Ok(code) => last_problem = format!("GET /health returned HTTP {code}"),
            Err(e) => last_problem = format!("{e:#}"),
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "inference server was not ready within {}s: {} (see logs/caption-server.log)",
                cfg.server_start_timeout_s,
                last_problem
            );
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

fn require_external_server(cfg: &CaptionConfig) -> Result<()> {
    match http::get_status(&health_url(cfg.port), None, Duration::from_secs(3)) {
        Ok(code) if health_ok(code) => Ok(()),
        Ok(code) => bail!(
            "inference server on 127.0.0.1:{} is not healthy (GET /health returned HTTP {code})",
            cfg.port
        ),
        Err(e) => bail!(
            "no healthy inference server on 127.0.0.1:{} (manage_server = false): {e:#}",
            cfg.port
        ),
    }
}

// ---------------------------------------------------------------------------
// Image preparation and model call
// ---------------------------------------------------------------------------

/// Decode a stored WebP screenshot, shrink its long side to `max_px`, and
/// encode it as a JPEG data URI for the vision endpoint.
fn image_data_uri(webp_bytes: &[u8], max_px: u32) -> Result<String> {
    let img = image::load_from_memory_with_format(webp_bytes, image::ImageFormat::WebP)
        .context("decoding WebP screenshot")?;
    let (w, h) = (img.width(), img.height());
    if w == 0 || h == 0 {
        bail!("screenshot has zero dimensions");
    }
    let max_px = max_px.max(64);
    let long = w.max(h);
    let img = if long > max_px {
        let scale = f64::from(max_px) / f64::from(long);
        let nw = ((f64::from(w) * scale).round() as u32).max(1);
        let nh = ((f64::from(h) * scale).round() as u32).max(1);
        img.resize_exact(nw, nh, image::imageops::FilterType::Triangle)
    } else {
        img
    };
    let rgb = img.to_rgb8();
    let mut jpeg: Vec<u8> = Vec::new();
    let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 85);
    encoder
        .write_image(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            image::ExtendedColorType::Rgb8,
        )
        .context("encoding screenshot as JPEG")?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(&jpeg);
    Ok(format!("data:image/jpeg;base64,{b64}"))
}

fn chat_body(cfg: &CaptionConfig, data_uri: &str) -> Value {
    let prompt = if cfg.prompt.trim().is_empty() {
        DEFAULT_CAPTION_PROMPT
    } else {
        cfg.prompt.as_str()
    };
    let mut body = json!({
        "messages": [{
            "role": "user",
            "content": [
                { "type": "text", "text": prompt },
                { "type": "image_url", "image_url": { "url": data_uri } }
            ]
        }],
        "max_tokens": cfg.max_tokens.max(16),
        "temperature": 0.1
    });
    // llama-server serves a single loaded model and ignores this field, but
    // Ollama's OpenAI-compatible endpoint requires it to pick the model.
    let model = cfg.model.trim();
    if !model.is_empty() {
        body["model"] = json!(model);
    }
    body
}

/// Extract the assistant text from an OpenAI-compatible chat completion.
fn extract_caption(resp: &Value) -> Result<String> {
    let content = resp
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .ok_or_else(|| anyhow!("chat completion response has no choices[0].message.content"))?;
    let text = match content {
        Value::String(s) => s.trim().to_string(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join(" ")
            .trim()
            .to_string(),
        _ => String::new(),
    };
    if text.is_empty() {
        bail!("model returned an empty caption");
    }
    // Keep stored captions bounded so a runaway generation cannot bloat the DB.
    let bounded: String = text.chars().take(2000).collect();
    Ok(bounded.trim().to_string())
}

fn request_caption(cfg: &CaptionConfig, data_uri: &str) -> Result<String> {
    let url = format!("http://127.0.0.1:{}/v1/chat/completions", cfg.port);
    let body = chat_body(cfg, data_uri);
    let timeout = Duration::from_secs(cfg.request_timeout_s.clamp(5, 3600));
    let resp = http::post_json_value(&url, &body, None, timeout)
        .with_context(|| format!("requesting a caption from {url}"))?;
    extract_caption(&resp)
}

// ---------------------------------------------------------------------------
// Main loop
// ---------------------------------------------------------------------------

fn run(cli: Cli) -> Result<()> {
    let loaded = LoadedConfig::load(cli.config.as_deref())?;
    let cfg = loaded.cfg.caption.clone();
    let load_cfg = loaded.cfg.load_gate.clone();
    if !cfg.enabled {
        tracing::info!("[caption].enabled = false; nothing to do");
        return Ok(());
    }
    let paths = AppPaths::new(&loaded, cli.data_dir.as_deref());
    paths.ensure_dirs()?;
    let mut conn = db::open_db(&paths.db_path)
        .with_context(|| format!("opening database {}", paths.db_path.display()))?;

    platform::lower_priority();
    // If this worker dies (even on a crash or kill), take the inference server
    // it started with it.
    platform::kill_children_on_exit();

    let exclude_names: Vec<String> = load::server_process_pattern(&cfg.server_cmd)
        .into_iter()
        .collect();
    let mut load_monitor = LoadMonitor::new(&[std::process::id()], &exclude_names, load_cfg.sample_s);
    let mut server: Option<ServerGuard> = None;
    let mut done: u32 = 0;

    loop {
        match check_gates(&cfg) {
            Gate::Open => {}
            Gate::Closed(reason) => {
                tracing::info!(reason = %reason, done, "stopping: privacy/power gate closed");
                return Ok(());
            }
        }
        if load_cfg.enabled {
            let verdict = load::poll_check(&load_cfg, &mut load_monitor, GateStage::Continue);
            if verdict.busy {
                let reason = verdict.reason.unwrap_or_else(|| "system is busy".into());
                tracing::info!(reason = %reason, done, "stopping: load gate closed");
                return Ok(());
            }
        }
        let now = util::now_ms();
        if hourly_cap_reached(&conn, &cfg, now)? {
            tracing::info!(
                cap = cfg.max_per_hour,
                done,
                "hourly caption cap reached; stopping until the cap window moves"
            );
            return Ok(());
        }

        let Some(job) = db::next_caption_job(&conn)? else {
            tracing::info!(done, "caption queue is empty");
            return Ok(());
        };
        let frame_id = job.frame_id;

        // Resolve the stored screenshot safely beneath <data>/images.
        let abs = if job.path.trim().is_empty() {
            None
        } else {
            util::safe_image_path(&paths.images_dir, &job.path)
        };
        let Some(abs) = abs.filter(|p| p.is_file()) else {
            tracing::warn!(
                frame_id,
                path = %job.path,
                "screenshot is missing or invalid; skipping this caption job"
            );
            db::skip_caption_job(&conn, frame_id)?;
            continue;
        };

        // Start or verify the inference server (lazy: only if there is work).
        let started = Instant::now();
        let prep = (|| -> Result<String> {
            if cfg.manage_server {
                if server.is_none() {
                    server = Some(start_server(&cfg, &paths)?);
                }
            } else {
                require_external_server(&cfg)?;
            }
            let bytes = std::fs::read(&abs)
                .with_context(|| format!("reading screenshot {}", abs.display()))?;
            let data_uri = image_data_uri(&bytes, cfg.max_image_px)?;
            request_caption(&cfg, &data_uri)
        })();

        match prep {
            Ok(caption) => {
                let now = util::now_ms();
                db::save_caption(&mut conn, frame_id, &cfg.model_name, &caption, now)?;
                done += 1;
                tracing::info!(
                    frame_id,
                    chars = caption.chars().count(),
                    elapsed_s = started.elapsed().as_secs_f32(),
                    "caption saved"
                );
            }
            Err(e) => {
                // Keep the job pending for a bounded number of tries, then park it.
                match db::record_caption_failure(&conn, frame_id, cfg.max_tries) {
                    Ok(tries) => tracing::warn!(
                        frame_id,
                        tries,
                        max_tries = cfg.max_tries,
                        "caption attempt failed; job will be retried"
                    ),
                    Err(db_err) => tracing::warn!(
                        frame_id,
                        error = %db_err,
                        "caption attempt failed and the failure could not be recorded"
                    ),
                }
                return Err(e);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_cfg() -> CaptionConfig {
        CaptionConfig::default()
    }

    #[test]
    fn image_data_uri_downscales_and_encodes_jpeg() {
        // Build a 200x100 lossless WebP in memory via the image crate's WebP
        // encoder (if unavailable this test only exercises the JPEG path).
        let img = image::RgbImage::from_fn(200, 100, |x, _| image::Rgb([(x % 256) as u8, 80, 160]));
        let mut webp = Vec::new();
        let enc = image::codecs::webp::WebPEncoder::new_lossless(&mut webp);
        enc.encode(img.as_raw(), 200, 100, image::ExtendedColorType::Rgb8)
            .unwrap();

        let uri = image_data_uri(&webp, 64).unwrap();
        let prefix = "data:image/jpeg;base64,";
        assert!(uri.starts_with(prefix), "unexpected prefix: {}", &uri[..prefix.len().min(uri.len())]);
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&uri[prefix.len()..])
            .unwrap();
        assert_eq!(&bytes[..2], &[0xFF, 0xD8], "not a JPEG");
        let decoded = image::load_from_memory_with_format(&bytes, image::ImageFormat::Jpeg).unwrap();
        assert!(decoded.width().max(decoded.height()) <= 64);
        assert_eq!((decoded.width(), decoded.height()), (64, 32));
    }

    #[test]
    fn rejects_non_webp_bytes() {
        assert!(image_data_uri(b"not an image", 768).is_err());
    }

    #[test]
    fn chat_body_has_expected_shape() {
        let cfg = test_cfg();
        let body = chat_body(&cfg, "data:image/jpeg;base64,AAAA");
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(body["messages"][0]["content"][0]["type"], "text");
        assert_eq!(body["messages"][0]["content"][0]["text"], cfg.prompt);
        assert_eq!(body["messages"][0]["content"][1]["type"], "image_url");
        assert_eq!(
            body["messages"][0]["content"][1]["image_url"]["url"],
            "data:image/jpeg;base64,AAAA"
        );
        assert_eq!(body["max_tokens"], cfg.max_tokens);
        assert_eq!(body["temperature"], 0.1);
        assert!(body.get("model").is_none(), "empty [caption].model must be omitted");
    }

    #[test]
    fn chat_body_sends_request_model_when_configured() {
        let mut cfg = test_cfg();
        cfg.model = "  qwen2.5vl:3b  ".to_string();
        let body = chat_body(&cfg, "data:image/jpeg;base64,AAAA");
        assert_eq!(body["model"], "qwen2.5vl:3b");
        // The storage/search label stays independent of the request model.
        assert_eq!(cfg.model_name, "vlm");
    }

    #[test]
    fn extract_caption_handles_string_and_parts() {
        let s = json!({"choices":[{"message":{"content":"  A blue mug on a desk.  "}}]});
        assert_eq!(extract_caption(&s).unwrap(), "A blue mug on a desk.");
        let parts = json!({"choices":[{"message":{"content":[
            {"type":"text","text":"A blue mug"},
            {"type":"text","text":"on a desk."}
        ]}}]});
        assert_eq!(extract_caption(&parts).unwrap(), "A blue mug on a desk.");
        assert!(extract_caption(&json!({"choices":[]})).is_err());
        assert!(extract_caption(&json!({"choices":[{"message":{"content":"   "}}]})).is_err());
    }

    #[test]
    fn health_ok_accepts_ready_and_legacy_servers() {
        assert!(health_ok(200));
        assert!(health_ok(404));
        assert!(!health_ok(503));
        assert!(!health_ok(500));
    }

    #[test]
    fn only_safe_image_paths_are_used() {
        let dir = std::env::temp_dir().join(format!("leanrecall-caption-test-{}", std::process::id()));
        let images = dir.join("images");
        let rel = "2026/12/18/1_0.webp";
        let abs = images.join(rel);
        std::fs::create_dir_all(abs.parent().unwrap()).unwrap();
        std::fs::write(&abs, b"x").unwrap();
        assert_eq!(util::safe_image_path(&images, rel), Some(abs.clone()));
        assert_eq!(util::safe_image_path(&images, "../token"), None);
        assert_eq!(util::safe_image_path(&images, "C:\\Windows\\win.ini"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
