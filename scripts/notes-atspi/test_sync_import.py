"""Pure controls for the native gate (do not claim display acceptance)."""
from pathlib import Path
import os
import tempfile
import subprocess
import sys
import unittest
from unittest.mock import patch

import probe
import sync_import


class NativeImportGateTest(unittest.TestCase):
    def test_page_identity_requires_monotonic_bounded_exact_heading(self):
        self.assertEqual(sync_import.review_page("仅查看 · 详情 2 / 5\nidentity"), (2, 5))
        for invalid in ("", "仅查看 · 详情 0 / 5", "仅查看 · 详情 6 / 5",
                        "仅查看 · 详情 1 / 65", "only detail 1/5", "仅查看 · 详情 1 / 5oops"):
            with self.subTest(invalid=invalid), self.assertRaises(probe.ProbeError):
                sync_import.review_page(invalid)

    def test_exact_reviewed_fields_reject_changed_digest_and_missing_paths(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            pair = root / "pair.json"
            pair.write_text("fixture")
            case = {"local": root / "notes", "pair": pair}
            labels = sync_import.DETAIL_FIELDS
            values = [sync_import.NOTE, "".join(f"{ord(c):x} " for c in sync_import.NOTE),
                      str(len(sync_import.BODY)), sync_import.hashlib.sha256(sync_import.BODY).hexdigest(),
                      str(case["local"]), str(pair), sync_import.digest(pair)]
            lines = []
            for label, value in zip(labels, values):
                lines.append(label)
                lines.extend([value[:12], value[12:]])
            sync_import.verify_details(lines, case)
            for index in [lines.index(labels[3])+1, lines.index(labels[4])+1]:
                altered = lines.copy()
                altered[index] += "x"
                with self.assertRaises(probe.ProbeError):
                    sync_import.verify_details(altered, case)

    def test_fresh_environment_removes_desktop_and_ssh_agent(self):
        inherited = dict(DISPLAY=":4", WAYLAND_DISPLAY="wayland", AT_SPI_BUS_ADDRESS="old",
                         SSH_AUTH_SOCK="/existing", DBUS_SESSION_BUS_ADDRESS="old")
        with tempfile.TemporaryDirectory() as directory, patch.dict(os.environ, inherited):
            env = sync_import.private_env(Path(directory))
            for key in inherited:
                self.assertNotIn(key, env)
            for key in ("HOME", "XDG_STATE_HOME", "XDG_RUNTIME_DIR", "XDG_DATA_HOME"):
                path = Path(env[key])
                self.assertEqual(path.parent, Path(directory))
                self.assertEqual(path.stat().st_mode & 0o777, 0o700)
                self.assertEqual(list(path.iterdir()), [])
            self.assertEqual(env["WINIT_UNIX_BACKEND"], "x11")

    def test_bus_runtime_is_private_and_app_runtime_remains_fresh(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            env = sync_import.private_env(root)
            # Execute the exact inner env command with a simulated daemon
            # startup residue. Real D-Bus/GUI startup remains a CI gate.
            child = [sys.executable, "-c",
                     "import os, pathlib; p=pathlib.Path(os.environ['XDG_RUNTIME_DIR']); "
                     "assert not list(p.iterdir()); print(p)"]
            bus_env, command = sync_import.private_session_command(root, env, child)
            self.assertEqual(command[:3], ["dbus-run-session", "--", "env"])
            bus_runtime = Path(bus_env["XDG_RUNTIME_DIR"])
            self.assertEqual(bus_runtime.parent, root)
            self.assertEqual(bus_runtime.stat().st_mode & 0o777, 0o700)
            self.assertNotEqual(bus_runtime, Path(env["XDG_RUNTIME_DIR"]))
            (bus_runtime / "dbus-1").mkdir()
            result = subprocess.run(command[2:], env=bus_env, text=True, capture_output=True,
                                    check=True, timeout=5)
            self.assertEqual(result.stdout.strip(), env["XDG_RUNTIME_DIR"])
            sync_import.require_fresh_private(root, env)
            self.assertTrue((bus_runtime / "dbus-1").is_dir())
            (Path(env["XDG_RUNTIME_DIR"]) / "unexpected").touch()
            with self.assertRaises(probe.ProbeError):
                sync_import.require_fresh_private(root, env)

    def test_fresh_validation_rejects_symlink_and_wrong_permissions(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            env = sync_import.private_env(root)
            path = Path(env["XDG_RUNTIME_DIR"])
            path.chmod(0o755)
            with self.assertRaises(probe.ProbeError):
                sync_import.require_fresh_private(root, env)
            path.rmdir()
            other = root / "other"
            other.mkdir(mode=0o700)
            path.symlink_to(other, target_is_directory=True)
            with self.assertRaises(probe.ProbeError):
                sync_import.require_fresh_private(root, env)


if __name__ == "__main__":
    unittest.main()
