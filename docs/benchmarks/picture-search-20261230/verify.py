#!/usr/bin/env python3
"""Check the committed recordings and print P50/P95 or single observations."""
import csv
import json
import math
from pathlib import Path
from statistics import median

HERE = Path(__file__).resolve().parent
QUERIES = [
    "name:nonmatch", "name:nonmatcher", "camera:orchid",
    "camera:orchid lens:35", "camera:absent", "name:take camera:orchid",
    "name:take-0000 camera:orchid",
]


def check(value, description):
    if not value:
        raise ValueError(description)


def times(ns):
    if len(ns) == 1:
        return f"{ns[0]/1e6:.3f} ms (single)"
    p95 = sorted(ns)[math.ceil(len(ns) * .95) - 1]
    return f"{median(ns)/1e6:.3f}/{p95/1e6:.3f} ms"


def rows(path):
    with path.open(encoding="utf8") as stream:
        return [json.loads(line) for line in stream]


def cpu():
    with (HERE / "release-scan.csv").open() as f:
        blocks = list(csv.DictReader(f))
    check(len(blocks) == 192, "release rows")
    for core in ("2", "6"):
        for arm in ("before", "after"):
            for size in ("100000", "1000000"):
                block = [r for r in blocks if (r["cpu"], r["arm"], r["count"]) == (core, arm, size)]
                check([int(r["iteration"]) for r in block] == list(range(24)), "release order")
                print("release", core, arm, size, times([int(r["ns"]) for r in block[4:]]))
        for run in ("ab", "aa"):
            with (HERE / f"names-{run}-{core}.csv").open() as f:
                data = list(csv.DictReader(f))
            check(len(data) == 96, "paired rows")
            for size in ("100000", "1000000"):
                block = [r for r in data if r["scope"] == size]
                order = [(str(i), arm) for i in range(24) for arm in ("BA" if i % 2 else "AB")]
                check([(r["pair"], r["arm"]) for r in block] == order, "paired order")
                for r in block:
                    check(r["scanned"] == size and r["query"] == "3"
                          and all(r[k] == "0" for k in ("matches", "unavailable", "hits", "rows")),
                          "query counters")
                a, b = ([int(r["ns"]) for r in block[8:] if r["arm"] == arm] for arm in "AB")
                print(run, core, size, times(a), times(b), sum(y < x for x, y in zip(a, b)), "/ 20")


def gtk(backend, arm, count):
    path = HERE / f"{arm}-{backend}-{count}.jsonl"
    data = rows(path)
    check(len(data) == (42 if count == 100000 else 7), path)
    samples = {q: [] for q in QUERIES}
    for i, r in enumerate(data):
        query = QUERIES[i % 7]
        t = r["trace"]
        expected = min(count, 1000) // 100 if query == QUERIES[6] else count // 100
        if "camera:orchid" not in query:
            expected = 0
        label = (path.name, i)
        check(r["backend"] == backend and r["count"] == count and r["mode"] == arm, label)
        check(r["display_type"] == ("GdkX11Display" if backend == "x11" else "GdkWaylandDisplay"), label)
        check(r["query"] == query and r["trial"] == i // 7 and r["frame"] >= 0, label)
        check(r["revision"] == t["revision"] == i + 1, label)
        check(r["matches"] == t["matches"] == expected and r["rows"] == min(512, expected), label)
        check(t["scanned"] == count and t["unavailable"] == 0, label)
        check(r["warmup"] == (count == 100000 and i < 7), label)
        check(r["changed_to_reply_ns"] > 0 and r["reply_to_after_paint_ns"] >= 0, label)
        check(r["changed_to_after_paint_ns"] == r["changed_to_reply_ns"] + r["reply_to_after_paint_ns"], label)
        if arm == "after":
            skips = [0, 0, 0 if i == 2 else count * 99 // 100, count * 99 // 100,
                     count, count * 9 // 100, 90]
            check(t["metadata_skipped"] == skips[i % 7], label)
        if not r["warmup"]:
            samples[query].append(r["changed_to_after_paint_ns"])
    for query, values in samples.items():
        print(path.stem, query, times(values))


if __name__ == "__main__":
    cpu()
    for display in ("x11", "wayland"):
        gtk(display, "before", 100000)
        gtk(display, "after", 100000)
        gtk(display, "after", 1000000)
    native = rows(HERE / "native-x11.jsonl")
    check(len(native) == 4, "native rows")
    for record in native:
        replacement = bool(record["replaced_indices"])
        target = "photo-3.jpg" if replacement else "photo-7.jpg"
        check(record["opened_title"].startswith(target) and record["final_bytes_as_expected"], target)
        check(record["opened_rgb"][2 if replacement else 1] > 185, target)
        check(len(record["trace"]) == (3 if replacement else 1), target)
        for result in record["trace"]:
            check((result["scanned"], result["matches"], result["unavailable"]) == (10, 1, 0), target)
    production = rows(HERE / "native-4224.jsonl")
    check(len(production) == 4, "production observations")
    for i, r in enumerate(production):
        arm = "before" if i < 2 else "after"
        check(any(n["binary_sha256"] == r["binary_sha256"] and n["arm"] == arm
                  for n in native), arm)
        trace = r["trace"]
        check(r["query"] == ("camera:absentx" if i % 2 else "camera:absent"), arm)
        check(trace["revision"] == 13 + i % 2 and trace["scanned"] == 4224, arm)
        check(trace["matches"] == trace["unavailable"] == 0, arm)
        check(r["xdotool_to_observed_trace_ns"] > 0, arm)
    check(production[1]["trace"]["cache_hits"] == 0, "baseline refinement")
    check(production[3]["trace"]["metadata_skipped"] == 4224, "indexed refinement")
    print("All recording checks passed")
