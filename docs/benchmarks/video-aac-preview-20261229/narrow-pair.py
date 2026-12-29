import os,struct,subprocess,time,json,hashlib,signal,tempfile,sys
from pathlib import Path
root=Path(os.environ['VP'])
control=sys.argv[1]=='aa'; paths=[str(root/'baseline-worker'),str(root/('baseline-worker' if control else 'narrow-worker'))]
def measure(bin,f,t):
 s=f.stat();stamp=struct.pack('<7Q',s.st_dev,s.st_ino,s.st_size,s.st_mtime_ns//10**9,s.st_mtime_ns%10**9,s.st_ctime_ns//10**9,s.st_ctime_ns%10**9).hex()
 a=time.perf_counter_ns()
 with f.open('rb') as fi, tempfile.TemporaryFile(dir=root) as out, tempfile.TemporaryFile(dir=root) as err:
  p=subprocess.Popen([bin,'--thumbnail-worker',str(t),stamp,str(f)],stdin=fi,stdout=out,stderr=err,start_new_session=True)
  timed=False
  while True:
   pid,status,ru=os.wait4(p.pid,os.WNOHANG)
   if pid:break
   if time.perf_counter_ns()-a>2e9:
    timed=True
    try:os.killpg(p.pid,signal.SIGKILL)
    except ProcessLookupError:pass
    _,status,ru=os.wait4(p.pid,0);break
   time.sleep(.001)
  elapsed=(time.perf_counter_ns()-a)/1e6
  p.returncode=os.waitstatus_to_exitcode(status)
  out.seek(0);b=out.read(57625);err.seek(0);e=err.read(2048)
  base=dict(elapsed_ms=elapsed,cpu_ms=(ru.ru_utime+ru.ru_stime)*1000,rss_kib=ru.ru_maxrss)
  if timed or p.returncode or len(b)!=57624 or b[:8]!=b'JWMTILE1':return dict(ok=False,reason=f'timeout={timed},exit={p.returncode},bytes={len(b)}',error=e.decode(errors='replace'),**base)
  return dict(ok=True,sha=hashlib.sha256(b).hexdigest(),pts_ns=struct.unpack_from('<Q',b,16)[0],**base)
fixtures=sorted([*(root/'fixtures').iterdir(), *(root/'more-fixtures').iterdir(),root/'controls/av.mkv'])
for i in range(12):
 for f in (fixtures if i%2==0 else fixtures[::-1]):
  t=[0.,.75,1.5,2.5][i%4]; result=[None,None]
  for k in ([0,1] if i%2==0 else [1,0]):result[k]=measure(paths[k],f,t)
  a,b=result
  print(json.dumps(dict(i=i,fixture=f.name,seconds=t,control=control,exact=a['ok'] and b['ok'] and a['sha']==b['sha'] and a['pts_ns']==b['pts_ns'],baseline=a,candidate=b)),flush=True)
