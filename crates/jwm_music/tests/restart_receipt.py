"""Read-only fixture checkpoint evidence at the existing restart boundary."""
from contextlib import closing
import sqlite3


def snapshot(database, expected_source):
    # One SQLite read snapshot, no storage changes and no source path in the
    # result. This runs on the isolated native fixture, never a user library.
    try:
        with closing(sqlite3.connect(database.as_uri() + "?mode=ro", uri=True,
                                      timeout=0.05)) as db:
            row = db.execute("""
                SELECT (SELECT count(*) FROM queue_items), s.cursor, e.epoch,
                       (SELECT q.id FROM queue_items q JOIN tracks t ON t.id=q.track_id
                         WHERE t.path=? ORDER BY q.id LIMIT 1),
                       p.queue_id, p.position_us, p.state, p.session_epoch
                FROM queue_state s CROSS JOIN queue_session e
                LEFT JOIN queue_playback p ON p.singleton=1
                WHERE s.singleton=1 AND e.singleton=1
            """, (str(expected_source),)).fetchone()
        if row is None:
            return {"available": False, "reason": "missing-state"}
        count, cursor, epoch, expected, saved, position, state, saved_epoch = row
        return {"available": True, "count": count, "cursor": cursor,
                "epoch": epoch, "expected_target": expected, "checkpoint_id": saved,
                "position_us": position,
                "state": state if state in (None, "Playing", "Paused", "Stopped") else "other",
                "checkpoint_epoch": saved_epoch}
    except sqlite3.Error as error:
        # Do not emit SQLite exception messages, which may contain paths.
        return {"available": False, "reason": type(error).__name__}
