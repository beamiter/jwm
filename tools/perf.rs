//! Collection and evaluation front-end for the Phase 5 performance contract.
//!
//! `record` drives the contract scenarios against the live JWM session over
//! the IPC socket plus `/proc` sampling and writes one labeled baseline.
//! Scenarios the running session cannot measure are recorded as skipped with
//! the reason, never silently omitted. `compare` evaluates a candidate
//! against a baseline under the version-1 budgets and refuses mismatched or
//! unlabeled results.

use crate::perf_contract::{
    self, MeasurementSemantics, PerfBaselineV1, ScenarioResult, SystemLabel, VerdictOutcome,
    default_budgets,
};
use jwm::backend::compositor_common::benchmark::{
    WAYLAND_POINTER_TO_RENDER_END, X11_POINTER_TO_SWAP_RETURN,
};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[path = "perf_kms.rs"]
pub(super) mod kms;

pub struct RecordOptions {
    pub out: Option<PathBuf>,
    pub frames: u32,
    pub warmup: u32,
    pub idle_seconds: u32,
    /// Drive a continuous animation during the benchmark window so frame
    /// pacing does not depend on ambient desktop activity.
    pub waterlily_workload: bool,
}

// ---------------------------------------------------------------------------
// IPC plumbing
// ---------------------------------------------------------------------------

fn ipc_call(request: &Value) -> Result<Value, String> {
    let path = crate::ipc_socket_path();
    if !path.exists() {
        return Err(format!(
            "IPC socket not found at {}; is JWM running?",
            path.display()
        ));
    }
    let stream = jwm::ipc_connection::connect(&path, Duration::from_secs(10))
        .map_err(|error| format!("connect {}: {error}", path.display()))?;
    ipc_exchange(stream, request, Duration::from_secs(10))
}

const IPC_RESPONSE_LIMIT: usize = 4 * 1024 * 1024;

fn io_remaining(deadline: Instant) -> Result<Duration, String> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
        .ok_or_else(|| "IPC I/O deadline exceeded".into())
}

fn ipc_exchange(
    mut stream: UnixStream,
    request: &Value,
    budget: Duration,
) -> Result<Value, String> {
    let deadline = Instant::now() + budget;
    let mut line = serde_json::to_vec(request).map_err(|error| error.to_string())?;
    line.push(b'\n');
    let mut written = 0;
    while written < line.len() {
        stream
            .set_write_timeout(Some(io_remaining(deadline)?))
            .map_err(|error| error.to_string())?;
        match stream.write(&line[written..]) {
            Ok(0) => return Err("IPC request write returned zero".into()),
            Ok(count) => written += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(format!("IPC request write: {error}")),
        }
    }
    let mut response = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        stream
            .set_read_timeout(Some(io_remaining(deadline)?))
            .map_err(|error| error.to_string())?;
        let count = match stream.read(&mut chunk) {
            Ok(0) => return Err("IPC response ended before newline".into()),
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(format!("IPC response read: {error}")),
        };
        let newline = chunk[..count].iter().position(|byte| *byte == b'\n');
        let frame_bytes = newline.map_or(count, |index| index + 1);
        if response.len() + frame_bytes > IPC_RESPONSE_LIMIT {
            return Err("IPC response exceeds 4 MiB limit".into());
        }
        response.extend_from_slice(&chunk[..frame_bytes]);
        if newline.is_some() {
            let value: Value = serde_json::from_slice(&response)
                .map_err(|error| format!("malformed response: {error}"))?;
            if value.get("success").and_then(Value::as_bool).is_none() {
                return Err("malformed response: missing boolean success".into());
            }
            return Ok(value);
        }
    }
}

fn ipc_query(name: &str) -> Result<Value, String> {
    let response = ipc_call(&serde_json::json!({ "query": name, "args": {} }))?;
    if response.get("success").and_then(Value::as_bool) == Some(false) {
        return Err(response
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("query failed")
            .to_string());
    }
    Ok(response.get("data").cloned().unwrap_or(Value::Null))
}

/// Run a command; `Ok` carries its response data (`Null` when it has none).
fn ipc_command(name: &str, args: Value) -> Result<Value, String> {
    let response = ipc_call(&serde_json::json!({ "command": name, "args": args }))?;
    if response.get("success").and_then(Value::as_bool) == Some(false) {
        return Err(response
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("command failed")
            .to_string());
    }
    Ok(response.get("data").cloned().unwrap_or(Value::Null))
}

fn metric_f64(value: &Value, key: &str) -> Option<f64> {
    value.get(key).and_then(Value::as_f64)
}

fn insert_percentiles(metrics: &mut BTreeMap<String, f64>, prefix: &str, stats: &Value) -> bool {
    let mut previous = 0.0;
    for key in ["p50_ms", "p95_ms", "p99_ms"] {
        let Some(value) = metric_f64(stats, key).filter(|v| v.is_finite() && *v >= previous) else {
            return false;
        };
        metrics.insert(format!("{prefix}_{key}"), value);
        previous = value;
    }
    true
}

fn input_boundary(backend: &str) -> Option<&'static str> {
    match backend {
        "x11rb" | "xcb" => Some(X11_POINTER_TO_SWAP_RETURN),
        "wayland-udev" => Some(WAYLAND_POINTER_TO_RENDER_END),
        _ => None,
    }
}

/// Keep the timing contract local to the measured run. Rolling IPC history
/// can contain input from before warmup or even a previous benchmark.
fn input_scenario(report: &Value, backend: &str) -> ScenarioResult {
    let Some(stats) = report.get("input_latency") else {
        return ScenarioResult::skipped("benchmark reported no input timing");
    };
    let Some(count) = stats["count"].as_u64().filter(|n| *n > 0) else {
        return ScenarioResult::skipped("no input samples during the measured frames");
    };
    let Some(boundary) = input_boundary(backend) else {
        return ScenarioResult::skipped("input timing unavailable on this backend");
    };
    if stats["measurement_kind"].as_str() != Some(boundary) {
        return ScenarioResult::skipped("unknown or legacy input timing boundary");
    }
    if report["frame_time"]["count"]
        .as_u64()
        .is_none_or(|frames| count > frames)
    {
        return ScenarioResult::skipped("input sample count exceeds the measured frames");
    }
    let mut metrics = BTreeMap::new();
    if !insert_percentiles(&mut metrics, "input_latency", stats) {
        return ScenarioResult::skipped("invalid input timing percentiles");
    }
    metrics.insert("input_latency_samples".into(), count as f64);
    ScenarioResult::recorded(metrics)
}

#[derive(Clone, Copy)]
enum FrameTiming {
    Cadence,
    Swap,
}

impl FrameTiming {
    fn boundary(self, backend: &str) -> Option<&'static str> {
        match (self, backend) {
            (Self::Cadence, "x11rb" | "xcb") => Some("x11_swap_return"),
            (Self::Cadence, "wayland-udev") => Some("wayland_render_start"),
            (Self::Swap, "x11rb" | "xcb") => Some("x11_swap_call"),
            _ => None,
        }
    }

    fn scenario(self, report: &Value, backend: &str, frames: u32) -> ScenarioResult {
        let Some(boundary) = self.boundary(backend) else {
            return ScenarioResult::skipped("timing unavailable on this backend");
        };
        let (stats, prefix, expected) = match self {
            Self::Cadence => (&report["cadence"], "interval", frames.saturating_sub(1)),
            Self::Swap => (&report["swap_duration"], "swap", frames),
        };
        if expected == 0
            || report["frame_time"]["count"].as_u64() != Some(u64::from(frames))
            || stats["count"].as_u64() != Some(u64::from(expected))
            || stats["measurement_kind"].as_str() != Some(boundary)
        {
            return ScenarioResult::skipped("missing or inconsistent frame timing window");
        }
        let mut metrics = BTreeMap::new();
        let Some(avg) = metric_f64(stats, "avg_ms").filter(|v| v.is_finite() && *v >= 0.0) else {
            return ScenarioResult::skipped("invalid timing average");
        };
        if matches!(self, Self::Cadence) {
            let Some(rate) = metric_f64(stats, "fps_avg")
                .filter(|v| v.is_finite() && (avg * v - 1000.0).abs() <= 0.001)
            else {
                return ScenarioResult::skipped("cadence does not match the measured intervals");
            };
            metrics.insert("cadence_hz".into(), rate);
        }
        metrics.insert(format!("{prefix}_avg_ms"), avg);
        metrics.insert(format!("{prefix}_samples"), f64::from(expected));
        if !insert_percentiles(&mut metrics, prefix, stats) {
            return ScenarioResult::skipped("invalid frame timing percentiles");
        }
        ScenarioResult::recorded(metrics)
    }
}

/// A benchmark report as the session sent it; older sessions send the
/// report as a JSON string payload.
fn decode_report(value: Value) -> Value {
    match value {
        Value::String(text) => serde_json::from_str(&text).unwrap_or(Value::String(text)),
        other => other,
    }
}

/// Pause between benchmark polls.
const BENCHMARK_POLL_INTERVAL: Duration = Duration::from_secs(1);
/// How long `record` waits for the benchmark report before giving up.
const BENCHMARK_DEADLINE: Duration = Duration::from_secs(300);

/// Everything `record` needs from the running session. The live
/// implementation talks to the IPC socket and `/proc`; tests script it so the
/// recorder's skip and cleanup paths run without a session or real waits.
trait RecordSession {
    fn query(&mut self, name: &str) -> Result<Value, String>;
    /// Run a command; `Ok` carries its response data (`Null` when it has
    /// none), which `benchmark stop` uses for the report it ends with.
    fn command(&mut self, name: &str, args: Value) -> Result<Value, String>;
    /// Sample the compositor process for `seconds` (the idle scenario).
    fn sample_idle(&mut self, pid: u32, seconds: u32) -> Result<BTreeMap<String, f64>, String>;
    /// Wait one benchmark poll interval. Returns false once `deadline` has
    /// passed, so the caller makes its final poll and gives up.
    fn wait_poll(&mut self, deadline: Instant) -> bool;
}

/// The live session behind the IPC socket.
struct LiveSession;

impl RecordSession for LiveSession {
    fn query(&mut self, name: &str) -> Result<Value, String> {
        ipc_query(name)
    }

    fn command(&mut self, name: &str, args: Value) -> Result<Value, String> {
        ipc_command(name, args)
    }

    fn sample_idle(&mut self, pid: u32, seconds: u32) -> Result<BTreeMap<String, f64>, String> {
        record_idle(pid, seconds)
    }

    fn wait_poll(&mut self, deadline: Instant) -> bool {
        std::thread::sleep(BENCHMARK_POLL_INTERVAL);
        Instant::now() <= deadline
    }
}

/// The `get_metrics` payload, only when it really comes from a compositor;
/// otherwise the skip reason for the compositor-backed scenarios.
///
/// `get_metrics` answers even without a compositor (a window/monitor/tag
/// count fallback), so an ok object proves nothing. The versioned status
/// reports the renderer state directly; sessions predating that field are
/// judged by `frame_count`, which only compositor metrics carry.
fn compositor_metrics(status: &Value, metrics: Result<Value, String>) -> Result<Value, String> {
    if status.get("compositor_active").and_then(Value::as_bool) == Some(false) {
        return Err("compositor inactive: get_status reports compositor_active=false".into());
    }
    let metrics =
        metrics.map_err(|error| format!("compositor inactive: get_metrics failed: {error}"))?;
    if metrics.get("frame_count").is_some_and(Value::is_number) {
        Ok(metrics)
    } else {
        Err("compositor inactive: get_metrics carried no compositor metrics".into())
    }
}

// ---------------------------------------------------------------------------
// System label
// ---------------------------------------------------------------------------

const MAX_HOST_LABEL_BYTES: u64 = 1024 * 1024;

fn read_host_label(path: &Path) -> io::Result<String> {
    let bytes = read_regular_file(path, MAX_HOST_LABEL_BYTES)?;
    String::from_utf8(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn nonempty_label(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

fn system_field<'a>(system: &'a Value, name: &str) -> Option<&'a str> {
    system
        .get(name)?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "unknown")
}

/// Keep GL_RENDERER and GL_VERSION together. A host can have several GPUs
/// or use software rendering even when a hardware driver is loaded.
fn renderer_identity(system: &Value) -> Option<(String, String)> {
    let gpu = system_field(system, "gpu");
    let driver = system_field(system, "driver");
    (gpu.is_some() || driver.is_some()).then(|| {
        (
            gpu.unwrap_or("unknown").to_owned(),
            driver.unwrap_or("unknown").to_owned(),
        )
    })
}

fn cpu_model() -> String {
    read_host_label(Path::new("/proc/cpuinfo"))
        .ok()
        .and_then(|content| {
            content.lines().find_map(|line| {
                line.strip_prefix("model name")
                    .and_then(|rest| rest.split(':').nth(1))
                    .and_then(nonempty_label)
            })
        })
        .unwrap_or_else(|| "unknown".into())
}

fn kernel_release() -> String {
    read_host_label(Path::new("/proc/sys/kernel/osrelease"))
        .ok()
        .and_then(|value| nonempty_label(&value))
        .unwrap_or_else(|| "unknown".into())
}

/// GPU model fallback for runs without a GL-string report (legacy sessions,
/// no compositor, a refused or skipped benchmark): the model NVIDIA's procfs
/// reports; `None` elsewhere, where only `driver_fallback` has anything to
/// say.
fn gpu_fallback() -> Option<String> {
    if let Ok(entries) = glob::glob("/proc/driver/nvidia/gpus/*/information") {
        for path in entries.flatten() {
            if let Ok(info) = read_host_label(&path)
                && let Some(model) = info
                    .lines()
                    .find_map(|line| line.strip_prefix("Model:").and_then(nonempty_label))
            {
                return Some(model);
            }
        }
    }
    None
}

/// Driver identity fallback: the NVIDIA kernel-module version, else the DRM
/// driver bound to card0.
fn driver_fallback() -> Option<String> {
    if let Ok(version) = read_host_label(Path::new("/proc/driver/nvidia/version"))
        && let Some(line) = version.lines().next()
    {
        let release = line
            .split_whitespace()
            .find(|token| {
                token.chars().next().is_some_and(|c| c.is_ascii_digit()) && token.contains('.')
            })
            .unwrap_or("");
        if !release.is_empty() {
            return Some(format!("nvidia {release}"));
        }
    }
    std::fs::read_link("/sys/class/drm/card0/device/driver")
        .ok()
        .and_then(|target| {
            target
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
}

/// Resolution label fallback for runs without a benchmark report: the extent
/// the `get_monitors` entries span, in the report's `{screen_w}x{screen_h}`
/// form. The report measures the whole screen, not one monitor, so a
/// multi-monitor machine keeps one label either way.
fn screen_extent(monitors: &[Value]) -> Option<String> {
    let mut bounds: Option<(i64, i64, i64, i64)> = None;
    for monitor in monitors {
        let field = |key: &str| monitor.get(key).and_then(Value::as_i64);
        let (x, y, w, h) = (field("x")?, field("y")?, field("w")?, field("h")?);
        if w <= 0 || h <= 0 {
            return None;
        }
        let (right, bottom) = (x.checked_add(w)?, y.checked_add(h)?);
        bounds = Some(match bounds {
            Some((left, top, max_right, max_bottom)) => (
                left.min(x),
                top.min(y),
                max_right.max(right),
                max_bottom.max(bottom),
            ),
            None => (x, y, right, bottom),
        });
    }
    let (left, top, right, bottom) = bounds?;
    let (width, height) = (right.checked_sub(left)?, bottom.checked_sub(top)?);
    Some(format!("{width}x{height}"))
}

/// Only X11 uses `behavior.compositor_api`. Both nested backends create a
/// GLES renderer even when they offer no desktop compositor metrics. Keep
/// the label versionless when the session does not report a GLES version.
fn renderer_api_fallback(backend: &str, status: &Value) -> Option<String> {
    use jwm::application::BackendChoice;

    let choice = backend.parse::<BackendChoice>().ok()?;
    match choice {
        BackendChoice::WaylandWinit | BackendChoice::WaylandX11 => Some("egl/gles".to_owned()),
        // The direct backend reports its active renderer in get_metrics.
        BackendChoice::WaylandUdev => None,
        BackendChoice::X11rb | BackendChoice::Xcb => {
            if status.get("compositor_active").and_then(Value::as_bool) == Some(false) {
                return Some("inactive".to_owned());
            }
            renderer_api_from_config_path(&jwm::application::config_path(choice))
        }
    }
}

const MAX_CONFIG_BYTES: u64 = 4 * 1024 * 1024;
const MAX_BASELINE_BYTES: u64 = 4 * 1024 * 1024;

/// Inspect the opened descriptor, allowing symlinks to regular files while
/// rejecting FIFOs before reading. The extra byte also catches file growth.
fn read_regular_file(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected a regular file",
        ));
    }
    if metadata.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds {limit}-byte limit"),
        ));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds {limit}-byte limit"),
        ));
    }
    Ok(bytes)
}

fn renderer_api_from_config_path(path: &Path) -> Option<String> {
    let content = String::from_utf8(read_regular_file(path, MAX_CONFIG_BYTES).ok()?).ok()?;
    let parsed: toml::Table = toml::from_str(&content).ok()?;
    let api = parsed
        .get("behavior")
        .and_then(|section| section.get("compositor_api"))
        .and_then(toml::Value::as_str)?;
    match api {
        "egl" | "gles" | "egl-gles" | "egl_gles" => Some("egl/gles3".to_string()),
        "glx" | "opengl" => Some("glx/opengl".to_string()),
        _ => None,
    }
}

/// Deterministic FNV-1a 64 over the on-disk configuration file. Hashing the
/// file (not the effective config JSON) keeps the fingerprint stable across
/// jwm versions that add new defaulted settings.
fn config_fingerprint(backend: &str) -> String {
    let Ok(choice) = backend.parse::<jwm::application::BackendChoice>() else {
        return "unknown".into();
    };
    let path = jwm::application::config_path(choice);
    config_fingerprint_path(&path)
}

fn config_fingerprint_path(path: &Path) -> String {
    let bytes = match read_regular_file(path, MAX_CONFIG_BYTES) {
        Ok(bytes) => bytes,
        // A missing file selects the built-in defaults, preserving that label.
        Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(_) => return "unknown".into(),
    };
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

// ---------------------------------------------------------------------------
// /proc sampling for the idle scenario
// ---------------------------------------------------------------------------

struct ProcSample {
    start_time: u64,
    cpu_ticks: u64,
    voluntary_switches: u64,
    rss_kb: u64,
}

// Procfs reports zero metadata length, so enforce the cap on actual reads.
const PROC_SAMPLE_LIMIT: usize = 64 * 1024;

fn read_proc_sample(mut reader: impl Read) -> io::Result<String> {
    let mut bytes = Vec::new();
    reader
        .by_ref()
        .take((PROC_SAMPLE_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > PROC_SAMPLE_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "proc sample exceeds 64 KiB",
        ));
    }
    String::from_utf8(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn read_proc_sample_path(path: impl AsRef<Path>) -> io::Result<String> {
    read_proc_sample(std::fs::File::open(path)?)
}

fn sample_proc(pid: u32) -> Result<ProcSample, String> {
    // Pin one procfs process directory while reading both files. If the PID
    // exits and is reused between reads, the second open must not switch to
    // the new process's status file.
    let process = std::fs::File::open(format!("/proc/{pid}"))
        .map_err(|error| format!("/proc/{pid}: {error}"))?;
    let directory = format!("/proc/self/fd/{}", process.as_raw_fd());
    let stat = read_proc_sample_path(format!("{directory}/stat"))
        .map_err(|error| format!("/proc/{pid}/stat: {error}"))?;
    let status = read_proc_sample_path(format!("{directory}/status"))
        .map_err(|error| format!("/proc/{pid}/status: {error}"))?;
    parse_proc_sample(&stat, &status)
}

fn parse_proc_sample(stat: &str, status: &str) -> Result<ProcSample, String> {
    // Fields after the parenthesised comm, which may itself contain spaces.
    let after_comm = stat
        .rsplit_once(')')
        .map(|(_, rest)| rest.trim_start())
        .ok_or("malformed /proc stat")?;
    let fields: Vec<&str> = after_comm.split_whitespace().collect();
    if fields
        .first()
        .is_some_and(|state| matches!(*state, "Z" | "X" | "x"))
    {
        return Err("compositor process exited during idle sampling".into());
    }
    // Post-comm index: state=0, ..., utime=11, stime=12.
    let utime: u64 = fields
        .get(11)
        .and_then(|value| value.parse().ok())
        .ok_or("missing utime")?;
    let stime: u64 = fields
        .get(12)
        .and_then(|value| value.parse().ok())
        .ok_or("missing stime")?;
    let start_time = fields
        .get(19)
        .and_then(|value| value.parse().ok())
        .ok_or("missing process start time")?;
    let field = |name: &str| {
        status.lines().find_map(|line| {
            line.strip_prefix(name)?
                .trim_start_matches(':')
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()
        })
    };
    Ok(ProcSample {
        start_time,
        cpu_ticks: utime.checked_add(stime).ok_or("CPU counter overflow")?,
        voluntary_switches: field("voluntary_ctxt_switches").unwrap_or(0),
        rss_kb: field("VmRSS").unwrap_or(0),
    })
}

/// Find the compositor pid: the versioned status reports it directly on
/// current builds; older sessions fall back to the daemon's child, then to a
/// process-name scan.
fn compositor_pid(status: &Value) -> Result<u32, String> {
    if let Some(pid) = status.get("pid").and_then(Value::as_u64) {
        return u32::try_from(pid)
            .ok()
            .filter(|pid| *pid > 0)
            .ok_or_else(|| "status pid out of range".into());
    }
    // Legacy status responses can omit the compositor PID. A versioned daemon
    // record is only a hint after its process identity has been verified.
    if let Some(daemon) = crate::read_daemon_identity()
        && crate::process_identity_matches(daemon)
        && let Ok(children) =
            std::fs::read_to_string(format!("/proc/{}/task/{}/children", daemon.pid, daemon.pid))
    {
        let candidates: Vec<u32> = children
            .split_whitespace()
            .filter_map(|child| child.parse::<u32>().ok())
            .filter(|pid| {
                std::fs::read_to_string(format!("/proc/{pid}/comm"))
                    .is_ok_and(|comm| comm.trim() == "jwm")
            })
            .collect();
        if !candidates.is_empty() {
            return unique_compositor_pid(&candidates);
        }
    }
    // Last resort: unique process whose comm is exactly "jwm".
    let mut candidates = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(pid) = name.to_str().and_then(|value| value.parse::<u32>().ok()) else {
                continue;
            };
            if std::fs::read_to_string(format!("/proc/{pid}/comm"))
                .is_ok_and(|comm| comm.trim() == "jwm")
            {
                candidates.push(pid);
            }
        }
    }
    candidates.sort_unstable();
    unique_compositor_pid(&candidates)
}

fn unique_compositor_pid(candidates: &[u32]) -> Result<u32, String> {
    match candidates {
        [pid] if *pid > 0 => Ok(*pid),
        [] => Err(
            "could not determine the compositor pid (no status pid or unique jwm process)".into(),
        ),
        _ => {
            Err("ambiguous compositor pid; refusing to mix metrics from different sessions".into())
        }
    }
}

#[cfg(test)]
mod compositor_identity_tests {
    use super::unique_compositor_pid;

    #[test]
    fn legacy_pid_fallback_requires_one_unambiguous_process() {
        assert_eq!(unique_compositor_pid(&[42]).unwrap(), 42);
        assert!(unique_compositor_pid(&[]).is_err());
        assert!(unique_compositor_pid(&[0]).is_err());
        assert!(unique_compositor_pid(&[42, 43]).is_err());
        assert!(unique_compositor_pid(&[43, 42]).is_err());
    }
}

// ---------------------------------------------------------------------------
// record
// ---------------------------------------------------------------------------

pub fn run_record(options: &RecordOptions) -> io::Result<()> {
    record_baseline(&mut LiveSession, options)
        .and_then(|baseline| write_baseline(options, &baseline))
        .map_err(io::Error::other)
}

/// Measure every contract scenario against `session`. Only a session that
/// cannot report its status fails the run; a scenario the session cannot
/// measure is recorded as skipped with the reason.
fn record_baseline(
    session: &mut dyn RecordSession,
    options: &RecordOptions,
) -> Result<PerfBaselineV1, String> {
    let status = session.query("get_status")?;
    let backend = status
        .get("backend")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    let jwm_version = status
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    eprintln!("perf record: live session backend={backend} version={jwm_version}");

    let mut scenarios: BTreeMap<String, ScenarioResult> = BTreeMap::new();

    // -- idle -------------------------------------------------------------
    let idle_result = match compositor_pid(&status) {
        Err(reason) => ScenarioResult::skipped(reason),
        Ok(pid) => {
            let seconds = options.idle_seconds.max(2);
            eprintln!(
                "perf record: sampling idle pid {pid} for {seconds}s (leave the session untouched)"
            );
            match session.sample_idle(pid, seconds) {
                Ok(metrics) => ScenarioResult::recorded(metrics),
                Err(reason) => ScenarioResult::skipped(reason),
            }
        }
    };
    scenarios.insert("idle".into(), idle_result);

    // -- compositor-backed scenarios ---------------------------------------
    let mut renderer = None;
    let mut resolution = "unknown".to_string();
    let mut renderer_api = "unknown".to_string();

    // Both cumulative baselines must be taken after idle sampling. Using the
    // startup status here includes idle allocations but excludes idle frames.
    let allocation_status_before = session.query("get_status").unwrap_or(Value::Null);
    let measured = match compositor_metrics(&status, session.query("get_metrics")) {
        Err(reason) => Err(reason),
        Ok(before) => {
            if let Some(system) = before.get("system") {
                renderer = renderer_identity(system);
                if let Some(extent) = system_field(system, "resolution") {
                    resolution = extent.to_owned();
                }
            }
            renderer_api = before
                .get("renderer_api")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .unwrap_or("unknown")
                .to_string();
            let workload = if options.waterlily_workload {
                "WaterLily"
            } else {
                "ambient"
            };
            eprintln!(
                "perf record: requesting {} frames (warmup {}) with {workload} workload",
                options.frames, options.warmup
            );
            run_benchmark_window(session, options).map(|window| (before, window))
        }
    };

    match measured {
        Err(reason) => {
            for scenario in [
                "steady_frame",
                "frame_cadence",
                "swap_duration",
                "damage_redraw",
                "input_latency",
                "allocation_steady",
                "direct_scanout",
            ] {
                scenarios.insert(scenario.into(), ScenarioResult::skipped(reason.clone()));
            }
        }
        Ok((before, window)) => {
            let BenchmarkWindow {
                report,
                stopped_report,
                samples,
                minutes: window_minutes,
            } = window;
            let after = session.query("get_metrics").unwrap_or(Value::Null);
            let status_after = session.query("get_status").unwrap_or(Value::Null);

            let report = report.map(decode_report);
            let stopped_report = stopped_report.map(decode_report);
            // The label comes from the completed report, else from the one
            // `benchmark stop` ended an overdue run with: the same GL strings
            // and screen size either way, so a stalled candidate keeps the
            // label of the baseline it must be judged against. The stopped
            // run's frame stats cover an incomplete window and stay unused.
            if let Some(system) = report
                .as_ref()
                .or(stopped_report.as_ref())
                .and_then(|report| report.get("system"))
            {
                if let Some(identity) = renderer_identity(system) {
                    renderer = Some(identity);
                }
                if let Some(extent) = system_field(system, "resolution") {
                    resolution = extent.to_owned();
                }
                // Sessions predating the metrics renderer_api field: derive
                // the API family from the GL version string the benchmark
                // captured (GLES contexts always embed "OpenGL ES").
                if renderer_api == "unknown"
                    && let Some(driver) = system_field(system, "driver")
                {
                    renderer_api = if driver.contains("OpenGL ES") {
                        "egl/gles3".to_string()
                    } else {
                        "glx/opengl".to_string()
                    };
                }
            }

            match &report {
                None => {
                    for scenario in ["frame_cadence", "swap_duration"] {
                        scenarios.insert(
                            scenario.into(),
                            ScenarioResult::skipped("benchmark did not complete"),
                        );
                    }
                    scenarios.insert(
                        "steady_frame".into(),
                        ScenarioResult::skipped(
                            "benchmark did not complete within 300s (too little ambient damage)",
                        ),
                    );
                    scenarios.insert(
                        "input_latency".into(),
                        ScenarioResult::skipped("benchmark did not complete"),
                    );
                }
                Some(report) => {
                    let mut frame = BTreeMap::new();
                    if let Some(stats) = report.get("frame_time") {
                        for (metric, key) in [
                            ("frame_time_avg_ms", "avg_ms"),
                            ("frame_time_p50_ms", "p50_ms"),
                            ("frame_time_p95_ms", "p95_ms"),
                            ("frame_time_p99_ms", "p99_ms"),
                            ("frame_time_stddev_ms", "stddev_ms"),
                            ("fps_avg", "fps_avg"),
                            ("frame_samples", "count"),
                        ] {
                            if let Some(value) = metric_f64(stats, key) {
                                frame.insert(metric.to_string(), value);
                            }
                        }
                    }
                    scenarios.insert(
                        "steady_frame".into(),
                        if frame.is_empty() {
                            ScenarioResult::skipped("benchmark report carried no frame stats")
                        } else {
                            ScenarioResult::recorded(frame)
                        },
                    );

                    scenarios.insert(
                        "frame_cadence".into(),
                        FrameTiming::Cadence.scenario(report, &backend, options.frames),
                    );
                    scenarios.insert(
                        "swap_duration".into(),
                        FrameTiming::Swap.scenario(report, &backend, options.frames),
                    );
                    scenarios.insert("input_latency".into(), input_scenario(report, &backend));
                }
            }

            // Damage/redraw ratios: averages over the sampled window.
            let averaged = |key: &str| {
                let values: Vec<f64> = samples
                    .iter()
                    .filter_map(|sample| metric_f64(sample, key))
                    .collect();
                (!values.is_empty()).then(|| values.iter().sum::<f64>() / values.len() as f64)
            };
            let mut damage = BTreeMap::new();
            if let Some(value) = averaged("dirty_fraction_percent") {
                damage.insert("dirty_fraction_avg_percent".into(), value);
            }
            if let Some(value) = averaged("dirty_regions_count") {
                damage.insert("dirty_regions_avg".into(), value);
            }
            if let Some(value) = averaged("dirty_region_merge_count") {
                damage.insert("dirty_region_merges_avg".into(), value);
            }
            scenarios.insert(
                "damage_redraw".into(),
                if damage.is_empty() {
                    ScenarioResult::skipped("no damage metrics sampled")
                } else {
                    ScenarioResult::recorded(damage)
                },
            );

            // Direct scanout entry/exit stability over the window.
            let mut scanout = BTreeMap::new();
            if let (Some(first), Some(last)) = (
                metric_f64(&before, "direct_scanout_count"),
                after
                    .is_object()
                    .then(|| metric_f64(&after, "direct_scanout_count"))
                    .flatten(),
            ) {
                let toggles = (last - first).max(0.0);
                scanout.insert(
                    "scanout_toggles_per_minute".into(),
                    if window_minutes > 0.0 {
                        toggles / window_minutes
                    } else {
                        0.0
                    },
                );
            }
            if let Some(active) = after
                .is_object()
                .then(|| after.get("direct_scanout_active").and_then(Value::as_bool))
                .flatten()
            {
                scanout.insert("scanout_active_end".into(), f64::from(u8::from(active)));
            }
            scenarios.insert(
                "direct_scanout".into(),
                if scanout.is_empty() {
                    ScenarioResult::skipped("backend exposes no direct-scanout counters")
                } else {
                    ScenarioResult::recorded(scanout)
                },
            );

            // Steady-state allocations per produced frame.
            let alloc_result =
                allocation_scenario(&allocation_status_before, &before, &status_after, &after);
            scenarios.insert("allocation_steady".into(), alloc_result);
        }
    }

    // A host inventory is a last resort for sessions without any GL strings.
    let (gpu, driver) = renderer.unwrap_or_else(|| {
        (
            gpu_fallback().unwrap_or_else(|| "unknown".into()),
            driver_fallback().unwrap_or_else(|| "unknown".into()),
        )
    });
    if renderer_api == "unknown"
        && let Some(api) = renderer_api_fallback(&backend, &status)
    {
        renderer_api = api;
    }

    // -- multi-monitor ------------------------------------------------------
    let mut monitor_metrics = BTreeMap::new();
    if let Ok(monitors) = session.query("get_monitors")
        && let Some(list) = monitors.as_array()
    {
        monitor_metrics.insert("monitor_count".into(), list.len() as f64);
        if resolution == "unknown"
            && let Some(extent) = screen_extent(list)
        {
            resolution = extent;
        }
    }
    if let Ok(metrics) = session.query("get_metrics")
        && let Some(value) = metric_f64(&metrics, "current_refresh_rate")
    {
        monitor_metrics.insert("refresh_hz".into(), value);
    }
    scenarios.insert(
        "multi_monitor".into(),
        if monitor_metrics.is_empty() {
            ScenarioResult::skipped("no monitor data available")
        } else {
            ScenarioResult::recorded(monitor_metrics)
        },
    );

    let label = SystemLabel {
        cpu: cpu_model(),
        gpu,
        driver,
        kernel: kernel_release(),
        backend: backend.clone(),
        renderer_api,
        resolution,
        config_fingerprint: config_fingerprint(&backend),
    };

    for (name, result) in &mut scenarios {
        if result.status != perf_contract::ScenarioStatus::Recorded {
            continue;
        }
        let (kind, source, clock) = match name.as_str() {
            "idle" => ("process_counters", "procfs", "linux_proc_ticks"),
            "input_latency" => (
                input_boundary(&backend).ok_or("unsupported input timing backend")?,
                "compositor_benchmark",
                "rust_instant_monotonic",
            ),
            "steady_frame" => (
                "cpu_render_pass_duration",
                "compositor_benchmark",
                "rust_instant_monotonic",
            ),
            "frame_cadence" | "swap_duration" => {
                let timing = if name == "frame_cadence" {
                    FrameTiming::Cadence
                } else {
                    FrameTiming::Swap
                };
                let boundary = timing
                    .boundary(&backend)
                    .ok_or("unsupported frame timing backend")?;
                (boundary, "compositor_benchmark", "rust_instant_monotonic")
            }
            "damage_redraw" => ("software_counters", "compositor_damage", "sample_window"),
            "allocation_steady" => ("software_counters", "counting_allocator", "sample_window"),
            "direct_scanout" => ("software_counters", "compositor_scanout", "sample_window"),
            _ => ("topology_snapshot", "jwm_ipc", "not_applicable"),
        };
        result.measurement = Some(MeasurementSemantics {
            measurement_kind: kind.into(),
            source: source.into(),
            clock_domain: clock.into(),
            workload: if options.waterlily_workload && name != "idle" {
                "waterlily_paced"
            } else {
                "ambient"
            }
            .into(),
        });
    }

    Ok(PerfBaselineV1 {
        schema_version: perf_contract::SCHEMA_VERSION,
        recorded_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        jwm_version,
        label,
        scenarios,
    })
}

fn allocation_scenario(
    status_before: &Value,
    metrics_before: &Value,
    status_after: &Value,
    metrics_after: &Value,
) -> ScenarioResult {
    let (Some(first), Some(last)) = (
        status_before.get("allocations").and_then(Value::as_u64),
        status_after.get("allocations").and_then(Value::as_u64),
    ) else {
        return ScenarioResult::skipped(
            "allocation counter unavailable (build with --features alloc-counter)",
        );
    };
    let pid = status_before.get("pid").and_then(Value::as_u64);
    if pid.is_none_or(|pid| pid == 0) || pid != status_after.get("pid").and_then(Value::as_u64) {
        return ScenarioResult::skipped("compositor identity changed or is unavailable");
    }
    let (Some(frames_before), Some(frames_after)) = (
        metrics_before.get("frame_count").and_then(Value::as_u64),
        metrics_after.get("frame_count").and_then(Value::as_u64),
    ) else {
        return ScenarioResult::skipped("frame counter unavailable during the allocation window");
    };
    let (Some(allocations), Some(frames)) = (
        last.checked_sub(first),
        frames_after.checked_sub(frames_before),
    ) else {
        return ScenarioResult::skipped("cumulative counters reset during the allocation window");
    };
    if frames == 0 {
        return ScenarioResult::skipped("no frames were produced during the window");
    }
    ScenarioResult::recorded(BTreeMap::from([
        (
            "allocs_per_frame".into(),
            allocations as f64 / frames as f64,
        ),
        ("frames_observed".into(), frames as f64),
    ]))
}

/// Drive one benchmark window: make sure the WaterLily workload runs when it
/// was requested, start the benchmark, and poll metrics until the report
/// lands or the deadline passes.
///
/// Every exit leaves the session as it was found: WaterLily is switched back
/// off only when this run switched it on, whether or not the benchmark
/// started, and a benchmark that outlives the deadline is stopped instead of
/// being left running. `Err` means nothing was measured; its text is the skip
/// reason.
fn run_benchmark_window(
    session: &mut dyn RecordSession,
    options: &RecordOptions,
) -> Result<BenchmarkWindow, String> {
    // Measuring ambient pacing under a paced-workload request would make the
    // baseline lie about its conditions, so a missing workload skips instead.
    let enabled_here = options.waterlily_workload
        && start_waterlily_workload(session)
            .map_err(|reason| format!("waterlily workload unavailable: {reason}"))?;
    let window = poll_benchmark(session, options);
    if enabled_here && let Err(error) = session.command("toggle_waterlily", serde_json::json!({})) {
        eprintln!(
            "perf record: WARNING: could not switch the waterlily workload back off: {error}"
        );
    }
    window
}

fn waterlily_enabled(status: &Value) -> bool {
    status.get("enabled").and_then(Value::as_bool) == Some(true)
}

/// Make sure the WaterLily animation drives the benchmark window. `Ok` says
/// whether this call switched it on, so the caller must switch it back off;
/// `Err` is why the workload cannot run.
///
/// `toggle_waterlily` cannot answer either question: it flips rather than
/// sets, and it reports success even on a backend without WaterLily (the
/// session only logs a warning there). `get_waterlily_status` fails exactly
/// where WaterLily does not exist, so it is both the availability probe and
/// the guard that keeps an animation the user already runs from being
/// switched off for the measurement.
fn start_waterlily_workload(session: &mut dyn RecordSession) -> Result<bool, String> {
    let status = session.query("get_waterlily_status")?;
    // The effect only shows frames a connected worker publishes; without one
    // it adds no damage, and the window would measure the ambient workload.
    if status.get("worker_connected").and_then(Value::as_bool) != Some(true) {
        return Err("no WaterLily worker is connected".into());
    }
    if waterlily_enabled(&status) {
        eprintln!(
            "perf record: the waterlily animation is already running; using it as the paced workload"
        );
        return Ok(false);
    }
    eprintln!("perf record: enabling the waterlily animation as a paced workload");
    session.command("toggle_waterlily", serde_json::json!({}))?;
    match session.query("get_waterlily_status") {
        Ok(status) if waterlily_enabled(&status) => Ok(true),
        Ok(_) => Err("toggle_waterlily did not enable it".into()),
        // The session lost WaterLily between the calls (the compositor went
        // away) or stopped answering; a toggle back would be a no-op or fail
        // the same way, so none is sent.
        Err(error) => Err(format!("could not confirm it started: {error}")),
    }
}

/// What one benchmark window produced.
struct BenchmarkWindow {
    /// The benchmark report, or `None` when the deadline passed first.
    report: Option<Value>,
    /// The report `benchmark stop` ended an overdue run with. Only its
    /// `system` block is used: its frame stats cover an incomplete window.
    stopped_report: Option<Value>,
    /// `get_metrics` snapshots taken once per poll.
    samples: Vec<Value>,
    minutes: f64,
}

fn poll_benchmark(
    session: &mut dyn RecordSession,
    options: &RecordOptions,
) -> Result<BenchmarkWindow, String> {
    // A refusal (no compositor, another benchmark already running) leaves
    // nothing of ours to stop.
    session
        .command(
            "benchmark",
            serde_json::json!({
                "action": "start",
                "frames": options.frames,
                "warmup": options.warmup,
            }),
        )
        .map_err(|error| format!("benchmark could not start: {error}"))?;

    let window_start = Instant::now();
    let deadline = window_start + BENCHMARK_DEADLINE;
    let mut samples: Vec<Value> = Vec::new();
    let mut stopped_report = None;
    let report = loop {
        let in_time = session.wait_poll(deadline);
        if let Ok(sample) = session.query("get_metrics")
            && sample.is_object()
        {
            samples.push(sample);
        }
        match session.query("benchmark_report") {
            Ok(report) if report.is_object() || report.is_string() => break Some(report),
            _ => {}
        }
        if !in_time {
            // The benchmark we started is still running; leaving it would
            // keep the compositor in benchmark mode after `record` exits.
            // The report it stops with still names the system for the label.
            match session.command("benchmark", serde_json::json!({ "action": "stop" })) {
                Ok(report) if report.is_object() || report.is_string() => {
                    stopped_report = Some(report);
                }
                Ok(_) => {}
                Err(error) => {
                    eprintln!(
                        "perf record: WARNING: could not stop the overdue benchmark: {error}"
                    );
                }
            }
            break None;
        }
    };
    Ok(BenchmarkWindow {
        report,
        stopped_report,
        samples,
        minutes: window_start.elapsed().as_secs_f64() / 60.0,
    })
}

/// Write `baseline` where the options say and print its summary.
fn write_baseline(options: &RecordOptions, baseline: &PerfBaselineV1) -> Result<(), String> {
    let out = options.out.clone().unwrap_or_else(|| {
        PathBuf::from("perf/baselines").join(format!("{}.json", baseline.label.slug()))
    });
    let mut encoded = serde_json::to_string_pretty(baseline).map_err(|error| error.to_string())?;
    encoded.push('\n');
    write_report_atomic(&out, |file| file.write_all(encoded.as_bytes()))
        .map_err(|error| error.to_string())?;

    println!("perf baseline written to {}", out.display());
    let incomplete = baseline.label.incomplete_fields();
    if incomplete.is_empty() {
        println!("label complete: {}", baseline.label.slug());
    } else {
        println!(
            "WARNING: label incomplete ({}); comparisons against this file will be refused",
            incomplete.join(", ")
        );
    }
    for (name, result) in &baseline.scenarios {
        match result.status {
            perf_contract::ScenarioStatus::Recorded => {
                println!("  {name}: recorded ({} metrics)", result.metrics.len());
            }
            perf_contract::ScenarioStatus::Skipped => {
                println!(
                    "  {name}: skipped — {}",
                    result.reason.as_deref().unwrap_or("no reason")
                );
            }
        }
    }
    Ok(())
}

/// Publish only a complete, synced report. A failed write must leave the last
/// baseline usable for comparisons, and a substituted FIFO must not block.
fn write_report_atomic(
    path: &Path,
    write: impl FnOnce(&mut std::fs::File) -> io::Result<()>,
) -> io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    // Keep --out symlink semantics: replace the target atomically, not the
    // user's link. canonicalize also rejects cycles and dangling links.
    if path.is_symlink() {
        return write_report_atomic(&std::fs::canonicalize(path)?, write);
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let permissions = match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => Some(metadata.permissions()),
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "baseline destination is not a regular file",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    for _ in 0..128 {
        let temporary = parent.join(format!(
            ".jwm-perf-{}-{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };
        let published = (|| {
            if let Some(permissions) = permissions {
                file.set_permissions(permissions)?;
            }
            write(&mut file)?;
            file.sync_all()?;
            std::fs::rename(&temporary, path)
        })();
        if published.is_err() {
            let _ = std::fs::remove_file(&temporary);
            return published;
        }
        // Rename released the temporary name; do not remove it if a later
        // directory-sync error occurs after another writer reused the name.
        return std::fs::File::open(parent)?.sync_all();
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "baseline temporary namespace is exhausted",
    ))
}

/// Read-only process profiling without starting a compositor benchmark. An
/// explicit extra PID is observed, never inferred from a service's active flag.
pub fn run_idle(seconds: u32, additional: &[u32]) -> io::Result<()> {
    if !(1..=3600).contains(&seconds) || additional.len() > 16 || additional.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "idle duration must be1..3600seconds and at most16positive component PIDs",
        ));
    }
    let result = (|| -> Result<Value, String> {
        let status = ipc_query("get_status")?;
        let compositor = compositor_pid(&status)?;
        let mut pids = vec![compositor];
        pids.extend_from_slice(additional);
        pids.sort_unstable();
        pids.dedup();
        let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        if ticks <= 0 {
            return Err("SC_CLK_TCK unavailable".into());
        }
        let first = pids
            .iter()
            .map(|pid| sample_proc(*pid))
            .collect::<Result<Vec<_>, _>>()?;
        let started = Instant::now();
        std::thread::sleep(Duration::from_secs(u64::from(seconds)));
        let second = pids
            .iter()
            .map(|pid| sample_proc(*pid))
            .collect::<Result<Vec<_>, _>>()?;
        let elapsed = started.elapsed().as_secs_f64();
        let after = ipc_query("get_status")?;
        if compositor_pid(&after)? != compositor
            || status.get("wm_instance_id") != after.get("wm_instance_id")
        {
            return Err("compositor session changed during idle sampling".into());
        }
        let mut processes = Vec::new();
        let mut cpu = 0.0;
        let mut rss = 0.0;
        let mut switches = 0.0;
        for ((pid, first), second) in pids.iter().zip(&first).zip(&second) {
            let mut metrics = idle_metrics(first, second, ticks as f64, elapsed)?;
            let context_switches = metrics.remove("wakeups_per_s").unwrap_or(0.0);
            metrics.insert(
                "main_thread_voluntary_context_switches_per_s".into(),
                context_switches,
            );
            cpu += metrics["cpu_percent_avg"];
            rss += metrics["rss_mb"];
            switches += context_switches;
            processes.push(serde_json::json!({"pid":pid,"start_ticks":first.start_time,
                "role":if *pid==compositor {"compositor"} else {"explicit_additional_component"},
                "metrics":metrics}));
        }
        Ok(serde_json::json!({"format":1,"status":"recorded",
            "measurement_kind":"process_cpu_rss_and_main_thread_voluntary_context_switch_proxy",
            "source":"linux_procfs","clock_domain":"monotonic_elapsed_and_SC_CLK_TCK",
            "requested_seconds":seconds,"sample_seconds":elapsed,
            "scope":"only listed observed PIDs; RSS is additive, not PSS; context switches are not kernel wakeups",
            "recorded_at":chrono::Utc::now().to_rfc3339(),"processes":processes,
            "backend":status.get("backend"),"jwm_version":status.get("version"),
            "wm_instance_id":status.get("wm_instance_id"),"cpu":cpu_model(),"kernel":kernel_release(),
            "totals":{"cpu_percent_avg":cpu,"rss_mb":rss,"main_thread_voluntary_context_switches_per_s":switches}}))
    })();
    let report = result.map_err(io::Error::other)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&report).map_err(io::Error::other)?
    );
    Ok(())
}

fn record_idle(pid: u32, seconds: u32) -> Result<BTreeMap<String, f64>, String> {
    let clk_tck = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    let clk_tck = if clk_tck > 0 { clk_tck as f64 } else { 100.0 };
    let first = sample_proc(pid)?;
    let started = Instant::now();
    std::thread::sleep(Duration::from_secs(u64::from(seconds)));
    let second = sample_proc(pid)?;
    let elapsed = started.elapsed().as_secs_f64();

    idle_metrics(&first, &second, clk_tck, elapsed)
}

fn idle_metrics(
    first: &ProcSample,
    second: &ProcSample,
    clk_tck: f64,
    elapsed: f64,
) -> Result<BTreeMap<String, f64>, String> {
    if !elapsed.is_finite() || elapsed <= 0.0 || !clk_tck.is_finite() || clk_tck <= 0.0 {
        return Err("invalid idle sampling interval or clock frequency".into());
    }
    if first.start_time != second.start_time {
        return Err("compositor process changed during idle sampling".into());
    }
    let cpu_ticks = second
        .cpu_ticks
        .checked_sub(first.cpu_ticks)
        .ok_or("idle CPU counter decreased during sampling")?;
    let wakeups = second
        .voluntary_switches
        .checked_sub(first.voluntary_switches)
        .ok_or("idle context-switch counter decreased during sampling")?;
    let mut metrics = BTreeMap::new();
    metrics.insert(
        "cpu_percent_avg".into(),
        cpu_ticks as f64 / clk_tck / elapsed * 100.0,
    );
    metrics.insert("wakeups_per_s".into(), wakeups as f64 / elapsed);
    metrics.insert("rss_mb".into(), second.rss_kb as f64 / 1024.0);
    metrics.insert("sample_seconds".into(), elapsed);
    Ok(metrics)
}

// ---------------------------------------------------------------------------
// compare / budgets
// ---------------------------------------------------------------------------

fn load_baseline(path: &Path) -> Result<PerfBaselineV1, String> {
    let content = read_regular_file(path, MAX_BASELINE_BYTES)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    serde_json::from_slice(&content).map_err(|error| format!("{}: {error}", path.display()))
}

pub fn run_compare(baseline: &Path, candidate: &Path, json: bool) -> io::Result<()> {
    let result = (|| -> Result<perf_contract::CompareReport, String> {
        let baseline = load_baseline(baseline)?;
        let candidate = load_baseline(candidate)?;
        let report = perf_contract::compare(&baseline, &candidate, &default_budgets())?;
        // The contract reports whether any evaluated budget was violated. The
        // CLI gate also needs at least one evaluated budget to claim success.
        if report
            .verdicts
            .iter()
            .all(|verdict| verdict.outcome == VerdictOutcome::NotComparable)
        {
            return Err("no budgeted metrics could be evaluated".into());
        }
        Ok(report)
    })();

    match result {
        Err(refusal) => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({"comparable": false, "refusal": refusal})
                );
            } else {
                eprintln!("comparison refused: {refusal}");
            }
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "comparison refused",
            ))
        }
        Ok(report) => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({"comparable": true, "report": report})
                );
            } else {
                for verdict in &report.verdicts {
                    let tag = match verdict.outcome {
                        VerdictOutcome::Pass => "PASS",
                        VerdictOutcome::Violation => "FAIL",
                        VerdictOutcome::NotComparable => "n/a ",
                    };
                    println!(
                        "[{tag}] {}/{}: {}",
                        verdict.scenario, verdict.metric, verdict.detail
                    );
                }
                println!(
                    "verdict: {}",
                    if report.passed {
                        "within budgets"
                    } else {
                        "REGRESSION beyond budgets"
                    }
                );
            }
            if report.passed {
                Ok(())
            } else {
                Err(io::Error::other("regression beyond budgets"))
            }
        }
    }
}

pub fn run_budgets(json: bool) -> io::Result<()> {
    let budgets = default_budgets();
    if json {
        println!(
            "{}",
            serde_json::json!({
                "schema_version": perf_contract::SCHEMA_VERSION,
                "scenarios": perf_contract::SCENARIOS,
                "budgets": budgets,
            })
        );
    } else {
        println!("performance contract v{}", perf_contract::SCHEMA_VERSION);
        for rule in budgets {
            let bound = match rule.direction {
                perf_contract::Direction::LowerIsBetter => {
                    format!("<= baseline x {:.2}", rule.ratio)
                }
                perf_contract::Direction::HigherIsBetter => {
                    format!(">= baseline x {:.2}", rule.ratio)
                }
                perf_contract::Direction::Exact => "must equal the baseline".to_string(),
            };
            let absolute = rule
                .absolute
                .map(|value| format!(" (absolute rail {value:.1})"))
                .unwrap_or_default();
            let optional = if rule.fail_closed {
                ""
            } else {
                " (n/a when only the candidate lacks it)"
            };
            println!(
                "  {}/{}: {bound}{absolute}{optional}",
                rule.scenario, rule.metric
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::perf_contract::ScenarioStatus;
    use serde_json::json;

    #[test]
    fn only_a_complete_labeled_current_run_can_supply_input_latency() {
        let mut report = json!({
            "frame_time": {"count": 5},
            "input_latency": {"count": 3, "p50_ms": 0.0, "p95_ms": 2.5, "p99_ms": 3.5}
        });
        assert_eq!(
            input_scenario(&report, "x11rb").status,
            ScenarioStatus::Skipped
        );
        report["input_latency"]["measurement_kind"] = json!(X11_POINTER_TO_SWAP_RETURN);
        let sample = input_scenario(&report, "xcb");
        assert_eq!(sample.status, ScenarioStatus::Recorded);
        assert_eq!(sample.metrics["input_latency_samples"], 3.0);
        assert_eq!(sample.metrics["input_latency_p50_ms"], 0.0);
        assert_eq!(sample.metrics["input_latency_p95_ms"], 2.5);
        for (field, invalid) in [
            ("count", json!(0)),
            ("count", json!(1.5)),
            ("count", json!(6)),
            ("p50_ms", json!(-10)),
            ("p95_ms", Value::Null),
            ("p99_ms", json!(1.0)),
            ("measurement_kind", json!("cpu_heuristic")),
        ] {
            let mut other = report.clone();
            other["input_latency"][field] = invalid;
            assert_eq!(
                input_scenario(&other, "x11rb").status,
                ScenarioStatus::Skipped
            );
        }
        assert_eq!(
            input_scenario(&report, "wayland-udev").status,
            ScenarioStatus::Skipped
        );
        report["input_latency"]["measurement_kind"] = json!(WAYLAND_POINTER_TO_RENDER_END);
        assert_eq!(
            input_scenario(&report, "wayland-udev").status,
            ScenarioStatus::Recorded
        );
        for backend in ["wayland-winit", "wayland-x11", "xcb", "x11rb"] {
            assert_eq!(
                input_scenario(&report, backend).status,
                ScenarioStatus::Skipped
            );
        }
    }

    #[test]
    fn timing_series_require_the_right_backend_boundary_and_exact_frame_window() {
        use FrameTiming::{Cadence, Swap};
        let mut report = json!({
            "frame_time": {"count": 11},
            "cadence": {
                "count": 10, "measurement_kind": "x11_swap_return",
                "avg_ms": 4.0, "p50_ms": 3.9, "p95_ms": 4.1, "p99_ms": 4.2, "fps_avg": 250.0
            },
            "swap_duration": {
                "count": 11, "measurement_kind": "x11_swap_call",
                "avg_ms": 0.2, "p50_ms": 0.0, "p95_ms": 1.0, "p99_ms": 1.0
            }
        });
        for backend in ["x11rb", "xcb"] {
            let cadence = Cadence.scenario(&report, backend, 11);
            assert_eq!(cadence.metrics["cadence_hz"], 250.0);
            assert_eq!(cadence.metrics["interval_samples"], 10.0);
            assert_eq!(cadence.metrics["interval_p99_ms"], 4.2);
            assert_eq!(
                Swap.scenario(&report, backend, 11).metrics["swap_samples"],
                11.0
            );
            for kind in [Cadence, Swap] {
                for frames in [0, 1, 10, 12] {
                    assert_eq!(
                        kind.scenario(&report, backend, frames).status,
                        ScenarioStatus::Skipped
                    );
                }
            }
        }
        for (field, invalid) in [
            ("count", json!(11)),
            ("avg_ms", json!(0.0)),
            ("p95_ms", json!(3.0)),
            ("fps_avg", json!(500.0)),
            ("measurement_kind", json!("x11_swap_call")),
        ] {
            let mut other = report.clone();
            other["cadence"][field] = invalid;
            assert_eq!(
                Cadence.scenario(&other, "xcb", 11).status,
                ScenarioStatus::Skipped
            );
        }
        for kind in [Cadence, Swap] {
            assert_eq!(
                kind.scenario(&report, "wayland-udev", 11).status,
                ScenarioStatus::Skipped
            );
        }
        report["cadence"]["measurement_kind"] = json!("wayland_render_start");
        assert_eq!(
            Cadence.scenario(&report, "wayland-udev", 11).status,
            ScenarioStatus::Recorded
        );
    }

    fn socket_response(bytes: Vec<u8>) -> Result<Value, String> {
        let (client, mut server) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || {
            let mut request = [0; 1024];
            let _ = server.read(&mut request);
            let _ = server.write_all(&bytes);
        });
        let result = ipc_exchange(client, &json!({"query": "status"}), Duration::from_secs(1));
        worker.join().unwrap();
        result
    }

    #[test]
    fn ipc_response_requires_complete_valid_envelope() {
        for bytes in [
            b"".as_slice(),
            b"\n",
            b"null\n",
            b"{}\n",
            b"{\"success\":1}\n",
            b"{\"success\":true}",
            b"invalid\n",
        ] {
            assert!(socket_response(bytes.to_vec()).is_err(), "{bytes:?}");
        }
        assert_eq!(
            socket_response(b"{\"success\":true,\"data\":7}\n".to_vec()).unwrap()["data"],
            7
        );
        assert_eq!(
            socket_response(b"{\"success\":false,\"error\":\"failed\"}\n".to_vec()).unwrap()["success"],
            false
        );
    }

    #[test]
    fn ipc_response_cap_accepts_boundary_and_rejects_overflow() {
        let mut frame = b"{\"success\":true}".to_vec();
        frame.resize(IPC_RESPONSE_LIMIT - 1, b' ');
        frame.push(b'\n');
        assert!(socket_response(frame).is_ok());
        assert!(
            socket_response(vec![b' '; IPC_RESPONSE_LIMIT + 1])
                .unwrap_err()
                .contains("4 MiB")
        );
    }

    #[test]
    fn ipc_absolute_deadline_stops_slow_drip() {
        let (client, mut server) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || {
            let mut request = [0; 1024];
            let _ = server.read(&mut request);
            for _ in 0..30 {
                if server.write_all(b" ").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let start = Instant::now();
        let error = ipc_exchange(client, &json!({}), Duration::from_millis(40)).unwrap_err();
        // EOF after the sender finishes would also be an error with an
        // incorrectly reset per-read timeout. Require the I/O deadline to
        // stop this exchange while the peer still has an unfinished frame.
        assert!(
            error.contains("deadline") || error.contains("IPC response read"),
            "expected a deadline failure instead of waiting for peer EOF: {error}"
        );
        assert!(start.elapsed() < Duration::from_secs(1));
        worker.join().unwrap();
    }

    #[test]
    fn ipc_deadline_bounds_blocked_request_write() {
        let (client, server) = UnixStream::pair().unwrap();
        let request = json!({"args": "x".repeat(4 * 1024 * 1024)});
        let start = Instant::now();
        let error = ipc_exchange(client, &request, Duration::from_millis(40)).unwrap_err();
        assert!(
            error.contains("write") || error.contains("deadline"),
            "{error}"
        );
        assert!(start.elapsed() < Duration::from_secs(1));
        drop(server);
    }

    #[test]
    fn proc_sampling_reads_enforce_actual_byte_limit_and_utf8() {
        assert_eq!(
            read_proc_sample(&b"VmRSS: 42 kB\n"[..]).unwrap(),
            "VmRSS: 42 kB\n"
        );
        assert_eq!(
            read_proc_sample(io::repeat(b'a').take(PROC_SAMPLE_LIMIT as u64))
                .unwrap()
                .len(),
            PROC_SAMPLE_LIMIT
        );
        let mut endless = io::repeat(b'a');
        assert_eq!(
            read_proc_sample(&mut endless).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            read_proc_sample(&[0xff][..]).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let directory = InputDir::new();
        let path = directory.path("stat");
        std::fs::write(&path, vec![b' '; PROC_SAMPLE_LIMIT + 1]).unwrap();
        assert!(read_proc_sample_path(&path).is_err());
    }

    struct InputDir(PathBuf);

    impl InputDir {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "jwm-perf-input-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for InputDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn baseline_publication_preserves_previous_report_on_write_failure() {
        use std::os::unix::fs::PermissionsExt;
        let dir = InputDir::new();
        let path = dir.path("baseline.json");
        std::fs::write(&path, b"previous complete baseline\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        let error = write_report_atomic(&path, |file| {
            file.write_all(b"partial replacement")?;
            Err(io::Error::other("simulated full disk"))
        })
        .unwrap_err();
        assert!(error.to_string().contains("full disk"));
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"previous complete baseline\n"
        );
        assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 1);
        write_report_atomic(&path, |file| file.write_all(b"new complete baseline\n")).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new complete baseline\n");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );
        assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 1);
    }

    #[test]
    fn baseline_publication_keeps_links_and_rejects_special_files() {
        let dir = InputDir::new();
        let target = dir.path("user-file");
        let link = dir.path("baseline-link.json");
        std::fs::write(&target, b"user data").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        write_report_atomic(&link, |file| file.write_all(b"new baseline")).unwrap();
        assert!(link.is_symlink());
        assert_eq!(std::fs::read(&target).unwrap(), b"new baseline");
        let fifo = dir.path("baseline-fifo.json");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRUSR).unwrap();
        assert_eq!(
            write_report_atomic(&fifo, |_| panic!("must not open a FIFO"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            write_report_atomic(&dir.0, |_| panic!("must not overwrite a directory"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 3);
    }

    #[test]
    fn failed_config_reads_do_not_claim_the_default_fingerprint() {
        let dir = InputDir::new();
        let empty = dir.path("empty");
        std::fs::write(&empty, []).unwrap();
        assert_eq!(config_fingerprint_path(&empty), "cbf29ce484222325");
        assert_eq!(
            config_fingerprint_path(&dir.path("missing")),
            config_fingerprint_path(&empty)
        );
        assert_eq!(config_fingerprint_path(&dir.0), "unknown");
        let config = dir.path("config");
        std::fs::write(&config, b"[behavior]\ncompositor_api = 'egl'\n").unwrap();
        assert_ne!(
            config_fingerprint_path(&config),
            config_fingerprint_path(&empty)
        );
        let link = dir.path("link");
        std::os::unix::fs::symlink(&config, &link).unwrap();
        assert_eq!(
            config_fingerprint_path(&link),
            config_fingerprint_path(&config)
        );
        let mut session = FakeSession::new(status(false), no_compositor_metrics());
        let mut baseline = record_baseline(&mut session, &options(false)).unwrap();
        baseline.label.config_fingerprint = config_fingerprint_path(&dir.0);
        let error = perf_contract::compare(&baseline, &baseline, &default_budgets()).unwrap_err();
        assert!(error.contains("config_fingerprint"), "{error}");
    }

    #[test]
    fn config_labels_reject_oversized_files_and_fifos() {
        let dir = InputDir::new();
        let config = dir.path("config");
        std::fs::write(&config, b"[behavior]\ncompositor_api = 'glx'\n").unwrap();
        assert_eq!(
            renderer_api_from_config_path(&config).as_deref(),
            Some("glx/opengl")
        );
        std::fs::OpenOptions::new()
            .write(true)
            .open(&config)
            .unwrap()
            .set_len(MAX_CONFIG_BYTES + 1)
            .unwrap();
        assert_eq!(renderer_api_from_config_path(&config), None);
        assert_eq!(config_fingerprint_path(&config), "unknown");
        let fifo = dir.path("fifo");
        nix::unistd::mkfifo(
            &fifo,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .unwrap();
        // No writer is connected: blocking open would hang this regression.
        assert_eq!(renderer_api_from_config_path(&fifo), None);
        assert_eq!(config_fingerprint_path(&fifo), "unknown");
    }

    #[test]
    fn baseline_loading_bounds_inputs_and_reports_corruption() {
        let dir = InputDir::new();
        let path = dir.path("baseline");
        let mut session = FakeSession::new(status(false), no_compositor_metrics());
        let baseline = record_baseline(&mut session, &options(false)).unwrap();
        std::fs::write(&path, serde_json::to_vec(&baseline).unwrap()).unwrap();
        assert_eq!(load_baseline(&path).unwrap(), baseline);
        std::fs::write(&path, b"{corrupt").unwrap();
        assert!(load_baseline(&path).unwrap_err().contains("baseline"));
        std::fs::write(&path, [0xff]).unwrap();
        assert!(load_baseline(&path).is_err());
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(MAX_BASELINE_BYTES + 1)
            .unwrap();
        assert!(load_baseline(&path).unwrap_err().contains("byte limit"));
        assert!(load_baseline(&dir.0).unwrap_err().contains("regular file"));
        let fifo = dir.path("fifo");
        nix::unistd::mkfifo(
            &fifo,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .unwrap();
        assert!(load_baseline(&fifo).unwrap_err().contains("regular file"));
    }

    #[test]
    fn compare_file_entry_rejects_negative_recorded_metrics() {
        let directory = InputDir::new();
        let baseline_path = directory.path("baseline.json");
        let candidate_path = directory.path("candidate.json");
        let baseline = PerfBaselineV1 {
            schema_version: perf_contract::SCHEMA_VERSION,
            recorded_at: "2026-09-30T00:00:00Z".into(),
            jwm_version: "0.2.0".into(),
            label: SystemLabel {
                cpu: "test-cpu".into(),
                gpu: "test-gpu".into(),
                driver: "test-driver".into(),
                kernel: "test-kernel".into(),
                backend: "xcb".into(),
                renderer_api: "glx/opengl".into(),
                resolution: "1920x1080".into(),
                config_fingerprint: "test-config".into(),
            },
            scenarios: BTreeMap::from([(
                "idle".into(),
                ScenarioResult::recorded(BTreeMap::from([("cpu_percent_avg".into(), 1.0)])),
            )]),
        };
        assert!(
            perf_contract::compare(&baseline, &baseline, &default_budgets())
                .unwrap()
                .passed
        );
        let mut candidate = baseline.clone();
        candidate
            .scenarios
            .get_mut("idle")
            .unwrap()
            .metrics
            .insert("cpu_percent_avg".into(), -1.0);
        std::fs::write(&baseline_path, serde_json::to_vec(&baseline).unwrap()).unwrap();
        std::fs::write(&candidate_path, serde_json::to_vec(&candidate).unwrap()).unwrap();

        let error = run_compare(&baseline_path, &candidate_path, true).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        // The CLI prints the detailed refusal as JSON and exposes a stable
        // generic I/O error to its caller.
        assert_eq!(error.to_string(), "comparison refused");
    }

    const COMPOSITOR_SCENARIOS: &[&str] = &[
        "steady_frame",
        "frame_cadence",
        "swap_duration",
        "damage_redraw",
        "input_latency",
        "allocation_steady",
        "direct_scanout",
    ];

    /// What `get_metrics` answers when no compositor is running.
    fn no_compositor_metrics() -> Value {
        json!({ "window_count": 3, "monitor_count": 1, "tag_count": 9 })
    }

    /// Scripted WaterLily state behind `get_waterlily_status`.
    #[derive(Clone, Copy, Debug)]
    struct FakeWaterlily {
        enabled: bool,
        worker_connected: bool,
        /// `toggle_waterlily` is acknowledged but changes nothing.
        toggle_ignored: bool,
    }

    /// Scripted session: answers queries from a table, logs every command,
    /// and lets the benchmark deadline pass after a fixed number of polls.
    struct FakeSession {
        queries: BTreeMap<&'static str, Result<Value, String>>,
        /// `None` models a backend without WaterLily the way the real
        /// session answers it: `get_waterlily_status` fails while
        /// `toggle_waterlily` still reports success.
        waterlily: Option<FakeWaterlily>,
        refuse_benchmark_start: Option<String>,
        /// What `benchmark stop` answers with.
        stop_report: Value,
        polls_before_deadline: u32,
        commands: Vec<String>,
    }

    impl FakeSession {
        fn new(status: Value, metrics: Value) -> Self {
            let mut queries = BTreeMap::new();
            queries.insert("get_status", Ok(status));
            queries.insert("get_metrics", Ok(metrics));
            queries.insert("get_monitors", Ok(json!([{ "id": 0 }])));
            queries.insert(
                "benchmark_report",
                Err("benchmark not complete or not running".to_string()),
            );
            Self {
                queries,
                waterlily: Some(FakeWaterlily {
                    enabled: false,
                    worker_connected: true,
                    toggle_ignored: false,
                }),
                refuse_benchmark_start: None,
                stop_report: Value::Null,
                polls_before_deadline: 0,
                commands: Vec::new(),
            }
        }

        fn waterlily_enabled(&self) -> bool {
            self.waterlily.is_some_and(|waterlily| waterlily.enabled)
        }
    }

    impl RecordSession for FakeSession {
        fn query(&mut self, name: &str) -> Result<Value, String> {
            if name == "get_waterlily_status" {
                return self
                    .waterlily
                    .map(|waterlily| {
                        json!({
                            "enabled": waterlily.enabled,
                            "active": waterlily.enabled && waterlily.worker_connected,
                            "worker_connected": waterlily.worker_connected,
                        })
                    })
                    .ok_or_else(|| "compositor not active".to_string());
            }
            self.queries
                .get(name)
                .cloned()
                .unwrap_or_else(|| Err(format!("unknown query: {name}")))
        }

        fn command(&mut self, name: &str, args: Value) -> Result<Value, String> {
            let action = args.get("action").and_then(Value::as_str);
            self.commands.push(match action {
                Some(action) => format!("{name} {action}"),
                None => name.to_string(),
            });
            match (name, action) {
                ("toggle_waterlily", _) => {
                    if let Some(waterlily) = self.waterlily.as_mut()
                        && !waterlily.toggle_ignored
                    {
                        waterlily.enabled = !waterlily.enabled;
                    }
                    Ok(Value::Null)
                }
                ("benchmark", Some("start")) => self
                    .refuse_benchmark_start
                    .clone()
                    .map_or(Ok(Value::Null), Err),
                ("benchmark", Some("stop")) => Ok(self.stop_report.clone()),
                _ => Ok(Value::Null),
            }
        }

        fn sample_idle(
            &mut self,
            _pid: u32,
            _seconds: u32,
        ) -> Result<BTreeMap<String, f64>, String> {
            Err("idle sampling is not scripted".to_string())
        }

        fn wait_poll(&mut self, _deadline: Instant) -> bool {
            let in_time = self.polls_before_deadline > 0;
            self.polls_before_deadline = self.polls_before_deadline.saturating_sub(1);
            in_time
        }
    }

    fn options(waterlily_workload: bool) -> RecordOptions {
        RecordOptions {
            out: None,
            frames: 120,
            warmup: 10,
            idle_seconds: 2,
            waterlily_workload,
        }
    }

    /// A status whose backend name matches no configuration, so the label
    /// never reads the developer's real config file.
    fn status(compositor_active: bool) -> Value {
        json!({
            "backend": "fake",
            "version": "0.0.0-test",
            "pid": 1,
            "compositor_active": compositor_active,
        })
    }

    #[test]
    fn allocation_rate_excludes_allocations_from_the_idle_phase() {
        struct Session {
            inner: FakeSession,
            idle_allocations: u64,
            allocations: u64,
            frames: u64,
        }
        impl RecordSession for Session {
            fn query(&mut self, name: &str) -> Result<Value, String> {
                let mut value = self.inner.query(name)?;
                match name {
                    "get_status" => value["allocations"] = json!(self.allocations),
                    "get_metrics" => value["frame_count"] = json!(self.frames),
                    _ => {}
                }
                Ok(value)
            }
            fn command(&mut self, name: &str, args: Value) -> Result<Value, String> {
                if name == "benchmark" && args["action"] == "start" {
                    self.allocations += 3_000;
                    self.frames += 300;
                }
                self.inner.command(name, args)
            }
            fn sample_idle(
                &mut self,
                _pid: u32,
                _seconds: u32,
            ) -> Result<BTreeMap<String, f64>, String> {
                self.allocations += self.idle_allocations;
                Ok(BTreeMap::new())
            }
            fn wait_poll(&mut self, deadline: Instant) -> bool {
                self.inner.wait_poll(deadline)
            }
        }
        for idle_allocations in [0, 10_000, 1_000_000] {
            let mut session = Session {
                inner: FakeSession::new(
                    status(true),
                    json!({"frame_count": 100, "renderer_api": "egl/gles3"}),
                ),
                idle_allocations,
                allocations: 10_000,
                frames: 100,
            };
            let baseline = record_baseline(&mut session, &options(false)).unwrap();
            assert_eq!(
                baseline.scenarios["allocation_steady"].metrics["allocs_per_frame"], 10.0,
                "idle allocations {idle_allocations} must not enter the benchmark delta"
            );
        }
    }

    #[test]
    fn allocation_rate_rejects_counter_resets_and_identity_changes() {
        let before = json!({"pid": 10, "allocations": 1000});
        let frames = json!({"frame_count": 100});
        for (after, after_frames) in [
            (
                json!({"pid": 10, "allocations": 999}),
                json!({"frame_count": 200}),
            ),
            (
                json!({"pid": 10, "allocations": 1100}),
                json!({"frame_count": 99}),
            ),
            (
                json!({"pid": 11, "allocations": 1100}),
                json!({"frame_count": 200}),
            ),
            (json!({"allocations": 1100}), json!({"frame_count": 200})),
        ] {
            assert_eq!(
                allocation_scenario(&before, &frames, &after, &after_frames).status,
                ScenarioStatus::Skipped
            );
        }
    }

    fn assert_compositor_scenarios_skipped(baseline: &PerfBaselineV1, reason_part: &str) {
        for &name in COMPOSITOR_SCENARIOS {
            let result = &baseline.scenarios[name];
            assert_eq!(result.status, ScenarioStatus::Skipped, "{name}");
            let reason = result.reason.as_deref().unwrap_or_default();
            assert!(reason.contains(reason_part), "{name}: {reason}");
        }
    }

    #[test]
    fn compositor_metrics_ignore_the_no_compositor_fallback() {
        let compositor = json!({ "frame_count": 42, "renderer_api": "egl/gles3" });

        assert!(compositor_metrics(&status(false), Ok(compositor.clone())).is_err());
        assert!(compositor_metrics(&status(true), Ok(no_compositor_metrics())).is_err());
        assert!(compositor_metrics(&status(true), Err("socket closed".into())).is_err());
        assert_eq!(
            compositor_metrics(&status(true), Ok(compositor.clone())),
            Ok(compositor.clone())
        );
        // Sessions predating `compositor_active` are judged by the metrics.
        let legacy = json!({ "backend": "fake" });
        assert!(compositor_metrics(&legacy, Ok(no_compositor_metrics())).is_err());
        assert_eq!(
            compositor_metrics(&legacy, Ok(compositor.clone())),
            Ok(compositor)
        );
    }

    #[test]
    fn inactive_x11_backend_never_claims_the_configured_renderer() {
        for backend in ["x11rb", "xcb", "x11-xcb", "XCB"] {
            assert_eq!(
                renderer_api_fallback(backend, &status(false)).as_deref(),
                Some("inactive")
            );
        }
        assert_eq!(renderer_api_fallback("fake", &status(false)), None);
    }

    #[test]
    fn wayland_fallback_does_not_use_the_x11_compositor_setting() {
        for session in [status(false), status(true), json!({})] {
            for backend in ["wayland-winit", "wayland-x11", "winit", "windowed"] {
                assert_eq!(
                    renderer_api_fallback(backend, &session).as_deref(),
                    Some("egl/gles")
                );
            }
            assert_eq!(renderer_api_fallback("wayland-udev", &session), None);
        }
    }

    #[test]
    fn record_writes_skips_instead_of_failing_without_a_compositor() {
        let mut session = FakeSession::new(status(false), no_compositor_metrics());
        session.refuse_benchmark_start =
            Some("benchmark: compositor unavailable or benchmark could not be started".to_string());

        let baseline = record_baseline(&mut session, &options(false))
            .expect("a session without a compositor still yields a baseline");

        assert_compositor_scenarios_skipped(&baseline, "compositor inactive");
        assert!(session.commands.is_empty(), "{:?}", session.commands);
        assert_eq!(
            baseline.scenarios["multi_monitor"].status,
            ScenarioStatus::Recorded
        );
        assert_eq!(baseline.scenarios["idle"].status, ScenarioStatus::Skipped);
    }

    #[test]
    fn refused_benchmark_start_is_skipped_and_restores_waterlily() {
        let mut session = FakeSession::new(
            status(true),
            json!({
                "frame_count": 100,
                "renderer_api": "egl/gles3",
                "system": {
                    "gpu": "Mesa Intel Graphics",
                    "driver": "OpenGL ES 3.2 Mesa",
                    "resolution": "1280x800",
                }
            }),
        );
        session.refuse_benchmark_start = Some("benchmark already running".to_string());

        let baseline = record_baseline(&mut session, &options(true))
            .expect("a refused benchmark still yields a baseline");

        assert_compositor_scenarios_skipped(&baseline, "benchmark already running");
        assert_eq!(baseline.label.gpu, "Mesa Intel Graphics");
        assert_eq!(baseline.label.driver, "OpenGL ES 3.2 Mesa");
        assert_eq!(baseline.label.resolution, "1280x800");
        // Enabled, refused, turned back off; the other benchmark is not ours
        // to stop.
        assert_eq!(
            session.commands,
            ["toggle_waterlily", "benchmark start", "toggle_waterlily"]
        );
        assert!(!session.waterlily_enabled());
        assert_eq!(baseline.label.renderer_api, "egl/gles3");
    }

    #[test]
    fn partial_live_identity_never_borrows_an_unrelated_host_driver() {
        let mut session = FakeSession::new(
            status(true),
            json!({
                "frame_count": 1,
                "renderer_api": "glx/opengl",
                "system": {"gpu": " llvmpipe ", "driver": "  ", "resolution": "unknown"}
            }),
        );
        session.waterlily = None;
        let recorded = record_baseline(&mut session, &options(true)).unwrap();
        assert_eq!(recorded.label.gpu, "llvmpipe");
        assert_eq!(recorded.label.driver, "unknown");
        assert!(session.commands.is_empty());
        assert_eq!(renderer_identity(&json!({"gpu": 42, "driver": null})), None);
    }

    #[test]
    fn unavailable_waterlily_workload_skips_without_toggling_or_benchmarking() {
        // The real session acknowledges `toggle_waterlily` even without
        // WaterLily; only the status query tells, and it must decide.
        let mut session = FakeSession::new(status(true), json!({ "frame_count": 100 }));
        session.waterlily = None;

        let baseline = record_baseline(&mut session, &options(true))
            .expect("a missing workload still yields a baseline");

        assert_compositor_scenarios_skipped(
            &baseline,
            "waterlily workload unavailable: compositor not active",
        );
        assert!(session.commands.is_empty(), "{:?}", session.commands);
    }

    #[test]
    fn waterlily_workload_without_a_worker_skips_without_toggling() {
        let mut session = FakeSession::new(status(true), json!({ "frame_count": 100 }));
        session.waterlily = Some(FakeWaterlily {
            enabled: false,
            worker_connected: false,
            toggle_ignored: false,
        });

        let baseline = record_baseline(&mut session, &options(true))
            .expect("a missing worker still yields a baseline");

        assert_compositor_scenarios_skipped(&baseline, "no WaterLily worker is connected");
        assert!(session.commands.is_empty(), "{:?}", session.commands);
        assert!(!session.waterlily_enabled());
    }

    #[test]
    fn waterlily_toggle_that_does_not_take_effect_skips_the_window() {
        let mut session = FakeSession::new(status(true), json!({ "frame_count": 100 }));
        session.waterlily = Some(FakeWaterlily {
            enabled: false,
            worker_connected: true,
            toggle_ignored: true,
        });

        let baseline = record_baseline(&mut session, &options(true))
            .expect("an unconfirmed workload still yields a baseline");

        assert_compositor_scenarios_skipped(&baseline, "did not enable it");
        // Nothing changed, so there is nothing to switch back.
        assert_eq!(session.commands, ["toggle_waterlily"]);
    }

    #[test]
    fn running_waterlily_workload_is_used_and_left_running() {
        let mut session = FakeSession::new(status(true), json!({ "frame_count": 100 }));
        session.waterlily = Some(FakeWaterlily {
            enabled: true,
            worker_connected: true,
            toggle_ignored: false,
        });
        session.queries.insert(
            "benchmark_report",
            Ok(json!({ "frame_time": { "avg_ms": 6.9, "count": 120 } })),
        );

        let baseline = record_baseline(&mut session, &options(true))
            .expect("a completed benchmark yields a baseline");

        // A blind toggle pair would have measured with WaterLily off and
        // then switched the user's animation back on.
        assert_eq!(session.commands, ["benchmark start"]);
        assert!(session.waterlily_enabled());
        assert_eq!(
            baseline.scenarios["steady_frame"].status,
            ScenarioStatus::Recorded
        );
    }

    /// A benchmark report whose `system` block identifies the test GPU.
    fn report_with_system(frame_time: Value) -> Value {
        json!({
            "system": {
                "gpu": "Test GPU/PCIe",
                "driver": "4.6.0 Test 555.0",
                "resolution": "2560x1440",
            },
            "frame_time": frame_time,
        })
    }

    #[test]
    fn overdue_benchmark_is_stopped_and_waterlily_restored() {
        let mut session = FakeSession::new(status(true), json!({ "frame_count": 100 }));
        session.polls_before_deadline = 2;
        session.stop_report = report_with_system(json!({ "avg_ms": 40.0, "count": 3 }));

        let baseline = record_baseline(&mut session, &options(true))
            .expect("an overdue benchmark still yields a baseline");

        assert_eq!(
            session.commands,
            [
                "toggle_waterlily",
                "benchmark start",
                "benchmark stop",
                "toggle_waterlily"
            ]
        );
        assert!(!session.waterlily_enabled());
        let steady = &baseline.scenarios["steady_frame"];
        assert_eq!(steady.status, ScenarioStatus::Skipped);
        assert!(
            steady
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("did not complete")),
            "{steady:?}"
        );
        // The stopped run still names the system, not its partial numbers.
        assert_eq!(baseline.label.gpu, "Test GPU/PCIe");
        assert_eq!(baseline.label.driver, "4.6.0 Test 555.0");
        assert_eq!(baseline.label.resolution, "2560x1440");
        assert!(steady.metrics.is_empty());
    }

    #[test]
    fn overdue_candidate_fails_the_gate_against_a_completed_baseline() {
        let record = |session: &mut FakeSession| {
            let mut baseline = record_baseline(session, &options(false)).unwrap();
            // CPU, kernel and the config fingerprint come from this host and
            // its config file, identical for both runs; pin them so the
            // comparison does not depend on the machine running the test.
            baseline.label.cpu = "Test CPU".into();
            baseline.label.kernel = "6.17.0".into();
            baseline.label.config_fingerprint = "abcd1234".into();
            baseline
        };
        // Both the completed and stopped reports supersede the pre-start
        // snapshot, e.g. if the output changed in between.
        let metrics = json!({
            "frame_count": 100,
            "renderer_api": "glx/opengl",
            "system": {"gpu": "old", "driver": "old", "resolution": "1200x900"}
        });

        let mut session = FakeSession::new(status(true), metrics.clone());
        session.queries.insert(
            "benchmark_report",
            Ok(report_with_system(json!({
                "avg_ms": 6.9,
                "p50_ms": 6.8,
                "p95_ms": 8.1,
                "p99_ms": 9.0,
                "fps_avg": 60.0,
                "count": 120,
            }))),
        );
        let baseline = record(&mut session);
        assert_eq!(baseline.label.gpu, "Test GPU/PCIe");
        assert_eq!(baseline.label.driver, "4.6.0 Test 555.0");
        assert_eq!(baseline.label.resolution, "2560x1440");

        let mut session = FakeSession::new(status(true), metrics);
        session.polls_before_deadline = 1;
        session.stop_report = report_with_system(json!({ "avg_ms": 40.0, "count": 3 }));
        let candidate = record(&mut session);

        assert!(candidate.label.differing_fields(&baseline.label).is_empty());
        let report = perf_contract::compare(&baseline, &candidate, &default_budgets())
            .expect("an overdue candidate keeps the baseline's label");
        assert!(!report.passed);
        let lost = report
            .verdicts
            .iter()
            .find(|verdict| verdict.metric == "frame_time_p95_ms")
            .unwrap();
        assert_eq!(lost.outcome, VerdictOutcome::Violation);
        assert!(lost.detail.contains("did not complete"), "{lost:?}");
    }

    #[test]
    fn reportless_runs_take_the_resolution_from_the_monitor_extent() {
        let mut session = FakeSession::new(status(false), no_compositor_metrics());
        session.queries.insert(
            "get_monitors",
            Ok(json!([
                { "num": 0, "x": 0, "y": 0, "w": 1920, "h": 1080 },
                { "num": 1, "x": 1920, "y": 0, "w": 2560, "h": 1440 },
            ])),
        );

        let baseline = record_baseline(&mut session, &options(false))
            .expect("a session without a compositor still yields a baseline");

        assert_eq!(baseline.label.resolution, "4480x1440");
    }

    #[test]
    fn monitor_extent_is_independent_of_coordinate_origin() {
        for (x, y) in [(-1920, -1080), (500, 700), (0, 0)] {
            let monitors = [
                json!({ "x": x, "y": y, "w": 1920, "h": 1080 }),
                json!({ "x": x + 1920, "y": y + 360, "w": 2560, "h": 1440 }),
            ];
            assert_eq!(screen_extent(&monitors).as_deref(), Some("4480x1800"));
        }
        for monitor in [
            json!({ "x": 0, "y": 0, "w": -1, "h": 1080 }),
            json!({ "x": i64::MAX, "y": 0, "w": 1, "h": 1080 }),
        ] {
            assert_eq!(screen_extent(&[monitor]), None);
        }
        assert_eq!(
            screen_extent(&[
                json!({ "x": i64::MIN, "y": 0, "w": 1, "h": 1 }),
                json!({ "x": 0, "y": 0, "w": 1, "h": 1 }),
            ]),
            None
        );
    }

    #[test]
    fn host_labels_allow_regular_symlinks_and_reject_invalid_inputs() {
        let dir = InputDir::new();
        let label = dir.path("label");
        std::fs::write(&label, "  Host CPU\n").unwrap();
        let link = dir.path("link");
        std::os::unix::fs::symlink(&label, &link).unwrap();
        assert_eq!(
            nonempty_label(&read_host_label(&link).unwrap()).as_deref(),
            Some("Host CPU")
        );
        assert_eq!(nonempty_label(" \n\t"), None);
        assert!(read_host_label(&dir.0).is_err());
        let fifo = dir.path("fifo");
        nix::unistd::mkfifo(
            &fifo,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .unwrap();
        assert!(read_host_label(&fifo).is_err());
        std::fs::OpenOptions::new()
            .write(true)
            .open(&label)
            .unwrap()
            .set_len(MAX_HOST_LABEL_BYTES + 1)
            .unwrap();
        assert!(read_host_label(&link).is_err());
        std::fs::write(&label, [0xff]).unwrap();
        assert!(read_host_label(&label).is_err());
    }

    #[test]
    fn idle_metrics_reject_counter_resets_instead_of_recording_zero() {
        let first = ProcSample {
            start_time: 42,
            cpu_ticks: 100,
            voluntary_switches: 50,
            rss_kb: 1024,
        };
        let mut second = ProcSample {
            start_time: 42,
            cpu_ticks: 120,
            voluntary_switches: 54,
            rss_kb: 2048,
        };
        let metrics = idle_metrics(&first, &second, 100.0, 2.0).unwrap();
        assert_eq!(metrics["cpu_percent_avg"], 10.0);
        assert_eq!(metrics["wakeups_per_s"], 2.0);
        assert_eq!(metrics["rss_mb"], 2.0);
        second.cpu_ticks = 99;
        assert!(
            idle_metrics(&first, &second, 100.0, 2.0)
                .unwrap_err()
                .contains("CPU counter")
        );
        second.cpu_ticks = 120;
        second.voluntary_switches = 49;
        assert!(
            idle_metrics(&first, &second, 100.0, 2.0)
                .unwrap_err()
                .contains("context-switch")
        );
        for elapsed in [0.0, f64::NAN, f64::INFINITY] {
            assert!(idle_metrics(&first, &first, 100.0, elapsed).is_err());
        }
        second.cpu_ticks = 120;
        second.voluntary_switches = 54;
        second.start_time += 1;
        assert!(
            idle_metrics(&first, &second, 100.0, 2.0)
                .unwrap_err()
                .contains("process changed")
        );
    }

    #[test]
    fn proc_sample_parses_identity_after_a_parenthesized_process_name() {
        let stat = "123 (jwm (test)) S 1 2 3 4 5 6 7 8 9 10 12 13 14 15 16 17 18 19 456";
        let sample =
            parse_proc_sample(stat, "VmRSS:\t1024 kB\nvoluntary_ctxt_switches:\t50\n").unwrap();
        assert_eq!(sample.start_time, 456);
        assert_eq!(sample.cpu_ticks, 25);
        assert_eq!(sample.voluntary_switches, 50);
        assert_eq!(sample.rss_kb, 1024);
        assert!(parse_proc_sample("123 (jwm) S", "").is_err());
        assert!(parse_proc_sample(&stat.replacen(") S ", ") Z ", 1), "").is_err());
        assert!(sample_proc(std::process::id()).is_ok());
    }

    #[test]
    fn screen_extent_spans_every_monitor_and_needs_their_geometry() {
        let monitors = [
            json!({ "x": 0, "y": 360, "w": 1920, "h": 1080 }),
            json!({ "x": 1920, "y": 0, "w": 2560, "h": 1440 }),
        ];
        assert_eq!(screen_extent(&monitors).as_deref(), Some("4480x1440"));
        assert_eq!(screen_extent(&[]), None);
        assert_eq!(screen_extent(&[json!({ "id": 0 })]), None);
    }

    #[test]
    fn completed_benchmark_is_recorded_without_a_stop() {
        let mut session = FakeSession::new(status(true), json!({ "frame_count": 100 }));
        session.queries.insert(
            "benchmark_report",
            Ok(json!({
                "frame_time": { "avg_ms": 6.9, "p95_ms": 8.1, "count": 120 },
            })),
        );

        let baseline = record_baseline(&mut session, &options(true))
            .expect("a completed benchmark yields a baseline");

        assert_eq!(
            session.commands,
            ["toggle_waterlily", "benchmark start", "toggle_waterlily"]
        );
        assert!(!session.waterlily_enabled());
        let steady = &baseline.scenarios["steady_frame"];
        assert_eq!(steady.status, ScenarioStatus::Recorded);
        assert_eq!(steady.metrics.get("frame_time_avg_ms"), Some(&6.9));
    }
}
