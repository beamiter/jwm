"""Exercise the shipped SQL gates against a disposable WAL database, then
recompute the historical CSV comparison and inspect the captured JSON lines.
Python 3.11+ with SQLite FTS5, no running player required.
"""
from argparse import Namespace
from collections import defaultdict
from contextlib import closing
import csv
import json
from pathlib import Path
import runpy
import sqlite3
from statistics import median
import tempfile

HERE = Path(__file__).resolve().parent
PAIR = runpy.run_path(str(HERE.parents[2] / "scripts/bench-music-fts-removal.py"))
FIXTURE = PAIR["fixture"]


def eligible(db, root):
    return bool(db.execute(PAIR["SCHEMA"], (PAIR["TRIGGER"],)).fetchone()[0]
                and db.execute(PAIR["BUDGET"], (root,)).fetchone()[0])


def contracts(path):
    connect = FIXTURE["connect"]
    config = Namespace(remove=8192, tracks=8704, mixed=True)
    with closing(connect(path)) as db, closing(connect(path)) as reader:
        FIXTURE["seed"](db, config)
        assert eligible(db, 1) and not eligible(db, 2)
        for change in (
            "DELETE FROM tracks WHERE id=1",
            "INSERT INTO tracks VALUES(124000,2,'/r2/new','i','added','','',60)",
            "UPDATE tracks SET artist=zeroblob(2100000) WHERE id=8200",
            "DROP INDEX tracks_by_root",
            "CREATE TRIGGER test AFTER UPDATE ON tracks BEGIN SELECT 1; END",
            "CREATE TEMP TRIGGER test AFTER DELETE ON tracks BEGIN SELECT 1; END",
            "DROP TRIGGER tracks_ad",
        ):
            db.execute("BEGIN IMMEDIATE")
            db.execute(change)
            assert not eligible(db, 1), change
            db.rollback()
            assert eligible(db, 1)
        db.execute("BEGIN IMMEDIATE")
        db.execute("INSERT INTO roots VALUES (0,'/r0')")
        db.execute("UPDATE tracks SET root_id=0 WHERE id>8500")
        assert eligible(db, 1)
        db.execute("INSERT INTO tracks VALUES(24000,0,'/r0/new','i','added','','',60)")
        assert not eligible(db, 1)
        db.rollback()

        def revision():
            return reader.execute("PRAGMA data_version").fetchone()

        old = revision()
        db.execute("BEGIN IMMEDIATE")
        assert db.execute(FIXTURE["SAVE"], (2, 1400000, "Paused", 1)).rowcount == 0
        db.commit()
        assert old == revision()
        db.execute("BEGIN IMMEDIATE")
        assert db.execute(FIXTURE["SAVE"], (2, 2400000, "Paused", 1)).rowcount == 1
        db.commit()
        assert old != revision()
        triggers = db.execute(PAIR["TRIGGERS"]).fetchall()
        db.execute("UPDATE queue_session SET epoch=9223372036854775807")
        db.execute("UPDATE queue_playback SET session_epoch=9223372036854775807")
        db.execute("BEGIN IMMEDIATE")
        db.execute("DROP TRIGGER main.tracks_ad")
        try:
            db.execute("DELETE FROM roots WHERE id=1")
        except sqlite3.IntegrityError as error:
            assert "session limit" in str(error)
        else:
            raise AssertionError("failed to abort on epoch overflow")
        db.rollback()
        assert eligible(db, 1)
        assert db.execute("SELECT count(*) FROM queue_items").fetchone() == (512,)
        assert db.execute("SELECT * FROM queue_playback").fetchone() == (
            1, 2, 2400000, "Paused", 9223372036854775807)
        db.execute("INSERT INTO search(search,rank) VALUES('integrity-check',1)")
        db.execute("UPDATE queue_session SET epoch=1")
        db.execute("UPDATE queue_playback SET session_epoch=1")

        def hits():
            return reader.execute("SELECT count(*) FROM search WHERE search MATCH 'r1'").fetchone()[0]

        reader.execute("BEGIN")
        assert hits() == 8192
        db.execute("BEGIN IMMEDIATE")
        db.execute("DROP TRIGGER main.tracks_ad")
        db.execute("DELETE FROM roots WHERE id=1")
        assert hits() == 8192
        db.execute("INSERT INTO search(search) VALUES('rebuild')")
        db.execute(PAIR["TRIGGER"])
        db.commit()
        assert hits() == 8192
        reader.commit()
        assert hits() == 0
        PAIR["verify"](db, config, triggers)
        print("SQL contract checks passed", sqlite3.sqlite_version)


def pairs(key, rows):
    # Nearest rank P95 is max for the recorded groups of 6 or 8.
    assert len(rows) in (6, 8)
    a, b = zip(*rows)
    print(key, "n", len(a), "A and B median/max ms, paired median delta ms",
          *[round(x, 3) for x in (median(a), max(a), median(b), max(b),
                                 median(x-y for x, y in rows))],
          "B faster", sum(x > y for x, y in rows))


def report():
    groups = defaultdict(list)
    with (HERE.parent / "music-queue-cascade-20261228/raw.csv").open() as fp:
        original = list(csv.DictReader(fp))
    assert len(original) == 120
    for row in original:
        if row["removed_tracks"] == "50000" and int(row["trial"]) >= 2:
            key = ("FK", row["queue_entries"], row["retain_all"], row["control"])
            groups[key].append((float(row["baseline_ms"]), float(row["candidate_ms"])))
    with (HERE.parent / "music-scan-delete-writer-20261228/raw.csv").open() as fp:
        for row in csv.DictReader(fp):
            if (row["removed_tracks"], row["all_retained"], row["aa_control"]) == (
                    "50000", "true", "false") and int(row["trial"]) >= 2:
                for op in ("publication", "enqueue"):
                    groups[op].append((float(row[f"a_{op}_ms"]), float(row[f"b_{op}_ms"])))
    recorded = []
    for name, n in (("fts-pairs.jsonl", 50000), ("fts-scale.jsonl", 99999)):
        data = list(map(json.loads, (HERE / name).read_text().splitlines()))
        assert len(data) == 48 and all(r["removed"] == n for r in data)
        recorded.extend(data)
    for row in recorded:
        assert row["warmup"] == (row["trial"] < 2)
        assert row["second_slot_first"] == bool(row["trial"] % 2)
        assert row["rebuilt"] == (not row["control"] and row["kept"] == 1)
        if not row["warmup"]:
            key = ("FTS", row["removed"], row["kept"], row["mixed"], row["control"])
            groups[key].append((row["baseline_ns"] / 1e6, row["candidate_ns"] / 1e6))
    for key, values in groups.items():
        pairs(key, values)
    locks = defaultdict(list)
    for row in map(json.loads, (HERE / "locks.jsonl").read_text().splitlines()):
        locks[row["tracks"], row["retained"]].append(row)
    assert {key: len(v) for key, v in locks.items()} == {
        (100000, 512): 3, (100000, 16): 3, (800000, 512): 1, (1000000, 512): 1}
    for key, rows in locks.items():
        print("locks", key, "n", len(rows), "delete/commit/wait/old/new ms",
              *(round(median(r[col + "_ns"] for r in rows) / 1e6, 3)
                for col in ("delete", "commit", "writer_wait", "fts_old", "fts_new")))


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("assertions must be enabled")
    with tempfile.TemporaryDirectory() as folder:
        contracts(Path(folder) / "catalog.sqlite")
    report()
