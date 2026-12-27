"""Compare two builds through the same native slider route and observer."""
import json
import math
from pathlib import Path
import re
import statistics

from seek_pair_receipt import summarize

ORDER = ("baseline", "candidate", "candidate", "baseline")


def compare(reports):
    if len(reports) != len(ORDER):
        raise ValueError("four complete ABBA sessions required")
    source = None
    binaries = {}
    values = {}
    for arm, report in zip(ORDER, reports):
        if report.get("capture_backend") != "xgetimage":
            raise ValueError("wrong capture backend")
        digest = report.get("source_sha256")
        binary = report.get("binary_sha256")
        if any(not isinstance(d, str) or not re.fullmatch(r"[0-9a-f]{64}", d)
               for d in (digest, binary)):
            raise ValueError("missing exact input or binary")
        if source is None:
            source = digest
        if digest != source or binaries.setdefault(arm, binary) != binary:
            raise ValueError("fixture or build changed within pair")
        if report.get("summary") != summarize(report["receipts"]):
            raise ValueError("session receipt mismatch")
        burst = report.get("burst", {})
        expected_burst = dict(submissions=20, start_frame=10, target_frame=60,
                              observed_frame=60, source=0, position_us=2_400_000,
                              paused=True, same_track=True, same_window=True, stable_final=True)
        if any(type(burst.get(k)) is not type(v) or burst[k] != v
               for k, v in expected_burst.items()):
            raise ValueError("missing exact burst final receipt")
        for key in ("input_span_ms", "final_verified_ms"):
            value = burst.get(key)
            if type(value) not in (float, int) or not math.isfinite(value) or value <= 0:
                raise ValueError("invalid burst timing")
        for row in report["receipts"]:
            route = f'{row["start_frame"]}-{row["target_frame"]}-{row["arm"]}'
            values.setdefault((arm, route), []).append(
                (row["position_ready_ms"], row["verified_ms"]))
    if binaries["baseline"] == binaries["candidate"]:
        raise ValueError("identical build cannot show product change")
    def stats(samples):
        return {"count": len(samples), "p50_ms": statistics.median(samples),
                "p95_nearest_rank_ms": sorted(samples)[math.ceil(.95 * len(samples))-1]}
    return {arm: {route: {"position_ready": stats([p for p, _ in values[arm, route]]),
                          "verified": stats([v for _, v in values[arm, route]])}
                  for route in sorted(route for a, route in values if a == arm)}
            for arm in ("baseline", "candidate")}


if __name__ == "__main__":
    import argparse
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reports", type=Path, nargs=4)
    args = parser.parse_args()
    print(json.dumps(compare([json.loads(p.read_text()) for p in args.reports]), indent=2))
