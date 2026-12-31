import collections, csv, hashlib, os, random, statistics, subprocess
from pathlib import Path
cores=sorted(os.sched_getaffinity(0)); selected=[cores[1], cores[min(5,len(cores)-1)]]
files=sorted(Path('/tmp/jwm-packed-fixtures').glob('*.png'))
def expected(path):
 w,h=map(int,path.stem.split('-')[0].split('x')); layout=path.stem.split('-')[1]; c={'g':1,'a':2,'r':3,'rgba':4}[layout]
 data=[]
 for y in range(128):
  row=bytearray()
  for x in range(w):
   p=[(x//11*17+y//7*29+i*47)%256 for i in range(c)]
   row.extend([p[0]]*3+[p[1] if c==2 else 255] if c<3 else p+[255] if c==3 else p)
  data.append(row)
 dig=hashlib.sha256()
 for y in range(h):dig.update(data[y%128])
 return (w,h,dig.hexdigest())
exp={p:expected(p) for p in files}
def run(cpu,binary,path):
 with open('/tmp/packed-original-pixels','wb') as out,open('/tmp/packed-original-time','wb') as err:
  p=subprocess.Popen(['taskset','-c',str(cpu),binary,str(path)],stdout=out,stderr=err)
  _,status,usage=os.wait4(p.pid,0);p.returncode=os.waitstatus_to_exitcode(status)
 assert p.returncode==0,Path('/tmp/packed-original-time').read_text()
 ns,w,h=map(int,Path('/tmp/packed-original-time').read_text().split())
 with open('/tmp/packed-original-pixels','rb') as buf: digest=hashlib.file_digest(buf,'sha256').hexdigest()
 assert (w,h,digest)==exp[path],(path,w,h,digest,exp[path])
 assert os.path.getsize('/tmp/packed-original-pixels')==w*h*4
 return ns,usage.ru_maxrss,digest
a='/tmp/jwm-packed-old';b='/tmp/jwm-packed-new'
assert hashlib.file_digest(open(a,'rb'),'sha256').digest()!=hashlib.file_digest(open(b,'rb'),'sha256').digest()
with open('original-pairs.csv','w',newline='') as f:
 out=csv.writer(f);out.writerow(['cpu','fixture','pair','control','arm','ns','rss_kib','sha256'])
 for cpu in selected:
  order=files.copy();random.Random(5487+cpu).shuffle(order)
  for path in order:
   for control in (False,True):
    for pair in range(4):
     for arm in ([0,1] if pair%2==0 else [1,0]):
      result=run(cpu,a if control or arm==0 else b,path)
      out.writerow([cpu,path.name,pair,int(control),arm,*result]);f.flush()
   print(cpu,path.name,flush=True)
