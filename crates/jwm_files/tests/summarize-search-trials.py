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
BOUND_GROUP = ("corpus_file_count", "manifest_sha256", "timing_method", "run_id", "open_flow",
               "post_validation_timeout_ms")
TIMES = ("first_correct_ms", "both_correct_ms", "verified_open_ms")


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def duration(value):
    return type(value) in (int, float) and 0 <= value <= 10**9


def label(value):
    return isinstance(value, str) and bool(value.strip()) and value == value.strip()


def digest(value):
    return isinstance(value, str) and len(value) == 64 and set(value) <= set("0123456789abcdef")


def check_receipt(row, evidence_root):
    """Check the referenced bytes, not whether a recording proves its claims."""
    name = row.get("receipt")
    require(label(name), f"{row['trial']}: missing receipt reference")
    relative = Path(name)
    require(not relative.is_absolute() and all(p not in ("", ".", "..") for p in name.split("/")),
            f"{row['trial']}: receipt must be a contained relative path")
    path = (evidence_root / relative).resolve(strict=True)
    require(path.is_relative_to(evidence_root) and path.is_file(),
            f"{row['trial']}: receipt escapes evidence root or is not a file")
    expected = row.get("receipt_sha256")
    require(digest(expected), f"{row['trial']}: missing or invalid receipt_sha256")
    require(hashlib.sha256(path.read_bytes()).hexdigest() == expected,
            f"{row['trial']}: receipt SHA256 mismatch")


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
    if row.get("outcome") in ("not_run", "failed", "unsupported", "driver_interrupted"):
        return row["outcome"] if label(row.get("reason")) else "missing-outcome-reason"
    if row.get("outcome") == "timeout":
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


def summarize(manifest, rows, *, manifest_sha256=None, evidence_root=None,
              require_comparative=False):
    targets = reference(manifest)
    if evidence_root is not None:
        evidence_root = Path(evidence_root).resolve(strict=True)
        require(evidence_root.is_dir(), "evidence root must be a directory")
    require(not require_comparative or evidence_root is not None,
            "--require-comparative needs --evidence-root")
    groups = defaultdict(list)
    ids = set()
    checked_receipts = set()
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
        if require_comparative:
            require(all(key in row for key in BOUND_GROUP), f"{trial}: missing bound cohort metadata")
        if "corpus_file_count" in row:
            require(type(row["corpus_file_count"]) is int
                    and row["corpus_file_count"] == manifest["file_count"],
                    f"{trial}: corpus file count mismatch")
        if "manifest_sha256" in row:
            require(digest(row["manifest_sha256"]) and digest(manifest_sha256)
                    and row["manifest_sha256"] == manifest_sha256,
                    f"{trial}: corpus manifest SHA256 mismatch")
        for key in ("timing_method", "run_id", "open_flow"):
            if key in row:
                require(label(row[key]), f"{trial}: invalid {key}")
        if "post_validation_timeout_ms" in row:
            require(duration(row["post_validation_timeout_ms"]) and row["post_validation_timeout_ms"] > 0,
                    f"{trial}: invalid post_validation_timeout_ms")
        if row.get("outcome") == "driver_interrupted":
            require(label(row.get("reason")) and row.get("query_started") == "unknown",
                    f"{trial}: driver_interrupted needs a reason and query_started=unknown")
            require(not any(key in row for key in TIMES + ("actions",)),
                    f"{trial}: driver_interrupted cannot claim task timings or actions")
        if evidence_root is not None and row["evidence"] == "observed":
            check_receipt(row, evidence_root)
            checked_receipts.add(trial)
        group = tuple(row[k] for k in GROUP) + (row["evidence"],) + tuple(row.get(k) for k in BOUND_GROUP)
        groups[group].append((row, evaluate(row, manifest, targets)))
    require(groups, "no recorded trials")
    out = []
    # Legacy and bound cohorts can coexist; their optional numeric/string fields
    # need an explicit, stable sort key rather than comparisons against None.
    for group, outcomes in sorted(groups.items(), key=lambda item: tuple(str(v) for v in item[0])):
        cohort = dict(zip(GROUP + ("evidence",) + BOUND_GROUP, group))
        passed = [row for row, result in outcomes if result == "passed"]
        failures = [{"trial": row["trial"], "reason": result,
                     **({"detail": row["reason"]} if label(row.get("reason")) else {})}
                    for row, result in outcomes if result != "passed"]
        counts = Counter(result for _, result in outcomes)
        # An unavailable state is not an executed query and is never a zero-error
        # result. Incorrect results, bad opens, crashes and timeouts are attempts.
        attempted = [(row, result) for row, result in outcomes
                     if result not in ("unsupported", "not_run", "driver_interrupted")]
        errors = len(attempted) - len(passed)
        interruptions = counts["driver_interrupted"]
        count_complete = not interruptions
        known_error_rate = errors / len(attempted) if attempted else None
        target_counts = {name: sum(row["expected_target"] == name for row in passed) for name in targets}
        balanced = all(count >= 15 for count in target_counts.values())
        sample_ready = len(passed) >= 30 and cohort["evidence"] == "observed"
        integrity_checked = all(row["trial"] in checked_receipts for row, _ in outcomes)
        comparative_issues = []
        if not sample_ready:
            comparative_issues.append("fewer-than-30-successful-observed-trials")
        if not balanced:
            comparative_issues.append("fewer-than-15-successes-for-each-duplicate")
        if any(cohort[key] is None for key in BOUND_GROUP):
            comparative_issues.append("missing-bound-cohort-metadata")
        if not integrity_checked:
            comparative_issues.append("receipt-integrity-not-checked")
        if interruptions:
            comparative_issues.append("driver-interruption-unclassified-query")
        out.append({
            "cohort": cohort,
            "recorded": len(outcomes),
            "attempted": len(attempted),
            "attempt_count_complete": count_complete,
            "total_attempted": len(attempted) if count_complete else None,
            "passed": len(passed),
            "failed_attempts": errors,
            "error_rate": known_error_rate if count_complete else None,
            "error_rate_denominator": ("attempted queries; excludes unsupported and not_run" if count_complete else
                                       "unknown total; attempted counts only confirmed recorded queries"),
            "known_attempt_error_rate": known_error_rate,
            "driver_interruptions": interruptions,
            "timeouts": counts["timeout"],
            "unsupported": counts["unsupported"],
            "not_run": counts["not_run"],
            "outcome_counts": dict(sorted(counts.items())),
            "failures": failures,
            "all_trials_passed": not failures,
            "successful_targets": target_counts,
            "has_30_verified_observations": sample_ready,
            "has_15_observations_per_target": balanced and cohort["evidence"] == "observed",
            "receipt_integrity_checked": integrity_checked,
            "comparative_ready": not comparative_issues,
            "comparative_issues": comparative_issues,
            **{k: stats([row[k] for row in passed]) for k in TIMES + ("actions",)},
            "index_prep_ms": stats([row["index_prep_ms"] for row in passed
                                    if row.get("index_prep_ms") is not None]),
            "index_prep_ms_all_attempts": stats([row["index_prep_ms"] for row, _ in attempted
                                                 if duration(row.get("index_prep_ms"))]),
        })
    return {"schema": "jwm-search-trial-summary-1", "file_count": manifest["file_count"],
            "manifest_sha256": manifest_sha256, "require_comparative": require_comparative,
            "evidence_check_scope": "Receipt file containment and SHA256 only; recording semantics require review.",
            "cohorts": out}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("manifest", type=Path)
    parser.add_argument("trials", type=Path, help="JSON Lines, one trial per line")
    parser.add_argument("--evidence-root", type=Path,
                        help="verify contained receipt paths and their receipt_sha256 values")
    parser.add_argument("--require-comparative", action="store_true",
                        help="require bound observed evidence including open_flow and post-validation timeout, 30 successes and 15 per duplicate in every cohort")
    args = parser.parse_args()
    try:
        manifest_bytes = args.manifest.read_bytes()
        manifest = json.loads(manifest_bytes.decode("utf-8"))
        with args.trials.open(encoding="utf-8") as stream:
            result = summarize(manifest, (json.loads(line) for line in stream if line.strip()),
                               manifest_sha256=hashlib.sha256(manifest_bytes).hexdigest(),
                               evidence_root=args.evidence_root, require_comparative=args.require_comparative)
    except (ValueError, OSError) as error:
        print(f"Invalid search evidence: {error}", file=sys.stderr)
        return 2
    print(json.dumps(result, ensure_ascii=False, indent=2, allow_nan=False))
    return int(any(group["failures"] or (args.require_comparative and not group["comparative_ready"])
                   for group in result["cohorts"]))


if __name__ == "__main__":
    sys.exit(main())
