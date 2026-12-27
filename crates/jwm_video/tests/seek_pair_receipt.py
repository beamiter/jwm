"""Strict diagnostic comparison of scale admission vs direct MPRIS seeking."""
import math
import statistics

ARMS = ("mpris", "scale")
DIRECTIONS = ((10, 60), (60, 10))
# ABBA within each direction, repeated three times.
PLAN = tuple((start, target, arm) for start, target in DIRECTIONS
             for _ in range(3) for arm in ("mpris", "scale", "scale", "mpris"))


def summarize(receipts):
    if len(receipts) != len(PLAN):
        raise ValueError("incomplete seek matrix")
    groups = {}
    for index, ((start, target, arm), row) in enumerate(zip(PLAN, receipts)):
        expected = {"index": index, "start_frame": start, "target_frame": target,
                    "arm": arm, "observed_frame": target, "source": 0,
                    "position_us": target * 40_000, "paused": True,
                    "same_track": True, "same_window": True}
        if any(type(row.get(k)) is not type(v) or row[k] != v for k, v in expected.items()):
            raise ValueError(f"wrong seek receipt {index}")
        clocks = [row.get(k) for k in ("dispatch_ms", "position_ready_ms", "sample_start_ms",
                                      "sample_end_ms", "verified_ms")]
        if any(type(v) not in (int, float) or not math.isfinite(v) for v in clocks):
            raise ValueError("invalid clock")
        if not 0 <= clocks[0] <= clocks[1] <= clocks[2] <= clocks[3] <= clocks[4]:
            raise ValueError("inconsistent clock order")
        groups.setdefault(f"{start}-{target}-{arm}", []).append({
            "verified": clocks[-1], "position_ready": clocks[1],
            "matching_sample": clocks[3]-clocks[2],
        })
    def summary(values):
        return {"p50_ms": statistics.median(values),
                "p95_nearest_rank_ms": sorted(values)[math.ceil(.95 * len(values))-1]}

    return {key: {"count": len(values), **summary([row["verified"] for row in values]),
                  "position_ready": summary([row["position_ready"] for row in values]),
                  "matching_sample": summary([row["matching_sample"] for row in values])}
            for key, values in groups.items()}


def compare_observers(import_report, xgetimage_report):
    """Both arms must independently prove the same full fixture matrix."""
    import re
    for key in ("binary_sha256", "source_sha256"):
        digest = import_report.get(key)
        if not isinstance(digest, str) or not re.fullmatch(r"[0-9a-f]{64}", digest):
            raise ValueError("missing exact input/build digest")
        if xgetimage_report.get(key) != digest:
            raise ValueError("different input or build")
    result = {}
    for expected, report in (("import", import_report), ("xgetimage", xgetimage_report)):
        if report.get("capture_backend") != expected:
            raise ValueError("incorrect observer identity")
        summary = summarize(report["receipts"])
        if report.get("summary") != summary:
            raise ValueError("receipt summary differs")
        result[expected] = summary
    return result


if __name__ == "__main__":
    import argparse
    import json
    from pathlib import Path
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("import_report", type=Path)
    parser.add_argument("xgetimage_report", type=Path)
    args = parser.parse_args()
    print(json.dumps(compare_observers(json.loads(args.import_report.read_text()),
                                       json.loads(args.xgetimage_report.read_text())), indent=2))
