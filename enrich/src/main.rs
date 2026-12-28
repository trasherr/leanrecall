//! LeanRecall enrich worker.
//!
//! Optional helper that embeds OCR text for the semantic-search fallback by
//! calling a local, OpenAI-compatible `/v1/embeddings` endpoint. Like the
//! caption worker it only runs while the user is idle (and on AC power by
//! default) and exits as soon as the queue is empty or a gate closes.
//!
//! Exit codes: 0 when there is nothing to do or a privacy/power gate closed,
//! non-zero on endpoint/transient errors so the daemon backs off and retries.
//! Frames the endpoint cannot embed are retried a bounded number of times.

use anyhow::{bail, Context, Result};
use leanrecall_core::config::{AppPaths, EnrichConfig, LoadedConfig};
use leanrecall_core::load::{self, GateStage, LoadMonitor};
use leanrecall_core::{db, embeddings, platform, util};
use std::path::PathBuf;
use tracing_subscriber::EnvFilter;

const HELP: &str = "\
LeanRecall enrich worker

USAGE:
    enrich [--config <PATH>] [--data-dir <PATH>]

Reads [enrich] from the config, then embeds queued OCR text using the
configured OpenAI-compatible /v1/embeddings endpoint while the user is idle.
Normally started automatically by leanrecalld.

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
            eprintln!("enrich: {e}\n\nTry 'enrich --help' for usage.");
            std::process::exit(2);
        }
    };
    if cli.help {
        print!("{HELP}");
        return;
    }
    if cli.version {
        println!("enrich {}", leanrecall_core::VERSION);
        return;
    }
    init_logging();
    if let Err(e) = run(cli) {
        tracing::error!(error = %format!("{e:#}"), "enrich worker failed");
        std::process::exit(1);
    }
}

fn gate_closed(cfg: &EnrichConfig) -> Option<String> {
    if platform::session_locked() {
        return Some("session is locked".into());
    }
    let idle = platform::idle_ms();
    if idle < cfg.idle_min_ms {
        return Some(format!(
            "user is active (idle {}ms < idle_min_ms {}ms)",
            idle, cfg.idle_min_ms
        ));
    }
    if cfg.require_ac && !platform::on_ac_power() {
        return Some("on battery power (require_ac = true)".into());
    }
    None
}

/// Vectors must be non-empty and finite; anything else would poison cosine
/// ranking or the stored BLOB.
fn usable_vector(v: &[f32]) -> bool {
    !v.is_empty() && v.iter().all(|x| x.is_finite()) && v.iter().any(|x| *x != 0.0)
}

fn run(cli: Cli) -> Result<()> {
    let loaded = LoadedConfig::load(cli.config.as_deref())?;
    let cfg = loaded.cfg.enrich.clone();
    let load_cfg = loaded.cfg.load_gate.clone();
    if !cfg.enabled {
        tracing::info!("[enrich].enabled = false; nothing to do");
        return Ok(());
    }
    if cfg.endpoint.trim().is_empty() {
        bail!("[enrich].endpoint is empty");
    }
    let paths = AppPaths::new(&loaded, cli.data_dir.as_deref());
    paths.ensure_dirs()?;
    let mut conn = db::open_db(&paths.db_path)
        .with_context(|| format!("opening database {}", paths.db_path.display()))?;

    platform::lower_priority();

    let mut load_monitor = LoadMonitor::new(&[std::process::id()], &[], load_cfg.sample_s);
    let batch_size = cfg.batch_size.max(1);
    let mut embedded: u64 = 0;
    let mut batches: u32 = 0;

    loop {
        if let Some(reason) = gate_closed(&cfg) {
            tracing::info!(reason = %reason, embedded, "stopping: privacy/power gate closed");
            return Ok(());
        }
        if load_cfg.enabled {
            let verdict = load::poll_check(&load_cfg, &mut load_monitor, GateStage::Continue);
            if verdict.busy {
                let reason = verdict.reason.unwrap_or_else(|| "system is busy".into());
                tracing::info!(reason = %reason, embedded, "stopping: load gate closed");
                return Ok(());
            }
        }

        let jobs = db::next_embed_jobs(&conn, batch_size, cfg.max_chars.max(1))?;
        if jobs.is_empty() {
            tracing::info!(embedded, batches, "embedding queue is empty");
            return Ok(());
        }

        // Empty texts carry no semantic signal; park them instead of sending
        // them to the endpoint.
        let mut active: Vec<db::EmbedJob> = Vec::with_capacity(jobs.len());
        for job in jobs {
            if job.text.trim().is_empty() {
                tracing::debug!(frame_id = job.frame_id, "empty OCR text; skipping embedding job");
                db::skip_embed_job(&conn, job.frame_id)?;
            } else {
                active.push(job);
            }
        }
        if active.is_empty() {
            continue;
        }

        let texts: Vec<String> = active.iter().map(|j| j.text.clone()).collect();
        let started = std::time::Instant::now();
        // Transient/endpoint errors bubble up: the worker exits non-zero,
        // leaves the queue untouched, and the daemon retries with backoff.
        let vectors = embeddings::embed_texts(&cfg, &texts)
            .with_context(|| format!("embedding {} text(s)", texts.len()))?;
        if vectors.len() != active.len() {
            for job in &active {
                let _ = db::record_embed_failure(&conn, job.frame_id, cfg.max_tries);
            }
            bail!(
                "embedding endpoint returned {} vectors for {} inputs",
                vectors.len(),
                active.len()
            );
        }

        let now = util::now_ms();
        let mut saved = 0u32;
        let mut bad = 0u32;
        for (job, vec) in active.iter().zip(vectors.iter()) {
            if !usable_vector(vec) {
                bad += 1;
                let tries = db::record_embed_failure(&conn, job.frame_id, cfg.max_tries)?;
                tracing::warn!(
                    frame_id = job.frame_id,
                    tries,
                    max_tries = cfg.max_tries,
                    "endpoint returned an unusable vector (empty, zero or non-finite); marking attempt failed"
                );
                continue;
            }
            db::save_embedding(&mut conn, job.frame_id, &cfg.model_name, vec, now)?;
            saved += 1;
            embedded += 1;
        }
        batches += 1;
        tracing::info!(
            saved,
            failed = bad,
            dim = vectors.first().map(|v| v.len()).unwrap_or(0),
            elapsed_s = started.elapsed().as_secs_f32(),
            "embedding batch stored"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usable_vector_rejects_bad_values() {
        assert!(usable_vector(&[0.1, -0.2, 0.3]));
        assert!(!usable_vector(&[]));
        assert!(!usable_vector(&[0.0, 0.0]));
        assert!(!usable_vector(&[0.1, f32::NAN]));
        assert!(!usable_vector(&[f32::INFINITY, 0.1]));
    }

    #[test]
    fn cli_parses_flags_and_rejects_unknown() {
        let cli = parse_cli([
            "--config".to_string(),
            "cfg.toml".to_string(),
            "--data-dir=data".to_string(),
        ])
        .unwrap();
        assert_eq!(cli.config.unwrap().to_string_lossy(), "cfg.toml");
        assert_eq!(cli.data_dir.unwrap().to_string_lossy(), "data");
        assert!(parse_cli(["--bogus".to_string()]).is_err());
        assert!(parse_cli(["--config".to_string()]).is_err());
    }
}
