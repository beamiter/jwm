"""Strictly reproduce all successful paired worker receipt statistics."""
import json
import math
from pathlib import Path
import statistics

root = Path(__file__).parent
fixtures = {"h264-short.mp4", "h264-long-av.mp4", "h264-4k.mp4",
            "vp9.webm", "h264-4k-short.mp4", "h264-long-no-audio.mp4",
            "h264-long-two-audio.mp4"}
times = (0., .75, 1.5, 2.5)

def stats(values):
    return [round(statistics.median(values), 3),
            round(sorted(values)[math.ceil(.95 * len(values)) - 1], 3)]

for name, other, expected in [
        ("release-profile.jsonl", "probe", fixtures),
        ("narrow-ab.jsonl", "candidate", fixtures | {"av.mkv"}),
        ("narrow-aa.jsonl", "candidate", fixtures | {"av.mkv"})]:
    rows = [json.loads(line) for line in (root / name).read_text().splitlines()]
    assert len(rows) == len(expected) * 12
    assert {(r["fixture"], r["i"]) for r in rows} == {
        (f, i) for f in expected for i in range(12)}
    print(name)
    for r in rows:
        a, b = r["baseline"], r[other]
        assert r["seconds"] == times[r["i"] % 4]
        assert r["exact"] and a["ok"] and b["ok"] and a["sha"] == b["sha"]
        assert len(a["sha"]) == 64 and a["pts_ns"] == b["pts_ns"]
        if other == "candidate":
            assert r["control"] == name.endswith("aa.jsonl")
        else:
            assert len(b["stages"]) == 9
            assert [x[1] for x in b["stages"]] == sorted(x[1] for x in b["stages"])
    for f in sorted(expected):
        group = [r for r in rows if r["fixture"] == f and r["i"] >= 2]
        assert len(group) == 10
        metrics = {}
        for key in (["elapsed_ms"] if other == "probe" else ["elapsed_ms", "cpu_ms", "rss_kib"]):
            a = [r["baseline"][key] for r in group]
            b = [r[other][key] for r in group]
            metrics[key] = [stats(a), stats(b), sum(x > y for x, y in zip(a, b))]
        print(f, metrics)
        if other == "probe":
            for t in times:
                g = [dict(r["probe"]["stages"]) for r in group if r["seconds"] == t]
                print(t, "preroll", stats([v["preroll"] - v["paused"] for v in g]),
                      "seek", stats([v["seek"] - v["preroll"] for v in g]))
witness = [json.loads(line) for line in (root / "witness.jsonl").read_text().splitlines()]
positive = [r for r in witness if "fixture" in r]
assert len(positive) == 32
assert {(r["fixture"], r["time"]) for r in positive} == {(f, t) for f in fixtures | {"av.mkv"} for t in times}
for r in positive:
    assert r["exact"]
    outputs = [r[k] for k in ["baseline", "candidate", "baseline_probe", "candidate_probe"]]
    assert all(x["code"] == 0 and x["bytes"] == 57624 and x["magic"] == "4a574d54494c4531"
               and x["sha"] == outputs[0]["sha"] and x["pts_ns"] == outputs[0]["pts_ns"] for x in outputs)
    if r["fixture"] in {"av.mkv", "h264-long-av.mp4", "h264-long-two-audio.mp4"}:
        assert "avdec_aac" in outputs[2]["factories"]
        assert "avdec_aac" not in outputs[3]["factories"] and "aacparse" not in outputs[3]["factories"]
negative = {r["negative"]: r for r in witness if "negative" in r}
assert set(negative) == {"audio-only.m4a", "corrupt.mp4", "indirect.m3u8", "wrong-stamp", "wrong-path"}
for name, r in negative.items():
    for k in ["baseline", "candidate"]:
        assert r[k]["code"] != 0
        assert r[k]["bytes"] == (8 if name.startswith("wrong-") else 0)
        if name.startswith("wrong-"):
            assert r[k]["magic"] == "4a574d564641494c"
guards = [json.loads(line) for line in (root / "source-guard.jsonl").read_text().splitlines()]
assert [r["variant"] for r in guards] == ["baseline-worker", "narrow-worker"]
assert all(r["decoder_error"] and not r["target_opened"] and r["exit_code"] != 0
           and r["stdout_bytes"] == 0 for r in guards)
print("32 exact factory witnesses, five negative pairs and two open-refusal controls verified")
