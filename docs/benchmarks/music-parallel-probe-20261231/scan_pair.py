"""Actual paired CLI metadata scans. Synthetic files, isolated DB, no GUI."""
import argparse, csv, json, pathlib, shutil, sqlite3, statistics, subprocess, tempfile, time
p=argparse.ArgumentParser();p.add_argument('--base',default='/tmp/music-bounded-baseline');p.add_argument('--candidate',default='/tmp/music-bounded-candidate')
args=p.parse_args();bins={'A':args.base,'B':args.candidate}

def run(bin, db, *command):
 start=time.monotonic_ns()
 out=subprocess.check_output([bin,'--database',str(db),*map(str,command)],timeout=60)
 return json.loads(out),(time.monotonic_ns()-start)/1e9

def snapshot(db):
 with sqlite3.connect(db) as c:
  return [c.execute(q).fetchall() for q in (
   'SELECT id,root_id,path,identity,title,artist,album,duration FROM tracks ORDER BY id',
   'SELECT rowid,title,artist,album,path FROM search WHERE search MATCH \'"synthetic"\' ORDER BY rank,path',
   'SELECT id,track_id,identity FROM queue_items ORDER BY id',
   'SELECT * FROM queue_state',
   'SELECT * FROM queue_session',
   'SELECT * FROM queue_playback',
  )]
def seed_queue(db):
 with sqlite3.connect(db) as c:
  c.execute('INSERT INTO queue_items(track_id,identity) SELECT id,identity FROM tracks WHERE id IN (1,2) ORDER BY id')
  c.execute('UPDATE queue_state SET cursor=1 WHERE singleton=1')
  c.execute('UPDATE queue_session SET epoch=7 WHERE singleton=1')
  c.execute("INSERT INTO queue_playback(singleton,queue_id,position_us,state,session_epoch) VALUES(1,1,125000,'Paused',7)")
def copy_db(src,dst):
 with sqlite3.connect(src) as a,sqlite3.connect(dst) as b:a.backup(b)
with tempfile.TemporaryDirectory(prefix='jwm-music-scan-pair-') as temp:
 root=pathlib.Path(temp);media=root/'music';media.mkdir()
 for ext in ('wav','flac','mp3','ogg'):
  seed=root/f'seed.{ext}'
  subprocess.run(['ffmpeg','-v','error','-y','-f','lavfi','-i','sine=frequency=440:sample_rate=16000','-t','1','-metadata','title=synthetic 测试','-metadata','artist=fixture','-threads','1',str(seed)],check=True)
 for i in range(24):
  ext=('wav','flac','mp3','ogg')[i%4]
  shutil.copyfile(root/f'seed.{ext}',media/f'track-{i:02}.{ext}')
 rows=[];expected=None
 # Alternating ABBA: fresh DB per run, same persistent original root/files.
 for i,arm in enumerate('ABBAABBA'):
  db=root/f'first-{i}.db';run(bins[arm],db,'add-root',media)
  result,t=run(bins[arm],db,'scan',media);assert (result['indexed'],result['unchanged'],result['rejected'],result['removed'])==(24,0,0,0),result
  snap=snapshot(db)
  if expected is None:expected=snap
  assert snap==expected
  rows.append(('first',i,arm,t));print(rows[-1],flush=True)
  result,t=run(bins[arm],db,'scan',media);assert (result['indexed'],result['unchanged'],result['rejected'],result['removed'])==(0,24,0,0)
  assert snapshot(db)==expected
  rows.append(('unchanged',i,arm,t));print(rows[-1],flush=True)
 original=root/'first-0.db';seed_queue(original)
 old=snapshot(original)
 # Two changed entries; preserve exact old played-source identity, queue order
 # and checkpoints even when changed row is still indexed under the same ID.
 for name in ['track-02.mp3','track-03.ogg']:
  path=media/name;ext=path.suffix[1:];staged=root/f'updated.{ext}'
  subprocess.run(['ffmpeg','-v','error','-y','-f','lavfi','-i','sine=frequency=770:sample_rate=16000','-t','1.2','-metadata','title=synthetic replaced 测试','-metadata','artist=fixture','-threads','1',str(staged)],check=True)
  staged.replace(path)
 expected=None
 for i,arm in enumerate('ABBAABBA'):
  db=root/f'changed-{i}.db';copy_db(original,db)
  result,t=run(bins[arm],db,'scan',media);assert (result['indexed'],result['unchanged'],result['rejected'],result['removed'])==(2,22,0,0),result
  snap=snapshot(db)
  if expected is None:expected=snap
  assert snap==expected and snap[2:]==old[2:]
  rows.append(('changed',i,arm,t));print(rows[-1],flush=True)
 with open('scan-raw.csv','w') as f:csv.writer(f).writerows(rows)
 for workload in ('first','unchanged','changed'):
  print(workload,[(arm,statistics.median(r[3] for r in rows if r[0]==workload and r[2]==arm)) for arm in ('A','B')],flush=True)
