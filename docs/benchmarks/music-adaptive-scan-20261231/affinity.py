"""Change CPU affinity of our own live release CLI and observe actual refills."""
import argparse
import csv
import json
import os
from pathlib import Path
import signal
import sqlite3
import subprocess
import tempfile
import time

from scale import check, identity, snapshot


def exercise(binary, work):
    root = work / "music"
    root.mkdir()
    path = work / "sample.wav"
    subprocess.run(["ffmpeg", "-v", "error", "-f", "lavfi", "-i", "anullsrc=r=8000:cl=mono",
                    "-t", "1", "-metadata", "title=Affinityprobe", path], check=True, timeout=30)
    data = path.read_bytes()
    count = 224
    for i in range(count):
        (root / f"{i}.wav").write_bytes(data)
    db = work / "db"
    cmd = [binary, "--database", db]
    subprocess.run([*cmd, "add-root", root], check=True, stdout=subprocess.DEVNULL)
    cpus = sorted(os.sched_getaffinity(0))[:4]
    check(len(cpus) == 4, "requires four available CPUs")
    samples = []
    started = time.monotonic()
    process = subprocess.Popen([*cmd, "scan", root], stdout=subprocess.PIPE,
                               env=dict(os.environ, JWM_MUSIC_MAX_PROBES="2"),
                               start_new_session=True)
    try:
        for phase, cores in enumerate([cpus, cpus[:2], cpus]):
            # The main thread owns admission. Apply the same mask to existing
            # workers too. Subsequent children inherit their worker's mask.
            for task in Path(f"/proc/{process.pid}/task").iterdir():
                try:
                    os.sched_setaffinity(int(task.name), cores)
                except ProcessLookupError:
                    pass
            check(os.sched_getaffinity(process.pid) == set(cores), "unexpected affinity")
            begin = time.monotonic()
            while process.poll() is None:
                now = time.monotonic()
                check(now - started < 120, "deadline exceeded")
                sample = snapshot(process.pid)
                if sample:
                    pids = sample[-1]
                    samples.append((phase, len(cores), round((now-begin)*1000, 3),
                                    len(pids), " ".join(map(str, pids))))
                if phase < 2 and now - begin >= [1.5, 3.0][phase]:
                    break
                time.sleep(.02)
        output, _ = process.communicate(timeout=5)
        check(process.returncode == 0, "scanner failed")
    finally:
        if process.poll() is None:
            os.killpg(process.pid, signal.SIGKILL)
            process.wait()
    check(json.loads(output) == dict(visited=count, indexed=count, unchanged=0,
                                     rejected=0, removed=0, diagnostics=[]), output)
    with sqlite3.connect(db) as c:
        rows = c.execute("SELECT path,identity,title,duration FROM tracks ORDER BY id")
        for name, row in zip(root.iterdir(), rows, strict=True):
            check(row == (str(name), identity(name), "Affinityprobe", 1.0), row)
        c.execute("INSERT INTO search(search,rank) VALUES('integrity-check',1)")
    for phase, skip, expected in [(0, 0, 2), (1, 1500, 1), (2, 2500, 2)]:
        retained = [r for r in samples if r[0] == phase and r[2] >= skip]
        seen = {p for row in retained for p in row[4].split()}
        check(len(seen) >= 3 and max(r[3] for r in retained) == expected,
              f"phase {phase} lacks expected concurrency")
        print(f"phase={phase} observed_pids={len(seen)} sampled_max={expected}")
    return samples


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="jwm-affinity-") as scratch:
        rows = exercise(args.binary.resolve(strict=True), Path(scratch).resolve())
    with args.out.open("x") as stream:
        writer = csv.writer(stream, lineterminator="\n")
        writer.writerow(["phase", "cpus", "phase_ms", "active", "metadata_pids"])
        writer.writerows(rows)
