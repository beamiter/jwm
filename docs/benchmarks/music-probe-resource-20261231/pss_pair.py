"""Exact Music CLI ABBA resource pilot; sampled sums of RSS/PSS from owned process rollups."""
import argparse
import csv
import json
import os
from pathlib import Path
import shutil
import sqlite3
import statistics
import subprocess
import tempfile
import time

from collections import namedtuple

def direct_children(pid):
    # This sandbox does not expose per-thread children pseudo-files.
    # Read only PID/PPID from /proc stat, then RSS only for the owned process.
    found = set()
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        try:
            fields = (entry / "stat").read_text().rsplit(")", 1)[1].split()
            if int(fields[1]) == pid:
                found.add(int(entry.name))
        except (FileNotFoundError, ProcessLookupError):
            pass
    return found


def rss(pid, parent=None):
    try:
        if parent is not None:
            fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
            if int(fields[1]) != parent:
                return None
        fields = dict(line.split(":", 1) for line in Path(f"/proc/{pid}/smaps_rollup").read_text().splitlines() if ":" in line)
        if not all(key in fields for key in ("Rss","Pss","Private_Clean","Private_Dirty")):
            return None
        def value(key):
            size, unit = fields[key].split()
            assert unit == "kB"
            return int(size)
        return value("Rss"),value("Pss"),value("Private_Clean")+value("Private_Dirty")
    except (FileNotFoundError, ProcessLookupError):
        return None


def run(binary, db, *args, cpus, sample=False):
    cmd = ["taskset", "-c", cpus, str(binary), "--database", str(db), *map(str, args)]
    if not sample:
        return json.loads(subprocess.check_output(cmd, timeout=60))
    start = time.monotonic_ns()
    samples = []
    process = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    try:
        while process.poll() is None:
            now = time.monotonic_ns()
            root_rss = rss(process.pid)
            children = [r for pid in direct_children(process.pid) if (r := rss(pid, process.pid)) is not None]
            if root_rss is not None:
                samples.append((now, root_rss[0], sum(c[0] for c in children), len(children), max((c[0] for c in children), default=0), root_rss[1]+sum(c[1] for c in children), root_rss[2]+sum(c[2] for c in children), (time.monotonic_ns()-now)/1e6))
            if now-start > 60_000_000_000:
                raise TimeoutError("scan deadline")
            time.sleep(.005)
        out, err = process.communicate(timeout=5)
        assert process.returncode == 0, err
    finally:
        if process.poll() is None:
            process.kill()
            process.communicate()
    elapsed = (time.monotonic_ns()-start)/1e9
    assert samples and any(s[3] for s in samples), "no child RSS observed"
    scan = max(samples,key=lambda s:s[1]+s[2])
    return json.loads(out), dict(
        seconds=elapsed, samples=len(samples), max_gap_ms=max((b[0]-a[0])/1e6 for a,b in zip(samples,samples[1:])),
        sampled_total_kib=scan[1]+scan[2], at_total_root_kib=scan[1], at_total_child_kib=scan[2],
        at_total_children=scan[3], sampled_root_max_kib=max(s[1] for s in samples),
        sampled_child_sum_max_kib=max(s[2] for s in samples),
        sampled_child_single_max_kib=max(s[4] for s in samples),
        sampled_max_children=max(s[3] for s in samples), sampled_pss_max_kib=max(s[5] for s in samples), sampled_private_max_kib=max(s[6] for s in samples), max_observation_span_ms=max(s[7] for s in samples))


def snapshot(db):
    with sqlite3.connect(db) as c:
        return [c.execute(q).fetchall() for q in (
            'SELECT id,root_id,path,identity,title,artist,album,duration FROM tracks ORDER BY id',
            'SELECT rowid,title,artist,album,path FROM search WHERE search MATCH \'"synthetic"\' ORDER BY rank,path',
            'SELECT id,track_id,identity FROM queue_items ORDER BY id',
            'SELECT * FROM queue_state', 'SELECT * FROM queue_session','SELECT * FROM queue_playback')]


def seed_queue(db):
    with sqlite3.connect(db) as c:
        c.execute('INSERT INTO queue_items(track_id,identity) SELECT id,identity FROM tracks WHERE id IN (1,2) ORDER BY id')
        c.execute('UPDATE queue_state SET cursor=1 WHERE singleton=1')
        c.execute('UPDATE queue_session SET epoch=7 WHERE singleton=1')
        c.execute("INSERT INTO queue_playback(singleton,queue_id,position_us,state,session_epoch) VALUES(1,1,125000,'Paused',7)")


def encode(path, frequency, duration, title):
    subprocess.run(['ffmpeg','-v','error','-y','-f','lavfi','-i',f'sine=frequency={frequency}:sample_rate=16000','-t',str(duration),'-metadata',f'title={title}','-metadata','artist=fixture','-threads','1',str(path)],check=True)


def main():
    p=argparse.ArgumentParser()
    p.add_argument('--base', type=Path, required=True)
    p.add_argument('--candidate', type=Path, required=True)
    p.add_argument('--output', type=Path, required=True)
    args=p.parse_args()
    arms={'A':args.base.resolve(strict=True),'B':args.candidate.resolve(strict=True)}
    os.sched_setaffinity(0,{8})
    rows=[]
    with tempfile.TemporaryDirectory(prefix='jwm-music-resource-pair-') as temp:
        root=Path(temp); media=root/'music'; media.mkdir()
        for ext in ('wav','flac','mp3','ogg'):
            encode(root/f'seed.{ext}',440,1,'synthetic 测试')
        for i in range(24):
            ext=('wav','flac','mp3','ogg')[i%4]
            shutil.copyfile(root/f'seed.{ext}',media/f'track-{i:02}.{ext}')
        expected=None
        first_db=None
        for cpus in ('2,3,6,7','2,3'):
            for i,arm in enumerate('ABBA'):
                db=root/f'first-{cpus}-{i}.db'
                run(arms[arm],db,'add-root',media,cpus=cpus)
                result,record=run(arms[arm],db,'scan',media,cpus=cpus,sample=True)
                assert (result['indexed'],result['unchanged'],result['rejected'],result['removed'])==(24,0,0,0),result
                snap=snapshot(db)
                if expected is None:
                    expected=snap; first_db=db
                assert snap==expected
                assert record['sampled_max_children']==(2 if arm=='B' and cpus=='2,3,6,7' else 1), record
                rows.append(dict(workload='first',cpus=cpus,pair_index=i,arm=arm,**record))
                print(rows[-1],flush=True)
        seed_queue(first_db); old=snapshot(first_db)
        for name in ['track-02.mp3','track-03.ogg']:
            path=media/name; staged=root/f'updated{path.suffix}'
            encode(staged,770,1.2,'synthetic replaced 测试')
            staged.replace(path)
        expected=None
        for cpus in ('2,3,6,7','2,3'):
            for i,arm in enumerate('ABBA'):
                db=root/f'changed-{cpus}-{i}.db'
                with sqlite3.connect(first_db) as a,sqlite3.connect(db) as b: a.backup(b)
                result,record=run(arms[arm],db,'scan',media,cpus=cpus,sample=True)
                assert (result['indexed'],result['unchanged'],result['rejected'],result['removed'])==(2,22,0,0),result
                snap=snapshot(db)
                if expected is None: expected=snap
                assert snap==expected and snap[2:]==old[2:]
                assert record['sampled_max_children']==(2 if arm=='B' and cpus=='2,3,6,7' else 1), record
                rows.append(dict(workload='changed',cpus=cpus,pair_index=i,arm=arm,**record))
                print(rows[-1],flush=True)
    with args.output.open('x') as f:
        writer=csv.DictWriter(f,fieldnames=list(rows[0]));writer.writeheader();writer.writerows(rows)
    for workload in ('first','changed'):
        for cpus in ('2,3,6,7','2,3'):
            for arm in ('A','B'):
                subset=[r for r in rows if (r['workload'],r['cpus'],r['arm'])==(workload,cpus,arm)]
                print(workload,cpus,arm,{key:statistics.median(r[key] for r in subset) for key in ('seconds','sampled_total_kib','sampled_child_sum_max_kib','sampled_max_children','sampled_pss_max_kib','sampled_private_max_kib','max_gap_ms','max_observation_span_ms')},flush=True)

if __name__=='__main__':main()
