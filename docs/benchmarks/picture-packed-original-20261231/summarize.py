import csv,collections,statistics,hashlib,math
from pathlib import Path
rows=list(csv.DictReader(open('pairs.csv')))
assert len(rows)==512,len(rows)
pairs=collections.defaultdict(dict)
for r in rows:
 k=tuple(r[f] for f in ['cpu','fixture','control','pair'])
 assert r['arm'] not in pairs[k]
 pairs[k][r['arm']]=r
assert len(pairs)==256
groups=collections.defaultdict(list)
for k,p in pairs.items():
 assert set(p)=={'0','1'} and p['0']['sha256']==p['1']['sha256']
 groups[k[:3]].append(p)
assert all(len(x)==4 for x in groups.values())
table=[]
for (cpu,fixture,c),ps in sorted(groups.items()):
 if c!='0':continue
 aa=groups[cpu,fixture,'1']
 v=lambda samples,arm,k:[int(p[arm][k]) for p in samples]
 med=lambda x:statistics.median(x)
 f=lambda x:med(x)/1024
 t=lambda x:med(x)/1e6
 before,after=[v(ps,a,'rss_kib') for a in ['0','1']]
 table.append((cpu,fixture, f(before),f(after),t(v(ps,'0','ns')),t(v(ps,'1','ns')),f(v(aa,'0','rss_kib')), f(v(aa,'1','rss_kib')),t(v(aa,'0','ns')), t(v(aa,'1','ns'))))
for k in table: print(k)
wide=[p for k,p in pairs.items() if k[2]=='0' and k[1].split('-')[0] in ('3840x2160','1024x8192') and not k[1].endswith('rgba.png')]
print('large',len(wide),sum(int(p['1']['rss_kib'])<int(p['0']['rss_kib']) for p in wide),'lower RSS')
