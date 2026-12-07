#!/usr/bin/env python3
"""Check direct GTK frame-stage receipts, without equating after-paint and presentation."""
from collections import Counter, defaultdict
import json
from pathlib import Path
from statistics import median
import sys

def fields(line, prefix):
    tokens=[token.split("=",1) for token in line[len(prefix):].split()]
    value=dict(tokens)
    if len(tokens)!=len(value):
        raise ValueError(f"duplicate field in {line!r}")
    return value

def quantile(xs, q):
    xs=sorted(xs)
    pos=(len(xs)-1)*q
    i=int(pos)
    return xs[i]+(pos-i)*(xs[min(i+1,len(xs)-1)]-xs[i])

def run(receipts):
    rows=defaultdict(list)
    block=0
    phase=None
    counts=Counter()
    delta_error=[]
    for s in receipts:
        if s.startswith("files-native-wheel-block "):
            assert phase is None
            key=fields(s,"files-native-wheel-block ")
            assert int(key["block"])==block+1
            block+=1
            entries=int(key["entries"])
            assert entries in (100_000, 1_000_000)
        elif s.startswith("files-native-wheel-gtk-phase "):
            assert phase is None
            phase=fields(s,"files-native-wheel-gtk-phase ")
        elif s.startswith("files-native-wheel step="):
            a=fields(s,"files-native-wheel ")
            assert phase is not None and block>0
            step=len(rows[entries,block])+1
            assert step<=12 and int(a["step"])==int(phase["step"])==step
            assert int(a["entries"])==int(phase["entries"])==entries
            assert float(a["adjustment_delta"])==93.0
            p={k:int(v) for k,v in phase.items()}
            inp,change,before,paint,after=(p[k] for k in ("input_us","adjusted_us","before_us","paint_us","after_us"))
            assert 0<inp<=after and p["paint_frame"]>=p["input_frame"]
            assert 0<=change<=after and 0<=before<=after and 0<=paint<=after
            assert not change or inp<=change
            assert not (before and paint) or before<=paint
            assert p["presentation_us"]>=0
            holder={"input_to_after_us":after-inp}
            if change:
                holder["input_to_adjust_us"]=change-inp
            if before:
                holder["signed_input_to_before_us"]=before-inp
            if paint:
                holder["signed_input_to_paint_us"]=paint-inp
                holder["paint_to_after_us"]=after-paint
            if before and paint:
                holder["before_to_paint_us"]=paint-before
            rows[entries,block].append(holder)
            counts[(entries,"present_timing_available")]+=bool(p["presentation_us"])
            counts[(entries,"before_signal_matched")]+=bool(before)
            counts[(entries,"paint_signal_matched")]+=bool(paint)
            counts[(entries,"adjustment_signal_observed")]+=bool(change)
            counts[(entries,"input_before_frame_signal")]+=bool(before and inp<before)
            delta_error.append(abs((after-inp)/1000-float(a["event_to_paint_ms"])))
            phase=None
    assert phase is None and block==64 and len(rows)==64
    assert all(len(v)==12 for v in rows.values())
    assert all(counts[n,"paint_signal_matched"]>0 for n in (100_000,1_000_000))
    out={}
    for n in (100_000,1_000_000):
        blocks=[x for (size,_),x in rows.items() if size==n]
        assert len(blocks)==32
        modes={}
        for skip in (0,1):
            summary={}
            for key in ("input_to_after_us","input_to_adjust_us","signed_input_to_before_us",
                        "signed_input_to_paint_us","before_to_paint_us","paint_to_after_us"):
                series=[[x[key] for x in block[skip:] if key in x] for block in blocks]
                medians=[median(v) for v in series if v]
                if medians:
                    summary[key]=dict(blocks=len(medians), detents=sum(map(len,series)),
                        p50_ms=quantile(medians,.5)/1000,p95_ms=quantile(medians,.95)/1000)
            modes["all" if not skip else "exclude_first"]=summary
        out[n]=dict(modes=modes, detents=384, counts={k:v for (size,k),v in counts.items() if size==n})
    return {"phases":out,"trace_vs_original_event_to_after_max_abs_ms":max(delta_error)}

if __name__=="__main__":
    recv=Path(sys.argv[1]).read_text().splitlines()
    raw=Path(sys.argv[2]).read_text().splitlines()
    key="files-native-wheel-gtk-phase "
    assert [x for x in recv if x.startswith(key)] == [x for x in raw if x.startswith(key)]
    print(json.dumps(run(recv), sort_keys=True, indent=2))
