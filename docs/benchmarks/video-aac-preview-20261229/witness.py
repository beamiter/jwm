import os, subprocess, pathlib, struct, hashlib, json
root=pathlib.Path(os.environ['VP'])
def stamp(p):
 s=p.stat();return struct.pack('<7Q',s.st_dev,s.st_ino,s.st_size,s.st_mtime_ns//10**9,s.st_mtime_ns%10**9,s.st_ctime_ns//10**9,s.st_ctime_ns%10**9).hex()
def run(name,f,t,expected=None,arg=None):
 try:
  with f.open('rb') as file:r=subprocess.run([str(root/name),'--thumbnail-worker',str(t),expected or stamp(f),str(arg or f)],stdin=file,capture_output=True,timeout=2)
  return dict(code=r.returncode,bytes=len(r.stdout),magic=r.stdout[:8].hex(),sha=hashlib.sha256(r.stdout).hexdigest(),pts_ns=struct.unpack_from('<Q',r.stdout,16)[0] if len(r.stdout)==57624 else None,factories=[l.split(',')[1] for l in r.stderr.decode(errors='replace').splitlines() if l.startswith('ELEMENT,')])
 except subprocess.TimeoutExpired:return dict(timeout=True)
for f in sorted([*(root/'fixtures').iterdir(),*(root/'more-fixtures').iterdir(),root/'controls/av.mkv']):
 for t in [0.,.75,1.5,2.5]:
  a,b,c,d=[run(bin,f,t) for bin in ['baseline-worker','narrow-worker','diagnostic-worker','narrow-diagnostic-worker']]
  exact=all(x.get('code')==0 and x.get('bytes')==57624 and x.get('sha')==a['sha'] and x.get('pts_ns')==a['pts_ns'] for x in (a,b,c,d))
  print(json.dumps(dict(fixture=f.name,time=t,exact=exact,baseline=a,candidate=b,baseline_probe=c,candidate_probe=d)),flush=True)
for f in [root/'controls/audio-only.m4a',root/'controls/corrupt.mp4',root/'controls/indirect.m3u8']:
 a,b=[run(bin,f,0.) for bin in ['baseline-worker','narrow-worker']]
 print(json.dumps(dict(negative=f.name,baseline=a,candidate=b)),flush=True)
f=root/'fixtures/h264-short.mp4'
for mode, expected,arg in [('wrong-stamp','00'*56,None),('wrong-path',None,root/'fixtures/h264-long-av.mp4')]:
 a,b=[run(bin,f,0.,expected,arg) for bin in ['baseline-worker','narrow-worker']]
 print(json.dumps(dict(negative=mode,baseline=a,candidate=b)),flush=True)
