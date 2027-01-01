"""Run already compiled, independent test binaries against one owned fixture.
The two binaries must contain confirmed_full_scan_probe::confirmed_full_scan.
The baseline must use the exact prior production scan, plus that probe only.
"""
import csv, os, pathlib, subprocess, tempfile, sys, hashlib, shutil
BASE,CAND=map(pathlib.Path,sys.argv[1:3]); OUT=pathlib.Path(sys.argv[3]); assert BASE.read_bytes()!=CAND.read_bytes()
print('binary',BASE,hashlib.sha256(BASE.read_bytes()).hexdigest()); print('binary',CAND,hashlib.sha256(CAND.read_bytes()).hexdigest())
with tempfile.TemporaryDirectory(prefix='jwm-confirm-pair-') as tmp:
    root=pathlib.Path(tmp)
    def run(binary, mode, cpu):
        env={**os.environ,'JWM_CONFIRM_FIXTURE':str(root),'JWM_CONFIRM_MODE':mode}
        r=subprocess.run(['taskset','-c',f'0-{cpu-1}',str(binary),'--ignored','--exact','confirmed_full_scan_probe::confirmed_full_scan','--nocapture'],env=env,capture_output=True,text=True,timeout=60)
        if r.returncode!=0: raise RuntimeError(r.stdout+'\n'+r.stderr)
        lines=[x for x in r.stdout.splitlines() if x.startswith('full_scan,')]
        if mode=='seed': assert not lines;return
        assert len(lines)==1 and lines[0].split(',')[1]==mode and '1 passed; 0 failed' in r.stdout
        return float(lines[0].split(',')[2])
    run(BASE,'seed',2)
    with OUT.open('x') as f:
        w=csv.writer(f);w.writerow(['cpu','mode','trial','kind','baseline_ms','candidate_ms'])
        for mode,missing in [('warm',0),('sparse',16),('broad',500)]:
            for p in range(missing):
                path=root/'music'/f'tone-{p:05}.wav'
                if path.exists():path.unlink()
            for cpu in [2,6]:
                for i in range(10):
                    aa=i>=6
                    if i%2 and not aa:
                        b=run(CAND,mode,cpu); a=run(BASE,mode,cpu)
                    else:
                        a=run(BASE,mode,cpu); b=run(BASE if aa else CAND,mode,cpu)
                    w.writerow([cpu,mode,i,'AA' if aa else 'AB',a,b]);f.flush(); print(cpu,mode,i,aa,a,b,flush=True)
