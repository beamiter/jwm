import argparse,csv,re,statistics,math,collections
from pathlib import Path
p=argparse.ArgumentParser()
p.add_argument("label")
p.add_argument("log",type=Path)
p.add_argument("csv",type=Path)
args=p.parse_args()
groups=collections.defaultdict(list)
rows=[]
for prefix,data in re.findall(r"(ADDITIONAL_SQUARE|VIEWER_SQUARE|VIEWER_EDGE192),([^\n]+)",args.log.read_text()):
 layout,factor,control,trial,a,b=data.split(",")
 row=dict(round=args.label,scope=prefix,layout=layout,factor=int(factor),control=control,trial=int(trial),baseline_ms=float(a),candidate_ms=float(b))
 groups[(layout,int(factor),control)].append(row)
 rows.append(row)
assert rows
with args.csv.open("w",newline="") as f:
 w=csv.DictWriter(f,fieldnames=list(rows[0]))
 w.writeheader();w.writerows(rows)
for (layout,factor,control),group in sorted(groups.items()):
 assert sorted(x["trial"] for x in group)==list(range(len(group)))
 group=[x for x in group if x["trial"]>=2]
 a=[x["baseline_ms"] for x in group];b=[x["candidate_ms"] for x in group]
 assert a
 p95=lambda v: sorted(v)[math.ceil(.95*len(v))-1]
 print(args.label,layout,factor,"AA" if control=="true" else "AB",len(a),
       f"{statistics.median(a):.3f}/{p95(a):.3f} → {statistics.median(b):.3f}/{p95(b):.3f}",
       f"{sum(y<x for x,y in zip(a,b))}/{len(a)}",sep=" | ")
