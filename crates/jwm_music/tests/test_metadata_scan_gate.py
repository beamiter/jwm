import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time
import unittest
import wave

from metadata_scan_gate import PROBE_ARGUMENTS, install_metadata_gate, read_metadata_gate


class MetadataScanGateTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.shim = self.root / "ffprobe"
        install_metadata_gate(self.shim)
        self.target = self.root / "target.wav"
        with wave.open(str(self.target), "wb") as audio:
            audio.setparams((1, 2, 8000, 8000, "NONE", "not compressed"))
            audio.writeframes(b"\0" * 16000)
        self.other = self.root / "other.wav"
        self.other.write_bytes(self.target.read_bytes())
        self.ready = self.root / "ready"
        self.release = self.root / "release"
        self.assertIsNotNone(shutil.which("ffprobe"))
        self.env = {**os.environ,
                    "JWM_TEST_REAL_PROBE": shutil.which("ffprobe"),
                    "JWM_TEST_METADATA_TARGET": str(self.target),
                    "JWM_TEST_PROBE_READY": str(self.ready),
                    "JWM_TEST_PROBE_RELEASE": str(self.release)}

    def wait_ready(self, child):
        deadline = time.monotonic() + 2
        while not self.ready.exists():
            self.assertIsNone(child.poll(), "metadata gate exited before parking")
            self.assertLess(time.monotonic(), deadline)
            time.sleep(.01)
        pid, stamp = read_metadata_gate(self.ready)
        self.assertEqual(pid, child.pid)
        self.assertTrue(os.path.samestat(self.target.stat(), Path(f"/proc/{pid}/fd/0").stat()))
        return stamp

    def test_preflight_real_and_wrong_inode_or_arguments_never_park(self):
        preflight = subprocess.run([self.shim, "-version"], env=self.env, capture_output=True, timeout=3)
        self.assertEqual(preflight.returncode, 0)
        self.assertIn(b"ffprobe version", preflight.stdout)
        for file, args in [(self.other, PROBE_ARGUMENTS), (self.target, ["-v", "error", "other"])]:
            with file.open("rb") as source:
                run = subprocess.run([self.shim, *args], stdin=source, env=self.env,
                                     capture_output=True, timeout=3)
            self.assertNotEqual(run.returncode, 0)
            self.assertFalse(self.ready.exists())
            self.assertEqual(run.stdout, b"")

    def test_exact_request_holds_then_executes_real_probe(self):
        with self.target.open("rb") as source:
            child = subprocess.Popen([self.shim, *PROBE_ARGUMENTS], stdin=source,
                                     env=self.env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        try:
            self.wait_ready(child)
            self.assertIsNone(child.poll())
            self.release.touch()
            out, err = child.communicate(timeout=3)
            self.assertEqual(child.returncode, 0, err)
            result = json.loads(out)
            self.assertEqual(result["streams"][0]["codec_type"], "audio")
            self.assertEqual(float(result["format"]["duration"]), 1.)
            with self.target.open("rb") as exact:
                self.assertEqual(out, subprocess.check_output(
                    [self.env["JWM_TEST_REAL_PROBE"], *PROBE_ARGUMENTS],
                    stdin=exact, timeout=3))
        finally:
            if child.poll() is None:
                child.kill()
                child.communicate()

    def test_unreleased_gate_expires_without_metadata(self):
        with self.target.open("rb") as source:
            child = subprocess.Popen([self.shim, *PROBE_ARGUMENTS], stdin=source,
                                     env=self.env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        try:
            self.wait_ready(child)
            out, err = child.communicate(timeout=3.5)
            self.assertNotEqual(child.returncode, 0)
            self.assertEqual(out, b"")
            self.assertIn(b"metadata test gate expired", err)
            self.assertFalse(self.release.exists())
        finally:
            if child.poll() is None:
                child.kill()
                child.communicate()

    def test_cancel_fixture_counts_only_real_preflights_and_can_rearm_after_exit(self):
        install_metadata_gate(self.shim, count_preflights=True)
        log = self.root / "preflights"
        self.env["JWM_TEST_PREFLIGHT_LOG"] = str(log)
        for attempt in range(2):
            result = subprocess.run([self.shim, "-version"], env=self.env,
                                    capture_output=True, timeout=3)
            self.assertEqual(result.returncode, 0)
            self.assertIn(b"ffprobe version", result.stdout)
            records = [tuple(map(int, line.split())) for line in log.read_text().splitlines()]
            self.assertEqual(len(records), attempt + 1)
            self.assertTrue(all(pid > 0 and stamp > 0 for pid, stamp in records))
            if attempt:
                self.assertGreater(records[1][1], records[0][1])
            with self.target.open("rb") as source:
                child = subprocess.Popen([self.shim, *PROBE_ARGUMENTS], stdin=source,
                                         env=self.env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            try:
                self.wait_ready(child)
                if attempt == 0:
                    child.kill()
                    out, _ = child.communicate(timeout=3)
                    self.assertNotEqual(child.returncode, 0)
                    self.assertEqual(out, b"")
                    self.assertFalse(self.release.exists())
                    self.ready.unlink()
                else:
                    self.release.touch()
                    out, err = child.communicate(timeout=3)
                    self.assertEqual(child.returncode, 0, err)
                    self.assertEqual(json.loads(out)["streams"][0]["codec_type"], "audio")
                self.assertEqual(len(log.read_text().splitlines()), attempt + 1)
            finally:
                if child.poll() is None:
                    child.kill()
                    child.communicate()

    def test_existing_marker_or_release_never_authorizes_another_probe(self):
        self.release.touch()
        with self.target.open("rb") as f:
            run = subprocess.run([self.shim, *PROBE_ARGUMENTS], stdin=f, env=self.env,
                                 capture_output=True, timeout=3)
        self.assertNotEqual(run.returncode, 0)
        self.assertFalse(self.ready.exists())
        self.release.unlink()
        self.ready.write_text("1 0")
        with self.assertRaises(ValueError):
            read_metadata_gate(self.ready)
        with self.target.open("rb") as f:
            run = subprocess.run([self.shim, *PROBE_ARGUMENTS], stdin=f, env=self.env,
                                 capture_output=True, timeout=3)
        self.assertNotEqual(run.returncode, 0)
        self.assertEqual(self.ready.read_text(), "1 0")


if __name__ == "__main__":
    unittest.main()
