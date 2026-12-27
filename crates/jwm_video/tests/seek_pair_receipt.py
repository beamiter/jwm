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
        clocks = [row.get(k) for k in ("dispatch_ms", "sample_start_ms",
                                      "sample_end_ms", "verified_ms")]
        if any(type(v) not in (int, float) or not math.isfinite(v) for v in clocks):
            raise ValueError("invalid clock")
        if not 0 <= clocks[0] <= clocks[1] <= clocks[2] <= clocks[3]:
            raise ValueError("inconsistent clock order")
        groups.setdefault(f"{start}-{target}-{arm}", []).append(clocks[-1])
    return {key: {"count": len(values), "p50_ms": statistics.median(values),
                  "p95_nearest_rank_ms": sorted(values)[math.ceil(.95 * len(values))-1]}
            for key, values in groups.items()}
