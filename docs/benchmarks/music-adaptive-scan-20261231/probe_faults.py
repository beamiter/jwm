"""Check real process failures against a pre-existing queued track, on Linux."""
import argparse
import json
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess
import tempfile

SHIM = """#!/usr/bin/python3
import os, signal, sys, time
from pathlib import Path
if sys.argv[1:] == ['-version']:
    real = os.environ['REAL_PROBE']
    os.execv(real, [real, '-version'])
if sys.argv[-1] != '/proc/self/fd/0' or not os.path.samestat(os.fstat(0), os.stat(os.environ['TRACK'])):
    raise SystemExit('unexpected input')
with Path(os.environ['MARKER']).open('x') as marker:
    marker.write(str(os.getpid()))
if os.environ['FAULT'] == 'signal':
    os.kill(os.getpid(), signal.SIGTERM)
time.sleep(10)
raise SystemExit('deadline not enforced')
"""


def check(condition, message):
    if not condition:
        raise RuntimeError(message)


def snapshot(db):
    with sqlite3.connect(db) as conn:
        return [conn.execute(f"SELECT * FROM {table} ORDER BY 1").fetchall()
                for table in ("tracks", "queue_items", "queue_state", "queue_session", "queue_playback")] + [
            conn.execute("SELECT rowid FROM search WHERE search MATCH 'title:Originalprobe'").fetchall()]


def run(binary, work):
    root = work / "catalog"
    root.mkdir()
    db = work / "library.sqlite3"
    track = root / "queued.wav"
    env = os.environ.copy()
    for key in ("JWM_MUSIC_SCAN_ENTRIES", "JWM_MUSIC_MAX_PROBES"):
        env.pop(key, None)

    def cli(cmd, **settings):
        return subprocess.run([binary, "--database", db, cmd, root],
                              env={**env, **settings}, capture_output=True, text=True, timeout=15)

    def audio(title):
        subprocess.run(["ffmpeg", "-y", "-v", "error", "-f", "lavfi", "-i",
                        "anullsrc=r=8000:cl=mono", "-t", "1", "-metadata", f"title={title}",
                        str(track)], check=True, timeout=20)

    audio("Originalprobe")
    cli("add-root").check_returncode()
    first = cli("scan")
    first.check_returncode()
    check(json.loads(first.stdout)["indexed"] == 1, "missing initial source")
    with sqlite3.connect(db) as c:
        c.execute("INSERT INTO queue_items(track_id,identity) SELECT id,identity FROM tracks")
        c.execute("UPDATE queue_state SET cursor=1")
        c.execute("INSERT INTO queue_playback SELECT 1,1,125000,'Paused',epoch FROM queue_session")
    before = snapshot(db)
    check(before[-1] == [(1,)] and before[-2] == [(1, 1, 125000, "Paused", 1)], "bad seed")
    audio("Replacementprobe")
    shim = work / "ffprobe"
    shim.write_text(SHIM)
    shim.chmod(0o700)
    for fault, expected in (("signal", "terminated by signal"), ("timeout", "timed out")):
        marker = work / fault
        result = cli("scan", PATH=str(work) + os.pathsep + env["PATH"],
                     REAL_PROBE=shutil.which("ffprobe"), TRACK=str(track), MARKER=str(marker),
                     FAULT=fault)
        pid = int(marker.read_text())
        check(result.returncode == 1 and expected in result.stderr, (fault, result))
        check(not Path(f"/proc/{pid}").exists(), "child was not reaped")
        check(snapshot(db) == before, "failed probe changed catalog, FTS or queue")
        print(f"PASS {fault}, pinned child reaped and rollback exact")
    (root / "sidecar.txt").touch()
    limited = cli("scan", JWM_MUSIC_SCAN_ENTRIES="1")
    check(limited.returncode == 1 and "entry budget exceeded" in limited.stderr, limited)
    check(snapshot(db) == before, "entry overflow changed prior state")
    retry = cli("scan")
    retry.check_returncode()
    check(json.loads(retry.stdout) == dict(visited=2, indexed=1, unchanged=0, removed=0,
                                           rejected=0, diagnostics=[]), retry)
    after = snapshot(db)
    check(after[1:-1] == before[1:-1] and after[-1] == [], "silent queue retarget or stale FTS")
    with sqlite3.connect(db) as c:
        check(c.execute("SELECT rowid FROM search WHERE search MATCH 'title:Replacementprobe'").fetchall()
              == [(1,)], "replacement missing from FTS")
        c.execute("INSERT INTO search(search,rank) VALUES('integrity-check',1)")
    print("PASS entry overflow rollback, fresh retry, FTS, queue identity and paused checkpoint")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    with tempfile.TemporaryDirectory(prefix="music-faults-") as temp:
        run(parser.parse_args().binary.resolve(strict=True), Path(temp).resolve())
