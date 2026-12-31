#!/usr/bin/env python3
"""Validate paired parser and indexed-scan CSV coverage and summarize medians."""
import csv
from pathlib import Path
import statistics
import sys
HERE=Path(__file__).resolve().parent
for cpu in (4,5):
    rows=list(csv.DictReader((HERE/f"cpu{cpu}-admit.csv").open()))
    assert len(rows)==13*24, len(rows)
    for case in sorted({row["fixture"] for row in rows}):
        group=[row for row in rows if row["fixture"]==case]
        assert sorted(int(r["index"]) for r in group)==list(range(24))
        assert {kind:sum(r["kind"]==kind for r in group) for kind in ("AA","AB","BA")}=={"AA":8,"AB":8,"BA":8}
        pairs=[(int(r["first_ns"]),int(r["second_ns"])) if r["kind"]=="AB"
               else (int(r["second_ns"]),int(r["first_ns"])) for r in group if r["kind"]!="AA"]
        aa=[int(r["second_ns"])/int(r["first_ns"]) for r in group if r["kind"]=="AA"]
        print("parser",cpu,case,statistics.median(a for a,b in pairs)/1000,
              statistics.median(b for a,b in pairs)/1000,sum(b<a for a,b in pairs),len(pairs),
              "AA-ratio",statistics.median(aa))
rows=list(csv.DictReader((HERE/"indexed-raw.csv").open()))
assert len(rows)==128
expected={"tag:rust":128,"tag:notes":96,"tag:hidden":0,"tag:comment":32}
for cpu in (2,6):
    for query,count in expected.items():
        group=[r for r in rows if r["cpu"]==str(cpu) and r["query"]==query]
        assert len(group)==16
        assert sorted((int(r["trial"]),r["aa"]) for r in group)==[(i,aa) for i in range(8) for aa in ("false","true")]
        assert all((int(r["count"]),int(r["reads"]),r["fts"])==(count,0,"false") for r in group)
        pairs=[(float(r["base_ms"]),float(r["other_ms"])) for r in group if r["aa"]=="false" and int(r["trial"])>=2]
        aa=[float(r["other_ms"])/float(r["base_ms"]) for r in group if r["aa"]=="true" and int(r["trial"])>=2]
        print("indexed",cpu,query,statistics.median(a for a,b in pairs),statistics.median(b for a,b in pairs),
              max(a for a,b in pairs),max(b for a,b in pairs),sum(b<a for a,b in pairs),len(pairs),
              "AA-ratio",statistics.median(aa))
