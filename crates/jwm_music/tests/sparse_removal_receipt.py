"""Exact private fixture catalog/FTS witness for a sparse removal scan."""

import hashlib
import json
import sqlite3


def retained_digest(database, removed):
    excluded = {str(path) for path in removed}
    digest = hashlib.sha256()
    with sqlite3.connect(database) as connection:
        for row in connection.execute(
            "SELECT id,root_id,path,identity,title,artist,album,duration FROM tracks ORDER BY id"
        ):
            if row[2] not in excluded:
                digest.update(json.dumps(row, ensure_ascii=False).encode() + b"\n")
    return digest.hexdigest()


def verify_removal(database, removed, original_count, digest):
    assert retained_digest(database, []) == digest
    with sqlite3.connect(database) as connection:
        assert connection.execute("SELECT count(*) FROM tracks").fetchone() == (
            original_count - len(removed),
        )
        for path in removed:
            assert connection.execute("SELECT count(*) FROM tracks WHERE path=?", (str(path),)).fetchone() == (0,)
            # The fixture uses unique numeric "Fixture N" titles. Match the
            # entire phrase so other retained numbers cannot satisfy it.
            index = int(path.stem.removeprefix("track-"))
            assert connection.execute("SELECT count(*) FROM search WHERE search MATCH ?",
                                      (f'"Fixture {index}"',)).fetchone() == (0,)
        index = len(removed)
        assert connection.execute("SELECT count(*) FROM search WHERE search MATCH ?",
                                  (f'"Fixture {index}"',)).fetchone() == (1,)
        assert connection.execute("SELECT count(*) FROM search WHERE search MATCH 'Fixture'").fetchone() == (
            original_count - len(removed) - 1,
        )
