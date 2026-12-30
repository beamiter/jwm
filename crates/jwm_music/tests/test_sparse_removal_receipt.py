from pathlib import Path
import sqlite3
import tempfile
import unittest

from sparse_removal_receipt import retained_digest, verify_removal, removal_trace_lines, verify_removal_trace


class SparseReceipt(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.db = self.root / "fixture.sqlite"
        self.removed = [self.root / f"track-{i:06}.wav" for i in range(2)]
        with sqlite3.connect(self.db) as db:
            db.executescript("""
                CREATE TABLE tracks(id INTEGER PRIMARY KEY, root_id INTEGER, path TEXT,
                  identity TEXT,title TEXT,artist TEXT,album TEXT,duration REAL);
                CREATE VIRTUAL TABLE search USING fts5(title,content='tracks',content_rowid='id');
                CREATE TRIGGER ai AFTER INSERT ON tracks BEGIN
                  INSERT INTO search(rowid,title) VALUES(new.id,new.title); END;
                CREATE TRIGGER ad AFTER DELETE ON tracks BEGIN
                  INSERT INTO search(search,rowid,title) VALUES('delete',old.id,old.title); END;
            """)
            for i in range(3):
                db.execute("INSERT INTO tracks VALUES(?,1,?,'identity',?,'','',1)",
                           (i+1, str(self.root / f"track-{i:06}.wav"), f"Fixture {i}"))
            db.execute("INSERT INTO tracks VALUES(4,1,?,'identity','Pressure Target','','',10)",
                       (str(self.root / "target.wav"),))
        self.digest = retained_digest(self.db, self.removed)

    def delete(self, stale_fts=False):
        with sqlite3.connect(self.db) as db:
            if stale_fts:
                db.execute("DROP TRIGGER ad")
            db.executemany("DELETE FROM tracks WHERE path=?", [(str(path),) for path in self.removed])

    def test_boundary_trace_rejects_wrong_branch_count_and_order(self):
        for count, expected in ((16, "sparse"), (256, "sparse"), (257, "broad")):
            branch, staged, committed = removal_trace_lines(count)
            self.assertEqual(branch, expected)
            verify_removal_trace(["other", staged], count, 1, 0)
            verify_removal_trace([staged, staged, committed], count, 2, 1)
            for records in ([staged, committed, staged], [staged, staged, committed, committed],
                            [staged, staged, committed.replace(str(count), "255")],
                            [staged, staged, committed, "JWM_MUSIC_BROAD staged=999"]):
                with self.assertRaises(AssertionError):
                    verify_removal_trace(records, count, 2, 1)
        with self.assertRaises(AssertionError):
            removal_trace_lines(258)

    def test_exact_removal_and_fts(self):
        self.delete()
        verify_removal(self.db, self.removed, 4, self.digest)

    def test_stale_fts_rejected_even_when_catalog_digest_matches(self):
        self.delete(stale_fts=True)
        self.assertEqual(retained_digest(self.db, []), self.digest)
        with self.assertRaises(AssertionError):
            verify_removal(self.db, self.removed, 4, self.digest)

    def test_same_count_wrong_identity_rejected(self):
        self.delete()
        with sqlite3.connect(self.db) as db:
            db.execute("UPDATE tracks SET identity='foreign' WHERE id=3")
        with self.assertRaises(AssertionError):
            verify_removal(self.db, self.removed, 4, self.digest)


if __name__ == "__main__":
    unittest.main()
