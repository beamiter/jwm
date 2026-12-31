#!/usr/bin/env python3
"""One mixed-change release CLI scan per size, including process startup.

The synthetic catalog is seeded through live FTS triggers. This is a warm
rescan with real probes for 32 replaced files, not a first import benchmark.
"""
import argparse
import csv
import hashlib
import json
import os
from pathlib import Path
import platform
import signal
import sqlite3
import subprocess
import tempfile
import time

GROUP = 1000
CHANGED = 32
PAGE_KIB = os.sysconf("SC_PAGE_SIZE") // 1024
OLD = "Originalmarker"
NEW = "Updatedmarker"


def check(ok, detail):
    if not ok:
        raise RuntimeError(detail)


def identity(path):
    stat = os.stat(path, follow_symlinks=False)
    fields = (stat.st_dev, stat.st_ino, stat.st_size,
              *divmod(stat.st_mtime_ns, 10**9), *divmod(stat.st_ctime_ns, 10**9))
    return ":".join(map(str, fields))


def track(root, index):
    return f"{root}/{index // GROUP:04d}/{index % GROUP:03d}.wav"


def prepare(work, count):
    root = work / "music"
    root.mkdir()
    for tag in (OLD, NEW):
        subprocess.run(["ffmpeg", "-v", "error", "-f", "lavfi", "-i",
                        "anullsrc=r=8000:cl=mono", "-t", "1", "-metadata",
                        f"title={tag}", str(work / tag) + ".wav"], check=True, timeout=20)
    old = (work / f"{OLD}.wav").read_bytes()
    for start in range(0, count, GROUP):
        (root / f"{start // GROUP:04d}").mkdir()
        # Each group has a separate filler inode. The changed cohort always
        # gets private inodes so replacement cannot invalidate the fillers.
        source = track(root, start + GROUP - 1)
        Path(source).write_bytes(old)
        for index in range(start, start + GROUP - 1):
            name = track(root, index)
            if index < CHANGED:
                Path(name).write_bytes(old)
            else:
                os.link(source, name)
    return root


def queue(db):
    return [db.execute(f"SELECT * FROM {table} ORDER BY 1").fetchall()
            for table in ("queue_items", "queue_state", "queue_session", "queue_playback")]


def seed(binary, work, root, count):
    db = work / "library.db"
    subprocess.run([binary, "--database", db, "add-root", root], check=True,
                   stdout=subprocess.DEVNULL, timeout=20)
    # No link mutations after this point. Capture ctime after the last link.
    with sqlite3.connect(db) as c:
        c.execute("PRAGMA foreign_keys=ON")
        c.executemany("INSERT INTO tracks VALUES(?,1,?,?,?,'','',1.0)",
                      ((i + 1, name, identity(name), OLD) for i in range(count)
                       for name in (track(root, i),)))
        c.execute("INSERT INTO queue_items(track_id,identity) SELECT id,identity "
                  "FROM tracks WHERE id IN (1,?) ORDER BY id", (count,))
        c.execute("UPDATE queue_state SET cursor=2")
        c.execute("UPDATE queue_session SET epoch=7")
        c.execute("INSERT INTO queue_playback VALUES(1,2,125000,'Paused',7)")
        before = queue(c)
        check(len(before[0]) == 2 and before[1:] == [[(1, 2)], [(1, 7)],
              [(1, 2, 125000, "Paused", 7)]], "invalid seeded queue")
    c.close()
    replacement = (work / f"{NEW}.wav").read_bytes()
    for index in range(CHANGED):
        staged = work / "staged.wav"
        staged.write_bytes(replacement)
        staged.replace(track(root, index))
    return db, before


def verify(db, root, count, before):
    with sqlite3.connect(db) as c:
        check(queue(c) == before, "queue ID, identity, cursor, epoch or checkpoint changed")
        check(c.execute("SELECT q.id, q.identity=t.identity FROM queue_items q "
                        "JOIN tracks t ON q.track_id=t.id ORDER BY q.id").fetchall()
              == [(1, 0), (2, 1)], "queue silently retargeted")
        rows = c.execute("SELECT * FROM tracks ORDER BY id")
        for i in range(count):
            name = track(root, i)
            expected = (i + 1, 1, name, identity(name), NEW if i < CHANGED else OLD, "", "", 1.0)
            check(next(rows) == expected, f"track mismatch at {i}")
        check(next(rows, None) is None, "extra track")
        found = c.execute("SELECT rowid FROM search WHERE search MATCH ? ORDER BY rowid", (NEW,))
        check(list(found) == [(i + 1,) for i in range(CHANGED)], "FTS replacement rows")
        check(c.execute("SELECT count(*) FROM search WHERE search MATCH ?", (OLD,)).fetchone()
              == (count - CHANGED,), "FTS prior rows")
        c.execute("INSERT INTO search(search,rank) VALUES('integrity-check',1)")
        check(not c.execute("PRAGMA foreign_key_check").fetchall(), "foreign key mismatch")
    c.close()


def snapshot(group):
    # The scanner owns a new session. Its ffprobe children inherit this PGID,
    # including those launched from other threads. Never add separate maxima.
    parent = None
    children = []
    metadata = []
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        pid = int(entry.name)
        try:
            if os.getpgid(pid) != group:
                continue
            # Read state, process group and RSS together. The kernel can
            # omit VmRSS from status while an exiting task drops its mm.
            stat = (entry / "stat").read_bytes().rsplit(b") ", 1)[1].split()
            if int(stat[2]) != group or stat[0] in (b"Z", b"X", b"x"):
                continue
            rss = int(stat[21]) * PAGE_KIB
            if pid == group:
                parent = rss
            else:
                args = (entry / "cmdline").read_bytes().split(b"\0")
                children.append(rss)
                if b"-show_entries" in args and b"/proc/self/fd/0" in args:
                    metadata.append(pid)
        except (FileNotFoundError, ProcessLookupError):
            # The kernel reaped a task between enumeration and inspection.
            continue
    if parent is None:
        return None
    return parent, sum(children), parent + sum(children), len(children), sorted(metadata)


def measure(binary, work, root, db, count, before, out, source):
    env = dict(os.environ, JWM_MUSIC_SCAN_ENTRIES="1250000")
    env.pop("JWM_MUSIC_MAX_PROBES", None)
    samples = []
    digest = hashlib.sha256(binary.read_bytes()).hexdigest()
    paths = ("Cargo.lock", "Cargo.toml", "src/main.rs", "src/lib.rs",
             "src/probe_budget.rs", "src/probe_pipeline.rs")
    hashes = {p: hashlib.sha256((source / p).read_bytes()).hexdigest() for p in paths}
    start = time.monotonic_ns()
    with (work / "result").open("wb") as result:
        child = subprocess.Popen([binary, "--database", db, "scan", root], env=env,
                                 stdout=result, start_new_session=True)
        try:
            while child.poll() is None:
                check(time.monotonic_ns() - start < 600 * 10**9, "scan timed out")
                sample = snapshot(child.pid)
                if sample:
                    samples.append(((time.monotonic_ns() - start) // 1000, *sample))
                try:
                    child.wait(timeout=.020)
                except subprocess.TimeoutExpired:
                    pass
            elapsed = time.monotonic_ns() - start
            check(child.returncode == 0, f"CLI returned {child.returncode}")
        finally:
            if child.poll() is None:
                os.killpg(child.pid, signal.SIGKILL)
                child.wait()
    check(hashlib.sha256(binary.read_bytes()).hexdigest() == digest, "binary changed")
    summary = json.loads((work / "result").read_text())
    check(summary == dict(indexed=CHANGED, unchanged=count - CHANGED, removed=0,
                          rejected=0, visited=count + count // GROUP, diagnostics=[]), summary)
    check(samples and max(s[3] for s in samples) > 0, "no RSS sample")
    check(any(s[5] for s in samples), "missed all real metadata children")
    check(max(s[4] for s in samples) <= 2, "child cap exceeded")
    verify(db, root, count, before)
    receipt = dict(tracks=count, elapsed_ns=elapsed, cli=summary, sample_count=len(samples),
                   peak_sum_rss_kib=max(s[3] for s in samples),
                   peak_children=max(s[4] for s in samples),
                   peak_metadata=max(len(s[5]) for s in samples),
                   observed_metadata_pids=len({pid for s in samples for pid in s[5]}),
                   scan_entries=int(env["JWM_MUSIC_SCAN_ENTRIES"]), probes="default",
                   kernel=platform.release(), machine=platform.machine(),
                   affinity=sorted(os.sched_getaffinity(0)), sqlite=sqlite3.sqlite_version,
                   ffprobe=subprocess.check_output(["ffprobe", "-version"], text=True,
                                                   timeout=10).splitlines()[0],
                   binary_sha256=digest, source_sha256=hashes,
                   verified="all rows and identities, FTS5 integrity and matches, queue and checkpoint")
    with (out / f"scale-{count}.csv").open("x", newline="") as f:
        writer = csv.writer(f, lineterminator="\n")
        writer.writerow(("us", "cli_kib", "children_kib", "sum_kib", "children", "metadata_pids"))
        for *fields, pids in samples:
            writer.writerow([*fields, " ".join(map(str, pids))])
    with (out / f"scale-{count}.json").open("x") as f:
        json.dump(receipt, f, indent=2)
        f.write("\n")
    print(json.dumps(receipt), flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--source", type=Path,
                        default=Path(__file__).resolve().parents[3] / "crates/jwm_music")
    parser.add_argument("--tracks", type=int, nargs="+", choices=(100000, 1000000),
                        default=[100000, 1000000])
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    args.out.mkdir(parents=True, exist_ok=True)
    for count in args.tracks:
        with tempfile.TemporaryDirectory(prefix="music-scale-") as directory:
            work = Path(directory).resolve()
            root = prepare(work, count)
            db, before = seed(binary, work, root, count)
            measure(binary, work, root, db, count, before, args.out, args.source)


if __name__ == "__main__":
    main()
