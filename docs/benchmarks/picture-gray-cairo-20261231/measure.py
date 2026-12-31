import csv, os, hashlib, subprocess as sp, random
from pathlib import Path
cores=sorted(os.sched_getaffinity(0))
binary='/tmp/jwm-gray-final2-target/release/gray-cairo-probe'
def run(cpu, arm, w,h,layout,texture):
 with open('/tmp/gray-cairo-pixels','wb') as out,open('/tmp/gray-cairo-time','wb') as err:
  p=sp.Popen(['taskset','-c',str(cpu),binary,arm,str(w),str(h),layout,str(texture)],stdout=out,stderr=err)
  _,status,usage=os.wait4(p.pid,0);p.returncode=os.waitstatus_to_exitcode(status)
 assert p.returncode==0,Path('/tmp/gray-cairo-time').read_text()
 ns,ow,oh=map(int,Path('/tmp/gray-cairo-time').read_text().split())
 assert (ow,oh)==(w,h) and os.path.getsize('/tmp/gray-cairo-pixels')==w*h*4
 with open('/tmp/gray-cairo-pixels','rb') as f:sha=hashlib.file_digest(f,'sha256').hexdigest()
 return ns,usage.ru_maxrss,sha
with open('final-pairs.csv','w',newline='') as f:
 out=csv.writer(f);out.writerow(['cpu','w','h','layout','texture','comparison','pair','arm','ns','rss_kib','sha256'])
 for cpu in [cores[1],cores[min(5,len(cores)-1)]]:
  groups=[(w,h,l,t) for w,h in [(3840,2160),(1024,8192),(1920,1080)] for l in 'ga' for t in [0,1]]
  random.Random(873+cpu).shuffle(groups)
  for w,h,l,t in groups:
   for compare in ['b','a']:
    for i in range(4):
     results=[]
     for index in ([0,1] if i%2==0 else [1,0]):
      result=run(cpu,'a' if index==0 else compare,w,h,l,t)
      results.append(result);out.writerow([cpu,w,h,l,t,compare,i,index,*result]);f.flush()
     assert results[0][-1]==results[1][-1]
   print(cpu,w,h,l,t,flush=True)
