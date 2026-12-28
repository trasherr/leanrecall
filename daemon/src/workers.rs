//! Supervises the optional worker binaries (`caption`, `enrich`).
//!
//! The daemon process itself never loads a model. It only starts a worker when
//! all of these hold: the worker is enabled with `auto_spawn`, the user has
//! been idle for `idle_min_ms`, AC power is present (if required), the session
//! is unlocked, the queue is non-empty, any hourly caption cap allows work,
//! and the system-load gate sees a quiet machine (effective CPU and GPU below
//! `[load_gate]` limits, averaged over `sample_s`, with own processes
//! excluded). A worker that finishes gets a short cooldown; a failing worker
//! is retried with exponential backoff (capped at 30 minutes).

use crate::state::{LoadGateView, Shared, WorkerSlotView};
use anyhow::{anyhow, Result};
use leanrecall_core::load::{self, GateStage, LoadMonitor};
use leanrecall_core::{db, platform, util};
use std::fs::OpenOptions;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

const SUCCESS_COOLDOWN_MS: i64 = 30_000;
const FAILURE_BASE_MS: i64 = 60_000;
const FAILURE_MAX_MS: i64 = 30 * 60_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerKind {
    Caption,
    Enrich,
}

impl WorkerKind {
    fn bin(self) -> &'static str {
        match self {
            Self::Caption => "caption",
            Self::Enrich => "enrich",
        }
    }

    fn name(self) -> &'static str {
        self.bin()
    }
}

struct Slot {
    kind: WorkerKind,
    child: Option<Child>,
    /// Earliest time to consider spawning again (cooldown / backoff).
    next_try_ms: i64,
    /// Backoff used for the next failure; doubles on consecutive failures.
    failure_backoff_ms: i64,
    runs: u64,
    last_start_ts: Option<i64>,
    last_exit_ts: Option<i64>,
    last_exit_code: Option<i32>,
    last_error: Option<String>,
    status: String,
}

impl Slot {
    fn new(kind: WorkerKind) -> Self {
        Self {
            kind,
            child: None,
            next_try_ms: 0,
            failure_backoff_ms: FAILURE_BASE_MS,
            runs: 0,
            last_start_ts: None,
            last_exit_ts: None,
            last_exit_code: None,
            last_error: None,
            status: "starting".into(),
        }
    }

    fn is_running(&self) -> bool {
        self.child.is_some()
    }

    fn view(&self) -> WorkerSlotView {
        WorkerSlotView {
            status: self.status.clone(),
            running: self.is_running(),
            runs: self.runs,
            last_start_ts: self.last_start_ts,
            last_exit_ts: self.last_exit_ts,
            last_exit_code: self.last_exit_code,
            last_error: self.last_error.clone(),
            next_try_ts: (self.next_try_ms > 0).then_some(self.next_try_ms),
        }
    }

    fn publish(&self, shared: &Shared) {
        let view = self.view();
        shared.update_workers(|w| match self.kind {
            WorkerKind::Caption => w.caption = view,
            WorkerKind::Enrich => w.enrich = view,
        });
    }

    fn schedule_failure(&mut self, now: i64) {
        self.next_try_ms = now.saturating_add(self.failure_backoff_ms);
        self.status = "backoff".into();
        self.failure_backoff_ms = self
            .failure_backoff_ms
            .saturating_mul(2)
            .min(FAILURE_MAX_MS);
    }

    fn on_exit(&mut self, code: Option<i32>, now: i64) {
        let ran_s = self
            .last_start_ts
            .map(|s| ((now - s).max(0) as f64 / 1000.0).round())
            .unwrap_or(0.0);
        self.last_exit_ts = Some(now);
        self.last_exit_code = code;
        if code == Some(0) {
            self.failure_backoff_ms = FAILURE_BASE_MS;
            self.next_try_ms = now + SUCCESS_COOLDOWN_MS;
            self.status = "cooldown".into();
            self.last_error = None;
            tracing::info!(
                worker = self.kind.name(),
                ran_s,
                "worker finished cleanly; cooling down before checking the queue again"
            );
        } else {
            let reason = match code {
                Some(c) => format!("exit code {c}"),
                None => "termination by signal".to_string(),
            };
            self.last_error = Some(format!(
                "worker exited with {reason} after {ran_s:.0}s (see logs/{}.log)",
                self.kind.bin()
            ));
            self.schedule_failure(now);
            tracing::warn!(
                worker = self.kind.name(),
                code = ?code,
                ran_s,
                "worker failed; backing off"
            );
        }
    }
}

fn worker_binary(kind: WorkerKind) -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let dir = exe
        .parent()
        .ok_or_else(|| anyhow!("daemon executable has no parent directory"))?;
    let path = dir.join(format!("{}{}", kind.bin(), platform::exe_suffix()));
    if !path.is_file() {
        return Err(anyhow!("worker binary not found: {}", path.display()));
    }
    Ok(path)
}

fn queue_pending(shared: &Shared, kind: WorkerKind) -> i64 {
    let Ok(conn) = shared.db.lock() else {
        return 0;
    };
    let res = match kind {
        WorkerKind::Caption => db::caption_pending_count(&conn),
        WorkerKind::Enrich => db::embed_pending_count(&conn),
    };
    res.unwrap_or(0)
}

fn captions_last_hour(shared: &Shared, now: i64) -> i64 {
    let Ok(conn) = shared.db.lock() else {
        return 0;
    };
    db::captions_last_hour(&conn, now).unwrap_or(0)
}

fn supervise(
    shared: &Arc<Shared>,
    slot: &mut Slot,
    now: i64,
    start_busy_reason: Option<&str>,
) {
    // 1. Reap a finished child (or keep waiting on a running one).
    if let Some(mut child) = slot.child.take() {
        match child.try_wait() {
            Ok(Some(status)) => {
                slot.on_exit(exit_code(&status), now);
            }
            Ok(None) => {
                slot.child = Some(child);
                slot.status = "running".into();
                slot.publish(shared);
                return;
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                slot.last_error = Some(format!("could not poll worker process: {e}"));
                slot.schedule_failure(now);
            }
        }
    }

    // 2. Enabled / automatic?
    let (enabled, auto_spawn, idle_min_ms, require_ac) = match slot.kind {
        WorkerKind::Caption => {
            let c = &shared.cfg.caption;
            (c.enabled, c.auto_spawn, c.idle_min_ms, c.require_ac)
        }
        WorkerKind::Enrich => {
            let e = &shared.cfg.enrich;
            (e.enabled, e.auto_spawn, e.idle_min_ms, e.require_ac)
        }
    };
    if !enabled {
        slot.status = "disabled".into();
        slot.publish(shared);
        return;
    }
    if !auto_spawn {
        slot.status = "manual".into();
        slot.publish(shared);
        return;
    }

    // 3. Cooldown / backoff still active?
    if now < slot.next_try_ms {
        // Keep the "cooldown"/"backoff" status set when the child exited.
        if slot.status != "cooldown" && slot.status != "backoff" {
            slot.status = "cooldown".into();
        }
        slot.publish(shared);
        return;
    }

    // 4. Work available?
    if queue_pending(shared, slot.kind) <= 0 {
        slot.status = "waiting".into();
        slot.next_try_ms = 0;
        slot.publish(shared);
        return;
    }

    // 5. Gating: idle long enough, AC (optional), unlocked.
    let waiting = if platform::session_locked() {
        true
    } else if platform::idle_ms() < idle_min_ms {
        true
    } else if require_ac && !platform::on_ac_power() {
        true
    } else {
        false
    };
    if waiting {
        slot.status = "waiting".into();
        slot.publish(shared);
        return;
    }

    // 6. Worker-specific preconditions.
    match slot.kind {
        WorkerKind::Caption => {
            let c = &shared.cfg.caption;
            if c.max_per_hour > 0
                && captions_last_hour(shared, now) >= i64::from(c.max_per_hour)
            {
                slot.status = "capped".into();
                slot.publish(shared);
                return;
            }
            if c.manage_server {
                let model = shared.paths.resolve_base(&c.model_path);
                if !model.is_file() {
                    slot.last_error = Some(format!("model file not found: {}", model.display()));
                    slot.status = "waiting".into();
                    slot.publish(shared);
                    return;
                }
                if !c.mmproj_path.trim().is_empty() {
                    let mmproj = shared.paths.resolve_base(&c.mmproj_path);
                    if !mmproj.is_file() {
                        slot.last_error =
                            Some(format!("mmproj file not found: {}", mmproj.display()));
                        slot.status = "waiting".into();
                        slot.publish(shared);
                        return;
                    }
                }
            }
        }
        WorkerKind::Enrich => {
            if shared.cfg.enrich.endpoint.trim().is_empty() {
                slot.last_error = Some("[enrich].endpoint is empty".into());
                slot.status = "waiting".into();
                slot.publish(shared);
                return;
            }
        }
    }

    // 7. System-load gate: never start heavy work while the machine is busy or
    // the sampling window is not ready yet.
    if let Some(reason) = start_busy_reason {
        if slot.status != "busy" {
            tracing::info!(
                worker = slot.kind.name(),
                reason,
                "worker held by system load gate"
            );
        }
        slot.status = "busy".into();
        slot.publish(shared);
        return;
    }

    // 8. Spawn the worker binary next to the daemon.
    let exe = match worker_binary(slot.kind) {
        Ok(exe) => exe,
        Err(e) => {
            slot.last_error = Some(e.to_string());
            slot.schedule_failure(now);
            slot.publish(shared);
            return;
        }
    };
    let _ = std::fs::create_dir_all(&shared.paths.logs_dir);
    let log_path = shared.paths.logs_dir.join(format!("{}.log", slot.kind.bin()));
    let log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .ok();

    let mut cmd = Command::new(&exe);
    if let Some(cfg_path) = &shared.loaded.config_path {
        cmd.arg("--config").arg(cfg_path);
    }
    cmd.arg("--data-dir").arg(&shared.paths.data_dir);
    match log_file {
        Some(file) => {
            let err_clone = file.try_clone().ok();
            cmd.stdout(Stdio::from(file));
            if let Some(err) = err_clone {
                cmd.stderr(Stdio::from(err));
            } else {
                cmd.stderr(Stdio::null());
            }
        }
        None => {
            cmd.stdout(Stdio::null());
            cmd.stderr(Stdio::null());
        }
    }
    platform::hide_console_window(&mut cmd);

    match cmd.spawn() {
        Ok(child) => {
            tracing::info!(worker = slot.kind.name(), exe = %exe.display(), "started worker");
            slot.child = Some(child);
            slot.runs += 1;
            slot.last_start_ts = Some(now);
            slot.last_error = None;
            slot.next_try_ms = 0;
            slot.status = "running".into();
        }
        Err(e) => {
            slot.last_error = Some(format!(
                "failed to start {} worker ({}): {e}",
                slot.kind.name(),
                exe.display()
            ));
            slot.schedule_failure(now);
            tracing::warn!(worker = slot.kind.name(), error = %e, "spawn failed");
        }
    }
    slot.publish(shared);
}

fn exit_code(status: &ExitStatus) -> Option<i32> {
    status.code()
}

/// Background supervisor loop. Blocks the calling thread; spawn it on a
/// dedicated `std::thread`.
pub fn run_supervisor(shared: Arc<Shared>) {
    let mut slots = [Slot::new(WorkerKind::Caption), Slot::new(WorkerKind::Enrich)];
    let load_cfg = shared.cfg.load_gate.clone();
    let mut exclude_names: Vec<String> = Vec::new();
    if let Some(name) = load::server_process_pattern(&shared.cfg.caption.server_cmd) {
        exclude_names.push(name);
    }
    let mut monitor = LoadMonitor::new(&[std::process::id()], &exclude_names, load_cfg.sample_s);
    let mut last_gate_busy = false;

    loop {
        let now = util::now_ms();
        let reading = monitor.poll();
        let ready = monitor.ready();
        let running_any = slots.iter().any(|s| s.is_running());
        let stage = if running_any {
            GateStage::Continue
        } else {
            GateStage::Start
        };
        let pause_reason = if load_cfg.enabled {
            load::matching_running(&load_cfg.pause_when_running)
                .map(|name| format!("process {name} is running (matches pause_when_running)"))
        } else {
            None
        };
        let status_verdict = load::evaluate(
            &load_cfg,
            &reading,
            stage,
            ready,
            pause_reason.as_deref(),
        );
        let (status_busy, status_reason) = if load_cfg.enabled && !ready {
            (
                true,
                Some(format!("measuring system load ({}s window)", monitor.window_s())),
            )
        } else if load_cfg.enabled {
            (status_verdict.busy, status_verdict.reason.clone())
        } else {
            (false, None)
        };
        let start_busy_reason: Option<String> = if !load_cfg.enabled {
            None
        } else if !ready {
            Some(format!("measuring system load ({}s window)", monitor.window_s()))
        } else {
            let verdict = load::evaluate(
                &load_cfg,
                &reading,
                GateStage::Start,
                true,
                pause_reason.as_deref(),
            );
            verdict.busy.then(|| verdict.reason).flatten()
        };
        if status_busy && !last_gate_busy {
            tracing::info!(
                reason = %status_reason.as_deref().unwrap_or("system busy"),
                cpu_pct = ?status_verdict.cpu_pct,
                gpu_pct = ?status_verdict.gpu_pct,
                "system load gate holding workers"
            );
        }
        last_gate_busy = status_busy;

        shared.set_load_gate(LoadGateView {
            enabled: load_cfg.enabled,
            ready,
            busy: status_busy,
            reason: status_reason,
            cpu_pct: status_verdict.cpu_pct,
            gpu_pct: status_verdict.gpu_pct,
            cpu_total_pct: reading.cpu_total_pct,
            gpu_total_pct: reading.gpu_total_pct,
            max_cpu_pct: load_cfg.max_cpu_pct,
            max_gpu_pct: load_cfg.max_gpu_pct,
            hysteresis_pct: load_cfg.hysteresis_pct,
            sample_s: load_cfg.sample_s,
        });

        for slot in slots.iter_mut() {
            supervise(&shared, slot, now, start_busy_reason.as_deref());
        }
        if shared.is_shutdown() {
            break;
        }
        for _ in 0..10 {
            std::thread::sleep(Duration::from_millis(100));
            if shared.is_shutdown() {
                break;
            }
        }
    }

    // Graceful shutdown: stop any worker we started. Workers hold the
    // inference server in a kill-on-close job object, so it goes away with them.
    for slot in slots.iter_mut() {
        if let Some(mut child) = slot.child.take() {
            let _ = child.kill();
            let _ = child.wait();
            slot.status = "stopped".into();
            slot.publish(&shared);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_exit_cooldown_resets_backoff() {
        let mut slot = Slot::new(WorkerKind::Caption);
        let now = 1_000_000;
        slot.last_start_ts = Some(now - 5_000);
        slot.failure_backoff_ms = 8 * FAILURE_BASE_MS;
        slot.on_exit(Some(0), now);
        assert_eq!(slot.status, "cooldown");
        assert_eq!(slot.next_try_ms, now + SUCCESS_COOLDOWN_MS);
        assert_eq!(slot.failure_backoff_ms, FAILURE_BASE_MS);
        assert_eq!(slot.last_exit_code, Some(0));
        assert!(slot.last_error.is_none());
    }

    #[test]
    fn failures_back_off_exponentially_with_cap() {
        let mut slot = Slot::new(WorkerKind::Enrich);
        let mut now = 1_000_000;
        let mut expected = FAILURE_BASE_MS;
        for _ in 0..10 {
            slot.last_start_ts = Some(now - 1_000);
            slot.on_exit(Some(1), now);
            assert_eq!(slot.status, "backoff");
            assert_eq!(slot.next_try_ms, now + expected);
            assert!(slot.last_error.as_deref().unwrap().contains("exit code 1"));
            now = slot.next_try_ms + 1;
            expected = (expected * 2).min(FAILURE_MAX_MS);
        }
        assert_eq!(slot.failure_backoff_ms, FAILURE_MAX_MS);
    }

    #[test]
    fn signal_exit_is_treated_as_failure() {
        let mut slot = Slot::new(WorkerKind::Caption);
        slot.on_exit(None, 5_000);
        assert_eq!(slot.status, "backoff");
        assert_eq!(slot.next_try_ms, 5_000 + FAILURE_BASE_MS);
        assert!(slot.last_error.as_deref().unwrap().contains("signal"));
    }

    #[test]
    fn view_reflects_slot() {
        let mut slot = Slot::new(WorkerKind::Caption);
        slot.runs = 3;
        slot.next_try_ms = 123;
        slot.status = "cooldown".into();
        let v = slot.view();
        assert_eq!(v.status, "cooldown");
        assert_eq!(v.runs, 3);
        assert_eq!(v.next_try_ts, Some(123));
        assert!(!v.running);
    }
}
