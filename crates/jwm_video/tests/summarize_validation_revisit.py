"""Validate exact cached-worker and native revisit observations from matched runs."""
import argparse
import ast
import json
import math
from pathlib import Path
import re
import statistics

ORDER = ("baseline", "candidate", "candidate", "baseline") * 3

def one(pattern, log):
    values = re.findall(pattern, log, re.M)
    if len(values) != 1:
        raise ValueError(f"missing or duplicate witness: {pattern}")
    return values[0]

def positive(value):
    if type(value) not in (int, float) or not math.isfinite(value) or value <= 0:
        raise ValueError("invalid positive timing")
    return float(value)

def driver(log):
    source=one(r"^TIMELINE_SOURCE_SHA256 ([0-9a-f]{64})$",log)
    caption,pixels,blue=one(r"^TIMELINE_REVISIT caption_ms=([0-9.]+) pixels_observed_ms=([0-9.]+) blue=([0-9]+)$",log)
    caption,pixels=positive(float(caption)),positive(float(pixels))
    if caption>pixels or int(blue)<=10000:
        raise ValueError("incomplete revisit pixel observation")
    one(r"^PASS real hover red/blue pixels, no playback/metadata/rate mutation, pinned executable replacement, changed-source suppression, maximum children=[01], slots drained, Quit$",log)
    one(r"^TIMELINE_COMPARISON during_motion=1 .+$",log)
    gap,span=one(r"^TIMELINE_COMPARISON_INPUT count=120 max_gap_ms=([0-9.]+) span_ms=([0-9.]+)$",log)
    gap,span=positive(float(gap)),positive(float(span))
    if not gap<120 or span>119*gap+.12:
        raise ValueError("invalid continuous-motion cadence")
    calibration=ast.literal_eval(one(r"^TIMELINE_JITTER_CALIBRATION (.+)$",log))
    points=calibration[-2:]
    if len(points)!=2 or points[0][2]!=points[1][2]:
        raise ValueError("missing exact same-bucket calibration")
    return dict(source=source,points=points,caption_ms=caption,pixels_ms=pixels,blue=int(blue))

def worker(log):
    raw=ast.literal_eval(one(r"^(?:test exact_revisited_tiles_validate_before_reuse_and_match_fresh_decodes \.\.\. )?THUMBNAIL_CACHE pairs=14 exact_pixels=14 validation_hits=14 raw_ms=(.+)$",log))
    one(r"^test result: ok\. 1 passed; 0 failed;.*$",log)
    if len(raw)!=14 or any(len(pair)!=2 for pair in raw):
        raise ValueError("incomplete real validator route observations")
    fresh=[positive(pair[0]) for pair in raw]
    cached=[positive(pair[1]) for pair in raw]
    return dict(fresh_ms=fresh,cached_ms=cached,cached_session_p50=statistics.median(cached),
                fresh_session_p50=statistics.median(fresh))

def summarize(sessions, baseline, candidate):
    if not all(re.fullmatch(r"[0-9a-f]{40}",x) for x in (baseline,candidate)) or baseline==candidate:
        raise ValueError("require distinct exact refs")
    if len(sessions)!=len(ORDER) or tuple(s["arm"] for s in sessions)!=ORDER:
        raise ValueError("require 12 matched ABBA sessions")
    if len({s["driver"]["source"] for s in sessions})!=1:
        raise ValueError("different GUI source bytes")
    for i in range(0,len(sessions),4):
        points=sessions[i]["driver"]["points"]
        if any(x["driver"]["points"]!=points for x in sessions[i:i+4]):
            raise ValueError("different calibrated bucket coordinates")
    result={}
    for name,path in (("revisit_caption_ms",("driver","caption_ms")),
                      ("revisit_pixels_observed_ms",("driver","pixels_ms")),
                      ("worker_cached_session_median_ms",("worker","cached_session_p50")),
                      ("worker_fresh_session_median_ms",("worker","fresh_session_p50"))):
        result[name]={}
        for arm in ("baseline","candidate"):
            samples=sorted(s[path[0]][path[1]] for s in sessions if s["arm"]==arm)
            result[name][arm]=dict(count=len(samples),p50=statistics.median(samples),p95_nearest_rank=samples[math.ceil(len(samples)*.95)-1])
    return dict(baseline=baseline,candidate=candidate,order=ORDER,sessions=sessions,metrics_ms=result,
                gui_scope="Exact source bytes and calibrated revisit to observed caption and blue pixels; separate backend route witness, not direct GUI cache route or physical scanout",
                worker_scope="Actual real GStreamer cache-hit validation child per exact backend test, each session verifies fresh/cached exact pixels and source replacement")

def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument("root",type=Path)
    p.add_argument("--baseline",required=True)
    p.add_argument("--candidate",required=True)
    p.add_argument("--output",type=Path,required=True)
    a=p.parse_args()
    sessions=[]
    for i,arm in enumerate(ORDER,1):
        root=a.root/f"session-{i}-{arm}"
        sessions.append(dict(arm=arm,driver=driver((root/"driver.log").read_text()),
                             worker=worker((root/"worker.log").read_text())))
    result=summarize(sessions,a.baseline,a.candidate)
    with a.output.open("x") as f:json.dump(result,f,indent=2)
    print(json.dumps(result["metrics_ms"]))
if __name__=="__main__":main()
