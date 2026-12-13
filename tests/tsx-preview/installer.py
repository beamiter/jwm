"""Exercise the standalone installer in temporary homes without executing Node."""
import os
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts/install-tsx-preview.sh"
SOURCE = ROOT / "scripts/jwm-tsx-preview.mjs"


class InstallerTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(prefix="jwm-tsx-install-")
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.home = self.root / "home"
        self.home.mkdir(mode=0o700)
        self.bin = self.home / ".local/bin"
        self.target = self.bin / "jwm-tsx-preview"

    def install(self, **overrides):
        return subprocess.run(
            ["bash", str(SCRIPT)],
            env={**os.environ, "HOME": str(self.home), **overrides},
            capture_output=True,
            timeout=15,
        )

    def test_clean_and_upgrade_are_exact(self):
        alias = self.root / "alias"
        alias.symlink_to(self.home, target_is_directory=True)
        result = self.install(HOME=str(alias))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.target.read_bytes(), SOURCE.read_bytes())
        self.assertEqual(stat.S_IMODE(self.target.stat().st_mode), 0o755)
        self.target.write_text("old launcher\n")
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.target.read_bytes(), SOURCE.read_bytes())
        self.assertEqual(list(self.bin.iterdir()), [self.target])

    def test_symlinked_bin_never_writes_elsewhere(self):
        outside = self.root / "elsewhere"
        outside.mkdir()
        self.bin.parent.mkdir()
        self.bin.symlink_to(outside, target_is_directory=True)
        self.assertNotEqual(self.install().returncode, 0)
        self.assertEqual(list(outside.iterdir()), [])

    def test_writable_directory_is_refused_not_repaired(self):
        self.bin.mkdir(parents=True)
        self.bin.chmod(0o777)
        self.assertNotEqual(self.install().returncode, 0)
        self.assertEqual(stat.S_IMODE(self.bin.stat().st_mode), 0o777)
        self.assertFalse(self.target.exists())

    def test_existing_special_or_symlink_target_is_refused(self):
        self.bin.mkdir(parents=True)
        marker = self.root / "unrelated"
        marker.write_text("keep me")
        self.target.symlink_to(marker)
        self.assertNotEqual(self.install().returncode, 0)
        self.assertTrue(self.target.is_symlink())
        self.assertEqual(marker.read_text(), "keep me")
        self.target.unlink()
        os.mkfifo(self.target)
        self.assertNotEqual(self.install().returncode, 0)
        self.assertTrue(stat.S_ISFIFO(self.target.lstat().st_mode))

    def test_copy_failure_keeps_existing_launcher(self):
        self.bin.mkdir(parents=True)
        self.target.write_text("keep old launcher")
        fake = self.root / "fake-bin"
        fake.mkdir()
        bad_install = fake / "install"
        bad_install.write_text("#!/bin/sh\nexit 33\n")
        bad_install.chmod(0o755)
        result = self.install(PATH=str(fake) + os.pathsep + os.environ["PATH"])
        self.assertEqual(result.returncode, 33)
        self.assertEqual(self.target.read_text(), "keep old launcher")
        self.assertEqual(list(self.bin.iterdir()), [self.target])


if __name__ == "__main__":
    unittest.main()
