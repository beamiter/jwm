#!/usr/bin/env python3
"""Summarize observed search trials against the exact corpus manifest."""

import argparse
from collections import Counter, defaultdict
import hashlib
import json
import math
from pathlib import Path
from statistics import median
import sys


GROUP = (
    "app", "app_version", "os", "machine", "filesystem", "display", "locale",
    "build", "recording", "surface", "index_state", "os_cache", "timeout_ms",
)
TIMES = ("first_correct_ms", "both_correct_ms", "verified_open_ms")


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def duration(value):
    return type(value) in (int, float) and 0 <= value <= 10**9


def label(value):
    return isinstance(value, str) and bool(value.strip()) and value == value.strip()


def reference(manifest):
    require(isinstance(manifest, dict), "expected a fixture manifest object")
    require(manifest.get("schema") == "jwm-search-task-fixture-1", "wrong fixture schema")
    names = manifest.get("target_paths")
    require(isinstance(names, dict) and len(names) == 2, "expected two duplicate paths")
    require(type(manifest.get("file_count")) is int
            and manifest["file_count"] in (10_000, 100_000), "unsupported fixture size")
    require(manifest.get("root") == "search-root" and label(manifest.get("query")),
            "invalid fixture scope or query")
    hashes = {}
    for name, proof in names.items():
        require(label(name) and all(part not in ("", ".", "..") for part in name.split("/"))
                and isinstance(proof, dict), "invalid target proof")
        content = proof.get("content")
        require(isinstance(content, str), "missing expected target content")
        digest = hashlib.sha256(content.encode("utf-8")).hexdigest()
        require(digest == proof.get("sha256"), "target content/hash mismatch in manifest")
        hashes[name] = digest
    require(len(set(hashes.values())) == 2, "target proofs must distinguish duplicates")
    require(len({name.rsplit("/", 1)[-1] for name in hashes}) == 1
            and all(manifest["query"] in name.rsplit("/", 1)[-1] for name in hashes),
            "fixture paths do not carry the same matching filename")
    return hashes


def evaluate(row, manifest, targets):
    if row.get("outcome") in ("unsupported", "timeout"):
        return row["outcome"]
    if row.get("outcome") != "observed":
        return "unverified-outcome"
    if row.get("query") != manifest["query"] or row.get("scope") != manifest["root"]:
        return "scope-or-query-mismatch"
    if row.get("mode") != "recursive-filename-substring":
        return "wrong-search-mode"
    seen = row.get("result_paths")
    if not isinstance(seen, list) or not all(label(p) for p in seen):
        return "missing-result-evidence"
    if Counter(seen) != Counter(targets.keys()):
        return "incorrect-result-set"
    if row.get("paths_distinguishable") is not True:
        return "ambiguous-duplicates"
    selected = row.get("expected_target")
    if not isinstance(selected, str) or selected not in targets:
        return "invalid-target"
    if row.get("opened_path") != selected or row.get("opened_sha256") != targets[selected]:
        return "wrong-or-unverified-open"
    timing = [row.get(k) for k in TIMES]
    if not all(duration(v) for v in timing) or timing != sorted(timing) or timing[-1] > row["timeout_ms"]:
        return "invalid-timing"
    if type(row.get("actions")) is not int or not 1 <= row["actions"] <= 10_000:
        return "invalid-action-count"
    prep = row.get("index_prep_ms")
    if prep is not None and not duration(prep):
        return "invalid-index-prep"
    return "passed"


def stats(values):
    if not values:
        return None
    values = sorted(values)
    return {
        "count": len(values),
        "median": median(values),
        "p95_nearest_rank": values[math.ceil(0.95 * len(values)) - 1],
    }


def summarize(manifest, rows):
    targets = reference(manifest)
    groups = defaultdict(list)
    ids = set()
    for row in rows:
        require(isinstance(row, dict), "expected a trial object")
        trial = row.get("trial")
        require(label(trial) and trial not in ids, "missing or duplicate trial id")
        ids.add(trial)
        require(all(label(row.get(k)) for k in GROUP[:-1]), f"{trial}: missing cohort metadata")
        require(duration(row.get("timeout_ms")) and row["timeout_ms"] > 0, f"{trial}: invalid timeout")
        require(row.get("evidence") in ("observed", "synthetic"), f"{trial}: invalid evidence class")
        require(row.get("evidence") == "synthetic" or label(row.get("receipt")),
                f"{trial}: observed trial needs a receipt reference")
        group = tuple(row[k] for k in GROUP) + (row["evidence"],)
        groups[group].append((row, evaluate(row, manifest, targets)))
    require(groups, "no recorded trials")
    out = []
    for group, outcomes in sorted(groups.items()):
        passed = [row for row, result in outcomes if result == "passed"]
        failures = [{"trial": row["trial"], "reason": result} for row, result in outcomes if result != "passed"]
        out.append({
            "cohort": dict(zip(GROUP + ("evidence",), group)),
            "recorded": len(outcomes),
            "passed": len(passed),
            "failures": failures,
            "has_30_verified_observations": len(passed) >= 30 and group[-1] == "observed",
            **{k: stats([row[k] for row in passed]) for k in TIMES + ("actions",)},
            "index_prep_ms": stats([row["index_prep_ms"] for row in passed
                                    if row.get("index_prep_ms") is not None]),
        })
    return {"schema": "jwm-search-trial-summary-1", "file_count": manifest["file_count"], "cohorts": out}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("manifest", type=Path)
    parser.add_argument("trials", type=Path, help="JSON Lines, one trial per line")
    args = parser.parse_args()
    try:
        manifest = json.loads(args.manifest.read_text(encoding="utf-8"))
        with args.trials.open(encoding="utf-8") as stream:
            result = summarize(manifest, (json.loads(line) for line in stream if line.strip()))
    except (ValueError, OSError) as error:
        print(f"Invalid search evidence: {error}", file=sys.stderr)
        return 2
    print(json.dumps(result, ensure_ascii=False, indent=2, allow_nan=False))
    return int(any(group["failures"] for group in result["cohorts"]))


if __name__ == "__main__":
    sys.exit(main())
