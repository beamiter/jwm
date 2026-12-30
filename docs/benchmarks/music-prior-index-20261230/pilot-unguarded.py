import sqlite3,time,random,statistics,os,json
rng=random.Random(719)
db=sqlite3.connect(':memory:')
db.executescript('CREATE TABLE tracks(id INTEGER PRIMARY KEY,root_id INTEGER,path TEXT NOT NULL UNIQUE,identity TEXT NOT NULL); CREATE INDEX tracks_by_root ON tracks(root_id);')
def run(candidate):
 t=time.perf_counter_ns()
 db.execute('DROP TABLE IF EXISTS temp.scan_prior')
 db.execute('CREATE TEMP TABLE scan_prior(track_id INTEGER PRIMARY KEY,path TEXT NOT NULL '+('' if candidate else 'UNIQUE')+',identity TEXT NOT NULL)')
 c=db.execute('INSERT INTO scan_prior SELECT id,path,identity FROM tracks WHERE root_id=1').rowcount
 if candidate:db.execute('CREATE UNIQUE INDEX temp.scan_prior_path ON scan_prior(path)')
 db.commit()
 return (time.perf_counter_ns()-t)/1e6,c
for n in (100000,500000):
 for order in ('ordered','random'):
  db.execute('DELETE FROM tracks')
  ids=list(range(n))
  if order=='random': rng.shuffle(ids)
  db.executemany('INSERT INTO tracks(root_id,path,identity) VALUES(1,?,?)',((f'/synthetic/root/{i//1024:06d}/album/track-{i:010d}.flac',f'1:{i}:4096:1700000000:0:1700000000:0') for i in ids))
  db.commit()
  reference=None
  for k in range(10):
   control=k%4>=2
   if k%2: b=run(not control);a=run(False)
   else:a=run(False);b=run(not control)
   assert a[1]==b[1]==n
   assert db.execute('SELECT count(*) FROM tracks t LEFT JOIN scan_prior p ON p.track_id=t.id WHERE p.path IS NULL OR p.path!=t.path OR p.identity!=t.identity').fetchone()==(0,)
   print(json.dumps(dict(n=n,order=order,pair=k,control=control,old=a[0],new=b[0])),flush=True)
