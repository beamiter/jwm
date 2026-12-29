import collections, csv, pathlib, re, statistics, sys
label, fname, *rest=sys.argv[1:]
cpu="CPU" in label
pattern="CONFLICT_CPU," if cpu else "CONFLICT_PAIR,"
data=re.findall(pattern+r"([^\n]+)",pathlib.Path(fname).read_text())
g=collections.defaultdict(dict)
for row in data:
    layout,case,aa,trial,slot,x,y=row.split(",")
    key=layout,case,aa,int(trial)
    assert int(slot) not in g[key]
    g[key][int(slot)]=float(x),float(y)
assert all(set(v)=={0,1} for v in g.values())
for layout,case,aa in sorted(set((a,b,c) for a,b,c,t in g)):
    pairs=[v for (a,b,c,t),v in g.items() if (a,b,c)==(layout,case,aa) and t>=(4 if cpu else 2)]
    results=[]
    for i in (0,1):
        a=[v[0][i] for v in pairs]; b=[v[1][i] for v in pairs]
        results.append(f"{statistics.median(a):.2f}/{sorted(a)[(len(a)*95+99)//100-1]:.2f}→{statistics.median(b):.2f}/{sorted(b)[(len(b)*95+99)//100-1]:.2f} ({sum(y<x for x,y in zip(a,b))}/{len(a)})")
    print(label,"permuted" if layout=="true" else "ordered",case,"AA" if aa=="true" else "AB",*results,sep=" | ")
if rest:
    with open(rest[0],"w",newline="") as f:
        w=csv.writer(f)
        w.writerow(["permuted","case","aa","trial","slot",*(["thread_cpu_ms","wall_ms"] if cpu else ["validation_ms","writer_ms"])])
        for row in data:w.writerow(row.split(","))
