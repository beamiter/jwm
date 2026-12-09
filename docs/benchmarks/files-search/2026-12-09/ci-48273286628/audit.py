import zipfile,sys,hashlib,json,statistics,collections,math
z=zipfile.ZipFile(sys.argv[1])
p='common-clock-pilot/'
roots=json.loads(z.read(p+'paired-gate.json'))
assert roots['planned']==roots['observed']==64 and roots['comparison_eligible']
assert '3c2754ce669cd7a97947572bd15c38c2d77446d8' in z.read('source.txt').decode()
truth={'projects/alpha/records/机房交接.txt':'10f766b967366ca648f0d68ff6a769b23caad71d242c1d01cff5df8680d2d760','projects/beta/records/机房交接.txt':'801488909be327e8ff8aeb8a3dfb83a98fe5faada21c1b9fdf62052b41d112dc'}
D=collections.defaultdict(dict)
R=collections.Counter()
for x in map(json.loads,z.read(p+'paired-trials.jsonl').splitlines()):
 v,i=x['app'],x['pair']; a=x['viewer_receipt']; target=x['expected_target']
 assert x['outcome']=='observed' and a['event']=='visible-open'
 assert a['opened_path'].endswith('/search-root/'+target)
 assert a['opened_sha256']==truth[target]==hashlib.sha256(a['opened_content'].encode()).hexdigest()
 assert a['paint_boundary']=='gdk-frame-clock-after-paint'
 R[v,target]+=1
 if v=='jwm-files':
  e=next(q for q in x['actions_trace']['events'] if q['event']=='application-ready')
  markers=[l for l in z.read(p+e['log']).decode().splitlines() if l.startswith('[watched-name-search] page backend=')]
  assert markers==['[watched-name-search] page backend=hint'] and x['actions']==5
 else:
  assert v=='folio' and x['actions']==4
 ms=(a['after_paint_monotonic_ns']-x['search_start_monotonic_ns'])/1e6
 assert abs(ms-x['open_ms'])<1e-4 and ms>0 and i not in D[v]
 D[v][i]=ms
assert len(R)==4 and all(n==16 for n in R.values())
for k,s in D.items():
 assert set(s)==set(range(1,33))
 print(k,'median',round(statistics.median(s.values()),3),'p95',round(sorted(s.values())[math.ceil(0.95*len(s))-1],3))
a=D['folio']; b=D['jwm-files']; delta=[a[i]-b[i] for i in a]
print('median paired JWM advantage',round(statistics.median(delta),3),'JWM wins',sum(d>0 for d in delta)); print(sum(R.values()),'exact receipts')
