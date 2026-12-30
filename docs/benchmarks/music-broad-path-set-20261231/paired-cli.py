import pathlib,sqlite3,shutil,subprocess,time,json,hashlib,sys,os
# Only use the explicitly owned synthetic fixture and seed marker.
base=pathlib.Path('/tmp/music-broad-path-fixture')
assert (base/'.jwm-scan-benchmark').read_bytes()==b'owned synthetic scan fixture\n'
root=base/'music'
bins=pathlib.Path('/tmp/music-broad-bins')
source=base/'catalog.db'
template=base/'broad-template.db'
c=sqlite3.connect(source);c.execute('PRAGMA wal_checkpoint(TRUNCATE)').fetchall()
rows=c.execute('SELECT id,root_id,path,identity,title,artist,album,duration FROM tracks ORDER BY id').fetchall()
assert len(rows)==100000
queue=c.execute('SELECT * FROM queue_items ORDER BY id').fetchall()
checkpoint=c.execute('SELECT * FROM queue_playback').fetchall()
queue_state=c.execute('SELECT * FROM queue_state').fetchall()
assert len(queue)==len(checkpoint)==1
queued_id=queue[0][1]
c.close()
shutil.copyfile(source,template)
# Exclude the queued source; all removals are synthetic and scoped.
eligible=[r for r in rows if r[0]!=queued_id]
assert len(eligible)==99999
for removed_count in (0,257,20000):
 for r in eligible[:removed_count]:
  p=pathlib.Path(r[2]);assert p.parent==root and p.name.startswith('track-') and p.suffix=='.wav'
  p.unlink(missing_ok=True)
 removed={r[0] for r in eligible[:removed_count]}
 expected=[r for r in rows if r[0] not in removed]
 for cpu in (2,6):
  for pair in range(8):
   order=('baseline','candidate') if pair%4==0 else ('candidate','baseline') if pair%4==1 else ('baseline','baseline')
   measured=[]
   for mode in order:
    db=base/'broad-trial.db'
    for suffix in ('','-wal','-shm','-journal'):
     pathlib.Path(str(db)+suffix).unlink(missing_ok=True)
    shutil.copyfile(template,db);db.chmod(0o600)
    t=time.perf_counter_ns()
    p=subprocess.run(['taskset','-c',str(cpu),str(bins/(mode+'-cli')),'--database',str(db),'scan',str(root)],capture_output=True,text=True,check=True)
    elapsed=(time.perf_counter_ns()-t)/1e6
    report=json.loads(p.stdout)
    assert (report['visited'],report['unchanged'],report['indexed'],report['rejected'],report['removed'])==(100000-removed_count,100000-removed_count,0,0,removed_count),report
    v=sqlite3.connect(db)
    assert v.execute('SELECT id,root_id,path,identity,title,artist,album,duration FROM tracks ORDER BY id').fetchall()==expected
    assert v.execute('SELECT * FROM queue_items ORDER BY id').fetchall()==queue
    assert v.execute('SELECT * FROM queue_playback').fetchall()==checkpoint
    assert v.execute('SELECT * FROM queue_state').fetchall()==queue_state
    v.execute("INSERT INTO search(search,rank) VALUES('integrity-check',1)")
    v.rollback();v.close()
    measured.append(elapsed)
   print(json.dumps(dict(removed=removed_count,cpu=cpu,pair=pair,modes=order,ms=measured,exact=True)),flush=True)
