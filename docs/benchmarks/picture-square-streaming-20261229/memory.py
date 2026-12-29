import os,csv,time,re,statistics,sys,tempfile
from pathlib import Path
root=Path(sys.argv[1]).resolve(); binary=Path(sys.argv[2]).resolve()
with open(sys.argv[3],"w",newline="") as f:
 w=csv.writer(f);w.writerow(["channels","scale","trial","arm","rss_kib","elapsed_s","digest"])
 for c in (1,2,3,4):
  for scale in (10,15):
   for trial in range(3):
    for arm in (("full","stream") if trial%2==0 else ("stream","full")):
     env=os.environ|{"PNG_FIXTURE":str(Path(str(root)+str(scale))/f"{c}.png" if os.environ.get("PNG_VIEWER_EDGE_192") else root/f"{c}.png"),"PNG_SCALE":str(scale),"PNG_ARM":arm}
     with tempfile.TemporaryFile() as out:
      start=time.monotonic_ns()
      pid=os.posix_spawnp("taskset",["taskset","-c","2",str(binary),"--ignored","--exact","streaming_png_probe::isolated_large_square_memory","--nocapture","--test-threads=1"],env,file_actions=[(os.POSIX_SPAWN_DUP2,out.fileno(),1),(os.POSIX_SPAWN_DUP2,out.fileno(),2)])
      _,status,usage=os.wait4(pid,0); elapsed=(time.monotonic_ns()-start)/1e9
      out.seek(0);text=out.read().decode()
      assert os.waitstatus_to_exitcode(status)==0,text
      dig=re.findall(r"MEMORY,([0-9a-f]{16})",text); assert len(dig)==1,text
      w.writerow([c,scale,trial,arm,usage.ru_maxrss,f"{elapsed:.6f}",dig[0]])
      f.flush()
r=list(csv.DictReader(open(sys.argv[3]))); assert len(r)==48
for c in "1234":
 for scale in ("10","15"):
  x=[v for v in r if v["channels"]==c and v["scale"]==scale];assert len({v["digest"] for v in x})==1
  a=[int(v["rss_kib"]) for v in x if v["arm"]=="full"];b=[int(v["rss_kib"]) for v in x if v["arm"]=="stream"]
  print(c,scale,a,b,statistics.median(a),statistics.median(b))
