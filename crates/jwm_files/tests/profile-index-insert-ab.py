#!/usr/bin/env python3
"""Paired component experiment: identical index semantics, alternate insert bind style."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import runpy
from statistics import median


def main():
    p = argparse.ArgumentParser(description=__doc__)
    for name in ("manifest", "test-binary", "output"):
        p.add_argument("--" + name, type=Path, required=True)
    a = p.parse_args()
    manifest_raw = a.manifest.read_bytes()
    fixture = json.loads(manifest_raw)
    n = fixture["file_count"]
    if n not in (10000, 100000) or fixture["root"] != "search-root":
        p.error("expected the two canonical fixture sizes")
    a.output.mkdir(mode=0o700)
    logs = a.output / "raw"
    logs.mkdir(mode=0o700)
    probe = runpy.run_path(str(Path(__file__).with_name("profile-search-index.py")))["run_probe"]
    env = dict(os.environ, JWM_FILE_SEARCH_PILOT_ROOT=str(a.manifest.parent / "search-root"),
               JWM_FILE_SEARCH_PROFILE_FILES=str(n), JWM_FILE_SEARCH_PROFILE_MODE="attach")
    cmd = [str(a.test_binary), "index_worker::tests::search_build_breakdown", "--exact",
           "--ignored", "--nocapture", "--test-threads=1"]
    rows = []
    for pair in range(1, 33):
        order = ("one-at-a-time", "multirow") if pair % 2 else ("multirow", "one-at-a-time")
        for mode in order:
            env["JWM_FILES_BENCHMARK_MULTIROW_INSERT"] = str(int(mode == "multirow"))
            raw, code, outcome, cost = probe(cmd, env, 20, logs)
            name = f"{pair:02d}-{mode}.log"
            (logs / name).write_bytes(raw)
            m = re.search(rb"search-build-profile mode=attach files=(\d+) dirs=(\d+) fresh-process-ms=([0-9.]+)", raw)
            ok = outcome == "passed" and m is not None and int(m[1]) == n
            row = {"pair":pair, "order":order, "mode":mode, "evidence":name,
                   "evidence_sha256":hashlib.sha256(raw).hexdigest(),
                   "attach_ms":float(m[3]) if ok else None, "outcome":outcome if ok else "failed",
                   "exit_code":code, "process_peak_rss_kib":cost.get("process_peak_rss_kib")}
            rows.append(row)
            with (a.output / "trials.jsonl").open("a", encoding="utf-8") as out:
                out.write(json.dumps(row) + "\n")
    summary = {"manifest_sha256":hashlib.sha256(manifest_raw).hexdigest(),
               "test_binary_sha256":hashlib.sha256(a.test_binary.read_bytes()).hexdigest(),
               "file_count":n, "protocol":"warm corpus; alternate fresh worker process; component attach only",
               "groups":{}}
    for mode in ("one-at-a-time","multirow"):
        samples=[r["attach_ms"] for r in rows if r["mode"]==mode and r["attach_ms"] is not None]
        summary["groups"][mode]={"passed":len(samples),"p50_ms":median(samples) if samples else None}
    (a.output / "summary.json").write_text(json.dumps(summary,indent=2) + "\n")
    return int(any(x["passed"] != 32 for x in summary["groups"].values()))


if __name__ == "__main__":
    raise SystemExit(main())
