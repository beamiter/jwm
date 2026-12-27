import json
from pathlib import Path
import sqlite3
import tempfile
import unittest

from restart_receipt import snapshot


class RestartReceiptTest(unittest.TestCase):
    def test_observes_exact_cursor_then_committed_checkpoint_without_mutation(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            database = root / "fixture.sqlite3"
            first = root / "private-first.wav"
            target = root / "private-second.wav"
            with sqlite3.connect(database) as db:
                db.executescript("""
                    CREATE TABLE tracks(id INTEGER PRIMARY KEY, path TEXT);
                    CREATE TABLE queue_items(id INTEGER PRIMARY KEY, track_id INTEGER);
                    CREATE TABLE queue_state(singleton INTEGER PRIMARY KEY, cursor INTEGER);
                    CREATE TABLE queue_session(singleton INTEGER PRIMARY KEY, epoch INTEGER);
                    CREATE TABLE queue_playback(singleton INTEGER PRIMARY KEY, queue_id INTEGER,
                        position_us INTEGER, state TEXT, session_epoch INTEGER);
                    INSERT INTO queue_items VALUES(7, 1), (19, 2);
                    INSERT INTO queue_state VALUES(1, 7);
                    INSERT INTO queue_session VALUES(1, 4);
                """)
                db.executemany("INSERT INTO tracks VALUES(?,?)", [(1,str(first)),(2,str(target))])
            before = database.read_bytes()
            pending = snapshot(database, target)
            self.assertEqual(pending, {"available": True, "count": 2, "cursor": 7,
                             "epoch": 4, "expected_target": 19, "checkpoint_id": None,
                             "position_us": None, "state": None, "checkpoint_epoch": None})
            self.assertEqual(database.read_bytes(), before)
            with sqlite3.connect(database) as db:
                db.execute("UPDATE queue_state SET cursor=19")
                db.execute("UPDATE queue_session SET epoch=5")
                db.execute("INSERT INTO queue_playback VALUES(1,19,1500000,'Paused',5)")
            before = database.read_bytes()
            restored = snapshot(database, target)
            self.assertEqual(restored, {"available": True, "count": 2, "cursor": 19,
                             "epoch": 5, "expected_target": 19, "checkpoint_id": 19,
                             "position_us": 1500000, "state": "Paused", "checkpoint_epoch": 5})
            self.assertEqual(database.read_bytes(), before)
            self.assertNotIn("private-", json.dumps(restored))
            self.assertIsNone(snapshot(database, root / "absent")["expected_target"])

    def test_unavailable_database_is_not_created_and_error_is_bounded(self):
        with tempfile.TemporaryDirectory() as directory:
            database = Path(directory) / "unavailable.sqlite3"
            observed = snapshot(database, Path(directory) / "private.wav")
            self.assertEqual(observed, {"available": False, "reason": "OperationalError"})
            self.assertFalse(database.exists())


if __name__ == "__main__":
    unittest.main()
