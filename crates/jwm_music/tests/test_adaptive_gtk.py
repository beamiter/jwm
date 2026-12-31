"""Exercise the native benchmark's measurement and rejection paths without GTK."""
import json
import os
from pathlib import Path
import shutil
import signal
import sqlite3
import subprocess
import tempfile
from types import SimpleNamespace
from unittest.mock import patch
import unittest

from adaptive_gtk import PROBE_ARGUMENTS, identity, sample, silence, verify_catalog


class AdaptiveReceipts(unittest.TestCase):
    def test_process_tree_samples_real_ffprobe_and_validates_its_stdin(self):
        binary = Path(shutil.which("ffprobe")).resolve(strict=True)
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary).resolve()
            source = root / "input.wav"
            silence(source, 75)
            with source.open("rb") as audio, subprocess.Popen(
                    [binary, *PROBE_ARGUMENTS], stdin=audio, stdout=subprocess.PIPE) as probe:
                # Hold this test child only. The GUI benchmark never stops probes.
                probe.send_signal(signal.SIGSTOP)
                try:
                    rss, active = sample(os.getpid(), root, binary)
                    self.assertGreater(rss[os.getpid()], 0)
                    self.assertIn(probe.pid, rss)
                    self.assertEqual(active[probe.pid], source.name)
                    with self.assertRaises(AssertionError):
                        sample(os.getpid(), root / "wrong", binary)
                    with patch.object(Path, "readlink", side_effect=PermissionError):
                        with self.assertRaises(PermissionError):
                            sample(os.getpid(), root, binary)
                finally:
                    probe.send_signal(signal.SIGCONT)
                output, _ = probe.communicate(timeout=10)
                self.assertEqual(probe.returncode, 0)
                self.assertEqual(float(json.loads(output)["format"]["duration"]), 75)

    def test_denial_during_confirmed_probe_exit_cannot_count_as_evidence(self):
        binary = Path(shutil.which("ffprobe")).resolve(strict=True)
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary).resolve()
            source = root / "input.wav"
            silence(source, 75)
            with source.open("rb") as audio, subprocess.Popen(
                    [binary, *PROBE_ARGUMENTS], stdin=audio, stdout=subprocess.PIPE) as probe:
                probe.send_signal(signal.SIGSTOP)

                def exit_before_readlink():
                    probe.kill()
                    probe.wait(timeout=5)
                    raise PermissionError

                counters = {"denied_during_exit": 0}
                try:
                    with patch.object(Path, "readlink", side_effect=exit_before_readlink):
                        _, active = sample(os.getpid(), root, binary, counters)
                    self.assertEqual(counters["denied_during_exit"], 1)
                    self.assertEqual(active, {})
                finally:
                    if probe.poll() is None:
                        probe.kill()

    def test_exact_catalog_rejects_stale_metadata_ids_and_missing_fts(self):
        with tempfile.TemporaryDirectory() as temporary, sqlite3.connect(":memory:") as db:
            root = Path(temporary)
            db.executescript("""
                CREATE TABLE tracks(id INTEGER PRIMARY KEY, root_id, path, identity,
                                    title, artist, album, duration);
                CREATE VIRTUAL TABLE search USING fts5(title);
            """)
            args = SimpleNamespace(cold=False, changed=1, tracks=2)
            for i, (title, duration) in enumerate([("Currentfixture", .01), ("Oldfixture", .001)]):
                path = root / f"source-{i:06}.wav"
                path.touch()
                db.execute("INSERT INTO tracks VALUES(?,2,?,?,?,'','',?)",
                           (i+3, str(path), identity(path), title, duration))
                db.execute("INSERT INTO search(rowid,title) VALUES(?,?)", (i+3, title))
            verify_catalog(db, root, 2, args)
            db.commit()
            for sql in ("UPDATE tracks SET identity='stale' WHERE id=3",
                        "UPDATE tracks SET id=9 WHERE id=4",
                        "DELETE FROM search WHERE rowid=3"):
                with self.subTest(sql=sql), self.assertRaises(AssertionError):
                    db.execute(sql)
                    verify_catalog(db, root, 2, args)
                db.rollback()


if __name__ == "__main__":
    unittest.main()
