#!/usr/bin/env python3
"""Installation transaction tests; no real notebook or SSH connection."""
import argparse
import importlib.util
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch
from concurrent.futures import ThreadPoolExecutor

spec = importlib.util.spec_from_file_location("installer", Path(__file__).with_name("install-notes-sync.py"))
installer = importlib.util.module_from_spec(spec)
spec.loader.exec_module(installer)


class InstallPairTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.base = self.root / "install"

    def build(self, name):
        build = self.root / name
        build.mkdir()
        for binary in installer.BINARIES:
            path = build / binary
            path.write_bytes(f"{name} {binary}".encode())
            path.chmod(0o755)
        return build

    def check(self, current, name):
        self.assertTrue(current.is_symlink())
        self.assertEqual(installer.digest_pair(current.resolve()), os.readlink(current))
        for binary in installer.BINARIES:
            self.assertEqual((current / binary).read_bytes(), f"{name} {binary}".encode())

    def test_update_retains_old_pair_and_is_idempotent(self):
        first, second = self.build("first"), self.build("second")
        current = installer.install_pair(first, self.base)
        old = current.resolve()
        self.check(current, "first")
        self.assertEqual(installer.install_pair(first, self.base).resolve(), old)
        installer.install_pair(second, self.base)
        self.check(current, "second")
        self.assertNotEqual(current.resolve(), old)
        for binary in installer.BINARIES:
            self.assertEqual((old / binary).read_bytes(), f"first {binary}".encode())

    def test_incomplete_build_and_failed_activation_leave_previous_pair(self):
        current = installer.install_pair(self.build("first"), self.base)
        old = current.resolve()
        second = self.build("second")
        (second / installer.BINARIES[1]).unlink()
        with self.assertRaises(ValueError):
            installer.install_pair(second, self.base)
        self.check(current, "first")
        third = self.build("third")
        with patch.object(installer.os, "replace", side_effect=OSError("injected activation failure")):
            with self.assertRaises(OSError):
                installer.install_pair(third, self.base)
        self.assertEqual(current.resolve(), old)
        self.check(current, "first")
        self.assertFalse(list(self.base.glob(".stage-*")))
        installer.install_pair(third, self.base)
        self.check(current, "third")

    def test_unmanaged_entries_and_corrupt_release_are_never_overwritten(self):
        self.base.mkdir()
        unmanaged = self.root / "unmanaged"
        unmanaged.mkdir()
        current = self.base / "current"
        current.symlink_to(unmanaged)
        first = self.build("first")
        with self.assertRaises(ValueError):
            installer.install_pair(first, self.base)
        self.assertEqual(current.resolve(), unmanaged)
        current.unlink()
        current.write_text("keep")
        with self.assertRaises(ValueError):
            installer.install_pair(first, self.base)
        self.assertEqual(current.read_text(), "keep")
        current.unlink()
        installer.install_pair(first, self.base)
        corrupt = current / installer.BINARIES[0]
        corrupt.write_text("corrupt")
        with self.assertRaises(ValueError):
            installer.install_pair(self.build("second"), self.base)
        self.assertEqual(corrupt.read_text(), "corrupt")

    def test_concurrent_installs_publish_only_complete_pairs(self):
        first, second = self.build("first"), self.build("second")
        with ThreadPoolExecutor(max_workers=2) as workers:
            results = [workers.submit(installer.install_pair, b, self.base) for b in (first, second)]
            for r in results:
                self.assertEqual(r.result(), self.base / "current")
        current = self.base / "current"
        chosen = (current / installer.BINARIES[0]).read_bytes().decode().split()[0]
        self.assertIn(chosen, ("first", "second"))
        self.check(current, chosen)
        self.assertEqual(len(list(self.base.glob("release-*"))), 2)


def built_pair_smoke(build):
    with tempfile.TemporaryDirectory(prefix="jwm-installed-notes-sync-") as temporary:
        root = Path(temporary)
        current = installer.install_pair(build, root / "install")
        assert installer.digest_pair(current.resolve()) == installer.digest_pair(build)
        notebook = root / "notebook"
        notebook.mkdir()
        note = notebook / "研究.md"
        data = b"fixture\r\n"
        note.write_bytes(data)
        completed = subprocess.run([current / installer.BINARIES[0], notebook],
                                   input=b"JWMNS\x01LQ", capture_output=True, timeout=5, check=True)
        assert completed.stdout == b"RL", completed.stdout
        assert list(notebook.iterdir()) == [note] and note.read_bytes() == data
        # An absent configuration fails before starting an SSH connection.
        failed = subprocess.run([current / installer.BINARIES[1], root / "absent.json"],
                                capture_output=True, timeout=5)
        assert failed.returncode != 0 and not failed.stdout
        assert b"Could not open pair configuration" in failed.stderr
        print("Installed actual lock and preview binaries: local lock lifecycle and fail-closed entry PASS")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(add_help=False)
    parser.add_argument("--built-dir", type=Path)
    args, remaining = parser.parse_known_args()
    program = unittest.main(argv=[__file__, *remaining], exit=False)
    if not program.result.wasSuccessful():
        raise SystemExit(1)
    if args.built_dir:
        built_pair_smoke(args.built_dir)

