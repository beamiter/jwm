#!/usr/bin/env python3
"""Paired component experiment: identical index semantics, compare maintained FTS to no FTS with exact scans."""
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
    first_failure = None
    expected_queries = [
        ("sparse-path", 1), ("sparse-rank", 1), ("miss", 1),
        ("dense-path", 1), ("dense-path", 2), ("dense-rank", 1), ("dense-rank", 2),
        ("directory", 1), ("directory", 2),
    ]
    for pair in range(1, 33):
        order = ("indexed", "direct-scan") if pair % 2 else ("direct-scan", "indexed")
        for mode in order:
            env["JWM_FILES_BENCHMARK_DIRECT_SCAN"] = str(int(mode == "direct-scan"))
            raw, code, outcome, cost = probe(cmd, env, 20, logs)
            name = f"{pair:02d}-{mode}.log"
            (logs / name).write_bytes(raw)
            m = re.search(rb"search-build-profile mode=attach files=(\d+) dirs=(\d+) fresh-process-ms=([0-9.]+)", raw)
            ok = outcome == "passed" and m is not None and int(m[1]) == n
            row = {"pair":pair, "order":order, "mode":mode, "evidence":name,
                   "evidence_sha256":hashlib.sha256(raw).hexdigest(),
                   "attach_ms":float(m[3]) if ok else None, "outcome":outcome if ok else "failed",
                   "exit_code":code, "process_peak_rss_kib":cost.get("process_peak_rss_kib")}
            queries = [{"name": label.decode(), "page": int(page), "ms": float(ms),
                        "checksum": checksum.decode()} for label, page, ms, checksum in re.findall(
                rb"search-strategy-query ([a-z-]+) page=(\d+) ms=([0-9.]+) checksum=([0-9a-f]{16})", raw)]
            row["queries"] = queries
            if [(q["name"], q["page"]) for q in queries] != expected_queries:
                row["outcome"] = "failed"
                row["attach_ms"] = None
            if row["outcome"] != "passed" and first_failure is None:
                first_failure = name
                print(f"first invalid sample {name}: {raw[-3000:].decode(errors='replace')}", flush=True)
            rows.append(row)
            with (a.output / "trials.jsonl").open("a", encoding="utf-8") as out:
                out.write(json.dumps(row) + "\n")
    for a1, a2 in zip(rows[::2], rows[1::2], strict=True):
        signature = lambda row: [(q["name"], q["page"], q["checksum"]) for q in row["queries"]]
        if signature(a1) != signature(a2):
            raise ValueError(f"mismatched page identity for pair {a1['pair']}")
    summary = {"manifest_sha256":hashlib.sha256(manifest_raw).hexdigest(),
               "test_binary_sha256":hashlib.sha256(a.test_binary.read_bytes()).hexdigest(),
               "file_count":n, "protocol":"warm corpus; alternate fresh worker process; time attach and nine ordered query pages",
               "groups":{}}
    for mode in ("indexed","direct-scan"):
        samples=[r["attach_ms"] for r in rows if r["mode"]==mode and r["attach_ms"] is not None]
        summary["groups"][mode]={"passed":len(samples),"p50_ms":median(samples) if samples else None}
    (a.output / "summary.json").write_text(json.dumps(summary,indent=2) + "\n")
    return int(any(x["passed"] != 32 for x in summary["groups"].values()))


if __name__ == "__main__":
    raise SystemExit(main())
