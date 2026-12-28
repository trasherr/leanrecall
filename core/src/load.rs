//! System-load measurement and load-aware worker gating.
//!
//! Compute-heavy workers (captioning, embedding) should not compete with the
//! user's games, editors, renders or background builds. This module samples
//! system CPU and GPU utilization over a short rolling window and subtracts
//! LeanRecall's own processes (the daemon, workers and the caption server they
//! start) so a running worker does not trip the gate on itself.
//!
//! On Windows, CPU time comes from `GetSystemTimes` / `GetProcessTimes` and
//! GPU utilization comes from the PDH counter `\GPU Engine(*)\Utilization
//! Percentage`. Other platforms (and machines where the GPU counter is
//! unavailable) treat the missing metric as unknown and ignore it.

use crate::config::LoadGateConfig;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Whether a worker is being considered for startup or is already running.
/// Starting requires usage below `max_*_pct`; a running worker stops only
/// after usage rises above `max_*_pct + hysteresis_pct`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateStage {
    Start,
    Continue,
}

/// Instantaneous effective utilization, excluding LeanRecall's own processes.
/// Every metric is optional: `None` means unavailable/unknown and is ignored.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LoadReading {
    /// Effective system CPU utilization (0-100), own processes subtracted.
    pub cpu_pct: Option<f32>,
    /// Effective system GPU utilization (0-100), own processes subtracted.
    pub gpu_pct: Option<f32>,
    /// Raw system CPU utilization before subtracting own processes.
    pub cpu_total_pct: Option<f32>,
    /// Raw GPU utilization before subtracting own processes.
    pub gpu_total_pct: Option<f32>,
}

/// Result of applying the load gate config to a reading.
#[derive(Debug, Clone, Default)]
pub struct LoadVerdict {
    pub busy: bool,
    pub reason: Option<String>,
    pub cpu_pct: Option<f32>,
    pub gpu_pct: Option<f32>,
    /// Whether a full `sample_s` window has elapsed.
    pub ready: bool,
}

/// Extract the executable name used to start the inference server so it can
/// be excluded from load measurements even when it is managed externally.
pub fn server_process_pattern(server_cmd: &str) -> Option<String> {
    let trimmed = server_cmd.trim().trim_matches('"');
    let base = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed).trim();
    if base.is_empty() {
        return None;
    }
    if cfg!(windows) && !base.to_ascii_lowercase().ends_with(".exe") {
        Some(format!("{base}.exe"))
    } else {
        Some(base.to_string())
    }
}

/// Evaluate a load reading against the configured limits.
///
/// `pause_reason` is an optional already-formatted reason (for example a
/// process matched from `pause_when_running`); it blocks both stages.
pub fn evaluate(
    cfg: &LoadGateConfig,
    reading: &LoadReading,
    stage: GateStage,
    ready: bool,
    pause_reason: Option<&str>,
) -> LoadVerdict {
    let mut verdict = LoadVerdict {
        busy: false,
        reason: None,
        cpu_pct: round1(reading.cpu_pct),
        gpu_pct: round1(reading.gpu_pct),
        ready,
    };
    if !cfg.enabled {
        return verdict;
    }

    let mut reasons: Vec<String> = Vec::new();
    if let Some(cpu) = reading.cpu_pct {
        if over_limit(cpu, f32::from(cfg.max_cpu_pct), f32::from(cfg.hysteresis_pct), stage) {
            reasons.push(limit_reason(
                "CPU",
                cpu,
                f32::from(cfg.max_cpu_pct),
                f32::from(cfg.hysteresis_pct),
                stage,
            ));
        }
    }
    if let Some(gpu) = reading.gpu_pct {
        if over_limit(gpu, f32::from(cfg.max_gpu_pct), f32::from(cfg.hysteresis_pct), stage) {
            reasons.push(limit_reason(
                "GPU",
                gpu,
                f32::from(cfg.max_gpu_pct),
                f32::from(cfg.hysteresis_pct),
                stage,
            ));
        }
    }
    if let Some(reason) = pause_reason.filter(|r| !r.trim().is_empty()) {
        reasons.push(reason.trim().to_string());
    }

    if !reasons.is_empty() {
        verdict.busy = true;
        verdict.reason = Some(reasons.join("; "));
    }
    verdict
}

/// Poll a monitor once and evaluate it. Workers use this between jobs; the
/// daemon supervisor polls its shared monitor itself.
pub fn poll_check(
    cfg: &LoadGateConfig,
    monitor: &mut LoadMonitor,
    stage: GateStage,
) -> LoadVerdict {
    let reading = monitor.poll();
    let ready = monitor.ready();
    if !cfg.enabled {
        return evaluate(cfg, &reading, stage, ready, None);
    }
    let pause = matching_running(&cfg.pause_when_running);
    evaluate(cfg, &reading, stage, ready, pause.as_deref())
}

/// True when a process matching `pause_when_running` is currently running.
pub fn matching_running(patterns: &[String]) -> Option<String> {
    let pats: Vec<&str> = patterns
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if pats.is_empty() {
        return None;
    }
    let name = imp::matching_process(&pats)?;
    Some(format!(
        "process {} is running (matches pause_when_running)",
        name
    ))
}

fn over_limit(value: f32, max: f32, hysteresis: f32, stage: GateStage) -> bool {
    if !value.is_finite() {
        return false;
    }
    match stage {
        GateStage::Start => value >= max,
        GateStage::Continue => {
            let stop = (max + hysteresis).min(100.0);
            if stop >= 100.0 {
                value >= 100.0
            } else {
                value > stop
            }
        }
    }
}

fn limit_reason(
    name: &str,
    value: f32,
    max: f32,
    hysteresis: f32,
    stage: GateStage,
) -> String {
    match stage {
        GateStage::Start => format!("{name} {value:.1}% >= {max:.0}% start limit"),
        GateStage::Continue => {
            let stop = (max + hysteresis).min(100.0);
            if stop >= 100.0 {
                format!("{name} {value:.1}% >= {stop:.0}% stop limit")
            } else {
                format!("{name} {value:.1}% > {stop:.0}% stop limit")
            }
        }
    }
}

fn round1(value: Option<f32>) -> Option<f32> {
    value
        .filter(|v| v.is_finite())
        .map(|v| (v * 10.0).round() / 10.0)
}

/// Rolling-window sampler. Call `poll()` once per supervisor tick (or between
/// worker jobs); `reading()` is the average of samples still inside the
/// configured window. `ready()` turns true after one full window has elapsed.
pub struct LoadMonitor {
    window: Duration,
    started: Instant,
    samples: VecDeque<(Instant, LoadReading)>,
    sampler: imp::Sampler,
}

impl LoadMonitor {
    pub fn new(exclude_roots: &[u32], exclude_names: &[String], sample_s: u64) -> Self {
        let window = Duration::from_secs(sample_s.clamp(1, 60));
        let names: Vec<String> = exclude_names
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        Self {
            window,
            started: Instant::now(),
            samples: VecDeque::new(),
            sampler: imp::Sampler::new(exclude_roots, &names),
        }
    }

    pub fn window_s(&self) -> u64 {
        self.window.as_secs()
    }

    /// Take one sample, add it to the rolling window and return the average
    /// over samples still inside the window.
    pub fn poll(&mut self) -> LoadReading {
        let now = Instant::now();
        let sample = self.sampler.sample();
        self.samples.push_back((now, sample));
        if let Some(cutoff) = now.checked_sub(self.window) {
            while self
                .samples
                .front()
                .map(|(t, _)| *t < cutoff)
                .unwrap_or(false)
            {
                self.samples.pop_front();
            }
        }
        self.reading()
    }

    /// Average of samples currently inside the window.
    pub fn reading(&self) -> LoadReading {
        let avg = |mut iter: Box<dyn Iterator<Item = Option<f32>> + '_>| -> Option<f32> {
            let mut sum = 0.0f32;
            let mut n = 0u32;
            for value in iter.by_ref().flatten() {
                if value.is_finite() {
                    sum += value;
                    n += 1;
                }
            }
            (n > 0).then(|| round1(Some(sum / n as f32)).unwrap_or(0.0))
        };
        LoadReading {
            cpu_pct: avg(Box::new(self.samples.iter().map(|(_, r)| r.cpu_pct))),
            gpu_pct: avg(Box::new(self.samples.iter().map(|(_, r)| r.gpu_pct))),
            cpu_total_pct: avg(Box::new(self.samples.iter().map(|(_, r)| r.cpu_total_pct))),
            gpu_total_pct: avg(Box::new(self.samples.iter().map(|(_, r)| r.gpu_total_pct))),
        }
    }

    pub fn ready(&self) -> bool {
        self.started.elapsed() >= self.window && !self.samples.is_empty()
    }
}

#[cfg(windows)]
mod imp {
    use super::LoadReading;
    use crate::policy::wildcard_match_ci;
    use std::collections::{HashMap, HashSet};
    use std::time::Instant;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{CloseHandle, FILETIME};
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Performance::{
        PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData,
        PdhGetFormattedCounterArrayW, PdhOpenQueryW, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE,
        PDH_MORE_DATA, PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_VALID_DATA,
    };
    use windows::Win32::System::Threading::{
        GetProcessTimes, GetSystemTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    #[derive(Debug, Clone)]
    struct ProcInfo {
        pid: u32,
        parent: u32,
        name: String,
    }

    struct CpuBaseline {
        at: Instant,
        idle: u64,
        total: u64,
        procs: HashMap<u32, u64>,
    }

    pub struct Sampler {
        roots: Vec<u32>,
        exclude_names: Vec<String>,
        last: Option<CpuBaseline>,
        gpu: Option<GpuQuery>,
        num_cpus: f64,
    }

    impl Sampler {
        pub fn new(exclude_roots: &[u32], exclude_names: &[String]) -> Self {
            let num_cpus = std::thread::available_parallelism()
                .map(|n| n.get() as f64)
                .unwrap_or(1.0)
                .max(1.0);
            Self {
                roots: exclude_roots.to_vec(),
                exclude_names: exclude_names.to_vec(),
                last: None,
                gpu: GpuQuery::new(),
                num_cpus,
            }
        }

        pub fn sample(&mut self) -> LoadReading {
            let now = Instant::now();
            let procs = snapshot_processes();
            let excluded = excluded_pids(&procs, &self.roots, &self.exclude_names);
            let sys = system_times();
            let mut proc_times: HashMap<u32, u64> = HashMap::new();
            for pid in &excluded {
                if let Some(ticks) = process_cpu_time(*pid) {
                    proc_times.insert(*pid, ticks);
                }
            }

            let mut out = LoadReading::default();
            if let (Some((idle, kernel, user)), Some(prev)) = (sys, self.last.as_ref()) {
                let total = kernel.saturating_add(user);
                let total_delta = total.saturating_sub(prev.total);
                let idle_delta = idle.saturating_sub(prev.idle).min(total_delta);
                let wall = now.saturating_duration_since(prev.at).as_secs_f64();
                if total_delta > 0 && wall > 0.0 {
                    let total_pct = (((total_delta - idle_delta) as f64 / total_delta as f64)
                        * 100.0)
                        .clamp(0.0, 100.0) as f32;
                    let mut own_ticks = 0u64;
                    for (pid, current) in &proc_times {
                        let delta = match prev.procs.get(pid) {
                            Some(old) => current.saturating_sub(*old),
                            // A process that appeared since the previous sample
                            // (for example llama-server) accrued its whole
                            // lifetime CPU time inside this interval.
                            None => *current,
                        };
                        own_ticks = own_ticks.saturating_add(delta);
                    }
                    let own_pct =
                        ((own_ticks as f64 / 10_000_000.0) / (wall * self.num_cpus) * 100.0)
                            as f32;
                    let own_pct = own_pct.max(0.0).min(total_pct);
                    out.cpu_total_pct = Some(total_pct);
                    out.cpu_pct = Some((total_pct - own_pct).clamp(0.0, 100.0));
                }
            }
            self.last = sys.map(|(idle, kernel, user)| CpuBaseline {
                at: now,
                idle,
                total: kernel.saturating_add(user),
                procs: proc_times,
            });

            if let Some(gpu) = self.gpu.as_mut() {
                if let Some((raw_total, by_pid)) = gpu.read() {
                    let own_raw: f32 = excluded
                        .iter()
                        .filter_map(|pid| by_pid.get(pid))
                        .copied()
                        .sum();
                    let raw_total = raw_total.max(0.0);
                    out.gpu_total_pct = Some(raw_total.clamp(0.0, 100.0));
                    out.gpu_pct = Some((raw_total - own_raw).clamp(0.0, 100.0));
                }
            }
            out
        }
    }

    pub fn matching_process(patterns: &[&str]) -> Option<String> {
        for proc in snapshot_processes() {
            if patterns
                .iter()
                .any(|pattern| wildcard_match_ci(pattern, &proc.name))
            {
                return Some(proc.name);
            }
        }
        None
    }

    fn snapshot_processes() -> Vec<ProcInfo> {
        let mut out = Vec::new();
        unsafe {
            let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
                return out;
            };
            let mut entry = PROCESSENTRY32W {
                dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
                ..Default::default()
            };
            if Process32FirstW(snapshot, &mut entry).is_ok() {
                loop {
                    out.push(ProcInfo {
                        pid: entry.th32ProcessID,
                        parent: entry.th32ParentProcessID,
                        name: utf16_slice_to_string(&entry.szExeFile),
                    });
                    if Process32NextW(snapshot, &mut entry).is_err() {
                        break;
                    }
                }
            }
            let _ = CloseHandle(snapshot);
        }
        out
    }

    fn utf16_slice_to_string(units: &[u16]) -> String {
        let len = units.iter().position(|&c| c == 0).unwrap_or(units.len());
        String::from_utf16_lossy(&units[..len])
    }

    fn excluded_pids(procs: &[ProcInfo], roots: &[u32], names: &[String]) -> HashSet<u32> {
        let mut set: HashSet<u32> = roots.iter().copied().filter(|p| *p != 0).collect();
        for proc in procs {
            if proc.pid != 0
                && names
                    .iter()
                    .any(|pattern| wildcard_match_ci(pattern, &proc.name))
            {
                set.insert(proc.pid);
            }
        }
        // Include every descendant of the roots (worker -> inference server).
        for _ in 0..32 {
            let before = set.len();
            for proc in procs {
                if proc.pid != 0 && set.contains(&proc.parent) && !set.contains(&proc.pid) {
                    set.insert(proc.pid);
                }
            }
            if set.len() == before {
                break;
            }
        }
        set
    }

    fn filetime_u64(ft: FILETIME) -> u64 {
        (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
    }

    /// `(idle, kernel, user)` in 100 ns units.
    fn system_times() -> Option<(u64, u64, u64)> {
        unsafe {
            let mut idle = FILETIME::default();
            let mut kernel = FILETIME::default();
            let mut user = FILETIME::default();
            GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)).ok()?;
            Some((filetime_u64(idle), filetime_u64(kernel), filetime_u64(user)))
        }
    }

    /// Kernel + user time (100 ns units) for one process.
    fn process_cpu_time(pid: u32) -> Option<u64> {
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let mut creation = FILETIME::default();
            let mut exit = FILETIME::default();
            let mut kernel = FILETIME::default();
            let mut user = FILETIME::default();
            let ok = GetProcessTimes(
                handle,
                &mut creation,
                &mut exit,
                &mut kernel,
                &mut user,
            )
            .is_ok();
            let _ = CloseHandle(handle);
            if ok {
                Some(filetime_u64(kernel).saturating_add(filetime_u64(user)))
            } else {
                None
            }
        }
    }

    fn pid_from_instance(name: &str) -> Option<u32> {
        let rest = name.strip_prefix("pid_")?;
        let end = rest.find('_').unwrap_or(rest.len());
        rest[..end].parse::<u32>().ok()
    }

    fn pwstr_to_string(p: windows::core::PWSTR) -> String {
        if p.0.is_null() {
            return String::new();
        }
        unsafe {
            let mut len = 0usize;
            while len < 512 && *p.0.add(len) != 0 {
                len += 1;
            }
            String::from_utf16_lossy(std::slice::from_raw_parts(p.0, len))
        }
    }

    struct GpuQuery {
        query: isize,
        counter: isize,
    }

    impl GpuQuery {
        fn new() -> Option<Self> {
            unsafe {
                let mut query = 0isize;
                if PdhOpenQueryW(PCWSTR::null(), 0, &mut query) != 0 {
                    return None;
                }
                let path: Vec<u16> = "\\GPU Engine(*)\\Utilization Percentage\0"
                    .encode_utf16()
                    .collect();
                let mut counter = 0isize;
                if PdhAddEnglishCounterW(query, PCWSTR(path.as_ptr()), 0, &mut counter) != 0 {
                    let _ = PdhCloseQuery(query);
                    return None;
                }
                Some(Self { query, counter })
            }
        }

        /// Returns `(sum of all instance values, sum per pid)`.
        fn read(&mut self) -> Option<(f32, HashMap<u32, f32>)> {
            unsafe {
                if PdhCollectQueryData(self.query) != 0 {
                    return None;
                }
                for _ in 0..3 {
                    let mut buf_size = 0u32;
                    let mut count = 0u32;
                    let status = PdhGetFormattedCounterArrayW(
                        self.counter,
                        PDH_FMT_DOUBLE,
                        &mut buf_size,
                        &mut count,
                        None,
                    );
                    if status == 0 && (count == 0 || buf_size == 0) {
                        return Some((0.0, HashMap::new()));
                    }
                    if status != PDH_MORE_DATA && status != 0 {
                        return None;
                    }
                    if buf_size == 0 {
                        return Some((0.0, HashMap::new()));
                    }
                    // PDH writes structs and their instance-name strings into
                    // one buffer; u64 words keep it pointer-aligned.
                    let words = (buf_size as usize + 7) / 8;
                    let mut buf = vec![0u64; words.max(1)];
                    let mut size2 = buf_size;
                    let mut count2 = count;
                    let status = PdhGetFormattedCounterArrayW(
                        self.counter,
                        PDH_FMT_DOUBLE,
                        &mut size2,
                        &mut count2,
                        Some(buf.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W),
                    );
                    if status == PDH_MORE_DATA {
                        continue;
                    }
                    if status != 0 {
                        return None;
                    }
                    let items = std::slice::from_raw_parts(
                        buf.as_ptr() as *const PDH_FMT_COUNTERVALUE_ITEM_W,
                        count2 as usize,
                    );
                    let mut total = 0.0f32;
                    let mut by_pid: HashMap<u32, f32> = HashMap::new();
                    for item in items {
                        let cstatus = item.FmtValue.CStatus;
                        if cstatus != PDH_CSTATUS_VALID_DATA && cstatus != PDH_CSTATUS_NEW_DATA
                        {
                            continue;
                        }
                        let value = item.FmtValue.Anonymous.doubleValue as f32;
                        if !value.is_finite() || value < 0.0 {
                            continue;
                        }
                        let name = pwstr_to_string(item.szName);
                        let Some(pid) = pid_from_instance(&name) else {
                            continue;
                        };
                        total += value;
                        *by_pid.entry(pid).or_insert(0.0) += value;
                    }
                    return Some((total, by_pid));
                }
                None
            }
        }
    }

    impl Drop for GpuQuery {
        fn drop(&mut self) {
            unsafe {
                let _ = PdhCloseQuery(self.query);
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::LoadReading;

    pub struct Sampler;

    impl Sampler {
        pub fn new(_exclude_roots: &[u32], _exclude_names: &[String]) -> Self {
            Self
        }

        pub fn sample(&mut self) -> LoadReading {
            LoadReading::default()
        }
    }

    pub fn matching_process(_patterns: &[&str]) -> Option<String> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reading(cpu: Option<f32>, gpu: Option<f32>) -> LoadReading {
        LoadReading {
            cpu_pct: cpu,
            gpu_pct: gpu,
            cpu_total_pct: cpu,
            gpu_total_pct: gpu,
        }
    }

    #[test]
    fn start_requires_below_threshold() {
        let cfg = LoadGateConfig::default(); // 30%, hysteresis 10
        let at_limit = evaluate(&cfg, &reading(Some(30.0), None), GateStage::Start, true, None);
        assert!(at_limit.busy);
        assert!(at_limit.reason.as_deref().unwrap().contains("start limit"));
        let below = evaluate(&cfg, &reading(Some(29.9), Some(12.0)), GateStage::Start, true, None);
        assert!(!below.busy);
        assert!(below.reason.is_none());
        let gpu = evaluate(&cfg, &reading(Some(1.0), Some(31.0)), GateStage::Start, true, None);
        assert!(gpu.busy);
        assert!(gpu.reason.as_deref().unwrap().contains("GPU"));
    }

    #[test]
    fn continue_has_hysteresis_until_above_stop() {
        let cfg = LoadGateConfig::default(); // stop above 40%
        let at_start_limit = evaluate(&cfg, &reading(Some(30.0), None), GateStage::Continue, true, None);
        assert!(!at_start_limit.busy);
        let at_stop = evaluate(&cfg, &reading(Some(40.0), None), GateStage::Continue, true, None);
        assert!(!at_stop.busy);
        let above = evaluate(&cfg, &reading(Some(40.1), None), GateStage::Continue, true, None);
        assert!(above.busy);
        assert!(above.reason.as_deref().unwrap().contains("stop limit"));
        let gpu = evaluate(&cfg, &reading(Some(5.0), Some(55.0)), GateStage::Continue, true, None);
        assert!(gpu.busy);
        assert!(gpu.reason.as_deref().unwrap().contains("GPU"));
    }

    #[test]
    fn unknown_metrics_and_disabled_gate_do_not_block() {
        let cfg = LoadGateConfig::default();
        let unknown = evaluate(&cfg, &LoadReading::default(), GateStage::Start, true, None);
        assert!(!unknown.busy);
        let mut disabled = cfg.clone();
        disabled.enabled = false;
        let busy = evaluate(
            &disabled,
            &reading(Some(99.0), Some(99.0)),
            GateStage::Start,
            true,
            Some("game.exe"),
        );
        assert!(!busy.busy);
    }

    #[test]
    fn pause_reason_blocks_both_stages_and_combines_reasons() {
        let cfg = LoadGateConfig::default();
        let paused = evaluate(
            &cfg,
            &reading(Some(10.0), Some(10.0)),
            GateStage::Start,
            true,
            Some("process game.exe is running (matches pause_when_running)"),
        );
        assert!(paused.busy);
        assert!(paused.reason.as_deref().unwrap().contains("game.exe"));

        let combined = evaluate(
            &cfg,
            &reading(Some(50.0), None),
            GateStage::Continue,
            true,
            Some("process game.exe is running (matches pause_when_running)"),
        );
        let reason = combined.reason.unwrap();
        assert!(reason.contains("CPU"));
        assert!(reason.contains("game.exe"));
    }

    #[test]
    fn server_process_pattern_takes_basename() {
        assert_eq!(
            server_process_pattern(r#""F:\software\llama-vulkan\llama-server.exe""#).as_deref(),
            Some("llama-server.exe")
        );
        if cfg!(windows) {
            assert_eq!(server_process_pattern("llama-server").as_deref(), Some("llama-server.exe"));
        }
        assert_eq!(server_process_pattern("  "), None);
    }

    #[test]
    fn matching_running_finds_current_process_name() {
        let exe = std::env::current_exe().expect("current exe");
        let name = exe
            .file_name()
            .and_then(|s| s.to_str())
            .expect("exe file name")
            .to_string();
        // Windows compares the toolhelp snapshot's executable name; asking
        // for the pattern "this test binary" must find it.
        assert_eq!(
            matching_running(&[name.clone()]),
            Some(format!(
                "process {name} is running (matches pause_when_running)"
            ))
        );
        assert_eq!(matching_running(&["*no-such-process-xyz*".to_string()]), None);
    }

    #[test]
    fn monitor_is_not_ready_before_the_window_elapses() {
        let mut monitor = LoadMonitor::new(&[], &[], 1);
        let _ = monitor.poll();
        assert!(!monitor.ready());
        assert_eq!(monitor.window_s(), 1);
    }
}
