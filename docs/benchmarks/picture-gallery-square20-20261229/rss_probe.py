import os,sys,subprocess,csv,tempfile,pathlib,re
root=pathlib.Path(__file__).resolve().parent
binary=pathlib.Path(sys.argv[1]).resolve()
out=csv.writer(sys.stdout);out.writerow(['color','consumer','pair','arm','peak_kib','hash'])
for color in ['L','LA','RGB','RGBA']:
 for consumer in ['preview','viewer']:
  for pair in range(6):
   hashes=[]
   for arm in (['full','stream'] if pair%2==0 else ['stream','full']):
    env=dict(os.environ,PNG_FIXTURE=str(root/'fixtures'/f'{color}.png'),PNG_SCALE='20',PNG_VIEWER_EDGE_192='1',PNG_CONSUMER=consumer,PNG_ARM=arm)
    with tempfile.TemporaryFile() as f:
     p=subprocess.Popen(['taskset','-c','2',str(binary),'--ignored','--exact','streaming_png_probe::isolated_large_square_memory','--nocapture','--test-threads=1'],env=env,stdout=f,stderr=subprocess.STDOUT)
     pid,status,usage=os.wait4(p.pid,0); p.returncode=os.waitstatus_to_exitcode(status);f.seek(0);txt=f.read().decode()
     assert p.returncode==0 and '1 passed; 0 failed' in txt,txt
     digest=re.search(r'MEMORY,([0-9a-f]{16})',txt).group(1);hashes.append(digest);out.writerow([color,consumer,pair,arm,usage.ru_maxrss,digest]);sys.stdout.flush()
   assert hashes[0]==hashes[1]
