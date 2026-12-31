#!/usr/bin/env python3
"""Exercise the real scanner under queue writer pressure on a private catalog.

The metadata is seeded with actual file identities to isolate unchanged
rescans rather than ask ffprobe to re-index 100,000 identical small files.
The scanner still walks and validates every real file and all catalog rows.
This is a CLI/SQLite acceptance fixture, not a GUI or physical-input test.
"""
import argparse
import hashlib
import json
from pathlib import Path
import sqlite3
import subprocess
import tempfile
import time
import wave


def invoke(binary, database, *args):
    return json.loads(subprocess.check_output(
        [str(binary), "--database", str(database), *map(str, args)], timeout=60
    ))


def identity(path):
    stat = path.stat()
    return ":".join(map(str, (
        stat.st_dev, stat.st_ino, stat.st_size,
        *divmod(stat.st_mtime_ns, 10**9), *divmod(stat.st_ctime_ns, 10**9),
    )))


def catalog_digest(database, exclude=None, *, exclude_paths=()):
    excluded = {str(path) for path in exclude_paths}
    if exclude is not None:
        excluded.add(str(exclude))
    digest = hashlib.sha256()
    with sqlite3.connect(database) as connection:
        for row in connection.execute(
            "SELECT id,root_id,path,identity,title,artist,album,duration FROM tracks ORDER BY id"
        ):
            if row[2] in excluded:
                continue
            digest.update(json.dumps(row, ensure_ascii=False).encode() + b"\n")
    return digest.hexdigest()


def seed(binary, work, count):
    root = work / "music"
    root.mkdir()
    database = work / "library.sqlite3"
    invoke(binary, database, "add-root", root)
    target = root / "target.wav"
    with wave.open(str(target), "wb") as writer:
        writer.setparams((1, 2, 8000, 80000, "NONE", "not compressed"))
        writer.writeframes(b"\0" * 160000)
    filler = work / "filler.wav"
    with wave.open(str(filler), "wb") as writer:
        writer.setparams((1, 2, 8000, 8, "NONE", "not compressed"))
        writer.writeframes(b"\0" * 16)
    data = filler.read_bytes()
    with sqlite3.connect(database) as connection:
        root_id = connection.execute(
            "SELECT id FROM roots WHERE path=?", (str(root),)
        ).fetchone()[0]
        rows = [(root_id, str(target), identity(target), "Pressure Target", "", "", 10.)]

        def sources():
            yield from rows
            for index in range(count - 1):
                path = root / f"track-{index:06}.wav"
                path.write_bytes(data)
                yield (root_id, str(path), identity(path), f"Fixture {index}", "", "", .001)

        connection.executemany(
            "INSERT INTO tracks(root_id,path,identity,title,artist,album,duration) VALUES(?,?,?,?,?,?,?)",
            sources(),
        )
    return root, database, target


def run(binary, count):
    with tempfile.TemporaryDirectory(prefix="jwm-music-pressure-") as temporary:
        root, database, target = seed(binary, Path(temporary), count)
        before = catalog_digest(database)
        wanted = invoke(binary, database, "search", "Pressure Target")
        assert len(wanted) == 1 and wanted[0]["path"] == str(target)

        # A genuine separate SQLite WAL writer holds an uncommitted queue
        # insertion. The real CLI scan must complete before it is committed.
        with sqlite3.connect(database, timeout=5) as writer:
            writer.execute("PRAGMA foreign_keys=ON")
            writer.execute("BEGIN IMMEDIATE")
            queue_id = writer.execute(
                "INSERT INTO queue_items(track_id,identity) SELECT id,identity FROM tracks WHERE path=?",
                (str(target),),
            ).lastrowid
            start = time.monotonic_ns()
            summary = invoke(binary, database, "scan", root)
            elapsed = (time.monotonic_ns() - start) / 1e6
            assert summary == {
                "visited": count, "unchanged": count, "indexed": 0,
                "removed": 0, "rejected": 0, "diagnostics": [],
            }, summary
            assert catalog_digest(database) == before
            with sqlite3.connect(database) as observer:
                assert observer.execute("SELECT count(*) FROM queue_items").fetchone() == (0,)
            writer.commit()

        with sqlite3.connect(database) as observer:
            assert observer.execute(
                "SELECT q.id,t.path,q.identity=t.identity FROM queue_items q JOIN tracks t ON t.id=q.track_id"
            ).fetchall() == [(queue_id, str(target), 1)]
        assert catalog_digest(database) == before
        assert invoke(binary, database, "search", "Pressure Target") == wanted
        print(json.dumps({
            "tracks": count, "scan_under_writer_ms": elapsed,
            "catalog_unchanged": True, "queue_commit_exact": True,
        }), flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--tracks", type=int, choices=(10_000, 100_000), nargs="+",
                        default=(10_000, 100_000))
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    for count in args.tracks:
        run(binary, count)
