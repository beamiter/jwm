#!/usr/bin/env python3
"""Audit paired phase timings from the isolated, non-comparative Files pilot."""

import hashlib
import json
from pathlib import Path
import re
import sys

PHASES = (
    "attach-entered", "root-construction-started", "root-construction-finished",
    "prepare-started", "prepare-succeeded", "ready-consumed", "query-started",
    "query-succeeded", "rows-applied",
)
PREFIX = "jwm-files-search-phase-v1 "


def parse_phases(output):
    pairs = []
    for line in output.splitlines():
        if line.startswith(PREFIX):
            match = re.fullmatch(PREFIX + r"([a-z-]+) ([0-9]{1,19})", line)
            if not match:
                raise ValueError("Malformed phase record")
            pairs.append((match[1], int(match[2])))
    if tuple(phase for phase, _ in pairs) != PHASES:
        raise ValueError("Phase sequence incomplete, repeated, or out of order")
    clock = [stamp for _, stamp in pairs]
    if clock != sorted(clock):
        raise ValueError("Phase timestamps are not monotonic")
    return dict(pairs)


def safe_member(directory, name, pattern):
    if not isinstance(name, str) or not re.fullmatch(pattern, name):
        raise ValueError("Unexpected evidence filename")
    path = directory / name
    if path.is_symlink() or not path.is_file():
        raise ValueError("Evidence member is missing or a symlink")
    return path


def audit(root):
    index = json.loads((root / "index.json").read_text(encoding="utf-8"))
    if index["unfinished_states"] or len(index["states"]) != 2:
        raise ValueError("Expected both diagnostic cohorts")
    out = []
    sizes = set()
    for state in index["states"]:
        size = state["file_count"]
        if size not in (10000, 100000) or size in sizes or state["surface"] != "fresh":
            raise ValueError("Unexpected diagnostic cohort")
        sizes.add(size)
        if not re.fullmatch(r"[0-9]{2}-jwm-files-" + str(size) + "-fresh", state["directory"]):
            raise ValueError("Unexpected cohort path")
        cohort = root / state["directory"]
        if cohort.is_symlink():
            raise ValueError("Unexpected linked cohort")
        groups = state["summary"]["cohorts"]
        if len(groups) != 1 or groups[0]["passed"] != 2 or not groups[0]["all_trials_passed"]:
            raise ValueError("Pilot needs two validator-confirmed opens per size")
        trials = [json.loads(line) for line in (cohort / "trials.jsonl").read_text(encoding="utf-8").splitlines()]
        if len(trials) != 2 or len({r["opened_path"] for r in trials}) != 2:
            raise ValueError("Both duplicate targets must be opened")
        used_logs = set()
        for row in trials:
            trace = safe_member(cohort, row["receipt"], r"jwm-files-fresh-[0-9]{3}\.trace\.json").read_bytes()
            if hashlib.sha256(trace).hexdigest() != row["receipt_sha256"]:
                raise ValueError("Trace hash mismatch")
            events = json.loads(trace)["events"]
            ready = [event["log"] for event in events if event["event"] == "application-ready"]
            if len(ready) != 1 or ready[0] in used_logs:
                raise ValueError("Fresh trial must bind to exactly one unique application log")
            used_logs.add(ready[0])
            path = safe_member(cohort, ready[0], r"application-[0-9]+\.log")
            phase = parse_phases(path.read_text(encoding="utf-8"))
            out.append({
                "corpus_files": size, "receipt_sha256": row["receipt_sha256"], "app_log": path.name,
                "app_log_sha256": hashlib.sha256(path.read_bytes()).hexdigest(),
                "phase_ns": phase,
                "attach_to_ready_ms": (phase["ready-consumed"] - phase["attach-entered"]) / 1e6,
                "prepare_ms": (phase["prepare-succeeded"] - phase["prepare-started"]) / 1e6,
                "query_worker_ms": (phase["query-succeeded"] - phase["query-started"]) / 1e6,
                "query_to_rows_applied_ms": (phase["rows-applied"] - phase["query-started"]) / 1e6,
                "fallback_click": any(event.get("action") ==
                    "focus the already verified native selection for Return" for event in events),
            })
    return {"schema": "jwm-files-search-phases-diagnostic-1",
            "notice": "Instrumented synthetic pilot only; not a comparative or physical-presentation result.",
            "samples": out}


def self_test():
    def records(phases, stamps):
        return "\n".join(PREFIX + f"{p} {t}" for p, t in zip(phases, stamps))
    good = records(PHASES, range(len(PHASES)))
    if list(parse_phases("irrelevant\n" + good)) != list(PHASES):
        raise RuntimeError("Valid fixture rejected")
    bad = [
        records(PHASES, [0] * 7 + [2, 1]),
        records(PHASES[:-1], range(len(PHASES))),
        good + "\n" + PREFIX + "rows-applied 99",
        good.replace("rows-applied 8", "rows-applied nonnumeric"),
        good.replace("rows-applied 8", "unknown 8"),
        records(PHASES[::-1], range(len(PHASES))),
    ]
    for value in bad:
        try:
            parse_phases(value)
        except ValueError:
            continue
        raise RuntimeError("Invalid fixture accepted")
    print("phase parser: seven positive and negative fixtures passed")


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit("usage: audit-native-file-phases.py --self-test|PILOT_OUTPUT")
    if sys.argv[1] == "--self-test":
        self_test()
    else:
        print(json.dumps(audit(Path(sys.argv[1])), indent=2))
