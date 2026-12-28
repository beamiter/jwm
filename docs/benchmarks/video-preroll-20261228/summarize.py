"""Recompute the fixed-corpus receipt tables. Fail on missing/incorrect pairs."""
import json
import math
import statistics
from pathlib import Path

ROOT = Path(__file__).parent
FIXTURES = {"h264-4k.mp4", "h264-long-av.mp4", "h264-short.mp4", "vp9.webm"}

def describe(values):
    return [round(statistics.median(values), 3),
            round(sorted(values)[math.ceil(.95 * len(values)) - 1], 3)]

def load(name, count, other):
    rows = [json.loads(line) for line in (ROOT / name).read_text().splitlines()]
    assert len(rows) == count * len(FIXTURES)
    assert {(r["fixture"], r["i"]) for r in rows} == {
        (f, i) for f in FIXTURES for i in range(count)
    }
    for r in rows:
        a,b = r["baseline"], r[other]
        assert r["seconds"] == [0., .75, 1.5, 2.5][r["i"] % 4]
        assert r["exact"] and a["ok"] and b["ok"]
        assert len(a["sha"]) == 64 and a["sha"] == b["sha"]
        assert a["pts_ns"] == b["pts_ns"]
    return rows

for f in sorted(FIXTURES):
    group = [r for r in load("profile.jsonl",20,"probe") if r["fixture"]==f and r["i"]>=2]
    print(f, "profile", len(group))
    stages = {}
    for r in group:
        last=0
        for label, stamp in r["probe"]["stages"]:
            assert stamp >= last
            stages.setdefault(label,[]).append(stamp-last)
            last=stamp
        assert len(r["probe"]["stages"]) == 9
        stages.setdefault("outside",[]).append(r["probe"]["elapsed_ms"]-last)
    print({k:describe(v) for k,v in stages.items()})
    print("baseline total",describe([r["baseline"]["elapsed_ms"] for r in group]))
    for name in ("thread-ab.jsonl","thread-aa.jsonl"):
        group=[r for r in load(name,22,"candidate") if r["fixture"]==f and r["i"]>=2]
        print(name, len(group), {k:[describe([r["baseline"][k] for r in group]),
                            describe([r["candidate"][k] for r in group]),
                            sum(r["baseline"][k]>r["candidate"][k] for r in group)]
                            for k in ("elapsed_ms","cpu_ms","rss_kib")})
