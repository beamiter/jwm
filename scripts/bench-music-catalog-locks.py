#!/usr/bin/env python3
"""Disposable WAL diagnostic, not Rust, filesystem, playback or GTK timings.

Use Python 3.11+ with FTS5. Each JSON line is one raw trial. A concurrent reader
pins the previous snapshot, a second writer witnesses SQLITE_BUSY, then both
race a root removal. The rendezvous is reported separately. All 512 entries
survive by default. With --mixed the cursor and 495 other entries disappear.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
import json
from pathlib import Path
import re
import shutil
import sqlite3
import tempfile
import threading
from time import perf_counter_ns as now

SOURCE = (Path(__file__).resolve().parents[1] / "crates/jwm_music/src/lib.rs").read_text()
SEARCH = """SELECT t.path,t.title,t.artist,t.album,t.duration
            FROM search JOIN tracks t ON t.id=search.rowid
            WHERE search MATCH ?1 ORDER BY rank,t.path LIMIT ?2"""


def check(ok, label):
    if not ok:
        raise RuntimeError(label)


def sql(prefix):
    # Fail closed if the production schema or playback extension is refactored.
    pattern = r"\s+".join(map(re.escape, prefix.split()))
    found = re.findall(r'"\s*(' + pattern + '[^"]*)"', SOURCE)
    check(len(found) == 1, f"review SQL fixture for {prefix}")
    return found[0]


QUEUE_CHECK = sql("SELECT EXISTS(SELECT 1 FROM queue_items)")
QUEUE_INDEX = sql("CREATE INDEX IF NOT EXISTS queue_items_by_track")
SAVE = sql("INSERT INTO queue_playback")


def connect(path):
    db = sqlite3.connect(path, isolation_level=None, timeout=5)
    db.execute("PRAGMA foreign_keys=ON")
    check(db.execute("PRAGMA journal_mode=WAL").fetchone() == ("wal",), "need WAL")
    return db


def seed(db, args):
    db.executescript(sql("CREATE TABLE IF NOT EXISTS roots"))
    for prefix in ("CREATE INDEX IF NOT EXISTS tracks_by_root",
                   "CREATE TABLE IF NOT EXISTS queue_playback", "ALTER TABLE queue_playback",
                   "CREATE TABLE IF NOT EXISTS jwm_music_extensions"):
        db.executescript(sql(prefix))
    db.execute("BEGIN")
    # Flat synthetic roots. Every document has the same token count, so
    # 'catalog' ties on rank and the path tie-breaker is independently known.
    # Only the explicit SQL stress case may exceed the visited-entry
    # budget. It never alters the implementation's per-root limits.
    cap = max(100_000, (args.tracks - args.remove + 6) // 7)
    offset = 0
    for root in range(1, 9):
        count = args.remove if root == 1 else min(args.tracks - offset, cap)
        if not count:
            break
        db.execute("INSERT INTO roots VALUES(?,?)", (root, f"/r{root}"))
        db.execute("""WITH RECURSIVE n(i) AS (
            SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<?1)
            INSERT INTO tracks
            SELECT i+?2,?3,printf('/r%d/t%07d.wav',?3,i),'identity'||(i+?2),
                   'catalog number '||i, 'artist'||(i%100), 'Test album', 60 FROM n""",
                   (count, offset, root))
        offset += count
    check(offset == args.tracks, "fixture size")
    for i in range(512):
        track = 1 + i * args.remove // 512 if args.mixed and i % 32 else args.remove + 1
        db.execute("INSERT INTO queue_items(track_id,identity) "
                   "SELECT id,identity FROM tracks WHERE id=?", (track,))
    db.execute("UPDATE queue_state SET cursor=2")
    db.execute("INSERT INTO queue_playback VALUES(1,2,1400000,'Paused',1)")
    db.execute("COMMIT")
    check(db.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchone() == (0, 0, 0), "seed WAL")


def search(db, root):
    start = now()
    rows = db.execute(SEARCH, ('"catalog"', 50)).fetchall()
    end = now()
    check([r[0] for r in rows] == [f"/r{root}/t{i:07}.wav" for i in range(1, 51)], "FTS snapshot/order")
    return start, end


def trial(path, args):
    gate = threading.Barrier(3, timeout=15)

    def reader():
        with closing(connect(path)) as db:
            db.execute("BEGIN")
            check(db.execute("SELECT path FROM roots WHERE id=1").fetchone() == ("/r1",), "previous snapshot")
            gate.wait()
            return search(db, 1)

    def checkpoint():
        with closing(connect(path)) as db:
            db.execute("PRAGMA busy_timeout=0")
            try:
                db.execute("BEGIN IMMEDIATE")
            except sqlite3.OperationalError as err:
                check(err.sqlite_errorcode == sqlite3.SQLITE_BUSY, "writer contention")
            else:
                raise RuntimeError("uncontended sample")
            db.execute("PRAGMA busy_timeout=5000")
            gate.wait()
            start = now()
            db.execute("BEGIN IMMEDIATE")
            acquired = now()
            state = db.execute("SELECT cursor,epoch FROM queue_state CROSS JOIN queue_session").fetchone()
            saved = db.execute("SELECT * FROM queue_playback").fetchone()
            if state == (2, 1):
                check(not args.mixed and saved == (1, 2, 1400000, "Paused", 1), "old checkpoint")
                identity = db.execute("""SELECT q.identity,t.identity FROM queue_items q
                    JOIN tracks t ON t.id=q.track_id WHERE q.id=2""").fetchone()
                check(identity == (f"identity{args.remove+1}",) * 2, "cursor identity")
                db.execute(SAVE, (2, 1500000, "Playing", 1))
            else:
                check(args.mixed and state == (None, 2) and saved is None, "reject stale session")
            db.execute("COMMIT")
            return start, acquired, now()

    with closing(connect(path)) as db, ThreadPoolExecutor(2) as pool:
        expected = [(i + 1, args.remove + 1, f"identity{args.remove+1}")
                    for i in range(512) if not args.mixed or i % 32 == 0]
        start = now()
        db.execute("BEGIN IMMEDIATE")
        held = now()
        read = pool.submit(reader)
        write = pool.submit(checkpoint)
        gate.wait()
        go = now()
        check(db.execute("SELECT EXISTS(SELECT 1 FROM roots WHERE path=?1)",
                         ("/r1",)).fetchone() == (1,), "root")
        check(db.execute(QUEUE_CHECK).fetchone() == (1,), "queue size")
        db.execute(QUEUE_INDEX)
        delete = now()
        check(db.execute("DELETE FROM roots WHERE path=?1", ("/r1",)).rowcount == 1, "delete")
        commit = now()
        db.execute("COMMIT")
        done = now()
        w0, w1, w2 = write.result()
        r0, r1 = read.result()
        check(w0 < commit <= w1 and r0 < commit and r1 > delete, "missed overlap; increase fixture size")
        post0, post1 = search(db, 2)
        check(db.execute("SELECT count(*) FROM tracks").fetchone()[0] == args.tracks - args.remove, "tracks")
        check(db.execute("SELECT * FROM queue_items ORDER BY id").fetchall() == expected, "queue IDs/order")
        saved = db.execute("SELECT * FROM queue_playback").fetchone()
        check(saved == (None if args.mixed else (1, 2, 1500000, "Playing", 1)), "new checkpoint")
        check(not db.execute("PRAGMA foreign_key_check").fetchall(), "FK")
        db.execute("INSERT INTO search(search,rank) VALUES('integrity-check',1)")
        return dict(sqlite=sqlite3.sqlite_version, tracks=args.tracks, removed=args.remove,
                    over_scan_budget=args.tracks - args.remove > 700_000,
                    retained=len(expected), synchronous=db.execute("PRAGMA synchronous").fetchone()[0],
                    wal_autocheckpoint=db.execute("PRAGMA wal_autocheckpoint").fetchone()[0],
                    begin_ns=held-start, rendezvous_ns=go-held, preflight_ns=delete-go,
                    delete_ns=commit-delete, commit_ns=done-commit, writer_wait_ns=w1-w0,
                    writer_tx_ns=w2-w1, writer_start_rel_ns=w0-go, reader_start_rel_ns=r0-go,
                    fts_old_ns=r1-r0, fts_new_ns=post1-post0)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tracks", type=int, default=100_000)
    parser.add_argument("--remove", type=int, default=50_000)
    parser.add_argument("--trials", type=int, default=1)
    parser.add_argument("--mixed", action="store_true")
    parser.add_argument("--oversize-sql", action="store_true",
                        help="allow >100000 entries per retained root for SQL-only stress")
    args = parser.parse_args()
    if not (50 <= args.remove <= 100_000 and args.remove + 50 <= args.tracks <= 1_000_000
            and args.trials > 0):
        parser.error("need positive trials, 50..100000 removed, >=50 retained, <=1M total")
    if args.tracks - args.remove > 700_000 and not args.oversize_sql:
        parser.error("retained roots exceed the normal scan budget; see --oversize-sql")
    with tempfile.TemporaryDirectory(prefix="jwm-music-locks-") as temp:
        source, target = Path(temp) / "seed.db", Path(temp) / "trial.db"
        with closing(connect(source)) as db:
            seed(db, args)
        for i in range(args.trials):
            shutil.copyfile(source, target)
            print(json.dumps(dict(trial=i, **trial(target, args))), flush=True)
            target.unlink()


if __name__ == "__main__":
    main()
