"""Synthetic real ffprobe throughput pilot; no catalog/publication model."""
import os, pathlib, tempfile, subprocess, concurrent.futures, time, hashlib, csv, statistics
env=dict(os.environ,OPENBLAS_NUM_THREADS='1',OMP_NUM_THREADS='1')
command=['prlimit','--as=536870912','--cpu=2','--','ffprobe','-v','error','-protocol_whitelist','file','-show_entries','format=duration:format_tags=title,artist,album:stream=codec_type','-of','json','/proc/self/fd/0']
def probe(path):
 with path.open('rb') as f:
  p=subprocess.Popen(command,stdin=f,stdout=subprocess.PIPE,stderr=subprocess.DEVNULL,env=env)
  try:
   data,unused=p.communicate(timeout=3)
   assert p.returncode==0 and len(data)<=65536,(p.returncode,len(data))
   return path.name,hashlib.sha256(data).hexdigest()
  except BaseException:
   p.kill();p.wait();raise
with tempfile.TemporaryDirectory(prefix='jwm-music-parallel-') as tmp:
 root=pathlib.Path(tmp)
 for ext in ('wav','flac','mp3','ogg'):
  subprocess.run(['ffmpeg','-v','error','-y','-f','lavfi','-i','sine=frequency=440:sample_rate=16000','-t','1','-metadata','title=测试 synthetic','-metadata','artist=fixture','-threads','1',str(root/f'seed.{ext}')],check=True)
 paths=[]
 for i in range(24):
  ext=('wav','flac','mp3','ogg')[i%4];p=root/f'track-{i:02}.{ext}';p.write_bytes((root/f'seed.{ext}').read_bytes());paths.append(p)
 expected=None;rows=[]
 for round,order in enumerate([(1,2,4),(4,2,1),(2,1,4),(4,1,2)]):
  for workers in order:
   start=time.perf_counter_ns()
   with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as ex: result=list(ex.map(probe,paths))
   elapsed=(time.perf_counter_ns()-start)/1e9
   if expected is None:expected=result
   assert expected==result
   rows.append((round,workers,elapsed,len(result)));print(rows[-1],flush=True)
 with open('raw.csv','w') as f:csv.writer(f).writerows(rows)
 for w in (1,2,4):
  print(w,statistics.median(r[2] for r in rows if r[1]==w))
