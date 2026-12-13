import zipfile,sys,hashlib,json,statistics,collections,math
z=zipfile.ZipFile(sys.argv[1])
m=json.loads(z.read('manifest.json'))
assert m['file_count']==100000
assert z.read('revision.txt').decode().splitlines()==['4d3675e766b231c30724e7149f5c960f64cc2336','190e3728214666faf65bf069c7a93556d6cb1efd']
assert z.read('pristine-revision.txt').decode().splitlines()[0]=='0464ccc59cd7862afd500f3cebf4c5068b921e6d'
hashes={v:z.read(p+'.sha256').decode().split()[0] for v,p in [('staged','pristine'),('hint','candidate')]}
D=collections.defaultdict(dict)
orders=collections.Counter()
receipt_count=0
for x in map(json.loads,z.read('paired-trials.jsonl').splitlines()):
 v,i=x['variant'],x['pair']
 assert x['outcome']=='observed' and v in hashes and x['binary_sha256']==hashes[v]
 obs=[l for l in z.read(x['application_ready']['log']).decode().splitlines() if l.startswith('[watched-name-search] page backend=')]
 assert len(obs)==(2 if v=='hint' else 0) and all(l.endswith('backend=hint') for l in obs)
 assert x['observed_backends']==(['hint','hint'] if v=='hint' else [])
 assert [p['phase'] for p in x['phases']]==['fresh','repeat'] and len({p['target'] for p in x['phases']})==2
 assert x['phases'][0]['panel']==x['phases'][1]['panel']
 if x['mode_order'][0]==v: orders[v]+=1
 for p in x['phases']:
  a=p['viewer_receipt']; t=m['target_paths'][p['target']]
  assert a['event']=='visible-open' and a['opened_path']==x['application_ready']['scope']+'/'+p['target']
  assert a['opened_sha256']==t['sha256']==hashlib.sha256(a['opened_content'].encode()).hexdigest()
  assert a['opened_content']==t['content'] and p['before_submit_rows_blank'] and p['preopen_results']['both_parents']
  assert a['paint_boundary']=='gdk-frame-clock-after-paint' and p['actions']==5
  ms=(a['after_paint_monotonic_ns']-p['start_monotonic_ns'])/1e6
  assert abs(ms-p['open_ms'])<1e-4 and ms>0
  k=(v,p['phase'])
  assert i not in D[k]
  D[k][i]=ms
  receipt_count+=1
assert orders=={'staged':16,'hint':16} and receipt_count==128
for k,s in D.items():
 assert set(s)==set(range(1,33))
 print(k,'median',round(statistics.median(s.values()),3),'p95',round(sorted(s.values())[math.ceil(0.95*len(s))-1],3))
for p in ['fresh','repeat']:
 a=D['staged',p]; b=D['hint',p]; delta=[a[i]-b[i] for i in a]
 print(p,'median paired improvement',round(statistics.median(delta),3),'wins',sum(d>0 for d in delta))
print(receipt_count,'exact receipts',dict(orders))
