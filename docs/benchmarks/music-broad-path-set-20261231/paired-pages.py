import os, json, re, subprocess
env=os.environ|{'JWM_SCAN_PAIR_FIXTURE':'/tmp/music-broad-path-fixture'}
for cpu in (2,6):
 for pair in range(4):
    modes=('baseline','candidate') if pair%2==0 else ('candidate','baseline')
    vals=[]
    for mode in modes:
        p=subprocess.run(['taskset','-c',str(cpu),f'/tmp/music-broad-bins/{mode}-pages','broad_path_pages','--ignored','--nocapture','--test-threads=1'],env=env,check=True,capture_output=True,text=True)
        m=re.findall(r'BROAD_PATH_PAGES,([0-9.]+),([0-9]+)',p.stdout)
        assert len(m)==1 and '1 passed; 0 failed' in p.stdout,(p.stdout,p.stderr)
        vals.append([float(m[0][0]),int(m[0][1])])
    print(json.dumps(dict(cpu=cpu,pair=pair,modes=modes,values=vals,exact=True)),flush=True)
