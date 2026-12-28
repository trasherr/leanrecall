mod capture;
mod capture_loop;
mod gate;
mod janitor;
mod ocr;
mod server;
mod state;
mod workers;

use anyhow::{anyhow, Context, Result};
use leanrecall_core::config::{AppPaths, LoadedConfig};
use leanrecall_core::{db, token};
use state::Shared;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tracing_subscriber::EnvFilter;

const HELP: &str = "\
LeanRecall daemon (leanrecalld)

USAGE:
    leanrecalld [OPTIONS]

OPTIONS:
    -c, --config <PATH>      TOML config file (default: $LEANRECALL_CONFIG, ./config.toml, or built-in defaults)
        --data-dir <PATH>    Override the data directory (database, images, token, logs)
        --port <PORT>        Override [server].port (default 8083, loopback only)
        --paused             Start paused (same as clicking Pause in the UI)
    -h, --help               Print this help
    -V, --version            Print the version

ENVIRONMENT:
    LEANRECALL_CONFIG        Config file used when --config is not given
    RUST_LOG                 Log filter (default: info)

The daemon binds to 127.0.0.1 only. Open http://127.0.0.1:<port>/ in a browser to
use the UI; API clients must send the per-install token from <data-dir>/token
in the X-LR-Token header. Press Ctrl+C to stop.
";

#[derive(Debug, Default)]
struct Cli {
    config: Option<PathBuf>,
    data_dir: Option<PathBuf>,
    port: Option<u16>,
    paused: bool,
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
        let mut take_value = |name: &str| -> std::result::Result<String, String> {
            if let Some(v) = inline.clone() {
                if v.is_empty() {
                    return Err(format!("{name} requires a value"));
                }
                return Ok(v);
            }
            it.next()
                .ok_or_else(|| format!("{name} requires a value"))
                .and_then(|v| if v.is_empty() { Err(format!("{name} requires a value")) } else { Ok(v) })
        };
        match flag.as_str() {
            "-h" | "--help" => cli.help = true,
            "-V" | "--version" => cli.version = true,
            "--paused" => {
                if inline.is_some() {
                    return Err("--paused does not take a value".into());
                }
                cli.paused = true;
            }
            "-c" | "--config" => cli.config = Some(PathBuf::from(take_value("--config")?)),
            "--data-dir" => cli.data_dir = Some(PathBuf::from(take_value("--data-dir")?)),
            "--port" => {
                let raw = take_value("--port")?;
                let port: u16 = raw
                    .parse()
                    .map_err(|_| format!("invalid --port value '{raw}' (expected 1-65535)"))?;
                if port == 0 {
                    return Err("invalid --port value '0' (expected 1-65535)".into());
                }
                cli.port = Some(port);
            }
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
        Ok(cli) => cli,
        Err(e) => {
            eprintln!("leanrecalld: {e}\n\nTry 'leanrecalld --help' for usage.");
            std::process::exit(2);
        }
    };
    if cli.help {
        print!("{HELP}");
        return;
    }
    if cli.version {
        println!("leanrecalld {}", leanrecall_core::VERSION);
        return;
    }
    init_logging();

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("leanrecall-http")
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("leanrecalld: failed to start async runtime: {e:#}");
            std::process::exit(1);
        }
    };
    if let Err(e) = runtime.block_on(run(cli)) {
        eprintln!("leanrecalld: error: {e:#}");
        std::process::exit(1);
    }
}

async fn run(cli: Cli) -> Result<()> {
    let mut loaded = LoadedConfig::load(cli.config.as_deref())?;
    if let Some(port) = cli.port {
        loaded.cfg.server.port = port;
    }
    if cli.paused {
        loaded.cfg.capture.pause_on_start = true;
    }
    loaded.cfg.validate();

    let paths = AppPaths::new(&loaded, cli.data_dir.as_deref());
    paths.ensure_dirs()?;

    let conn = db::open_db(&paths.db_path)
        .with_context(|| format!("opening database {}", paths.db_path.display()))?;
    let api_token = token::load_or_create_token(&paths.token_path)?;
    let port = loaded.cfg.server.port;
    let config_source = loaded
        .config_path
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "(built-in defaults)".to_string());

    let cfg_for_shared = loaded.cfg.clone();
    let shared = Shared::new(loaded, cfg_for_shared, paths, api_token, conn);

    // Initial storage footprint for the UI (refreshed hourly by the janitor and
    // incremented by the capture loop as frames are written).
    if let Ok(guard) = shared.db.lock() {
        janitor::refresh_storage(&shared, &guard);
    }

    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| {
            format!("binding http://{addr} (is another LeanRecall instance already running?)")
        })?;

    tracing::info!(
        version = leanrecall_core::VERSION,
        url = %format!("http://127.0.0.1:{port}/"),
        data_dir = %shared.paths.data_dir.display(),
        config = %config_source,
        caption_enabled = shared.cfg.caption.enabled,
        enrich_enabled = shared.cfg.enrich.enabled,
        "LeanRecall daemon started (Ctrl+C to stop)"
    );

    let mut handles: Vec<std::thread::JoinHandle<()>> = Vec::new();
    let mut spawn_thread = |name: &str, s: Arc<Shared>, f: fn(Arc<Shared>)| -> Result<()> {
        let handle = std::thread::Builder::new()
            .name(name.to_string())
            .spawn(move || f(s))
            .map_err(|e| anyhow!("spawning {name} thread: {e}"))?;
        handles.push(handle);
        Ok(())
    };
    let spawn_result = (|| -> Result<()> {
        spawn_thread("leanrecall-capture", shared.clone(), capture_loop::run_capture)?;
        spawn_thread("leanrecall-janitor", shared.clone(), janitor::run_janitor)?;
        spawn_thread("leanrecall-workers", shared.clone(), workers::run_supervisor)?;
        Ok(())
    })();
    if let Err(e) = spawn_result {
        shared.shutdown.store(true, Ordering::Relaxed);
        for h in handles {
            let _ = h.join();
        }
        return Err(e);
    }

    let app = server::router(shared.clone());
    let serve_result = axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
            tracing::info!("shutdown signal received; stopping");
        })
        .await;

    // Stop the capture loop, janitor and supervisor (which also stops any
    // worker process it started), then wait for them to exit cleanly.
    shared.shutdown.store(true, Ordering::Relaxed);
    for h in handles {
        let _ = h.join();
    }
    serve_result.context("HTTP server failed")?;
    tracing::info!("LeanRecall daemon stopped");
    Ok(())
}
