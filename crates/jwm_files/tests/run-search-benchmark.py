#!/usr/bin/env python3
"""Run the duplicate-name search task in disposable, private Linux desktops."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import signal
import socket
import subprocess
import sys
import time
import uuid
from xml.sax.saxutils import escape


HERE = Path(__file__).resolve().parent
REPOSITORY = HERE.parents[2]
APPS = {"jwm-files": "JWM Files", "nemo": "Nemo", "nautilus": "Nautilus"}
OPEN_FLOWS = {"jwm-files": "native-reveal-then-open", "nemo": "native-result-open",
              "nautilus": "native-result-open"}
DEPENDENCIES = ("Xvfb", "xvfb-run", "xauth", "dbus-run-session", "dbus-daemon", "xdotool", "xclip",
                "update-desktop-database", "gsettings", "xprop")
TIMING_METHOD = "xtest-to-atspi-visible-and-x11-capture-v3"
RECORDING = "XTEST+AT-SPI+X11 screenshots"


def sha256(path):
    digest = hashlib.sha256()
    with Path(path).open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def write_json(path, value):
    Path(path).write_text(json.dumps(value, ensure_ascii=False, indent=2, allow_nan=False) + "\n", encoding="utf-8")


def command(argv, *, env=None, timeout=15):
    try:
        result = subprocess.run([str(part) for part in argv], capture_output=True, text=True,
                                timeout=timeout, env=env)
        return {"argv": [str(part) for part in argv], "returncode": result.returncode,
                "stdout": result.stdout, "stderr": result.stderr}
    except (OSError, subprocess.TimeoutExpired) as error:
        return {"argv": [str(part) for part in argv], "returncode": None, "error": str(error)}


def clean_environment():
    # Construct an allowlist rather than propagating a real desktop, credentials,
    # a session bus, startup hooks, or user GTK/Qt overrides into the experiment.
    return {"PATH": os.environ.get("PATH", os.defpath), "LANG": "C.UTF-8", "LC_ALL": "C.UTF-8"}


def hardware_metadata(output):
    cpu = "unknown"
    memory_kib = None
    try:
        for line in Path("/proc/cpuinfo").read_text().splitlines():
            if line.startswith("model name"):
                cpu = line.split(":", 1)[1].strip()
                break
        for line in Path("/proc/meminfo").read_text().splitlines():
            if line.startswith("MemTotal:"):
                memory_kib = int(line.split()[1])
                break
    except (OSError, ValueError):
        pass
    try:
        os_release = platform.freedesktop_os_release().get("PRETTY_NAME", "unknown Linux")
    except OSError:
        os_release = "unknown Linux"
    filesystem_result = command(["stat", "-f", "-c", "%T", output], env=clean_environment())
    filesystem = filesystem_result.get("stdout", "").strip() or "unknown"
    stable = {"cpu": cpu, "logical_cpus": os.cpu_count(), "memory_kib": memory_kib,
              "kernel": platform.release(), "architecture": platform.machine(),
              "os": os_release, "filesystem": filesystem, "display": "private-Xvfb-X11-1600x1000x24",
              "renderer_configuration": {"GDK_BACKEND": "x11", "GSK_RENDERER": "cairo"}}
    stable["machine"] = "setup-" + hashlib.sha256(json.dumps(stable, sort_keys=True).encode()).hexdigest()[:20]
    stable["filesystem_probe"] = filesystem_result
    stable["python"] = sys.version
    stable["note"] = "Hardware/setup fingerprint; no hostname, machine-id, user identity or environment dump."
    return stable


def preflight(output, python):
    checks = []
    for name in DEPENDENCIES:
        location = shutil.which(name)
        checks.append({"name": name, "available": bool(location), "path": location})
    probe = """import json,gi
gi.require_version('Gtk','3.0')
gi.require_version('Gdk','3.0')
gi.require_version('Atspi','2.0')
from gi.repository import Gtk,Gdk,Atspi
import pyatspi
print(json.dumps({'Gtk':'.'.join(str(v) for v in (Gtk.MAJOR_VERSION,Gtk.MINOR_VERSION,Gtk.MICRO_VERSION)),
 'Atspi':'2.0','pyatspi':getattr(pyatspi,'__version__','imported')}))
"""
    result = command([python, "-c", probe], env=clean_environment())
    checks.append({"name": "system-python-gi-atspi", "available": result["returncode"] == 0, "probe": result})
    service = Path("/usr/share/dbus-1/services/org.a11y.Bus.service")
    checks.append({"name": "a11y-bus-service", "available": service.is_file(), "path": str(service)})
    # X11, D-Bus and AT-SPI all need Unix sockets. A sandbox can expose the
    # binaries yet prohibit socket(), so availability alone is insufficient.
    endpoint = Path(output) / ("socket-probe-" + uuid.uuid4().hex[:8])
    try:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
            sock.bind(str(endpoint))
        checks.append({"name": "private-unix-socket", "available": True})
    except OSError as error:
        checks.append({"name": "private-unix-socket", "available": False,
                       "errno": error.errno, "reason": str(error)})
    finally:
        endpoint.unlink(missing_ok=True)
    return {"schema": "jwm-search-preflight-1", "checks": checks,
            "ready": all(check["available"] for check in checks),
            "missing": [check["name"] for check in checks if not check["available"]]}


def application_metadata(app, args):
    binary = args.jwm_binary if app == "jwm-files" and args.jwm_binary else shutil.which(app)
    path = Path(binary).resolve() if binary else None
    available = bool(path and path.is_file() and os.access(path, os.X_OK))
    result = {"app": APPS[app], "binary": str(path) if path else None, "available": available,
              "build": args.build_label if app == "jwm-files" else "distribution-release"}
    if available:
        result["binary_sha256"] = sha256(path)
    if app == "jwm-files":
        head = command(["git", "-C", REPOSITORY, "rev-parse", "HEAD"], env=clean_environment())
        revision = head.get("stdout", "").strip() or "unknown-commit"
        result["source_commit"] = revision
        result["app_version"] = revision + ":sha256:" + result.get("binary_sha256", "unavailable")
        result["source_binding"] = "Checkout commit plus binary hash; build provenance must be retained separately."
    elif available:
        # Some Nemo/Nautilus versions initialize GTK even for --version, and
        # must not be launched outside the private display merely for metadata.
        package = command(["dpkg-query", "--show", "--showformat=${Package} ${Version}\\n", app],
                          env=clean_environment())
        result["package_probe"] = package
        result["app_version"] = (package.get("stdout", "").strip() if package["returncode"] == 0 else "") \
            or "unidentified-package:sha256:" + result["binary_sha256"]
    else:
        result["app_version"] = "unavailable"
    return result


def private_profile(cohort_dir):
    profile = cohort_dir / "profile"
    profile.mkdir(mode=0o700)
    paths = {name: profile / name for name in ("home", "config", "cache", "data", "state", "runtime", "services")}
    for path in paths.values():
        path.mkdir(parents=True, mode=0o700)
        path.chmod(0o700)
    # Never copy the global session service directory: it may start Tracker or
    # another desktop application which would change both scope and index state.
    for name in ("org.a11y.Bus.service", "org.a11y.atspi.Registry.service"):
        source = Path("/usr/share/dbus-1/services") / name
        if source.is_file():
            shutil.copyfile(source, paths["services"] / name)
    dbus_config = profile / "session.conf"
    dbus_config.write_text(
        '<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"\n'
        ' "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">\n'
        '<busconfig><type>session</type><listen>unix:tmpdir=' + escape(str(paths["runtime"])) + '</listen>'
        '<auth>EXTERNAL</auth><servicedir>' + escape(str(paths["services"])) + '</servicedir>'
        '<policy context="default"><allow send_destination="*" eavesdrop="true"/>'
        '<allow eavesdrop="true"/><allow own="*"/></policy></busconfig>\n', encoding="utf-8")
    env = clean_environment()
    env.update({"HOME": str(paths["home"]), "XDG_CONFIG_HOME": str(paths["config"]),
                "XDG_CACHE_HOME": str(paths["cache"]), "XDG_DATA_HOME": str(paths["data"]),
                "XDG_STATE_HOME": str(paths["state"]), "XDG_RUNTIME_DIR": str(paths["runtime"]),
                "XDG_DATA_DIRS": "/usr/local/share:/usr/share", "GDK_BACKEND": "x11",
                "GSK_RENDERER": "cairo", "GTK_A11Y": "atspi", "NO_AT_BRIDGE": "0",
                "GDK_SCALE": "1", "GDK_DPI_SCALE": "1", "GIO_USE_VFS": "local",
                "GIO_USE_VOLUME_MONITOR": "unix", "GSETTINGS_BACKEND": "keyfile"})
    return profile, dbus_config, env


def runtime_socket_budget(profile):
    # sockaddr_un.sun_path is 108 bytes on Linux, including its trailing NUL.
    # Reserve a conservative suffix for both D-Bus and nested AT-SPI sockets.
    runtime = profile / "runtime"
    path_bytes = len(os.fsencode(str(runtime)))
    required = path_bytes + 32
    return {"name": "profile-unix-socket-path-budget", "available": required <= 107,
            "runtime_path_bytes": path_bytes, "reserved_suffix_bytes": 32,
            "required_bytes": required, "maximum_bytes": 107,
            "reason": "Use a shorter new output path under /tmp if the runtime socket budget exceeds 107 bytes."}


def record_status(cohort_dir, metadata, outcome, reason, evidence, suffix):
    trace = cohort_dir / f"{suffix}.json"
    unknown_query = {"query_started": "unknown"} if outcome == "driver_interrupted" else {}
    write_json(trace, {"schema": "jwm-search-environment-receipt-1", "outcome": outcome,
                       "reason": reason, "evidence": evidence, **unknown_query})
    row = dict(metadata, trial=f"{metadata['run_id']}-{suffix}", evidence="observed", outcome=outcome,
               reason=reason, receipt=trace.name, receipt_sha256=sha256(trace), **unknown_query)
    with (cohort_dir / "trials.jsonl").open("a", encoding="utf-8") as stream:
        stream.write(json.dumps(row, ensure_ascii=False, allow_nan=False) + "\n")


def preserve_interrupted_trials(cohort_dir):
    """Keep original bytes, salvage complete rows, and expose every bad line."""
    trials = cohort_dir / "trials.jsonl"
    if not trials.is_file():
        return {"complete_rows": 0, "invalid_lines": []}
    original = trials.read_bytes()
    complete, invalid = [], []
    for number, line in enumerate(original.splitlines(), start=1):
        if not line.strip():
            continue
        try:
            json.loads(line)
            complete.append(line)
        except (UnicodeDecodeError, json.JSONDecodeError) as error:
            invalid.append({"line": number, "reason": str(error)})
    if invalid:
        raw = cohort_dir / "trials.interrupted.raw.jsonl"
        raw.write_bytes(original)
        trials.write_bytes(b"\n".join(complete) + (b"\n" if complete else b""))
        return {"complete_rows": len(complete), "invalid_lines": invalid,
                "original": raw.name, "original_sha256": sha256(raw)}
    if original and not original.endswith(b"\n"):
        with trials.open("ab") as stream:
            stream.write(b"\n")
    return {"complete_rows": len(complete), "invalid_lines": []}


def record_driver_interruption(cohort_dir, metadata, launched):
    recovered = preserve_interrupted_trials(cohort_dir)
    # Completed rows prove only their own queries. An interrupted process may
    # have stopped before another invocation, during it, or during cleanup.
    # Do not manufacture an extra failed query or assume that none was started.
    outcome = "not_run" if launched.get("started") is False else "driver_interrupted"
    record_status(cohort_dir, metadata, outcome,
                  "native driver did not complete: " + json.dumps(launched),
                  {"process": launched, "recovered_trials": recovered}, "watchdog")


def child_command(args, config, dbus_config):
    # Start X11 first so accessibility services activated by the private bus
    # inherit its DISPLAY and XAUTHORITY rather than an empty desktop context.
    return ["xvfb-run", "-a", "-s", "-screen 0 1600x1000x24 -nolisten tcp -noreset",
            "dbus-run-session", "--config-file=" + str(dbus_config), "--",
            args.python, str(Path(__file__).resolve()),
            "--worker", str(config)]


def run_child(argv, cohort_dir, env, timeout_seconds):
    started = time.monotonic()
    process_started = False
    try:
        with (cohort_dir / "driver.stdout.log").open("w", encoding="utf-8") as stdout, \
             (cohort_dir / "driver.stderr.log").open("w", encoding="utf-8") as stderr:
            process = subprocess.Popen(argv, env=env, stdout=stdout, stderr=stderr, start_new_session=True)
            process_started = True
            try:
                returncode = process.wait(timeout=timeout_seconds)
                # Own process group only: never kill a desktop-wide app name.
                try:
                    os.killpg(process.pid, signal.SIGTERM)
                except ProcessLookupError:
                    pass
                return {"returncode": returncode, "elapsed_s": time.monotonic() - started,
                        "watchdog_timeout": False, "started": True}
            except subprocess.TimeoutExpired:
                os.killpg(process.pid, signal.SIGTERM)
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    os.killpg(process.pid, signal.SIGKILL)
                    process.wait()
                return {"returncode": process.returncode, "elapsed_s": time.monotonic() - started,
                        "watchdog_timeout": True, "started": True}
    except OSError as error:
        return {"returncode": None, "elapsed_s": time.monotonic() - started,
                "error": str(error), "started": process_started}


def finalize_child(cohort_dir, config, launched):
    """Require proof of normal CLI return, not merely a Python exit status."""
    marker = cohort_dir / "native-completion.json"
    expected = {"schema": "jwm-search-native-completion-1",
                "run_id": config["metadata"]["run_id"], "app": config["app"],
                "surface": config["surface"], "returncode": launched.get("returncode"),
                "outside_task_clock": True}
    completion = {"receipt": marker.name, "valid": False, "expected": expected}
    try:
        if not marker.resolve(strict=True).is_relative_to(cohort_dir.resolve()):
            raise ValueError("native completion marker escapes its cohort")
        content = marker.read_bytes()
        observed = json.loads(content)
        completion.update(receipt_sha256=hashlib.sha256(content).hexdigest(), observed=observed)
        completion["valid"] = (isinstance(observed, dict)
                               and type(observed.get("returncode")) is int
                               and observed["returncode"] in (0, 1)
                               and observed.get("outside_task_clock") is True
                               and all(observed.get(key) == value for key, value in expected.items()))
        if not completion["valid"]:
            completion["reason"] = "native completion marker does not match this process and cohort"
    except (OSError, ValueError) as error:
        completion["reason"] = str(error)
    launched["native_completion"] = completion
    write_json(cohort_dir / "process.json", launched)
    trials = cohort_dir / "trials.jsonl"
    normal = (not launched.get("watchdog_timeout") and not launched.get("error")
              and launched.get("returncode") in (0, 1) and completion["valid"]
              and trials.is_file() and trials.stat().st_size > 0)
    if not normal:
        record_driver_interruption(cohort_dir, config["metadata"], launched)
    return normal


def summarize_cohort(args, manifest, cohort_dir):
    argv = [sys.executable, str(HERE / "summarize-search-trials.py"), str(manifest),
            str(cohort_dir / "trials.jsonl"), "--evidence-root", str(cohort_dir), "--require-comparative"]
    result = command(argv, timeout=60)
    (cohort_dir / "summary.stderr.log").write_text(result.get("stderr", result.get("error", "")), encoding="utf-8")
    if result.get("stdout"):
        (cohort_dir / "summary.json").write_text(result["stdout"], encoding="utf-8")
    try:
        summary = json.loads(result.get("stdout", ""))
    except json.JSONDecodeError:
        summary = None
    return result["returncode"], summary


def worker(config_path):
    config = json.loads(config_path.read_text(encoding="utf-8"))
    output = Path(config["output_dir"]).resolve(strict=True)
    profile = output / "profile"
    display = os.environ.get("DISPLAY", "")
    if not display or not os.environ.get("DBUS_SESSION_BUS_ADDRESS"):
        raise ValueError("worker requires the newly created private X11 display and session bus")
    if Path(os.environ.get("HOME", "/")).resolve() != profile / "home":
        raise ValueError("worker HOME is not its isolated profile")
    os.environ.update({"JWM_SEARCH_PRIVATE_DISPLAY": display,
                       "JWM_SEARCH_PROFILE_ROOT": str(profile), "JWM_SEARCH_OUTPUT_ROOT": str(output),
                       "JWM_SEARCH_CORPUS_PARENT": str(Path(config["manifest"]).parent)})
    os.execv(sys.executable, [sys.executable, str(HERE / "search_benchmark_native.py"), "--config", str(config_path)])


def write_report(output, index):
    lines = ["# JWM Files / Nemo / Nautilus search benchmark", "",
             "These results describe the saved environment and task only. No SOTA or physical monitor presentation claim is made.", "",
             f"Run: `{index['run_id']}`. Planned successful observations per state: **{index['planned_samples_per_state']}**.", "",
             "Unfinished scheduled states (no completed state report yet): " +
             (", ".join(f"{s['app']}/{s['file_count']}/{s['surface']}" for s in index.get('unfinished_states', [])) or "none") + ".", "",
             "| App | Files | Surface / open flow | Recorded / attempted / passed | Error rate | First P50 / P95 (ms) | Both P50 / P95 (ms) | Open P50 / P95 (ms) | Actions P50 / P95 | Index prep P50 / P95 (ms) | Formal sample | Status |",
             "|---|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|---|---|"]
    def formatted(metric):
        return f"{metric['median']:.3f} / {metric['p95_nearest_rank']:.3f}" if metric else "N/A"
    for item in index["states"]:
        groups = (item.get("summary") or {}).get("cohorts", [])
        if not groups:
            lines.append(f"| {item['app']} | {item['file_count']} | {item['surface']} | N/A | N/A | N/A | N/A | N/A | N/A | N/A | no | invalid evidence |")
            continue
        for group in groups:
            count_complete = group.get("attempt_count_complete", True)
            error = ((f"{group['error_rate']:.2%}" if group["error_rate"] is not None else "N/A")
                     if count_complete else "unknown (driver interrupted)")
            attempts = (str(group["attempted"]) if count_complete else
                        f"{group['attempted']} known; total unknown")
            status = "passed" if group["all_trials_passed"] else ", ".join(f"{k}={v}" for k, v in group["outcome_counts"].items() if k != "passed")
            flow = group.get("cohort", {}).get("open_flow", item.get("open_flow", "unknown"))
            lines.append(f"| {item['app']} | {item['file_count']} | {item['surface']} / {flow} | "
                         f"{group['recorded']} / {attempts} / {group['passed']} | {error} | "
                         f"{formatted(group.get('first_correct_ms'))} | {formatted(group.get('both_correct_ms'))} | "
                         f"{formatted(group.get('verified_open_ms'))} | {formatted(group.get('actions'))} | "
                         f"{formatted(group.get('index_prep_ms_all_attempts'))} | "
                         f"{'yes' if group['comparative_ready'] else 'no'} | {status} |")
    lines += ["", "## Interpretation", "",
              "- P50 is the median; P95 uses nearest rank. Latencies and action counts include successful trials only. All failures remain in JSONL and the attempted-query error-rate denominator.",
              "- Unsupported and not-run states are excluded from the error-rate denominator. No attempted query means N/A, never 0%.",
              "- Driver interruptions retain all confirmed queries but do not invent another attempt. When another query's start cannot be established, total attempts and the overall error rate are unknown, and the cohort cannot qualify. JSON retains the error rate among confirmed recorded attempts separately.",
              "- A formal sample requires 30 successful observed trials and at least 15 successes for each duplicate. This sample qualification does not erase failures; the complete-run exit status still reports them.",
              "- Timing starts at scoped-search input dispatch and includes automation, AT-SPI polling and X11 capture overhead. It does not measure physical monitor presentation or human deliberation.",
              "- Native selection/open proceeds as soon as both paths are distinguishable. Complete-result-set verification for streaming searches happens after the content-open endpoint under the separately recorded validation timeout; a failed audit invalidates the sample.",
              "- Fresh/reused describe the search surface, not OS cache. OS cache is unknown; no global cache dropping is performed.",
              "- The primary workflow uses each application's native reveal/open controls. JWM's reveal closes its search panel, so reusing that same panel after a verified native open is unsupported; reopening a panel is a different state.",
              "- Screenshot encoding, evidence hashing and JSON writes are deferred until after the task clock stops. Pixel acquisition and accessibility observation remain inside the clock and their overhead is reported, not subtracted.",
              "- The private session bus exposes only accessibility activation services. External Tracker/miner services are excluded. Apps may still build their own in-process filename index; implementations are not assumed equivalent.",
              "- Index preparation is null unless independently measured. On-demand work remains in query latency; an unobservable component is not reported as zero.",
              "- Corpus generation, application startup/focus, and initial surface preparation are outside the search interval and retained as setup evidence.", "",
              "## Evidence", "",
              "See `index.json`, `schedule.json`, `hardware.json`, `preflight.json`, `applications.json`, each state's metadata/trials/summary, and each referenced trace and screenshot. Receipt hash checking establishes file integrity, not visual interpretation.", ""]
    (output / "REPORT.md").write_text("\n".join(lines), encoding="utf-8")


def parse_args(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, help="new absolute output directory; never overwritten")
    parser.add_argument("--jwm-binary", type=Path)
    parser.add_argument("--apps", nargs="+", choices=tuple(APPS), default=list(APPS))
    parser.add_argument("--files", nargs="+", type=int, choices=(10_000, 100_000), default=[10_000, 100_000])
    parser.add_argument("--surfaces", nargs="+", choices=("fresh", "reused"), default=["fresh", "reused"])
    parser.add_argument("--samples", type=int, default=30)
    parser.add_argument("--max-attempts", type=int, default=60)
    parser.add_argument("--timeout-ms", type=int, default=60_000)
    parser.add_argument("--post-validation-timeout-ms", type=int, default=60_000,
                        help="separate deadline for completed-result-set verification after content is visibly open")
    parser.add_argument("--build-label", default="unknown", help="JWM build provenance label; use release only for a release binary")
    parser.add_argument("--python", default="/usr/bin/python3", help="absolute system Python with PyGObject and pyatspi")
    parser.add_argument("--preflight-only", action="store_true")
    parser.add_argument("--worker", type=Path, help=argparse.SUPPRESS)
    args = parser.parse_args(argv)
    if args.worker:
        return args
    if args.output is None or not args.output.is_absolute():
        parser.error("--output must be a new absolute directory")
    if args.output.exists() or args.output.is_symlink():
        parser.error("--output already exists; choose a new directory")
    if not args.output.parent.is_dir():
        parser.error("--output parent must already exist")
    if args.jwm_binary is not None and not args.jwm_binary.is_absolute():
        parser.error("--jwm-binary must be absolute")
    if not Path(args.python).is_absolute():
        parser.error("--python must be absolute")
    if not 1 <= args.samples <= args.max_attempts <= 300:
        parser.error("require 1 <= --samples <= --max-attempts <= 300")
    if not 1 <= args.timeout_ms <= 300_000:
        parser.error("--timeout-ms must be between 1 and 300000")
    if not 1 <= args.post_validation_timeout_ms <= 300_000:
        parser.error("--post-validation-timeout-ms must be between 1 and 300000")
    if any(len(values) != len(set(values)) for values in (args.apps, args.files, args.surfaces)):
        parser.error("apps, file sizes and surfaces must not contain duplicates")
    return args


def main(argv=None):
    args = parse_args(argv)
    if args.worker:
        worker(args.worker.resolve(strict=True))
        return 2  # execv never returns.
    output = args.output
    output.mkdir(mode=0o700)
    run_id = "search-" + time.strftime("%Y%m%dT%H%M%SZ", time.gmtime()) + "-" + uuid.uuid4().hex[:8]
    hardware = hardware_metadata(output)
    checks = preflight(output, args.python)
    apps = {app: application_metadata(app, args) for app in args.apps}
    write_json(output / "hardware.json", hardware)
    write_json(output / "preflight.json", checks)
    write_json(output / "applications.json", apps)
    corpus_parent = output / "corpora"
    corpus_parent.mkdir()
    manifests = {}
    for count in args.files:
        corpus = corpus_parent / str(count)
        generated = command([sys.executable, HERE / "make-search-benchmark-corpus.py", corpus,
                             "--files", str(count)], timeout=300)
        write_json(output / f"corpus-generation-{count}.json", generated)
        if generated["returncode"] != 0:
            raise RuntimeError(f"corpus generation failed for {count}; see saved generation receipt")
        manifests[count] = corpus / "manifest.json"
    schedule = []
    rotation = 0
    for count in args.files:
        for surface in args.surfaces:
            order = args.apps[rotation % len(args.apps):] + args.apps[:rotation % len(args.apps)]
            rotation += 1
            for app in order:
                schedule.append({"app": app, "file_count": count, "surface": surface,
                                 "planned_successes": args.samples, "max_attempts": args.max_attempts})
    write_json(output / "schedule.json", {"schema": "jwm-search-schedule-1", "run_id": run_id,
                                          "order": "rotating app order by corpus/surface", "states": schedule})
    index = {"schema": "jwm-search-comparison-1", "run_id": run_id,
             "planned_samples_per_state": args.samples, "planned_states": len(schedule),
             "preflight_only": args.preflight_only, "states": [], "unfinished_states": schedule.copy()}
    write_json(output / "index.json", index)
    write_report(output, index)
    for number, state in enumerate(schedule):
        app, count, surface = state["app"], state["file_count"], state["surface"]
        cohort_dir = output / f"{number:02d}-{app}-{count}-{surface}"
        cohort_dir.mkdir()
        manifest = manifests[count]
        profile, dbus_config, env = private_profile(cohort_dir)
        socket_budget = runtime_socket_budget(profile)
        metadata = {"app": APPS[app], "app_version": apps[app]["app_version"], "os": hardware["os"],
                    "machine": hardware["machine"], "filesystem": hardware["filesystem"],
                    "display": hardware["display"], "locale": "C.UTF-8", "build": apps[app]["build"],
                    "recording": RECORDING, "surface": surface, "open_flow": OPEN_FLOWS[app],
                    "index_state": "on-demand-no-background-index" if surface == "fresh" else "reused-search-no-background-index",
                    "os_cache": "unknown", "timeout_ms": args.timeout_ms,
                    "post_validation_timeout_ms": args.post_validation_timeout_ms, "corpus_file_count": count,
                    "manifest_sha256": sha256(manifest), "timing_method": TIMING_METHOD, "run_id": run_id}
        write_json(cohort_dir / "metadata.json", dict(metadata, planned_successes=args.samples,
                   max_attempts=args.max_attempts, scope="search-root", isolation_profile=str(profile),
                   runtime_socket_budget=socket_budget,
                   index_prep_ms=None, index_prep_reason="No independently verified index readiness interval; do not infer zero cost.",
                   application=apps[app]))
        config = {"app": app, "binary": apps[app]["binary"], "manifest": str(manifest),
                  "scope_root": str(manifest.parent / "search-root"), "output_dir": str(cohort_dir),
                  "surface": surface, "samples": args.samples, "max_attempts": args.max_attempts,
                  "timeout_ms": args.timeout_ms, "post_validation_timeout_ms": args.post_validation_timeout_ms,
                  "metadata": metadata}
        config_path = cohort_dir / "worker-config.json"
        write_json(config_path, config)
        reason = []
        if args.preflight_only:
            reason.append("preflight-only requested; no graphical trial attempted")
        if not checks["ready"]:
            reason.append("missing or blocked capabilities: " + ", ".join(checks["missing"]))
        if not apps[app]["available"]:
            reason.append("application executable unavailable")
        if not socket_budget["available"]:
            reason.append("private runtime Unix socket path is too long; choose a shorter output path")
        if not (HERE / "search_benchmark_native.py").is_file():
            reason.append("native driver unavailable")
        if reason:
            record_status(cohort_dir, metadata, "not_run", "; ".join(reason),
                          {"preflight": checks, "application": apps[app], "runtime_socket_budget": socket_budget}, "preflight")
        else:
            argv = child_command(args, config_path, dbus_config)
            write_json(cohort_dir / "launch.json", {"argv": argv, "profile": str(profile),
                       "environment_policy": "explicit allowlist; no inherited display/session bus"})
            launched = run_child(argv, cohort_dir, env,
                                 args.max_attempts * (args.timeout_ms + args.post_validation_timeout_ms) / 1000 + 180)
            finalize_child(cohort_dir, config, launched)
        exitcode, summary = summarize_cohort(args, manifest, cohort_dir)
        index["states"].append({"app": APPS[app], "file_count": count, "surface": surface,
                                "open_flow": OPEN_FLOWS[app],
                                "directory": cohort_dir.name, "validator_exitcode": exitcode, "summary": summary})
        index["unfinished_states"] = schedule[number + 1:]
        write_json(output / "index.json", index)
        write_report(output, index)
        print(json.dumps({"state": cohort_dir.name, "validator_exitcode": exitcode}), flush=True)
    index["all_states_passed"] = all(state["validator_exitcode"] == 0 for state in index["states"])
    write_json(output / "index.json", index)
    write_report(output, index)
    print(str(output / "REPORT.md"), flush=True)
    return 0 if index["all_states_passed"] else 1


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, ValueError, RuntimeError) as error:
        print(f"Search benchmark error: {error}", file=sys.stderr)
        sys.exit(2)
