import os,struct,subprocess,time,json,statistics,math,hashlib,random
from pathlib import Path
root=Path(os.environ['VP'])
paths=[str(root/'baseline-worker'),str(root/'diagnostic-worker')]
def measure(bin,f,t):
 s=f.stat();stamp=struct.pack('<7Q',s.st_dev,s.st_ino,s.st_size,s.st_mtime_ns//10**9,s.st_mtime_ns%10**9,s.st_ctime_ns//10**9,s.st_ctime_ns%10**9).hex()
 a=time.perf_counter_ns()
 try:
  with f.open('rb') as fi:q=subprocess.run([bin,'--thumbnail-worker',str(t),stamp,str(f)],stdin=fi,capture_output=True,timeout=2)
 except subprocess.TimeoutExpired:
  return dict(ok=False,elapsed_ms=(time.perf_counter_ns()-a)/1e6,reason='parent timeout')
 elapsed=(time.perf_counter_ns()-a)/1e6
 lines=q.stderr.decode(errors='replace').splitlines()
 stages=[(l.split(',')[1],float(l.split(',')[2])) for l in lines if l.startswith('TIMING,')]
 elems=[(l.split(',')[1],float(l.split(',')[2])) for l in lines if l.startswith('ELEMENT,')]
 if q.returncode or len(q.stdout)!=57624 or q.stdout[:8]!=b'JWMTILE1':
  return dict(ok=False,elapsed_ms=elapsed,reason=f'exit={q.returncode},bytes={len(q.stdout)}',diagnostic=lines[-8:])
 time_ns=struct.unpack_from('<Q',q.stdout,16)[0]
 return dict(ok=True,elapsed_ms=elapsed,sha=hashlib.sha256(q.stdout).hexdigest(),pts_ns=time_ns,stages=stages,elements=elems)
fixtures=sorted([*(root/'fixtures').iterdir(), *(root/'more-fixtures').iterdir()])
for i in range(12):
 order=fixtures if i%2==0 else fixtures[::-1]
 for f in order:
  t=[0.,0.75,1.5,2.5][i%4]
  result=[None,None]
  for k in ([0,1] if i%2==0 else [1,0]):
   result[k]=measure(paths[k],f,t)
  a,b=result
  exact=a['ok'] and b['ok'] and a['sha']==b['sha'] and a['pts_ns']==b['pts_ns'] and len(b['stages'])==9
  print(json.dumps(dict(i=i,fixture=f.name,seconds=t,exact=exact,baseline=a,probe=b)),flush=True)
