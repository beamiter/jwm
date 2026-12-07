#!/usr/bin/env python3
"""Analyze an interleaved hook-on/off diagnostic, not hardware presentation."""

import json
from pathlib import Path
import re
import statistics
import sys

SIZES = (100000, 1000000)
METRICS = ("request_to_paint_ms", "request_to_event_ms", "event_to_paint_ms")
RAW = re.compile(
    r"^(files-native-wheel step=|files-native-wheel-(ingress|control|gtk-phase|result) "
    r"|JWM_FILES_FIRST_CORRECT_ROW_PAINTED$|JWM_FILES_FRESH_WINDOW_PAINTED$"
    r"|JWM_FILES_FRESH_PEAK_RSS_KIB=)"
)


def quantile(values, q):
    values = sorted(values)
    p = (len(values) - 1) * q
    i = int(p)
    return round(values[i] + (values[min(i + 1, len(values) - 1)] - values[i]) * (p - i), 6)


def stats(values):
    return {"p50_ms": quantile(values, 0.5), "p95_ms": quantile(values, 0.95)}


def order():
    for pair in range(1, 33):
        for size in (SIZES if pair % 2 else SIZES[::-1]):
            for mode in (("off", "on") if (pair + SIZES.index(size)) % 2 else ("on", "off")):
                yield pair, size, mode


def fields(line):
    return dict(item.split("=", 1) for item in line.split()[1:])


def analyze(host, raw):
    a = [v for v in host if RAW.match(v)]
    assert len(a) == 3072, len(a)
    assert a == [v for v in raw if RAW.match(v)], "raw and host projection differ"
    expected = list(order())
    assert host.count("files-native-wheel-complete pairs=32 blocks=128 steps=1536") == 1
    blocks = []
    for line in host:
        if line.startswith("files-native-wheel-block "):
            blocks.append((fields(line), []))
        elif RAW.match(line):
            assert blocks
            blocks[-1][1].append(line)
    assert len(blocks) == len(expected) == 128
    paired = {}
    for i, ((f, trace), (pair, size, mode)) in enumerate(zip(blocks, expected), 1):
        assert f == {"block": str(i), "pair": str(pair), "entries": str(size), "phase": mode}
        fixed = (
            "JWM_FILES_FIRST_CORRECT_ROW_PAINTED",
            "JWM_FILES_FRESH_WINDOW_PAINTED",
            "files-native-wheel-ingress backend=jwm-wayland-winit focus=exact hover=list",
            f"files-native-wheel-control quiet_without_input entries={size}",
            f"files-native-wheel-result entries={size} steps=12",
        )
        assert all(trace.count(k) == 1 for k in fixed)
        assert sum(v.startswith("JWM_FILES_FRESH_PEAK_RSS_KIB=") for v in trace) == 1
        steps = [fields(v) for v in trace if v.startswith("files-native-wheel step=")]
        phases = [fields(v) for v in trace if v.startswith("files-native-wheel-gtk-phase ")]
        assert len(steps) == 12 and len(phases) == (12 if mode == "on" else 0)
        for k, fstep in enumerate(steps, 1):
            assert (int(fstep["step"]), int(fstep["entries"]), float(fstep["adjustment_delta"])) == (k, size, 93.0)
            values = [float(fstep[key]) for key in METRICS]
            assert all(0 <= x < 2000 for x in values)
            assert abs(values[0] - values[1] - values[2]) <= 0.003
        for k, phase in enumerate(phases, 1):
            assert (int(phase["step"]), int(phase["entries"])) == (k, size)
            assert phase["clock"] == "instant-from-request"
            t = [int(phase[key]) for key in ("input_us", "adjusted_us", "before_us", "paint_us", "after_us")]
            assert 0 < t[0] <= t[1] <= t[-1] and t[0] <= t[2] <= t[3] <= t[-1]
            assert int(phase["paint_frame"]) >= int(phase["input_frame"])
            assert abs((t[-1] - t[0]) / 1000 - float(steps[k - 1]["event_to_paint_ms"])) <= .003
        paired[(pair, size, mode)] = {
            key: statistics.median(float(v[key]) for v in steps)
            for key in METRICS
        }
    summary = {}
    for size in SIZES:
        summary[size] = {}
        for key in METRICS:
            off = [paired[(p, size, "off")][key] for p in range(1, 33)]
            on = [paired[(p, size, "on")][key] for p in range(1, 33)]
            delta = [a - b for a, b in zip(on, off)]
            summary[size][key] = {"off": stats(off), "on": stats(on), "on_minus_off": stats(delta),
                                  "on_slower_pairs": sum(x > 0 for x in delta)}
    return {"mode_pairs_per_size": 32, "valid_inputs": 1536, "summary": summary}


if __name__ == "__main__":
    host, raw = (Path(x).read_text().splitlines() for x in sys.argv[1:])
    print(json.dumps(analyze(host, raw), indent=2, sort_keys=True))
