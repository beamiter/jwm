import os, subprocess, tempfile, re, json
from pathlib import Path
root=Path(os.environ["VP"])
exe=Path(os.environ["PNG_BENCH_EXE"]).resolve()
for ch in range(1,5):
    for scale in (8,12,16):
        for trial in range(4):
            pair={}
            for arm in (["full","stream"] if trial%2==0 else ["stream","full"]):
                env=dict(os.environ,PNG_FIXTURE=str(root/"memory-fixtures"/f"{ch}.png"),PNG_ARM=arm,PNG_SCALE=str(scale))
                with tempfile.TemporaryFile(dir=root) as out:
                    p=subprocess.Popen([str(exe),"streaming_png_probe::isolated_large_square_memory","--exact","--ignored","--nocapture","--test-threads=1"],stdout=out,stderr=out,env=env)
                    _,status,ru=os.wait4(p.pid,0);p.returncode=os.waitstatus_to_exitcode(status);out.seek(0)
                    data=out.read().decode();assert p.returncode==0,data
                    m=re.search(r"MEMORY,([0-9a-f]{16})",data);assert m,data
                    pair[arm]={"rss_kib":ru.ru_maxrss,"digest":m.group(1)}
            assert pair["full"]["digest"]==pair["stream"]["digest"]
            print(json.dumps(dict(channels=ch,scale=scale,trial=trial,**pair)),flush=True)
