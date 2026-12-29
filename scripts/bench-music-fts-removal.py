#!/usr/bin/env python3
"""Paired Python SQLite WAL diagnostic for the indexed root-removal SQL.

A keeps the row trigger. B executes the production schema and budget gates.
Each JSON line records one alternating pair, including warmups and A/A.
This measures a SQL transaction, not Rust, concurrency, audio or GTK.
"""
import argparse
from contextlib import closing
import json
from pathlib import Path
import re
import runpy
import shutil
import sqlite3
import tempfile
from time import perf_counter_ns as now

HERE = Path(__file__).resolve().parent
SRC = HERE.parent / "crates/jwm_music/src"
fixture = runpy.run_path(str(HERE / "bench-music-catalog-locks.py"))
check = fixture["check"]
SCHEMA = (SRC / "rebuild_schema.sql").read_text()
BUDGET = (SRC / "rebuild_budget.sql").read_text()
TRIGGER, = re.findall(r'const DELETE_TRIGGER: &str = r#"(.*?)"#;', fixture["SOURCE"], re.S)
TRIGGERS = "SELECT name,sql FROM sqlite_schema WHERE type='trigger' ORDER BY name"


def verify(db, args, triggers):
    keep = args.tracks - args.remove
    expected = [(i + 1, args.remove + 1, f"identity{args.remove + 1}")
                for i in range(512) if not args.mixed or i % 32 == 0]
    check(db.execute(TRIGGERS).fetchall() == triggers, "trigger definitions")
    check(db.execute("SELECT * FROM roots").fetchall() == [(2, "/r2")], "root")
    check(db.execute("SELECT count(*) FROM tracks").fetchone() == (keep,), "survivors")
    check(db.execute("SELECT * FROM queue_items ORDER BY id").fetchall() == expected, "queue")
    check(db.execute("""SELECT count(*) FROM queue_items q JOIN tracks t ON t.id=q.track_id
                     WHERE q.identity=t.identity AND t.path='/r2/t0000001.wav'""").fetchone()
          == (len(expected),), "live queue identity")
    check(db.execute("SELECT cursor,epoch FROM queue_state CROSS JOIN queue_session").fetchone()
          == ((None, 2) if args.mixed else (2, 1)), "session")
    check(db.execute("SELECT * FROM queue_playback").fetchall()
          == ([] if args.mixed else [(1, 2, 1400000, "Paused", 1)]), "checkpoint")
    check(not db.execute("PRAGMA foreign_key_check").fetchall(), "foreign keys")
    for term, count in (("r1", 0), ("r2", keep)):
        check(db.execute("SELECT count(*) FROM search WHERE search MATCH ?", (term,)).fetchone()
              == (count,), "FTS result")
    db.execute("INSERT INTO search(search,rank) VALUES('integrity-check',1)")


def arm(source, args, triggers, candidate):
    target = source.with_name("trial.db")
    shutil.copyfile(source, target)
    with closing(fixture["connect"](target)) as db:
        start = now()
        db.execute("BEGIN IMMEDIATE")
        root, = db.execute("SELECT id FROM roots WHERE path=?1", ("/r1",)).fetchone()
        if db.execute(fixture["QUEUE_CHECK"]).fetchone()[0]:
            db.execute(fixture["QUEUE_INDEX"])
        rebuild = bool(candidate and db.execute(SCHEMA, (TRIGGER,)).fetchone()[0]
                       and db.execute(BUDGET, (root,)).fetchone()[0])
        if rebuild:
            db.execute("DROP TRIGGER main.tracks_ad")
        check(db.execute("DELETE FROM roots WHERE path=?1", ("/r1",)).rowcount == 1, "delete")
        if rebuild:
            db.execute("INSERT INTO search(search) VALUES('rebuild')")
            db.execute(TRIGGER)
        check(db.in_transaction, "transaction boundary")
        db.execute("COMMIT")
        elapsed = now() - start
        check(rebuild == (candidate and args.tracks - args.remove == 1), "branch")
        verify(db, args, triggers)
    target.unlink()
    return elapsed, rebuild


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--remove", type=int, default=50_000)
    parser.add_argument("--warmup", type=int, default=2)
    parser.add_argument("--trials", type=int, default=6, help="measured pairs per arm and scenario")
    args = parser.parse_args()
    if not (8192 <= args.remove <= 100_000 and args.warmup >= 0 and args.trials > 0):
        parser.error("need 8192..100000 removed, nonnegative warmup and positive trials")
    for keep, mixed in ((1, False), (1, True), (args.remove, False)):
        args.tracks, args.mixed = args.remove + keep, mixed
        with tempfile.TemporaryDirectory(prefix="jwm-music-pair-") as temp:
            source = Path(temp) / "seed.db"
            with closing(fixture["connect"](source)) as db:
                fixture["seed"](db, args)
                triggers = db.execute(TRIGGERS).fetchall()
            for trial in range(args.warmup + args.trials):
                for control in (False, True):
                    pair = [None, None]
                    for slot in ((0, 1) if trial % 2 == 0 else (1, 0)):
                        pair[slot] = arm(source, args, triggers, slot == 1 and not control)
                    print(json.dumps(dict(sqlite=sqlite3.sqlite_version, removed=args.remove,
                                          kept=keep, mixed=mixed, control=control, trial=trial,
                                          warmup=trial < args.warmup, second_slot_first=bool(trial % 2),
                                          baseline_ns=pair[0][0], candidate_ns=pair[1][0],
                                          rebuilt=pair[1][1])), flush=True)


if __name__ == "__main__":
    main()
