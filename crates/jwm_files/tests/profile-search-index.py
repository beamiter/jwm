#!/usr/bin/env python3
"""Repeat the existing fresh-process index probe; never treat it as UI latency."""

import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import re
from statistics import median
import subprocess
import sys
import time


def write_json(path, value):
    path.write_text(json.dumps(value, ensure_ascii=False, indent=2, allow_nan=False) + "\n",
                    encoding="utf-8")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--manifest", type=Path, required=True)
    parser.add_argument("--test-binary", type=Path, required=True,
                        help="release jwm_files test executable from cargo test --no-run")
    parser.add_argument("--output", type=Path, required=True, help="new evidence directory")
    parser.add_argument("--samples", type=int, default=30)
    parser.add_argument("--timeout-seconds", type=float, default=120)
    parser.add_argument("--modes", nargs="+", choices=("walk", "watch", "build", "attach"),
                        default=["attach"])
    args = parser.parse_args()
    if args.samples < 1 or args.timeout_seconds <= 0:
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
    }
    write_json(output / "metadata.json", metadata)
    records = []
    with (output / "trials.jsonl").open("x", encoding="utf-8") as stream:
        for repetition in range(args.samples):
            shift = repetition % len(args.modes)
            for mode in args.modes[shift:] + args.modes[:shift]:
                env["JWM_FILE_SEARCH_PROFILE_MODE"] = mode
                trial = f"{mode}-{repetition + 1:03d}"
                cmd = [str(binary), "index_worker::tests::search_build_breakdown",
                       "--exact", "--ignored", "--nocapture", "--test-threads=1"]
                started = time.monotonic()
                try:
                    result = subprocess.run(cmd, env=env, capture_output=True,
                                            timeout=args.timeout_seconds, check=False)
                    raw = result.stdout + b"\n--- stderr ---\n" + result.stderr
                    returncode = result.returncode
                    outcome = "passed" if returncode == 0 else "failed"
                except subprocess.TimeoutExpired as error:
                    raw = (error.stdout or b"") + b"\n--- stderr ---\n" + (error.stderr or b"")
                    returncode, outcome = None, "timeout"
                receipt = f"raw/{trial}.log"
                (output / receipt).write_bytes(raw)
                match = re.search(rb"search-build-profile mode=(\w+) files=(\d+) dirs=(\d+) fresh-process-ms=([0-9.]+)", raw)
                row = {"trial": trial, "mode": mode, "outcome": outcome,
                       "returncode": returncode, "process_wall_ms": (time.monotonic() - started) * 1000,
                       "receipt": receipt, "receipt_sha256": hashlib.sha256(raw).hexdigest()}
                if outcome == "passed" and match and match[1].decode() == mode and int(match[2]) == manifest["file_count"]:
                    row.update(index_prep_ms=float(match[4]), directories=int(match[3]))
                elif outcome == "passed":
                    row.update(outcome="failed", reason="missing-or-mismatched-native-probe-receipt")
                stream.write(json.dumps(row, allow_nan=False) + "\n")
                stream.flush()
                records.append(row)
    groups = []
    for mode in args.modes:
        rows = [row for row in records if row["mode"] == mode]
        values = sorted(row["index_prep_ms"] for row in rows if row["outcome"] == "passed")
        groups.append({"mode": mode, "attempted": len(rows), "passed": len(values),
                       "failed": len(rows) - len(values),
                       "p50_ms": median(values) if values else None,
                       "p95_ms": values[math.ceil(len(values) * .95) - 1] if values else None,
                       "has_30_valid_observations": len(values) >= 30})
    summary = {**metadata, "cohorts": groups}
    write_json(output / "summary.json", summary)
    print(json.dumps(summary, ensure_ascii=False, indent=2))
    return int(any(row["outcome"] != "passed" for row in records))


if __name__ == "__main__":
    sys.exit(main())
