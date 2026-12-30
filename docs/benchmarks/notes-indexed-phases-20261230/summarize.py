"""Validate exact paired Notes worker receipts; report phases, not GUI latency."""
import argparse
import json
import math
import statistics
from pathlib import Path

COUNTS = {"x": 2047, "z": 4, "q": 0}
PHASES = ("setup_ms", "reconcile_ms", "query_ms", "commit_ms")


def number(value, *, positive=False):
    if type(value) not in (float, int) or not math.isfinite(value) or value < 0 or (positive and value == 0):
        raise ValueError("invalid timing")
    return value


def stats(values):
    return {"n": len(values), "p50": statistics.median(values),
            "p95": sorted(values)[math.ceil(.95 * len(values))-1]}


def summarize(lines):
    groups = {q: {} for q in COUNTS}
    for line in lines:
        # libtest puts its test name on the first nocapture output line.
        line = line.removeprefix("test notes_search::tests::benchmark_indexed_scan_phases ... ")
        if not line.startswith("NOTES_PHASES,"):
            continue
        _, index, payload = line.split(",", 2)
        i, record = int(index), json.loads(payload)
        q = record["query"]
        if q not in groups or i not in range(16) or i in groups[q]:
            raise ValueError("unexpected or duplicate pair")
        count = COUNTS[q]
        control = i % 4 >= 2
        if (record["matches"] != count or record["control"] is not control
                or record["warmup"] is not (i < 4)):
            raise ValueError("incorrect matched fixture")
        for key in ("baseline_ms", "candidate_ms"):
            number(record[key], positive=True)
        phases = record["phases"]
        if control:
            if phases is not None:
                raise ValueError("A/A control was profiled")
        else:
            if not isinstance(phases, dict):
                raise ValueError("missing phase profile")
            total = sum(number(phases[key]) for key in PHASES)
            sampled = number(phases["validation_sample_ms"])
            if (total > record["candidate_ms"] or sampled > phases["query_ms"]
                    or phases["validation_attempts"] != count
                    or phases["validation_samples"] != min(count, 4) + max(count-1, 0)//32
                    or (count == 0 and sampled != 0)):
                raise ValueError("invalid phase or sample boundary")
        groups[q][i] = record
    result = {}
    for q, pairs in groups.items():
        if set(pairs) != set(range(16)):
            raise ValueError("incomplete paired experiment")
        ab = [r for i, r in pairs.items() if i >= 4 and not r["control"]]
        aa = [r for i, r in pairs.items() if i >= 4 and r["control"]]
        phase_samples = [r["phases"] for r in ab]
        summary = {
            "matches": COUNTS[q],
            "profile_overhead_pair_delta_ms": stats([r["candidate_ms"]-r["baseline_ms"] for r in ab]),
            "unprofiled_repeat_pair_delta_ms": stats([r["candidate_ms"]-r["baseline_ms"] for r in aa]),
            "profiled_total_ms": stats([r["candidate_ms"] for r in ab]),
            "phase_ms": {key: stats([p[key] for p in phase_samples]) for key in PHASES},
            "validation_samples_per_run": phase_samples[0]["validation_samples"],
            "validation_sample_ms": stats([p["validation_sample_ms"] for p in phase_samples]),
        }
        if COUNTS[q]:
            summary["validation_sample_mean_us"] = stats([
                1000*p["validation_sample_ms"]/p["validation_samples"] for p in phase_samples])
        result[q] = summary
    return {"scope": "real indexed worker in Rust test harness; not GUI; sampled validation is not aggregate validation time",
            "queries": result}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("log", type=Path)
    args = parser.parse_args()
    print(json.dumps(summarize(args.log.read_text().splitlines()), indent=2))
