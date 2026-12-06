import hashlib,json,math,statistics as stats,sys
from pathlib import Path
sha=lambda b:hashlib.sha256(b).hexdigest()
def pct(xs): return [stats.median(xs),sorted(xs)[math.ceil(len(xs)*.95)-1]]
def calc(d):
 int_size=int(d.name)
 assert (d/'revision.txt').read_text().splitlines()==['8ba572a0806e44c6acb4b040e2711e21c7edb9f4','a1462b2ccc12c7f966fc7822fe98a221e9eeafd1']
 manifest=(d/'manifest.json').read_bytes()
 assert sha(manifest)==(d/'manifest.sha256').read_text().split()[0]
 m=json.loads(manifest); assert m['file_count']==int_size and m==json.loads((d/'manifest-stdout.json').read_text())
 h,binary=(d/'binary.sha256').read_text().split()
 gate=json.loads((d/'paired-gate.json').read_text())
 assert gate['binary_sha256']==h and gate['planned']==gate['observed']==64 and gate['complete_pairs']==gate['minimum_complete_pairs']==32
 rs=[json.loads(line) for line in (d/'paired-trials.jsonl').read_text().splitlines()]
 assert len(rs)==64
 phases={}
 for i in range(32):
  name=('alpha','beta')[i%2]
  first=next(p for p in m['target_paths'] if f'/{name}/' in p)
  second=next(p for p in m['target_paths'] if p!=first)
  order=['staged','hint'] if i%4 in (0,3) else ['hint','staged']
  pair=rs[i*2:i*2+2]; assert [r['variant'] for r in pair]==order
  for r in pair:
   backend=r['variant']; assert r['pair']==i+1 and r['mode_order']==order and r['expected_target']==first
   assert r['outcome']=='observed' and r['app']=='jwm-files' and r['executable']==binary and r['binary_sha256']==h
   assert r['observed_backends']==[backend]*2
   log=(d/r['application_ready']['log']).read_text(errors='replace')
   assert [l.split('=',1)[1] for l in log.splitlines() if l.startswith('[watched-hints] page backend=')]==[backend]*2
   scope=Path(r['application_ready']['scope'])
   assert scope.name=='search-root' and scope.parent.name=='corpus'
   assert len(r['phases'])==2 and r['phases'][0]['panel']==r['phases'][1]['panel']
   last=r['application_ready']['monotonic_ns']
   for p,target,phase in zip(r['phases'],[first,second],['fresh','repeat'],strict=True):
    assert p['phase']==phase and p['target']==target and p['query']==m['query']+('' if phase=='fresh' else '.txt')
    assert p['before_submit_rows_blank'] and p['actions']==5
    ev=p['events']; assert len(ev)==5 and all(e['event']=='xtest-action' for e in ev)
    assert [e['ordinal'] for e in ev]==list(range(1,6))
    assert 'submit filename query'==ev[2]['action'] and 'select result row'==ev[3]['action']
    start=p['start_monotonic_ns']; receipt=p['viewer_receipt'];end=receipt['after_paint_monotonic_ns']
    at=[start]+[e['monotonic_ns'] for e in ev]+[receipt['read_started_ns'],end]
    assert last<start and all(a<b for a,b in zip(at,at[1:])) and abs(p['open_ms']-(end-start)/1e6)<1e-9
    last=end
    if phase=='repeat': assert start-r['phases'][0]['viewer_receipt']['after_paint_monotonic_ns']>=800_000_000
    expected=m['target_paths'][target]
    assert receipt['event']=='visible-open' and receipt['paint_boundary']=='gdk-frame-clock-after-paint'
    assert receipt['opened_path']==str(scope/target) and receipt['opened_content']==expected['content']
    raw=receipt['opened_content'].encode()
    assert receipt['opened_sha256']==expected['sha256']==sha(raw) and receipt['opened_bytes']==len(raw)
    stem=f"jwm-{backend}-{i+1:03d}-{phase}"
    assert p['selected_frame_sha256']==sha((d/(stem+'-selected.png')).read_bytes())
    ocr=p['preopen_results']; assert ocr['both_parents'] and ocr['frame_sha256']==sha((d/(stem+'-results.png')).read_bytes())
    strings=[''.join(l.lower().split()) for l in ocr['ocr'].splitlines()]
    assert all(sum(f'projects/{t}/records/' in line for line in strings)==1 for t in ('alpha','beta'))
    phases[(backend,phase,i)]=(p['open_ms'],(ev[3]['monotonic_ns']-ev[2]['monotonic_ns'])/1e6,
                                 (end-ev[3]['monotonic_ns'])/1e6,p['observer_ms'])
 out={}
 for phase in ('fresh','repeat'):
  out[phase]={}
  for j,metric in enumerate(('total_ms','submit_to_select_ms','select_to_paint_ms','observer_ms')):
   a=[phases['staged',phase,i][j] for i in range(32)];b=[phases['hint',phase,i][j] for i in range(32)]
   deltas=[x-y for x,y in zip(a,b,strict=True)]
   out[phase][metric]={'staged_p50_p95':pct(a),'hint_p50_p95':pct(b),
                        'paired_median_staged_minus_hint':stats.median(deltas),'hint_wins':sum(v>0 for v in deltas)}
 return dict(metrics=out,observations=len(phases),binary=h,cpu=(d/'cpu-model.txt').read_text().strip())
out={n:calc(Path(n)) for n in sys.argv[1:]}
Path('audited-'+','.join(sys.argv[1:])+'.json').write_text(json.dumps(out,indent=2)+'\n')
print(json.dumps(out))
