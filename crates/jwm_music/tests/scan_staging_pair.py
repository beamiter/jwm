#!/usr/bin/env python3
"""Same-fixture paired incremental scan timing under a held main WAL writer.

This uses the real locked release CLI, not GTK or physical-device timing.
"""
import argparse
import hashlib
import json
from pathlib import Path
import sqlite3
import tempfile
import time

from unchanged_scan_pressure import catalog_digest, invoke, seed


def measure(before, after, count, pairs):
    with tempfile.TemporaryDirectory(prefix="jwm-music-stage-pair-") as temporary:
        root, database, target = seed(before, Path(temporary), count)
        original = catalog_digest(database)
        expected = invoke(before, database, "search", "Pressure Target")
        assert len(expected) == 1 and expected[0]["path"] == str(target)
        queue = []
        for trial in range(pairs + 2):
            order = (before, after) if trial % 2 == 0 else (after, before)
            timings = {}
            for binary in order:
                with sqlite3.connect(database, timeout=5) as writer:
                    writer.execute("PRAGMA foreign_keys=ON")
                    writer.execute("BEGIN IMMEDIATE")
                    queue_id = writer.execute(
                        "INSERT INTO queue_items(track_id,identity) SELECT id,identity FROM tracks WHERE path=?",
                        (str(target),),
                    ).lastrowid
                    start = time.monotonic_ns()
                    summary = invoke(binary, database, "scan", root)
                    timings[binary] = (time.monotonic_ns() - start) / 1e6
                    assert summary == {
                        "visited": count, "unchanged": count, "indexed": 0,
                        "removed": 0, "rejected": 0, "diagnostics": [],
                    }, summary
                    assert catalog_digest(database) == original
                    with sqlite3.connect(database) as observer:
                        assert observer.execute("SELECT count(*) FROM queue_items").fetchone() == (len(queue),)
                    writer.commit()
                    queue.append((queue_id, str(target), 1))
                with sqlite3.connect(database) as observer:
                    assert observer.execute(
                        "SELECT q.id,t.path,q.identity=t.identity FROM queue_items q JOIN tracks t ON t.id=q.track_id ORDER BY q.id"
                    ).fetchall() == queue
                assert invoke(binary, database, "search", "Pressure Target") == expected
            print(json.dumps({
                "tracks": count, "trial": trial, "warmup": trial < 2,
                "before_ms": timings[before], "after_ms": timings[after],
                "catalog_digest": original, "queue_entries": len(queue),
            }), flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--before", type=Path, required=True)
    parser.add_argument("--after", type=Path, required=True)
    parser.add_argument("--pairs", type=int, default=8)
    args = parser.parse_args()
    if not 1 <= args.pairs <= 100:
        parser.error("pairs must be between 1 and 100")
    before, after = args.before.resolve(strict=True), args.after.resolve(strict=True)
    hashes = [hashlib.file_digest(p.open("rb"), "sha256").hexdigest() for p in (before, after)]
    if hashes[0] == hashes[1]:
        parser.error("expected distinct binaries")
    print(json.dumps({"before_sha256": hashes[0], "after_sha256": hashes[1]}), flush=True)
    for count in (10_000, 100_000):
        measure(before, after, count, args.pairs)


if __name__ == "__main__":
    main()
