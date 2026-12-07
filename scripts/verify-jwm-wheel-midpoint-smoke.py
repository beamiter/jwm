#!/usr/bin/env python3
"""Verify the four-session ABBA smoke, not a latency benchmark."""
import json
from pathlib import Path
import statistics
import sys


def records(lines, prefix):
    result = []
    for line in lines:
        if line.startswith(prefix):
            fields = [token.split("=", 1) for token in line[len(prefix):].split()]
            item = dict(fields)
            if len(fields) != len(item):
                raise ValueError(f"duplicate field in {line!r}")
            result.append(item)
    return result


def phase_lines(lines):
    return [line for line in lines if line.startswith("jwm-nested-wheel-phase ")]


def summarize(root, expected):
    lines = (root / "receipts.txt").read_text().splitlines()
    raw = (root / "jwm-session.log").read_text().splitlines()
    assert records(lines, "files-native-wheel-cadence ") == [{"mode": expected}]
    assert lines.count("files-native-wheel-complete pairs=1 blocks=2 steps=24") == 1
    assert lines.count("files-native-wheel-ingress backend=jwm-wayland-winit focus=exact hover=list") == 2
    assert len(records(lines, "files-native-wheel-control quiet_without_input ")) == 2
    assert phase_lines(lines) == phase_lines(raw)

    phases = records(lines, "jwm-nested-wheel-phase ")
    hops = records(lines, "files-native-wheel-winit-hop ")
    steps = records(lines, "files-native-wheel ")
    arms = records(lines, "files-native-wheel-xtest-arm ")
    assert len(phases) == len(hops) == len(steps) == len(arms) == 24
    result = {10_000: [], 100_000: []}
    prev_submit = 0
    for i, (p, h, s, a) in enumerate(zip(phases, hops, steps, arms, strict=True), 1):
        n = 10_000 if i <= 12 else 100_000
        j = (i-1) % 12 + 1
        assert int(p["sequence"]) == i and int(a["block"]) == (i-1)//12+1
        assert all(int(q["entries"]) == n and int(q["step"]) == j for q in (h,s,a))
        assert a["arm"] == ("persistent" if j % 2 == 0 else "spawn")
        assert float(s["adjustment_delta"]) == 93
        assert p["wire_ms"] == h["axis_wire_ms"]
        cb, normal, mid, submit = (int(p[k]) for k in
                                  ("callback_us", "dispatch_us", "midpoll_dispatch_us",
                                   "successful_submits"))
        req, gtk = (int(h[k]) for k in ("request_mono_us", "gtk_capture_us"))
        assert req <= cb <= gtk and normal <= (mid or normal) <= cb
        assert submit >= prev_submit
        prev_submit = submit
        if expected == "control":
            assert mid == 0
        result[n].append((cb-req, float(s["request_to_paint_ms"]), submit, mid > 0))

    cpus = records(lines, "files-native-wheel-cpu ")
    assert [x["phase"] for x in cpus] == ["idle_before_clients", "active_including_client_startup"]
    cpu = {}
    for row in cpus:
        ticks, hz, elapsed = (int(row[k]) for k in ("ticks","ticks_per_second","elapsed_ns"))
        assert ticks >= 0 and hz > 0 and elapsed > 0
        if row["phase"] == "idle_before_clients":
            assert elapsed >= 2_000_000_000
        cpu[row["phase"]] = {"ticks": ticks, "ticks_per_second": hz, "elapsed_ns": elapsed,
                             "percent_of_one_cpu": 100*ticks*10**9/(hz*elapsed)}

    return {"mode": expected, "cpu": cpu, "sizes": {
        str(n): {"detents": len(rows),
                 "early_callbacks": sum(r[3] for r in rows),
                 "request_to_callback_median_us": statistics.median(r[0] for r in rows),
                 "request_to_paint_median_ms": statistics.median(r[1] for r in rows),
                 "successful_submits_first_to_last_callback": rows[-1][2]-rows[0][2]}
        for n, rows in result.items()}}


if __name__ == "__main__":
    assert len(sys.argv) == 5, "provide four ABBA session evidence directories"
    paths = [Path(p).resolve(strict=True) for p in sys.argv[1:]]
    assert len(set(paths)) == 4
    results = [summarize(root, arm) for root, arm in
               zip(paths, ("control", "midpoint", "midpoint", "control"), strict=True)]
    for n in ("10000", "100000"):
        # A nonzero early path both prevents accidentally testing identical
        # modes and avoids pretending every detent was phase-aligned.
        assert sum(r["sizes"][n]["early_callbacks"] for r in results
                   if r["mode"] == "midpoint") > 0, n
    print(json.dumps({"scope":"96-detent native ABBA smoke; not formal P95 or device proof",
                      "sessions": results}, sort_keys=True, indent=2))
