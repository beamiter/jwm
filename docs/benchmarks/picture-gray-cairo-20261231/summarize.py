import csv,collections,statistics,math
rows=list(csv.DictReader(open('pairs.csv')))
assert len(rows)==384
pairs=collections.defaultdict(dict)
for r in rows:
 k=tuple(r[f] for f in ('cpu','w','h','layout','texture','comparison','pair'))
 assert r['arm'] not in pairs[k]
 pairs[k][r['arm']]=r
assert len(pairs)==192
assert all(set(p)=={'0','1'} and p['0']['sha256']==p['1']['sha256'] for p in pairs.values())
groups=collections.defaultdict(list)
for k,p in pairs.items():groups[k[:-1]].append(p)
assert all(len(p)==4 for p in groups.values())
for k,p in sorted(groups.items()):
 if k[-1]!='b':continue
 aa=groups[k[:-1]+('a',)]
 vals=lambda p,a,name:[int(r[a][name]) for r in p]
 med=lambda v:statistics.median(v)/1e6
 rss=lambda v:statistics.median(v)/1024
 print(k, 'P50ms',*[round(med(vals(p,a,'ns')),3) for a in ('0','1')], 'P95ms',*[round(max(vals(p,a,'ns'))/1e6,3) for a in ('0','1')], 'AA P50',*[round(med(vals(aa,a,'ns')),3) for a in ('0','1')], 'RSS MiB',*[round(rss(vals(p,a,'rss_kib')),2) for a in ('0','1')])
q=[p for k,p in pairs.items() if k[-2]=='b']
print('AB faster',sum(int(p['1']['ns'])<int(p['0']['ns']) for p in q),len(q))
