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


def removal_trace_lines(missing):
    assert missing in (16, 256, 257)
    branch = "SPARSE" if missing <= 256 else "BROAD"
    prefix = f"JWM_MUSIC_{branch}"
    return branch.lower(), f"{prefix} staged={missing}", f"{prefix} committed={missing}"


def verify_removal_trace(lines, missing, staged_count, committed_count):
    _, staged, committed = removal_trace_lines(missing)
    records = [line for line in lines if line.startswith(("JWM_MUSIC_SPARSE ", "JWM_MUSIC_BROAD "))]
    # Exact whole sequence: every staged attempt precedes the sole publication.
    expected = [staged] * staged_count + [committed] * committed_count
    assert records == expected, (records, expected)
