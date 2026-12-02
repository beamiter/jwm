#!/usr/bin/env python3
"""Repeat the existing fresh-process index probe; never treat it as UI latency."""

import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import re
import signal
from statistics import median
import subprocess
import sys
import tempfile
import time


def write_json(path, value):
    path.write_text(json.dumps(value, ensure_ascii=False, indent=2, allow_nan=False) + "\n",
                    encoding="utf-8")


RESOURCE_FIELDS = ("process_user_cpu_ms", "process_system_cpu_ms", "process_peak_rss_kib")
RUSAGE_FIELDS = (
    "ru_utime", "ru_stime", "ru_maxrss", "ru_ixrss", "ru_idrss", "ru_isrss",
    "ru_minflt", "ru_majflt", "ru_nswap", "ru_inblock", "ru_oublock",
    "ru_msgsnd", "ru_msgrcv", "ru_nsignals", "ru_nvcsw", "ru_nivcsw",
)


def terminate_group(process):
    """Signal only the new process group owned by this individual probe."""
    try:
        os.killpg(process.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass


def run_probe(cmd, env, timeout_seconds, raw_directory):
    """Return per-child wait4 usage, never cumulative RUSAGE_CHILDREN deltas.

    File-backed output prevents a pipe buffer from blocking a child while the
    parent polls wait4. wait4 reaps the process; assigning Popen.returncode
    prevents Popen from trying to reap it again and losing the true exit code.
    The 5 ms poll is outside the Rust timer and is part of process_wall_ms only.
    """
    started = time.monotonic()
    usage, wait_status, returncode, child_pid = None, None, None, None
    unavailable = None
    outcome = "failed"
    with tempfile.TemporaryFile(dir=raw_directory) as stdout, \
         tempfile.TemporaryFile(dir=raw_directory) as stderr:
        try:
            process = subprocess.Popen(cmd, env=env, stdout=stdout, stderr=stderr,
                                       start_new_session=True)
        except OSError as error:
            unavailable = "probe could not start: " + str(error)
            stderr.write((unavailable + "\n").encode("utf-8"))
        else:
            child_pid = process.pid
            timed_out = False
            try:
                if hasattr(os, "wait4"):
                    deadline = started + timeout_seconds
                    while True:
                        waited_pid, status, observed_usage = os.wait4(process.pid, os.WNOHANG)
                        if waited_pid == process.pid:
                            wait_status, usage = status, observed_usage
                            break
                        if time.monotonic() >= deadline:
                            timed_out = True
                            terminate_group(process)
                            waited_pid, wait_status, usage = os.wait4(process.pid, 0)
                            if waited_pid != process.pid:
                                raise RuntimeError("wait4 returned an unexpected child")
                            break
                        time.sleep(0.005)
                    process.returncode = os.waitstatus_to_exitcode(wait_status)
                else:
                    unavailable = "os.wait4 unavailable; no per-child CPU/RSS measurement was made"
                    try:
                        process.wait(timeout=timeout_seconds)
                    except subprocess.TimeoutExpired:
                        timed_out = True
                        terminate_group(process)
                        process.wait()
                returncode = process.returncode
                outcome = "timeout" if timed_out else ("passed" if returncode == 0 else "failed")
            except BaseException:
                # On interruption, do not leave this probe or its children
                # running while the next measurement or caller proceeds.
                if process.returncode is None:
                    terminate_group(process)
                    if hasattr(os, "wait4"):
                        try:
                            _, status, _ = os.wait4(process.pid, 0)
                            process.returncode = os.waitstatus_to_exitcode(status)
                        except ChildProcessError:
                            process.returncode = -1
                    else:
                        process.wait()
                raise
        elapsed_ms = (time.monotonic() - started) * 1000
        stdout.seek(0)
        stderr.seek(0)
        raw = stdout.read() + b"\n--- stderr ---\n" + stderr.read()
    linux_rss = usage is not None and sys.platform.startswith("linux")
    resource = {
        "schema": "jwm-search-index-process-resource-1",
        "method": "os.wait4(child_pid, WNOHANG); individual reaped child, no cumulative usage subtraction",
        "scope": "whole probe process lifetime, including startup, test assertions and teardown; not index-only allocation",
        "child_pid": child_pid, "wait_status": wait_status, "returncode": returncode,
        "outcome": outcome, "process_wall_ms": elapsed_ms,
        "resource_available": usage is not None, "resource_unavailable_reason": unavailable,
        "process_user_cpu_ms": usage.ru_utime * 1000 if usage is not None else None,
        "process_system_cpu_ms": usage.ru_stime * 1000 if usage is not None else None,
        "process_peak_rss_kib": usage.ru_maxrss if linux_rss else None,
        "peak_rss_unit": "KiB (Linux ru_maxrss)" if linux_rss else None,
        "peak_rss_unavailable_reason": None if linux_rss else
            (unavailable or "ru_maxrss units are not normalized outside Linux"),
        "raw_rusage": {field: getattr(usage, field) for field in RUSAGE_FIELDS} if usage is not None else None,
        "raw_rusage_note": "Kernel counters exactly as returned; ru_inblock/ru_oublock are block-operation counters, not disk bytes.",
    }
    return raw, returncode, outcome, resource


def resource_stats(rows):
    out = {}
    for field in RESOURCE_FIELDS:
        values = sorted(row[field] for row in rows if row.get(field) is not None)
        out[field] = {"count": len(values), "p50": median(values) if values else None,
                      "p95_nearest_rank": values[math.ceil(len(values) * .95) - 1] if values else None}
    return out


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--manifest", type=Path, required=True)
    parser.add_argument("--test-binary", type=Path, required=True,
                        help="release jwm_files test executable from cargo test --no-run")
    parser.add_argument("--output", type=Path, required=True, help="new evidence directory")
    parser.add_argument("--samples", type=int, default=30)
    parser.add_argument("--timeout-seconds", type=float, default=120)
    parser.add_argument("--modes", nargs="+",
                        choices=("walk", "watch", "build", "attach", "row-build", "batch-build",
                                 "row-attach", "batch-attach"),
                        default=["attach"])
    args = parser.parse_args()
    if args.samples < 1 or not math.isfinite(args.timeout_seconds) or args.timeout_seconds <= 0:
        parser.error("samples and timeout must be positive")
    if len(set(args.modes)) != len(args.modes):
        parser.error("modes must be unique; duplicate modes would overwrite evidence")
    manifest_path = args.manifest.resolve(strict=True)
    manifest_bytes = manifest_path.read_bytes()
    manifest = json.loads(manifest_bytes)
    if manifest.get("schema") != "jwm-search-task-fixture-1" or manifest.get("file_count") not in (10_000, 100_000):
        parser.error("use the canonical 10K or 100K manifest")
    binary = args.test_binary.resolve(strict=True)
    if not os.access(binary, os.X_OK):
        parser.error("test binary must be executable")
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    (output / "raw").mkdir()
    env = os.environ.copy()
    env.update(JWM_FILE_SEARCH_PILOT_ROOT=str(manifest_path.parent / manifest["root"]),
               JWM_FILE_SEARCH_PROFILE_FILES=str(manifest["file_count"]))
    metadata = {
        "schema": "jwm-search-index-profile-1", "file_count": manifest["file_count"],
        "manifest_sha256": hashlib.sha256(manifest_bytes).hexdigest(),
        "test_binary_sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
        "planned_per_mode": args.samples, "modes": args.modes,
        "os_cache": "unknown", "index_state": "fresh-process-no-reusable-index",
        "clock": "Rust Instant inside existing index_worker::tests::search_build_breakdown",
        "scope": "component diagnostic; excludes input, paint, result selection and content open",
        "mode_order": "rotate starting mode each repetition; no system cache dropping",
        "resource_schema": "jwm-search-index-process-resource-1",
        "resource_fields": {"process_user_cpu_ms": "whole-process user CPU milliseconds",
                            "process_system_cpu_ms": "whole-process system CPU milliseconds",
                            "process_peak_rss_kib": "whole-process maximum RSS; Linux KiB, not growth above baseline"},
        "resource_method": "os.wait4 on each individual child; no RUSAGE_CHILDREN maxrss differencing",
        "resource_statistics": "P50 and nearest-rank P95; successful trials and all attempts reported separately; unavailable values remain null",
        "persistent_disk_cost": None,
        "persistent_disk_cost_reason": "No independent persistent index file size or write-byte measurement was performed.",
        "source_properties": {
            "sqlite_storage": "in-memory SQLite is a source property, not a measured zero disk cost",
            "sources": ["crates/jwm_files/src/index_worker/cache.rs: RootIndex::new",
                        "crates/jwm_file_index/src/lib.rs: NameIndex::memory uses Connection::open_in_memory"],
            "qualification": "build/attach use the in-memory index; walk/watch do not construct it",
        },
    }
    write_json(output / "metadata.json", metadata)
    records = []
    with (output / "trials.jsonl").open("x", encoding="utf-8") as stream:
        for repetition in range(args.samples):
            shift = repetition % len(args.modes)
            for mode in args.modes[shift:] + args.modes[:shift]:
                native_mode = mode.split("-")[-1]
                env["JWM_FILE_SEARCH_PROFILE_MODE"] = native_mode
                env["JWM_INDEX_EXPERIMENT_BATCH_FTS"] = "1" if mode.startswith("batch-") else "0"
                trial = f"{mode}-{repetition + 1:03d}"
                cmd = [str(binary), "index_worker::tests::search_build_breakdown",
                       "--exact", "--ignored", "--nocapture", "--test-threads=1"]
                raw, returncode, outcome, resource = run_probe(cmd, env, args.timeout_seconds, output / "raw")
                receipt = f"raw/{trial}.log"
                (output / receipt).write_bytes(raw)
                resource_receipt = f"raw/{trial}.resources.json"
                write_json(output / resource_receipt, resource)
                resource_digest = hashlib.sha256((output / resource_receipt).read_bytes()).hexdigest()
                match = re.search(rb"search-build-profile mode=(\w+) files=(\d+) dirs=(\d+) fresh-process-ms=([0-9.]+)", raw)
                row = {"trial": trial, "mode": mode, "outcome": outcome,
                       "returncode": returncode, "process_wall_ms": resource["process_wall_ms"],
                       "receipt": receipt, "receipt_sha256": hashlib.sha256(raw).hexdigest(),
                       "resource_receipt": resource_receipt, "resource_receipt_sha256": resource_digest,
                       **{field: resource[field] for field in RESOURCE_FIELDS},
                       "resource_unavailable_reason": resource["resource_unavailable_reason"],
                       "peak_rss_unavailable_reason": resource["peak_rss_unavailable_reason"]}
                if outcome == "passed" and match and match[1].decode() == native_mode and int(match[2]) == manifest["file_count"]:
                    row.update(index_prep_ms=float(match[4]), directories=int(match[3]))
                elif outcome == "passed":
                    row.update(outcome="failed", reason="missing-or-mismatched-native-probe-receipt")
                stream.write(json.dumps(row, allow_nan=False) + "\n")
                stream.flush()
                records.append(row)
    groups = []
    for mode in args.modes:
        rows = [row for row in records if row["mode"] == mode]
        passed = [row for row in rows if row["outcome"] == "passed"]
        values = sorted(row["index_prep_ms"] for row in rows if row["outcome"] == "passed")
        groups.append({"mode": mode, "attempted": len(rows), "passed": len(values),
                       "failed": len(rows) - len(values),
                       "p50_ms": median(values) if values else None,
                       "p95_ms": values[math.ceil(len(values) * .95) - 1] if values else None,
                       "has_30_valid_observations": len(values) >= 30,
                       "process_resources_successful": resource_stats(passed),
                       "process_resources_all_attempts": resource_stats(rows),
                       "has_30_resource_observations": {
                           field: sum(row.get(field) is not None for row in passed) >= 30
                           for field in RESOURCE_FIELDS}})
    summary = {**metadata, "cohorts": groups}
    write_json(output / "summary.json", summary)
    print(json.dumps(summary, ensure_ascii=False, indent=2))
    return int(any(row["outcome"] != "passed" for row in records))


if __name__ == "__main__":
    sys.exit(main())
