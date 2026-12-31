import csv, hashlib, os, pathlib, subprocess, tempfile, sys, re
bin=os.path.abspath(sys.argv[1])
out=pathlib.Path(sys.argv[2])
temporary=tempfile.TemporaryDirectory(prefix='jwm-gray-icc-')
fixtures=pathlib.Path(temporary.name)
subprocess.run([bin,'icc::real_gray_png::generate','--exact','--ignored'],env={**os.environ,'JWM_PRIVATE_ICC_DIR':str(fixtures)},check=True)
def run(path,mode,cpu,dest):
 env={**os.environ,'JWM_PRIVATE_ICC_INPUT':str(path),'JWM_PRIVATE_ICC_OUTPUT':str(dest)}
 if mode=='old':env['JWM_PRIVATE_ICC_BASELINE']='1'
 else:env.pop('JWM_PRIVATE_ICC_BASELINE',None)
 with tempfile.TemporaryFile() as log:
  pid=os.fork()
  if pid==0:
   os.sched_setaffinity(0,{cpu})
   os.dup2(log.fileno(),1);os.dup2(log.fileno(),2)
   os.execve(bin,[bin,'icc::real_gray_png::decode','--exact','--ignored','--nocapture'],env)
  _,status,rusage=os.wait4(pid,0)
  log.seek(0);msg=log.read().decode()
 assert status==0,msg
 m=re.search(r'RECEIPT,(\d+),(\d+),(\w+),(\d+),([0-9.]+)',msg)
 assert m,msg
 with open(dest,'rb') as f:digest=hashlib.file_digest(f,'sha256').hexdigest()
 return (*m.groups(),rusage.ru_maxrss,digest)
with out.open('w') as f:
 w=csv.writer(f);w.writerow(['cpu','file','pair','order','base_ms','candidate_ms','base_peak_kib','candidate_peak_kib','width','height','layout','bytes','sha256'])
 for cpu in tuple(map(int,os.environ.get('JWM_BENCH_CPUS','2,6').split(','))):
  for path in sorted(fixtures.glob('*.png')):
   for i in range(8):
    order=('old','new') if i%2==0 else ('new','old')
    d={k:run(path,'old' if len(sys.argv)>3 and sys.argv[3]=='AA' else k,cpu,fixtures/f'{k}.raw') for k in order}
    a,b=d['old'],d['new']
    assert a[:4]==b[:4] and a[-1]==b[-1],(path,a,b)
    w.writerow([cpu,path.name,i,'AB' if i%2==0 else 'BA',a[4],b[4],a[5],b[5],*a[:4],a[-1]])
    f.flush()
