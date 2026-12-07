#!/usr/bin/env python3
"""Join exact Files wheel receipts with direct, test-only nested phase receipts."""
import argparse
from collections import Counter, defaultdict
from pathlib import Path
from statistics import median
import json

PHASE = "jwm-nested-wheel-phase "
BLOCK = "files-native-wheel-block "
ARM = "files-native-wheel-xtest-arm "
HOP = "files-native-wheel-winit-hop "
WHEEL = "files-native-wheel "
WRAP_US = (2**32) * 1000


def fields(line, prefix):
    items = [item.split("=", 1) for item in line.removeprefix(prefix).split()]
    data = dict(items)
    if len(items) != len(data):
        raise ValueError(f"duplicate field: {line}")
    return data


def require(condition, context):
    if not condition:
        raise ValueError(context)


def input_rows(lines, pairs):
    block = arm = hop = None
    counts, tags, steps = Counter(), {}, Counter()
    for line in lines:
        if line.startswith(BLOCK):
            require(arm is None and hop is None, "unfinished detent before next block")
            p = fields(line, BLOCK)
            block, pair, n = (int(p[k]) for k in ("block", "pair", "entries"))
            require(block == len(tags) + 1 and pair == (block + 1) // 2, p)
            require(n in (100_000, 1_000_000), p)
            tags[block] = n
        elif line.startswith(ARM):
            require(block is not None and arm is None and hop is None, line)
            arm = fields(line, ARM)
        elif line.startswith(HOP):
            require(arm is not None and hop is None, line)
            hop = fields(line, HOP)
        elif line.startswith(WHEEL):
            require(block is not None and arm is not None and hop is not None, line)
            p = fields(line, WHEEL)
            steps[block] += 1
            j = steps[block]
            require(1 <= j <= 12 and int(arm["block"]) == block, line)
            require(all(int(d["step"]) == j and int(d["entries"]) == tags[block]
                        for d in (arm, hop, p)), line)
            expect = "persistent" if (j + (block - 1)//2) % 2 == 0 else "spawn"
            require(arm["arm"] == expect and float(p["adjustment_delta"]) == 93.0, line)
            counts[block, expect] += 1
            yield block, j, expect, arm, hop, p
            arm = hop = None
    require(arm is None and hop is None, "unfinished final detent")
    require(len(tags) == pairs * 2, tags)
    require(all(tags[i] != tags[i+1] for i in range(1, pairs * 2, 2)), tags)
    require(len(counts) == pairs * 4 and set(counts.values()) == {6}, counts)


def analyze(receipts, compositor_log, pairs):
    callbacks = [fields(line, PHASE) for line in compositor_log if line.startswith(PHASE)]
    wheels = list(input_rows(receipts, pairs))
    require(len(callbacks) == len(wheels) == pairs * 24,
            f"receipt counts: callbacks={len(callbacks)}, wheels={len(wheels)}")
    by_size = defaultdict(lambda: defaultdict(list))
    for seq, (trace, wheel) in enumerate(zip(callbacks, wheels, strict=True), 1):
        b, j, arm, a, h, p = wheel
        label = f"sequence={seq} block={b} step={j}"
        require(int(trace["sequence"]) == seq and trace["wire_ms"] == h["axis_wire_ms"],
                f"step correlation: {label}")
        # Host and clients in this isolated fixture must share CLOCK_MONOTONIC.
        cb, begin, prev, end, sleep, wake = [int(trace[k]) for k in
           ("callback_us", "dispatch_us", "previous_dispatch_us",
            "previous_dispatch_end_us", "previous_sleep_us", "previous_wake_us")]
        req, cap = (int(h[k]) for k in ("request_mono_us", "gtk_capture_us"))
        wire_raw = int(trace["wire_ms"]) * 1000
        wire_us = cb - ((cb - wire_raw) % WRAP_US)
        require(0 < prev <= end <= begin <= cb <= cap and req <= cb and req <= cap,
                f"nonmonotonic phase: {label}")
        require(0 <= cb-wire_us <= 250_000 and cap - ((cap - wire_raw) % WRAP_US) == wire_us,
                f"unwrapped clock mismatch: {label}")
        require(wire_us-req == int(h["request_to_winit_us"]) and
                cap-wire_us == int(h["winit_to_gtk_us"]) and
                abs((cap-req)/1000 - float(p["request_to_event_ms"])) < 0.1,
                f"wire→GTK closure: {label}")
        require((sleep == wake == 0) or (end <= sleep <= wake <= begin),
                f"invalid prior sleep: {label}")
        ack = None
        if arm == "persistent":
            bef, flush, ack = (int(a[k]) for k in ("before_us", "flush_us", "sync_us"))
            require(req <= bef <= flush <= ack, f"invalid XSync timing: {label}")
        bucket = by_size[int(h["entries"])][b]
        bucket.append(dict(arm=arm, step=j, dispatch_to_callback=cb-begin,
                           request_to_callback=cb-req, callback_to_gtk=cap-cb,
                           ack_to_callback=None if ack is None else cb-ack,
                           ack_during_previous_sleep=None if ack is None else
                           sleep != 0 and sleep <= ack <= wake,
                           previous_frame_slept=sleep != 0))
    return by_size


def percentiles(block_medians):
    values = sorted(block_medians)
    def linear(q):
        i = (len(values)-1)*q
        a = int(i)
        return values[a]+(i-a)*(values[min(a+1, len(values)-1)]-values[a])
    return dict(p50_ms=linear(.50)/1000, p95_ms=linear(.95)/1000)


def summary(by_size, exclude_first=False):
    out = {}
    for size, blocks in sorted(by_size.items()):
        arms = defaultdict(dict)
        for arm in ("persistent", "spawn"):
            groups = [[r for r in rows if r["arm"] == arm and
                       (not exclude_first or r["step"] > 1)] for rows in blocks.values()]
            for key in ("dispatch_to_callback", "request_to_callback", "callback_to_gtk"):
                arms[arm][key] = percentiles([median(r[key] for r in group) for group in groups])
            if arm == "persistent":
                rows = [r for group in groups for r in group]
                arms[arm]["xsync_during_prior_sleep"] = sum(r["ack_during_previous_sleep"] for r in rows)
                arms[arm]["count"] = len(rows)
                arms[arm]["xsync_to_callback"] = percentiles(
                    [median(r["ack_to_callback"] for r in group) for group in groups])
        out[size] = dict(blocks=len(blocks), arms=arms)
    return out


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("receipts", type=Path)
    parser.add_argument("compositor_log", type=Path)
    parser.add_argument("--pairs", type=int, default=32)
    args = parser.parse_args()
    require(args.pairs > 0, "pairs must be positive")
    data = analyze(args.receipts.read_text().splitlines(),
                   args.compositor_log.read_text().splitlines(), args.pairs)
    print(json.dumps(dict(including_first=summary(data), excluding_first=summary(data, True)),
                     indent=2, sort_keys=True))
