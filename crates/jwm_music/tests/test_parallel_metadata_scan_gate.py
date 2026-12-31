"""Real process tests of the new two-input fixture; no GTK claim."""
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess
import tempfile
import time
import unittest
import wave

from metadata_scan_gate import (PROBE_ARGUMENTS, install_parallel_metadata_gate,
                                read_metadata_gate)
from unchanged_scan_pressure import catalog_digest


class ParallelMetadataGateTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.shim = self.root / "ffprobe"
        install_parallel_metadata_gate(self.shim)
        self.targets = [self.root / name for name in ("one.wav", "two.wav", "wrong.wav")]
        for i, path in enumerate(self.targets):
            with wave.open(str(path), "wb") as audio:
                audio.setparams((1, 2, 8000, 8000, "NONE", "not compressed"))
                audio.writeframes(bytes([i, 0]) * 8000)
        self.release = self.root / "release"
        self.preflights = self.root / "preflights"
        self.markers = [self.root / f"ready-{i}" for i in range(2)]
        self.real = shutil.which("ffprobe")
        self.assertIsNotNone(self.real)
        self.env = {**os.environ, "JWM_TEST_REAL_PROBE": self.real,
                    "JWM_TEST_METADATA_TARGET": str(self.targets[0]),
                    "JWM_TEST_METADATA_SECOND_TARGET": str(self.targets[1]),
                    "JWM_TEST_PROBE_READY": str(self.root / "ready"),
                    "JWM_TEST_PROBE_RELEASE": str(self.release),
                    "JWM_TEST_PREFLIGHT_LOG": str(self.preflights)}
        self.children = []
        self.addCleanup(self.reap)

    def reap(self):
        for child in self.children:
            if child.poll() is None:
                child.kill()
            child.communicate()

    def start(self, index, args=PROBE_ARGUMENTS):
        with self.targets[index].open("rb") as source:
            child = subprocess.Popen([self.shim, *args], stdin=source, env=self.env,
                                     stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        self.children.append(child)
        return child

    def parked(self, children):
        deadline = time.monotonic() + 2
        while not all(p.is_file() for p in self.markers):
            self.assertTrue(all(c.poll() is None for c in children))
            self.assertLess(time.monotonic(), deadline)
            time.sleep(.01)
        records = [read_metadata_gate(p) for p in self.markers]
        self.assertEqual([pid for pid, _ in records], [c.pid for c in children])
        self.assertNotEqual(records[0][0], records[1][0])
        for target, (pid, _) in zip(self.targets, records):
            self.assertTrue(os.path.samestat(target.stat(), Path(f"/proc/{pid}/fd/0").stat()))
        return records

    def test_preflight_and_wrong_input(self):
        output = subprocess.check_output([self.shim, "-version"], env=self.env, timeout=3)
        self.assertIn(b"ffprobe version", output)
        self.assertEqual(len(self.preflights.read_text().splitlines()), 1)
        for child in (self.start(2), self.start(0, ["-version-invalid"])):
            output, _ = child.communicate(timeout=3)
            self.assertNotEqual(child.returncode, 0)
            self.assertEqual(output, b"")
        self.assertFalse(any(p.exists() for p in self.markers))

    def test_two_children_cancel_and_rearm_then_exact_real_outputs(self):
        original = [self.start(i) for i in range(2)]
        first = self.parked(original)
        duplicate = self.start(0)
        data, _ = duplicate.communicate(timeout=1)
        self.assertNotEqual(duplicate.returncode, 0)
        self.assertEqual(data, b"")
        self.assertEqual(self.parked(original), first)
        for child in original:
            child.kill()
            data, _ = child.communicate(timeout=1)
            self.assertNotEqual(child.returncode, 0)
            self.assertEqual(data, b"")
        self.assertFalse(self.release.exists())
        for marker in self.markers:
            marker.unlink()
        retry = [self.start(i) for i in range(2)]
        second = self.parked(retry)
        self.assertGreater(min(stamp for _, stamp in second), max(stamp for _, stamp in first))
        self.release.touch()
        for index, child in enumerate(retry):
            data, err = child.communicate(timeout=3)
            self.assertEqual(child.returncode, 0, err)
            with self.targets[index].open("rb") as source:
                expected = subprocess.check_output([self.real, *PROBE_ARGUMENTS],
                                                   stdin=source, timeout=3)
            self.assertEqual(data, expected)
        late = self.start(1)
        data, _ = late.communicate(timeout=1)
        self.assertNotEqual(late.returncode, 0)
        self.assertEqual(data, b"")

    def test_digest_excludes_only_explicit_paths(self):
        database = self.root / "catalog.sqlite3"
        with sqlite3.connect(database) as db:
            db.execute("CREATE TABLE tracks(id,root_id,path,identity,title,artist,album,duration)")
            db.execute("INSERT INTO tracks VALUES(1,1,'old','i','old','','',1.)")
        original = catalog_digest(database)
        with sqlite3.connect(database) as db:
            db.executemany("INSERT INTO tracks VALUES(?,1,?,'i',?,'','',1.)",
                           [(2, "newA", "a"), (3, "newB", "b")])
        self.assertEqual(catalog_digest(database, exclude_paths=["newA", "newB"]), original)
        self.assertNotEqual(catalog_digest(database, exclude="newA"), original)
        self.assertEqual(catalog_digest(database, exclude="newA"),
                         catalog_digest(database, exclude_paths=["newA"]))
        with sqlite3.connect(database) as db:
            db.execute("UPDATE tracks SET title='wrong' WHERE id=1")
        self.assertNotEqual(catalog_digest(database, exclude_paths=["newA", "newB"]), original)

    def test_both_deadlines_fail_closed(self):
        children = [self.start(i) for i in range(2)]
        self.parked(children)
        for child in children:
            data, err = child.communicate(timeout=4)
            self.assertNotEqual(child.returncode, 0)
            self.assertEqual(data, b"")
            self.assertIn(b"gate expired", err)
        self.assertFalse(self.release.exists())


if __name__ == "__main__":
    unittest.main()
