//! End-to-end checks of `jwm-tool` verbs whose contract is the exit status.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};

/// A private runtime directory, removed on drop.
struct RuntimeDir(PathBuf);

impl RuntimeDir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("jwm-tool-cli-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir(&path).expect("create runtime directory");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))
            .expect("restrict runtime directory");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for RuntimeDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Kills and reaps the stand-in daemon even when an assertion fails.
struct StandIn(Child);

impl Drop for StandIn {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn daemon_check(runtime: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_jwm-tool"))
        .arg("daemon-check")
        .env("XDG_RUNTIME_DIR", runtime)
        .output()
        .expect("run jwm-tool daemon-check")
}

/// `starttime` from `/proc/<pid>/stat`: field 22, counted after the
/// parenthesised command name, which may itself contain spaces.
fn process_start_time(pid: u32) -> u64 {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).expect("read process stat");
    let after_name = &stat[stat.rfind(')').expect("stat command name") + 1..];
    after_name
        .split_whitespace()
        .nth(19)
        .and_then(|field| field.parse().ok())
        .expect("stat start time")
}

#[test]
fn daemon_check_fails_when_no_daemon_is_running() {
    let runtime = RuntimeDir::new("absent");

    let absent = daemon_check(runtime.path());
    assert_eq!(
        absent.status.code(),
        Some(1),
        "stdout: {}",
        String::from_utf8_lossy(&absent.stdout)
    );
    assert!(String::from_utf8_lossy(&absent.stdout).contains("未运行"));

    // A live daemon identity and control pipe still report success.
    let stand_in = StandIn(
        Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn stand-in daemon"),
    );
    let pid = stand_in.0.id();
    let boot_id = fs::read_to_string("/proc/sys/kernel/random/boot_id").expect("read boot id");
    fs::write(
        runtime.path().join("jwm_daemon.pid"),
        format!("v2 {pid} {} {}\n", process_start_time(pid), boot_id.trim()),
    )
    .expect("write daemon pidfile");
    nix::unistd::mkfifo(
        &runtime.path().join(format!("jwm_control_{pid}")),
        nix::sys::stat::Mode::from_bits_truncate(0o600),
    )
    .expect("create control pipe");

    let running = daemon_check(runtime.path());
    assert!(
        running.status.success(),
        "status {:?}, stdout: {}",
        running.status,
        String::from_utf8_lossy(&running.stdout)
    );
    assert!(String::from_utf8_lossy(&running.stdout).contains("正在运行"));
}

#[test]
fn daemon_retains_private_child_stderr_and_actual_exit_code() {
    let runtime = RuntimeDir::new("child-diagnostics");
    let home = runtime.path().join("home");
    fs::create_dir(&home).unwrap();
    let fixture = runtime.path().join("jwm-fixture");
    fs::write(
        &fixture,
        "#!/bin/sh\nprintf 'private startup failure\\n' >&2\nexit 37\n",
    )
    .unwrap();
    fs::set_permissions(&fixture, fs::Permissions::from_mode(0o755)).unwrap();
    let mut daemon = StandIn(
        Command::new(env!("CARGO_BIN_EXE_jwm-tool"))
            .args(["daemon", "--jwm-binary"])
            .arg(&fixture)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &home)
            .env("XDG_RUNTIME_DIR", runtime.path())
            // X11 intentionally retains the supervisor after an abnormal
            // child exit. This diagnostics test exercises normal teardown;
            // X11 recovery is covered by the daemon's dedicated tests.
            .env("JWM_BACKEND", "wayland-winit")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let status = loop {
        if let Some(status) = daemon.0.try_wait().unwrap() {
            break status;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "private daemon failed to finish"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    assert!(status.success());
    let diagnostic = runtime.path().join("jwm_child_stderr.log");
    assert_eq!(
        fs::read_to_string(&diagnostic).unwrap(),
        "private startup failure\n"
    );
    assert_eq!(
        fs::metadata(diagnostic).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let daemon_log = fs::read_to_string(home.join(".local/share/jwm/jwm_daemon.log")).unwrap();
    assert!(daemon_log.contains("exit_code=37"), "{daemon_log}");
}

fn perf_compare(
    runtime: &Path,
    baseline_scenarios: serde_json::Value,
    candidate_scenarios: serde_json::Value,
    json: bool,
) -> Output {
    let snapshot = |scenarios| {
        serde_json::json!({
            "schema_version": 1,
            "recorded_at": "2026-07-25T00:00:00Z",
            "jwm_version": "0.2.0",
            "label": {
                "cpu": "Test CPU",
                "gpu": "Test GPU",
                "driver": "555.0",
                "kernel": "6.17.0",
                "backend": "xcb",
                "renderer_api": "glx/opengl",
                "resolution": "2560x1440",
                "config_fingerprint": "abcd1234"
            },
            "scenarios": scenarios
        })
    };
    let baseline = runtime.join("baseline.json");
    let candidate = runtime.join("candidate.json");
    fs::write(&baseline, snapshot(baseline_scenarios).to_string()).unwrap();
    fs::write(&candidate, snapshot(candidate_scenarios).to_string()).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_jwm-tool"));
    command
        .args(["perf", "compare"])
        .arg(baseline)
        .arg(candidate);
    if json {
        command.arg("--json");
    }
    command.output().expect("run jwm-tool perf compare")
}

/// Run the actual CLI against a disposable compositor endpoint. A prior
/// pending flip by itself must never satisfy either evidence requirement.
fn kms_sample(name: &str, fresh: u64, asynchronous: bool) -> Output {
    use jwm::backend::api::FlipTimingStatus;
    use serde_json::{Value, json};
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::time::{Duration, Instant};

    let runtime = RuntimeDir::new(name);
    let listener = UnixListener::bind(runtime.path().join("jwm-ipc.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let peer = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(8);
        for (elapsed, pending, queued) in [(0_u64, true, 1_u64), (1_000_000_000, false, 1 + fresh)]
        {
            let mut stream = loop {
                match listener.accept() {
                    Ok((socket, _)) => break socket,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline, "timed out waiting for KMS query");
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(error) => panic!("KMS test listener: {error}"),
                }
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut request = String::new();
            BufReader::new(&stream).read_line(&mut request).unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&request).unwrap(),
                json!({"query":"get_wayland_status","args":{}})
            );
            let completed = queued - u64::from(pending);
            let flips = FlipTimingStatus {
                queued,
                completed,
                direct_completed: completed,
                async_accepted: if asynchronous { queued } else { 0 },
                async_completed: if asynchronous { completed } else { 0 },
                async_pending: pending && asynchronous,
                ..Default::default()
            };
            let response = json!({"success": true, "data": {
                "private": "do-not-export",
                "presentation_timing": {
                    "session_started_ns": 10, "sampled_at_ns": 20 + elapsed,
                    "async_flip_enabled": true, "any_frame_pending": pending,
                    "outputs": [{
                        "output_name": "DP-1", "output_generation": 1,
                        "refresh_interval_ms": 8.0, "frame_pending": pending,
                        "watchdog_timeout_ms": 100, "frame_callback_roots": 1,
                        "visible_surface_count": 1, "send_frame_callbacks": false,
                        "flips": flips
                    }]
                }
            }});
            writeln!(stream, "{response}").unwrap();
        }
    });
    let output = Command::new(env!("CARGO_BIN_EXE_jwm-tool"))
        .args(["perf", "kms", "--seconds", "1", "--output", "DP-1"])
        .arg(if asynchronous {
            "--require-async"
        } else {
            "--require-direct"
        })
        .env("XDG_RUNTIME_DIR", runtime.path())
        .output()
        .unwrap();
    peer.join().unwrap();
    output
}

#[test]
fn perf_kms_cli_accepts_a_new_matching_async_completion() {
    let output = kms_sample("kms-new", 3, true);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["async_observed"], true);
    assert_eq!(report["outputs"][0]["async_queued_and_completed_min"], 3);
    assert!(!report.to_string().contains("do-not-export"));
}

#[test]
fn perf_kms_cli_preserves_json_on_unmet_async_requirement() {
    let output = kms_sample("kms-pending", 0, true);
    assert!(!output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["async_observed"], false);
    assert_eq!(report["outputs"][0]["async_completed"], 1);
    assert_eq!(report["outputs"][0]["async_queued_and_completed_min"], 0);
}

#[test]
fn perf_kms_cli_distinguishes_synchronous_direct_scanout_from_an_old_flip() {
    for (name, count) in [("kms-direct-new", 3), ("kms-direct-old", 0)] {
        let output = kms_sample(name, count, false);
        assert_eq!(output.status.success(), count > 0);
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["direct_observed"], count > 0);
        assert_eq!(report["async_observed"], false);
        assert_eq!(
            report["outputs"][0]["direct_queued_and_completed_min"],
            count
        );
    }
}

#[test]
fn perf_compare_refuses_when_no_budget_was_evaluated() {
    use serde_json::json;
    let runtime = RuntimeDir::new("perf-no-evidence");
    let skipped = json!({
        "allocation_steady": {"status": "skipped", "reason": "counter disabled"}
    });
    let output = perf_compare(runtime.path(), skipped.clone(), skipped, false);
    assert!(!output.status.success());
    assert!(!String::from_utf8_lossy(&output.stdout).contains("within budgets"));
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("comparison refused: no budgeted metrics could be evaluated")
    );

    let unbudgeted = json!({
        "steady_frame": {"status": "recorded", "metrics": {"sample_seconds": 1.0}}
    });
    for scenarios in [json!({}), unbudgeted] {
        let output = perf_compare(runtime.path(), scenarios.clone(), scenarios, true);
        assert!(!output.status.success());
        let verdict: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            verdict,
            json!({"comparable": false, "refusal": "no budgeted metrics could be evaluated"})
        );
    }
}

#[test]
fn perf_compare_preserves_partial_pass_and_missing_required_metric_failure() {
    use serde_json::json;
    let runtime = RuntimeDir::new("perf-partial-evidence");
    let recorded = json!({
        "steady_frame": {"status": "recorded", "metrics": {"frame_time_p95_ms": 2.0}},
        "allocation_steady": {"status": "skipped", "reason": "counter disabled"}
    });
    let output = perf_compare(runtime.path(), recorded.clone(), recorded.clone(), true);
    assert!(output.status.success(), "{output:?}");
    let verdict: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(verdict["comparable"], true);
    assert_eq!(verdict["report"]["passed"], true);

    // Loss of a required measurement is still a violation, even when no
    // paired measurement remains. Optional allocation metrics stay n/a.
    let output = perf_compare(runtime.path(), recorded, json!({}), true);
    assert!(!output.status.success());
    let verdict: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(verdict["comparable"], true);
    assert_eq!(verdict["report"]["passed"], false);
    assert!(
        verdict["report"]["verdicts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["metric"] == "frame_time_p95_ms" && row["outcome"] == "violation")
    );
}
