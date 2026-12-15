#!/usr/bin/env python3
"""Exercise default-handler ownership with private XDG profiles and real GIO.

The application in these tests is an argument-recording executable. The existing
x11-smoke.sh pilot remains responsible for proving the real GTK window opens.
No test reads or changes the caller's desktop preferences or session bus.
Run with --gtk-dialog to drive the Rust settings dialog under a private Xvfb.
"""

import base64
import configparser
import hashlib
import importlib.machinery
import importlib.util
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch


ROOT = Path(__file__).resolve().parents[1]
HELPER = ROOT / "scripts" / "jwm-files-default"
DESKTOP = ROOT / "data" / "org.jwm.Files.desktop"
JWM = "org.jwm.Files.desktop"
PREVIOUS = "org.jwm.TestPreviousFolder.desktop"
LATER = "org.jwm.TestLaterFolder.desktop"
MIME = "inode/directory"


def read_keys(path):
    parser = configparser.ConfigParser(interpolation=None, delimiters=("=",))
    parser.optionxform = str
    if path.exists():
        parser.read_string(path.read_text(encoding="utf-8"))
    return parser


def values(path, section, key=MIME):
    parser = read_keys(path)
    value = parser.get(section, key, fallback="")
    return [item for item in value.split(";") if item]


def put_value(path, section, value, key=MIME):
    """Model an external settings application which rewrites the keyfile."""
    parser = read_keys(path)
    if not parser.has_section(section):
        parser.add_section(section)
    if value is None:
        parser.remove_option(section, key)
    else:
        parser.set(section, key, value)
    with path.open("w", encoding="utf-8") as output:
        parser.write(output)


@unittest.skipUnless(shutil.which("gio"), "real gio is required for default-handler tests")
class DefaultHandlerTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="jwm-default-handler-")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.home = self.root / "home"
        self.config = self.root / "config"
        self.data = self.root / "data"
        self.state = self.root / "state"
        self.system_config = self.root / "system-config"
        self.system_data = self.root / "system-data"
        self.apps = self.data / "applications"
        self.bin = self.root / "bin"
        self.target = self.root / "- supplied folder % 资料 #"
        for path in [self.home, self.config, self.apps, self.system_config,
                     self.system_data, self.bin, self.target, self.root / "runtime"]:
            path.mkdir(parents=True, mode=0o700, exist_ok=True)
        self.env = os.environ.copy()
        self.env.update({
            "HOME": str(self.home),
            "XDG_CONFIG_HOME": str(self.config),
            "XDG_CONFIG_DIRS": str(self.system_config),
            "XDG_DATA_HOME": str(self.data),
            "XDG_DATA_DIRS": str(self.system_data),
            "XDG_CACHE_HOME": str(self.root / "cache"),
            "XDG_STATE_HOME": str(self.state),
            "XDG_RUNTIME_DIR": str(self.root / "runtime"),
            "XDG_CURRENT_DESKTOP": "JWM",
            "GIO_USE_VFS": "local",
            "GTK_USE_PORTAL": "0",
            "DBUS_SESSION_BUS_ADDRESS": "unix:path=" + str(self.root / "no-session-bus"),
            "PATH": str(self.bin) + os.pathsep + "/usr/bin:/bin",
            "LC_ALL": "C",
        })
        self.env.pop("DISPLAY", None)
        self.env.pop("WAYLAND_DISPLAY", None)
        self.env.pop("DESKTOP_STARTUP_ID", None)
        self.generic = self.config / "mimeapps.list"
        self.override = self.config / "jwm-mimeapps.list"
        self.inherited = self.system_config / "mimeapps.list"
        self.generic.write_text(
            "# unrelated user preference\n[Default Applications]\n"
            f"text/plain={PREVIOUS};\n", encoding="utf-8")
        self.inherited.write_text(
            "[Default Applications]\n" + f"{MIME}={PREVIOUS};\n", encoding="utf-8")
        self.recorder = self.root / "record.py"
        self.recorder.write_text(
            "import os, pathlib, sys\n"
            "receipt = pathlib.Path(__file__).with_name(sys.argv[1] + '.receipt')\n"
            "staged = receipt.with_suffix('.stage')\n"
            "args = sys.argv[2:]\n"
            "if args and args[0] == '--': args = args[1:]\n"
            "assert len(args) == 1, args\n"
            "staged.write_bytes(os.fsencode(args[0]))\n"
            "staged.replace(receipt)\n", encoding="utf-8")
        self.stub = self.bin / "jwm-files"
        self.stub.write_text(
            f"#!{sys.executable}\nimport os, sys\n"
            f"os.execv({sys.executable!r}, [{sys.executable!r}, {str(self.recorder)!r}, "
            "'jwm'] + sys.argv[1:])\n", encoding="utf-8")
        self.stub.chmod(0o755)
        shutil.copyfile(DESKTOP, self.apps / JWM)
        for app_id, name in [(PREVIOUS, "previous"), (LATER, "later")]:
            (self.apps / app_id).write_text(
                "[Desktop Entry]\nType=Application\nName=Private test folder handler\n"
                f"Exec={sys.executable} {self.recorder} {name} %f\n"
                "MimeType=inode/directory;text/plain;\nNoDisplay=true\n", encoding="utf-8")
        if shutil.which("update-desktop-database"):
            self.command(["update-desktop-database", str(self.apps)])

    def command(self, args, env=None, check=True):
        process = subprocess.run(args, env=env or self.env, text=True,
                                 stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                 timeout=15, cwd=self.root)
        if check:
            self.assertEqual(process.returncode, 0,
                             f"{args}:\n{process.stdout}\n{process.stderr}")
        return process

    def control(self, action, env=None, check=True, expected_default=None, expected_transaction=None):
        args = [sys.executable, str(HELPER), action, "--json"]
        if expected_default is not None:
            args.extend(["--expect-default", expected_default])
        if expected_transaction is not None:
            args.extend(["--expect-transaction", expected_transaction])
        process = self.command(args, env, check)
        if check:
            try:
                json.loads(process.stdout)
            except ValueError:
                self.fail(f"{action} did not return JSON: {process.stdout!r}")
        return process

    def interrupted_control(self, action, stage):
        # The production helper has no crash-control environment variable. Load
        # it only in this disposable subprocess and replace its no-op test seam.
        loader = (
            "import importlib.machinery, importlib.util, os, sys\n"
            "loader = importlib.machinery.SourceFileLoader('jwm_default_test', sys.argv[1])\n"
            "spec = importlib.util.spec_from_loader(loader.name, loader)\n"
            "module = importlib.util.module_from_spec(spec)\n"
            "sys.modules[loader.name] = module\n"
            "loader.exec_module(module)\n"
            "def interrupt(stage):\n"
            "    if stage == sys.argv[3]: os._exit(73)\n"
            "module.checkpoint = interrupt\n"
            "sys.exit(module.main([sys.argv[2], '--json']))\n"
        )
        result = self.command([sys.executable, "-c", loader, str(HELPER), action, stage], check=False)
        self.assertEqual(result.returncode, 73, f"checkpoint {stage}: {result.stdout}\n{result.stderr}")
        return result

    def assert_default(self, desktop_id, mime=MIME, env=None):
        result = self.command(["gio", "mime", mime], env)
        first = result.stdout.splitlines()[0] if result.stdout else ""
        self.assertTrue(first.endswith(desktop_id), result.stdout + result.stderr)

    def assert_open(self, name):
        receipt = self.root / (name + ".receipt")
        receipt.unlink(missing_ok=True)
        self.command(["gio", "open", str(self.target)])
        deadline = time.monotonic() + 5
        while not receipt.exists() and time.monotonic() < deadline:
            time.sleep(0.02)
        self.assertTrue(receipt.exists(), f"{name} never received the GIO request")
        self.assertEqual(receipt.read_bytes(), os.fsencode(self.target))

    def profile_snapshot(self):
        result = {}
        for path in sorted(self.root.rglob("*")):
            relative = str(path.relative_to(self.root))
            if path.is_symlink():
                result[relative] = ("link", os.readlink(path))
            elif path.is_file():
                result[relative] = (stat.S_IMODE(path.stat().st_mode), path.read_bytes())
            elif path.is_dir():
                result[relative] = ("directory", stat.S_IMODE(path.stat().st_mode))
        return result

    def install_legacy_session_journal(self, phase="enabled"):
        """Golden v1 disk state written by 75430d5b, independent of new policy.

        A legacy automatic cycle could overwrite an explicit desktop choice.
        Keep that pre-upgrade shape testable without needing git history, an
        installed old helper, or downloading code in the test process.
        """
        before = (f"# legacy original\n[Default Applications]\n"
                  f"{MIME}={PREVIOUS};{LATER};\n").encode()
        after = before.replace(f"{MIME}=".encode(), f"{MIME}={JWM};".encode())

        def snapshot(data):
            return {"data": base64.b64encode(data).decode("ascii"), "mode": 0o640,
                    "sha256": hashlib.sha256(data).hexdigest()}

        record = {"path": str(self.override), "keys": ["Default Applications"],
                  "before": snapshot(before), "after": snapshot(after)}
        state = {"version": 1, "phase": phase, "generation": "a" * 32,
                 "profile": {"config_home": str(self.config), "data_home": str(self.data)},
                 "scope_file": str(self.override), "baseline": [record],
                 "pending": [] if phase == "enabled" else [record]}
        journal = self.state / "jwm-files/jwm-session-default-v1/state.json"
        journal.parent.mkdir(parents=True, mode=0o700)
        journal.write_text(json.dumps(state), encoding="utf-8")
        journal.chmod(0o600)
        self.override.write_bytes(after)
        self.override.chmod(0o640)
        return journal, before, after
    def packaged_launcher(self):
        """Model the versioned installer's exact two-link desktop layout."""
        (self.apps / JWM).unlink()
        local = self.root / "package-root/usr/local"
        applications = local / "share/applications"
        current = local / "lib/jwm/current"
        desktop = local / "lib/jwm/versions/v1-test/share/applications" / JWM
        applications.mkdir(parents=True)
        desktop.parent.mkdir(parents=True)
        shutil.copyfile(DESKTOP, desktop)
        current.symlink_to("versions/v1-test")
        stable = applications / JWM
        stable.symlink_to("../../lib/jwm/current/share/applications/" + JWM)
        env = {**self.env, "XDG_DATA_DIRS": str(local / "share") + os.pathsep + str(self.system_data)}
        if shutil.which("update-desktop-database"):
            self.command(["update-desktop-database", str(applications)], env)
        return env, stable, current, desktop

    def assert_packaged_launcher_refused_without_profile_changes(self, env):
        before = self.generic.read_bytes(), self.inherited.read_bytes()
        result = self.control("enable-jwm-session", env, check=False)
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertEqual(before, (self.generic.read_bytes(), self.inherited.read_bytes()))
        self.assertFalse(self.override.exists())
        self.assertFalse((self.state / "jwm-files/jwm-session-default-v1/state.json").exists())
        self.assertFalse((self.state / "jwm-files/default-handler-v1/state.json").exists())
        self.assertFalse((self.data / "dbus-1/services/org.freedesktop.FileManager1.service").exists())

    def test_jwm_session_accepts_exact_packaged_launcher_and_restores_profile_bytes(self):
        env, stable, current, desktop = self.packaged_launcher()
        original = (f"# fixture default\n[Default Applications]\ntext/plain={LATER};\n").encode()
        self.override.write_bytes(original)
        self.override.chmod(0o640)
        profile_before = self.generic.read_bytes(), self.inherited.read_bytes()
        launcher_before = desktop.read_bytes(), os.readlink(stable), os.readlink(current)
        self.control("enable-jwm-session", env)
        expected = original.replace(
            b"[Default Applications]\n",
            f"[Default Applications]\n{MIME}={JWM};\n".encode(),
        )
        self.assertEqual(self.override.read_bytes(), expected)
        self.assert_default(JWM, env=env)
        journal_path = self.state / "jwm-files/jwm-session-default-v1/state.json"
        journal = json.loads(journal_path.read_bytes())
        self.assertEqual(journal["phase"], "enabled")
        self.assertEqual(journal["scope_file"], str(self.override))
        self.assertEqual([record["path"] for record in journal["baseline"]], [str(self.override)])
        self.assertEqual(journal["pending"], [])
        self.assertEqual(profile_before, (self.generic.read_bytes(), self.inherited.read_bytes()))
        self.control("disable", env)
        self.assertEqual(self.override.read_bytes(), original)
        self.assertEqual(stat.S_IMODE(self.override.stat().st_mode), 0o640)
        self.assertEqual(profile_before, (self.generic.read_bytes(), self.inherited.read_bytes()))
        self.assertEqual(launcher_before, (desktop.read_bytes(), os.readlink(stable), os.readlink(current)))
        self.assert_default(PREVIOUS, env=env)

    def test_jwm_session_rejects_profile_launcher_symlink_shadowing_valid_package(self):
        env, stable, current, desktop = self.packaged_launcher()
        (self.apps / JWM).symlink_to(desktop)
        before = desktop.read_bytes(), os.readlink(stable), os.readlink(current)
        self.assert_packaged_launcher_refused_without_profile_changes(env)
        self.assertTrue((self.apps / JWM).is_symlink())
        self.assertEqual(before, (desktop.read_bytes(), os.readlink(stable), os.readlink(current)))

    def test_jwm_session_packaged_launcher_preserves_existing_folder_choice(self):
        env, stable, current, desktop = self.packaged_launcher()
        original = f"# explicit choice\n[Default Applications]\n{MIME}={PREVIOUS};{LATER};\n".encode()
        self.override.write_bytes(original)
        self.override.chmod(0o640)
        launcher = desktop.read_bytes(), os.readlink(stable), os.readlink(current)
        before = self.generic.read_bytes(), self.inherited.read_bytes()
        self.control("enable-jwm-session", env)
        self.assertEqual(self.override.read_bytes(), original)
        self.assertEqual(stat.S_IMODE(self.override.stat().st_mode), 0o640)
        self.assertEqual(before, (self.generic.read_bytes(), self.inherited.read_bytes()))
        self.assertEqual(launcher, (desktop.read_bytes(), os.readlink(stable), os.readlink(current)))
        self.assertFalse((self.state / "jwm-files/jwm-session-default-v1/state.json").exists())
        self.assert_default(PREVIOUS, env=env)

    def test_jwm_session_rejects_noncanonical_package_current_links_without_edits(self):
        env, stable, current, desktop = self.packaged_launcher()
        original = desktop.read_bytes(), os.readlink(stable)
        for target in [
            str(desktop.parents[2]),
            "../versions/v1-test",
            "versions/../v1-test",
            "versions/v1..test",
            "versions/v1-test/extra",
        ]:
            with self.subTest(target=target):
                current.unlink()
                current.symlink_to(target)
                self.assert_packaged_launcher_refused_without_profile_changes(env)
                self.assertEqual(os.readlink(current), target)
                self.assertEqual(original, (desktop.read_bytes(), os.readlink(stable)))

    def test_jwm_session_rejects_package_launcher_extra_links_without_edits(self):
        env, stable, current, desktop = self.packaged_launcher()
        before = desktop.read_bytes()
        stable.unlink()
        stable.symlink_to(desktop)
        self.assert_packaged_launcher_refused_without_profile_changes(env)
        stable.unlink()
        stable.symlink_to("../../lib/jwm/current/share/applications/" + JWM)
        real = desktop.with_name("actual.desktop")
        desktop.rename(real)
        desktop.symlink_to(real.name)
        self.assert_packaged_launcher_refused_without_profile_changes(env)
        self.assertEqual(real.read_bytes(), before)
        desktop.unlink()
        real.rename(desktop)
        parent = desktop.parent
        aside = parent.with_name("real-applications")
        parent.rename(aside)
        parent.symlink_to(aside.name)
        self.assert_packaged_launcher_refused_without_profile_changes(env)
        self.assertEqual((aside / JWM).read_bytes(), before)
        self.assertEqual(os.readlink(current), "versions/v1-test")

    def test_status_is_read_only_before_enable(self):
        before = self.profile_snapshot()
        self.control("status")
        self.assertEqual(self.profile_snapshot(), before)
        self.assertFalse(self.state.exists())

    def test_file_manager_activation_service_is_user_scoped_and_reversible(self):
        service = self.data / "dbus-1/services/org.freedesktop.FileManager1.service"
        self.assertFalse(service.exists())
        self.control("enable")
        self.assertIn("Name=org.freedesktop.FileManager1\n", service.read_text())
        self.assertIn(str(self.stub), service.read_text())
        self.assertIn("--file-manager-service --dbus-activated", service.read_text())
        self.assertEqual(stat.S_IMODE(service.stat().st_mode), 0o600)
        self.control("disable")
        self.assertFalse(service.exists())

        service.parent.mkdir(parents=True, exist_ok=True)
        original = b"# original file manager\n[D-BUS Service]\nName=org.freedesktop.FileManager1\nExec=/usr/bin/previous\n"
        service.write_bytes(original)
        service.chmod(0o640)
        self.control("enable")
        self.control("disable")
        self.assertEqual(service.read_bytes(), original)
        self.assertEqual(stat.S_IMODE(service.stat().st_mode), 0o640)

    def test_activation_service_preserves_later_user_choice_and_refuses_aliases(self):
        service = self.data / "dbus-1/services/org.freedesktop.FileManager1.service"
        self.control("enable")
        later = b"[D-BUS Service]\nName=org.freedesktop.FileManager1\nExec=/usr/bin/later\n"
        service.write_bytes(later)
        self.assertEqual(json.loads(self.control("status").stdout)["state"], "user-modified")
        self.control("disable")
        self.assertEqual(service.read_bytes(), later)
        service.unlink()
        external = self.root / "external-service"
        external.write_bytes(later)
        service.symlink_to(external)
        before = self.generic.read_bytes()
        failed = self.control("enable", check=False)
        self.assertNotEqual(failed.returncode, 0)
        self.assertEqual(self.generic.read_bytes(), before)
        self.assertEqual(external.read_bytes(), later)

    def test_interrupted_activation_and_uninstall_restore_service_record(self):
        service = self.data / "dbus-1/services/org.freedesktop.FileManager1.service"
        self.interrupted_control("enable", "file:enable:2")
        self.assertTrue(service.exists())
        self.control("recover")
        self.assertFalse(service.exists())
        self.control("enable")
        self.interrupted_control("uninstall", "file:uninstall:2")
        self.control("recover")
        self.assertFalse(service.exists())

    def test_uninstall_cleans_orphaned_own_activation_service(self):
        self.control("enable")
        service = self.data / "dbus-1/services/org.freedesktop.FileManager1.service"
        (self.state / "jwm-files/default-handler-v1/state.json").unlink()
        self.assertTrue(service.exists())
        self.control("uninstall")
        self.assertFalse(service.exists())

    def test_uninstall_recovery_discovers_activation_service_added_while_interrupted(self):
        self.control("enable")
        service = self.data / "dbus-1/services/org.freedesktop.FileManager1.service"
        saved = service.read_bytes()
        state_file = self.state / "jwm-files/default-handler-v1/state.json"
        state = json.loads(state_file.read_bytes())
        state["baseline"] = [record for record in state["baseline"] if record.get("kind") != "file-manager-service"]
        state_file.write_text(json.dumps(state))
        service.unlink()
        self.interrupted_control("uninstall", "journal:uninstall")
        service.write_bytes(saved)
        service.chmod(0o600)
        self.control("recover")
        self.assertFalse(service.exists())

    def test_interrupted_activation_release_keeps_later_user_service(self):
        self.control("enable")
        self.interrupted_control("disable", "journal:disable")
        service = self.data / "dbus-1/services/org.freedesktop.FileManager1.service"
        later = b"[D-BUS Service]\nName=org.freedesktop.FileManager1\nExec=/usr/bin/later\n"
        service.write_bytes(later)
        self.control("recover")
        self.assertEqual(service.read_bytes(), later)

    def test_confirmed_enable_detects_changed_default_before_writing_preferences(self):
        observed = json.loads(self.control("status").stdout)["effective_default"]
        self.assertEqual(observed, PREVIOUS)
        put_value(self.override, "Default Applications", LATER + ";")
        before = self.generic.read_bytes(), self.override.read_bytes()
        failed = self.control("enable", check=False, expected_default=observed)
        self.assertNotEqual(failed.returncode, 0)
        self.assertIn("changed", json.loads(failed.stdout)["error"])
        self.assertEqual(before, (self.generic.read_bytes(), self.override.read_bytes()))
        self.assertFalse((self.state / "jwm-files/default-handler-v1/state.json").exists())
        self.control("enable", expected_default=LATER)
        self.assert_default(JWM)
        self.control("enable", expected_default=LATER)  # idempotent after commit
        self.control("disable")
        self.assert_default(LATER)

    def test_confirmed_enable_with_explicit_absent_default(self):
        for desktop in (PREVIOUS, LATER):
            (self.apps / desktop).unlink()
        launcher = self.apps / JWM
        launcher.write_text(launcher.read_text().replace("MimeType=inode/directory;\n", ""))
        self.command(["update-desktop-database", str(self.apps)])
        observed = json.loads(self.control("status").stdout)
        self.assertIsNone(observed["effective_default"])
        self.assertNotIn("query_error", observed)
        self.control("enable", expected_default="")
        self.assert_default(JWM)

    def test_confirmation_compares_exact_unicode_desktop_ids(self):
        original = "旧版.desktop"
        replacement = "新版.desktop"
        (self.apps / PREVIOUS).rename(self.apps / original)
        (self.apps / LATER).rename(self.apps / replacement)
        put_value(self.override, "Default Applications", original + ";")
        observed = json.loads(self.control("status").stdout)["effective_default"]
        self.assertEqual(observed, original)
        put_value(self.override, "Default Applications", replacement + ";")
        failed = self.control("enable", check=False, expected_default=observed)
        self.assertNotEqual(failed.returncode, 0)
        self.assertEqual(json.loads(self.control("status").stdout)["effective_default"], replacement)

    def test_unavailable_query_is_distinct_from_no_default_and_external_edit(self):
        fake_gio = self.bin / "gio"
        for script in ("exit 9", "echo 'response from an unknown GIO version'"):
            with self.subTest(script=script):
                fake_gio.write_text("#!/bin/sh\n" + script + "\n", encoding="ascii")
                fake_gio.chmod(0o755)
                output = json.loads(self.control("status").stdout)
                self.assertTrue(output["query_error"])
                result = self.control("enable", check=False, expected_default="")
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("verify", json.loads(result.stdout)["error"])
                self.assertFalse(self.override.exists())
        fake_gio.unlink()
        self.control("enable")
        fake_gio.write_text("#!/bin/sh\nexit 9\n", encoding="ascii")
        fake_gio.chmod(0o755)
        output = json.loads(self.control("status").stdout)
        self.assertEqual(output["state"], "unverified")
        self.assertTrue(output["query_error"])
        self.control("disable")
        self.assertFalse(self.override.exists())

    def test_enable_precondition_is_rejected_for_other_verbs(self):
        before = self.profile_snapshot()
        result = self.control("uninstall", check=False, expected_default="")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.profile_snapshot(), before)

    def test_guarded_disable_requires_the_reviewed_journal(self):
        self.assertNotIn("transaction", json.loads(self.control("status").stdout))
        enabled = json.loads(self.control("enable").stdout)
        token = enabled["transaction"]
        self.assertRegex(token, r"^[0-9a-f]{64}$")
        self.assertEqual(token, json.loads(self.control("status").stdout)["transaction"])
        for action, wrong in (("disable", "stale"), ("uninstall", token)):
            rejected = self.control(action, check=False, expected_transaction=wrong)
            self.assertNotEqual(rejected.returncode, 0)
            self.assert_default(JWM)
        self.control("disable", expected_transaction=token)
        self.assert_default(PREVIOUS)
        absent = self.control("disable", check=False, expected_transaction=token)
        self.assertNotEqual(absent.returncode, 0)
        next_cycle = json.loads(self.control("enable").stdout)["transaction"]
        self.assertNotEqual(next_cycle, token)
        stale = self.control("disable", check=False, expected_transaction=token)
        self.assertNotEqual(stale.returncode, 0)
        self.assert_default(JWM)
        self.control("disable", expected_transaction=next_cycle)

    def test_legacy_v1_journal_without_generation_can_still_be_released(self):
        report = json.loads(self.control("enable").stdout)
        path = Path(report["journal"])
        legacy = json.loads(path.read_bytes())
        legacy.pop("generation")
        path.write_text(json.dumps(legacy), encoding="utf-8")
        token = json.loads(self.control("status").stdout)["transaction"]
        self.control("disable", expected_transaction=token)
        self.assert_default(PREVIOUS)

    def test_stale_recover_does_not_complete_new_pending_uninstall(self):
        self.interrupted_control("enable", "file:enable:0")
        prior = json.loads(self.control("status").stdout)["transaction"]
        self.control("recover", expected_transaction=prior)
        self.control("enable")
        self.interrupted_control("uninstall", "journal:uninstall")
        status = json.loads(self.control("status").stdout)
        self.assertEqual(status["pending_action"], "uninstall")
        self.assertNotEqual(status["transaction"], prior)
        before = self.profile_snapshot()
        rejected = self.control("recover", check=False, expected_transaction=prior)
        self.assertNotEqual(rejected.returncode, 0)
        self.assertEqual(self.profile_snapshot(), before)
        self.control("recover", expected_transaction=status["transaction"])
        self.assert_default(PREVIOUS)

    def gtk_dialog_round_trip(self):
        # Build with the normal Cargo cache, then run only the test executable
        # under this fixture's private HOME, XDG roots, display and session bus.
        build = subprocess.run(["cargo", "test", "--locked", "--bin", "jwm-files",
                                "--no-run", "--message-format=json"], cwd=ROOT, text=True,
                               stdout=subprocess.PIPE, check=True)
        runners = []
        for line in build.stdout.splitlines():
            artifact = json.loads(line)
            if (artifact["reason"] == "compiler-artifact" and artifact["profile"]["test"]
                    and artifact["target"]["name"] == "jwm-files" and artifact["executable"]):
                runners.append(artifact["executable"])
        self.assertEqual(len(runners), 1, runners)
        runner = runners[0]
        test = "default_handler_ui::tests::folder_default_dialog_round_trip"
        listed = self.command([runner, "--exact", test, "--ignored", "--list"])
        self.assertIn(f"{test}: test", listed.stdout.splitlines())
        shutil.copy2(HELPER, self.bin / "jwm-files-default")
        before = self.generic.read_bytes()
        self.assert_default(PREVIOUS)
        env = dict(self.env, PATH=str(self.bin) + os.pathsep + os.environ["PATH"],
                   GDK_BACKEND="x11", GSK_RENDERER="cairo", GTK_A11Y="none",
                   GSETTINGS_BACKEND="memory", GSETTINGS_SCHEMA_DIR="/usr/share/glib-2.0/schemas",
                   JWM_FILE_DEFAULT_UI_TEST_ROOT=str(self.root))
        subprocess.run(["dbus-run-session", "--", "xvfb-run", "-a", "-s",
                        "-screen 0 1280x800x24 -nolisten tcp -noreset", runner, "--exact",
                        test, "--ignored", "--nocapture"], env=env, cwd=self.root,
                       check=True, timeout=60)
        self.assert_default(PREVIOUS)
        self.assertEqual(self.generic.read_bytes(), before)
        self.assertFalse(self.override.exists())

    def test_real_gio_dispatch_exact_path_and_restore_inherited_default(self):
        generic, inherited = self.generic.read_bytes(), self.inherited.read_bytes()
        desktop = (self.apps / JWM).read_bytes()
        self.assert_default(PREVIOUS)
        self.assert_open("previous")
        self.control("enable")
        self.assert_default(JWM)
        self.assert_open("jwm")
        self.assert_default(PREVIOUS, "text/plain")
        self.assertEqual((self.apps / JWM).read_bytes(), desktop)
        self.control("disable")
        self.assert_default(PREVIOUS)
        self.assert_open("previous")
        self.assertEqual(self.generic.read_bytes(), generic)
        self.assertEqual(self.inherited.read_bytes(), inherited)
        self.assertFalse(self.override.exists())

    def test_exact_bytes_modes_and_fallback_list_are_restored(self):
        original_override = (b"# keep this comment\r\n[Default Applications]\r\n"
                             + f"{MIME} = {PREVIOUS};{LATER};\r\n".encode()
                             + b"application/pdf=example-pdf.desktop;\r\n")
        original_generic = (f"# original\n[Added Associations]\n{MIME}={LATER};\n"
                            f"[Removed Associations]\n{MIME}={JWM};\n"
                            f"[Default Applications]\ntext/plain={PREVIOUS};\n").encode()
        self.override.write_bytes(original_override)
        self.generic.write_bytes(original_generic)
        self.override.chmod(0o640)
        self.generic.chmod(0o600)
        self.control("enable")
        self.assertEqual(values(self.override, "Default Applications"), [JWM, PREVIOUS, LATER])
        self.assertNotIn(JWM, values(self.generic, "Removed Associations"))
        self.assertIn(JWM, values(self.generic, "Added Associations"))
        self.assert_default(JWM)
        self.control("disable")
        self.assertEqual(self.override.read_bytes(), original_override)
        self.assertEqual(self.generic.read_bytes(), original_generic)
        self.assertEqual(stat.S_IMODE(self.override.stat().st_mode), 0o640)
        self.assertEqual(stat.S_IMODE(self.generic.stat().st_mode), 0o600)

    def test_jwm_session_only_sets_desktop_default_and_preserves_other_mime_keys(self):
        before = self.generic.read_bytes()
        self.override.write_bytes(
            b"# JWM custom settings\r\n[Default Applications]\r\n"
            + f"text/plain={LATER};\r\n".encode())
        original = self.override.read_bytes()
        self.override.chmod(0o640)
        self.control("enable-jwm-session")
        self.assert_default(JWM)
        result = self.control("status")
        self.assertTrue(json.loads(result.stdout)["session_default"])
        self.assertEqual(values(self.override, "Default Applications"), [JWM])
        self.assertEqual(self.generic.read_bytes(), before)
        self.assertFalse((self.data / "dbus-1/services/org.freedesktop.FileManager1.service").exists())
        self.assertFalse((self.state / "jwm-files/default-handler-v1/state.json").exists())
        self.control("disable")
        self.assertEqual(self.override.read_bytes(), original)
        self.assertEqual(stat.S_IMODE(self.override.stat().st_mode), 0o640)

    def test_jwm_session_skip_other_desktop_and_missing_installation(self):
        for desktop in ("GNOME", "GNOME:JWM", ""):
            env = {**self.env, "XDG_CURRENT_DESKTOP": desktop}
            result = self.control("enable-jwm-session", env)
            self.assertIn("Skipped", json.loads(result.stdout)["message"])
            self.assertFalse(self.override.exists())
        self.assertFalse((self.state / "jwm-files").exists())
        self.stub.unlink()
        self.control("enable-jwm-session")
        self.assertFalse(self.override.exists())

    def test_jwm_session_accepts_first_mixed_desktop_and_skips_missing_launcher(self):
        (self.apps / JWM).unlink()
        self.control("enable-jwm-session")
        self.assertFalse(self.override.exists())
        shutil.copyfile(DESKTOP, self.apps / JWM)
        self.command(["update-desktop-database", str(self.apps)])
        self.control("enable-jwm-session", {**self.env, "XDG_CURRENT_DESKTOP": ":JWM:GNOME"})
        self.assert_default(JWM)
        self.assertFalse((self.config / "gnome-mimeapps.list").exists())
        self.assert_default(PREVIOUS, env={**self.env, "XDG_CURRENT_DESKTOP": "GNOME"})

    def test_jwm_session_repeated_start_preserves_original_backup_and_external_choice(self):
        self.control("enable-jwm-session")
        journal = self.state / "jwm-files/jwm-session-default-v1/state.json"
        saved = journal.read_bytes()
        self.control("enable-jwm-session")
        self.assertEqual(journal.read_bytes(), saved)
        put_value(self.override, "Default Applications", LATER + ";" + PREVIOUS + ";")
        later = self.override.read_bytes()
        self.control("enable-jwm-session")
        self.assertEqual(self.override.read_bytes(), later)
        self.assert_default(LATER)
        self.control("enable-jwm-session")
        self.assertEqual(self.override.read_bytes(), later)
        self.control("disable")
        self.assertEqual(self.override.read_bytes(), later)

    def test_jwm_session_respects_same_scope_manual_transaction(self):
        self.control("enable")
        put_value(self.override, "Default Applications", LATER + ";")
        journal = self.state / "jwm-files/default-handler-v1/state.json"
        before = self.override.read_bytes(), journal.read_bytes()
        result = self.control("enable-jwm-session")
        self.assertIn("explicit", json.loads(result.stdout)["message"])
        self.assertEqual((self.override.read_bytes(), journal.read_bytes()), before)
        self.assertFalse((self.state / "jwm-files/jwm-session-default-v1/state.json").exists())

    def test_jwm_session_defers_interrupted_manual_and_stale_review_changes_nothing(self):
        self.interrupted_control("enable", "journal:enable")
        journal = self.state / "jwm-files/default-handler-v1/state.json"
        before = journal.read_bytes(), self.generic.read_bytes()
        result = self.control("enable-jwm-session")
        self.assertIn("explicit", json.loads(result.stdout)["message"])
        self.assertEqual((journal.read_bytes(), self.generic.read_bytes()), before)
        self.assertFalse(self.override.exists())
        self.control("recover")
        self.control("enable-jwm-session")
        session = self.state / "jwm-files/jwm-session-default-v1/state.json"
        before = session.read_bytes(), self.override.read_bytes()
        result = self.control("disable", expected_transaction="stale", check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual((session.read_bytes(), self.override.read_bytes()), before)

    def test_jwm_session_coexists_with_other_desktop_manual_transaction(self):
        gnome = {**self.env, "XDG_CURRENT_DESKTOP": "GNOME"}
        self.control("enable", gnome)
        journal = self.state / "jwm-files/default-handler-v1/state.json"
        service = self.data / "dbus-1/services/org.freedesktop.FileManager1.service"
        before = journal.read_bytes(), service.read_bytes(), self.generic.read_bytes()
        self.control("enable-jwm-session")
        self.assertEqual((journal.read_bytes(), service.read_bytes(), self.generic.read_bytes()), before)
        self.assert_default(JWM)
        self.control("uninstall")
        self.assertFalse(self.override.exists())
        self.assertFalse(service.exists())

    def test_reviewed_disable_releases_explicit_and_session_defaults(self):
        self.control("enable-jwm-session")
        result = self.control("enable")
        transaction = json.loads(result.stdout)["transaction"]
        service = self.data / "dbus-1/services/org.freedesktop.FileManager1.service"
        self.assertTrue(service.exists())
        result = self.control("disable", expected_transaction=transaction)
        self.assertFalse(service.exists())
        self.assertFalse(json.loads(result.stdout).get("session_default", False))
        self.assert_default(PREVIOUS)
        self.control("enable-jwm-session")
        self.assert_default(PREVIOUS)

    def test_disable_without_a_transaction_prevents_future_automatic_enrollment(self):
        original = self.generic.read_bytes()
        self.control("disable")
        for _ in range(3):
            self.control("enable-jwm-session")
            self.assert_default(PREVIOUS)
            self.assertFalse(self.override.exists())
            self.assertEqual(self.generic.read_bytes(), original)

    def test_opt_out_survives_new_process_new_session_and_replaced_helper(self):
        original = self.generic.read_bytes()
        self.control("enable-jwm-session")
        self.control("disable")
        self.assertFalse(self.override.exists())
        # Each invocation is a new interpreter. A new private runtime directory
        # models relogin/reboot while retaining the persistent XDG roots; the
        # final invocation models upgrading the installed helper. This does not
        # claim to reboot the test host or launch the real compositor.
        runtime = self.root / "next-session-runtime"
        runtime.mkdir(mode=0o700)
        next_session = dict(self.env, XDG_RUNTIME_DIR=str(runtime),
                            DBUS_SESSION_BUS_ADDRESS="unix:path=" + str(runtime / "bus"))
        installed = self.bin / "jwm-files-default"
        installed.write_text("#!/bin/sh\nexit 99\n", encoding="ascii")
        shutil.copy2(HELPER, installed)
        for event, env, helper in (("restart", self.env, HELPER),
                                   ("relogin", next_session, HELPER),
                                   ("upgrade", next_session, installed)):
            with self.subTest(event=event):
                result = self.command([sys.executable, str(helper), "enable-jwm-session", "--json"], env)
                self.assertEqual(json.loads(result.stdout)["effective_default"], PREVIOUS)
                self.assert_default(PREVIOUS, env=env)
                self.assertFalse(self.override.exists())
                self.assertEqual(self.generic.read_bytes(), original)

    def test_explicit_enable_after_opt_out_starts_a_reversible_new_cycle(self):
        self.control("enable-jwm-session")
        self.control("disable")
        put_value(self.override, "Default Applications", LATER + ";")
        original = self.override.read_bytes()
        self.control("enable", expected_default=LATER)
        self.assert_default(JWM)
        self.control("enable-jwm-session")
        self.assert_default(JWM)
        self.control("disable")
        self.assert_default(LATER)
        self.assertEqual(self.override.read_bytes(), original)
        self.control("enable-jwm-session")
        self.assert_default(LATER)
        self.assertEqual(self.override.read_bytes(), original)

    def test_external_deletion_and_generic_choice_are_not_recreated_on_startup(self):
        self.control("enable-jwm-session")
        self.override.unlink()
        put_value(self.generic, "Default Applications", LATER + ";")
        original = self.generic.read_bytes()
        for _ in range(3):
            self.control("enable-jwm-session")
            self.assertFalse(self.override.exists())
            self.assertEqual(self.generic.read_bytes(), original)
            self.assert_default(LATER)
        self.control("disable")
        self.assertFalse(self.override.exists())
        self.assertEqual(self.generic.read_bytes(), original)

    def test_external_scope_key_removal_and_unrelated_edits_survive_startup(self):
        self.control("enable-jwm-session")
        put_value(self.override, "Default Applications", None)
        put_value(self.override, "Default Applications", LATER + ";", "text/markdown")
        self.override.chmod(0o640)
        original = self.override.read_bytes()
        for _ in range(2):
            self.control("enable-jwm-session")
            self.assertEqual(self.override.read_bytes(), original)
            self.assertEqual(stat.S_IMODE(self.override.stat().st_mode), 0o640)
            self.assert_default(PREVIOUS)
        self.control("disable")
        self.assertEqual(self.override.read_bytes(), original)

    def test_both_transactions_release_without_resurrecting_automatic_baseline(self):
        original = self.generic.read_bytes()
        self.control("enable-jwm-session")
        self.control("enable")
        put_value(self.override, "Default Applications", LATER + ";")
        later = self.override.read_bytes()
        self.control("disable")
        self.assertEqual(self.override.read_bytes(), later)
        self.assertEqual(self.generic.read_bytes(), original)
        self.assertFalse((self.data / "dbus-1/services/org.freedesktop.FileManager1.service").exists())
        self.assert_default(LATER)
        self.control("enable-jwm-session")
        self.assertEqual(self.override.read_bytes(), later)
        self.assert_default(LATER)

    def test_other_desktop_transaction_and_session_release_preserve_external_choice(self):
        gnome = dict(self.env, XDG_CURRENT_DESKTOP="GNOME")
        self.control("enable", gnome)
        self.control("enable-jwm-session")
        other = self.config / "gnome-mimeapps.list"
        put_value(other, "Default Applications", LATER + ";")
        later = other.read_bytes()
        self.control("disable")
        self.assertEqual(other.read_bytes(), later)
        self.assertFalse(self.override.exists())
        self.assert_default(PREVIOUS)
        self.assert_default(LATER, env=gnome)
        self.control("enable-jwm-session")
        self.assertFalse(self.override.exists())
        self.assertEqual(other.read_bytes(), later)

    def test_session_only_status_and_guarded_disable_are_reviewable(self):
        self.control("enable-jwm-session")
        reviewed = json.loads(self.control("status").stdout)
        self.assertEqual(reviewed["state"], "enabled")
        self.assertEqual(reviewed["managed_by"], "session")
        self.assertEqual(reviewed["session_policy"], "automatic")
        self.assertRegex(reviewed["transaction"], r"^[0-9a-f]{64}$")
        before = self.profile_snapshot()
        rejected = self.control("disable", expected_transaction="stale", check=False)
        self.assertNotEqual(rejected.returncode, 0)
        self.assertEqual(self.profile_snapshot(), before)
        result = json.loads(self.control("disable", expected_transaction=reviewed["transaction"]).stdout)
        self.assertEqual(result["session_policy"], "disabled")
        self.assert_default(PREVIOUS)
        self.control("enable-jwm-session")
        self.assert_default(PREVIOUS)

    def test_guarded_release_rejects_a_token_issued_before_session_transaction_existed(self):
        gnome = dict(self.env, XDG_CURRENT_DESKTOP="GNOME")
        reviewed = json.loads(self.control("enable", gnome).stdout)["transaction"]
        self.control("enable-jwm-session")
        status = json.loads(self.control("status").stdout)
        self.assertEqual(status["managed_by"], "both")
        self.assertNotEqual(status["transaction"], reviewed)
        before = self.profile_snapshot()
        rejected = self.control("disable", expected_transaction=reviewed, check=False)
        self.assertNotEqual(rejected.returncode, 0)
        self.assertEqual(self.profile_snapshot(), before)
        self.control("disable", expected_transaction=status["transaction"])
        self.assertFalse(self.override.exists())
        self.assertFalse((self.config / "gnome-mimeapps.list").exists())
        self.assertFalse((self.data / "dbus-1/services/org.freedesktop.FileManager1.service").exists())
        self.assert_default(PREVIOUS)

    def test_both_transactions_disable_crash_preserves_external_choice_until_recovery(self):
        self.control("enable-jwm-session")
        self.control("enable")
        self.interrupted_control("disable", "journal:disable")
        put_value(self.override, "Default Applications", LATER + ";")
        later = self.override.read_bytes()
        self.control("enable-jwm-session")
        self.assertEqual(self.override.read_bytes(), later)
        self.assert_default(LATER)
        self.control("recover")
        self.assertEqual(self.override.read_bytes(), later)
        self.assert_default(LATER)
        self.assertFalse((self.state / "jwm-files/default-handler-v1/state.json").exists())
        self.assertFalse((self.state / "jwm-files/jwm-session-default-v1/state.json").exists())
        self.assertFalse((self.data / "dbus-1/services/org.freedesktop.FileManager1.service").exists())
        self.control("enable-jwm-session")
        self.assertEqual(self.override.read_bytes(), later)
        self.assert_default(LATER)

    def test_disable_recovers_the_gap_between_manual_and_session_release(self):
        original = self.generic.read_bytes()
        self.control("enable-jwm-session")
        self.control("enable")
        # The first release has committed and deleted its journal. Recovery
        # must still know to finish the other half of the user's disable.
        self.interrupted_control("disable", "commit:disable")
        self.control("recover")
        self.control("recover")
        self.assertFalse((self.state / "jwm-files/default-handler-v1/state.json").exists())
        self.assertFalse((self.state / "jwm-files/jwm-session-default-v1/state.json").exists())
        self.assertFalse((self.data / "dbus-1/services/org.freedesktop.FileManager1.service").exists())
        self.assertFalse(self.override.exists())
        self.assertEqual(self.generic.read_bytes(), original)
        self.assert_default(PREVIOUS)
        self.control("enable-jwm-session")
        self.assertFalse(self.override.exists())
        self.assert_default(PREVIOUS)

    def test_disable_crash_before_journal_release_is_resumed_without_reenrollment(self):
        self.control("enable-jwm-session")
        self.control("enable")
        self.interrupted_control("disable", "policy:disable")
        put_value(self.override, "Default Applications", LATER + ";")
        before = self.override.read_bytes()
        status = json.loads(self.control("status").stdout)
        self.assertEqual(status["state"], "interrupted")
        self.assertEqual(status["session_policy"], "disabled")
        self.assertEqual(status["pending_action"], "disable")
        self.control("enable-jwm-session")
        self.assertEqual(self.override.read_bytes(), before)
        self.assert_default(LATER)
        self.assertFalse((self.data / "dbus-1/services/org.freedesktop.FileManager1.service").exists())
        self.control("recover")
        self.control("enable-jwm-session")
        self.assertEqual(self.override.read_bytes(), before)
        self.assert_default(LATER)

    def test_policy_only_interrupted_disable_can_be_reviewed_and_recovered(self):
        original = self.generic.read_bytes()
        self.interrupted_control("disable", "policy:disable")
        status = json.loads(self.control("status").stdout)
        self.assertEqual(status["state"], "interrupted")
        self.assertEqual(status["pending_action"], "disable")
        self.assertRegex(status["transaction"], r"^[0-9a-f]{64}$")
        self.control("recover", expected_transaction=status["transaction"])
        self.control("enable-jwm-session")
        self.assertFalse(self.override.exists())
        self.assertEqual(self.generic.read_bytes(), original)
        self.assert_default(PREVIOUS)

    def test_legacy_session_journal_upgrade_preserves_backup_and_later_user_choice(self):
        journal, before, installed = self.install_legacy_session_journal()
        saved = journal.read_bytes()
        self.control("enable-jwm-session")
        self.assertEqual(journal.read_bytes(), saved)
        self.assertEqual(self.override.read_bytes(), installed)
        self.assert_default(JWM)
        put_value(self.override, "Default Applications", LATER + ";")
        chosen = self.override.read_bytes()
        self.control("enable-jwm-session")
        self.assertEqual(self.override.read_bytes(), chosen)
        self.assert_default(LATER)
        self.control("disable")
        self.assertEqual(self.override.read_bytes(), chosen)
        self.assertNotEqual(self.override.read_bytes(), before)
        self.control("enable-jwm-session")
        self.assert_default(LATER)

    def test_legacy_session_backup_restores_exact_bytes_with_new_guarded_disable(self):
        _, before, _ = self.install_legacy_session_journal()
        status = json.loads(self.control("status").stdout)
        self.control("disable", expected_transaction=status["transaction"])
        self.assertEqual(self.override.read_bytes(), before)
        self.assertEqual(stat.S_IMODE(self.override.stat().st_mode), 0o640)
        self.assert_default(PREVIOUS)
        self.control("enable-jwm-session")
        self.assertEqual(self.override.read_bytes(), before)

    def test_legacy_interrupted_session_is_rolled_back_without_automatic_reactivation(self):
        journal, before, _ = self.install_legacy_session_journal(phase="enable")
        self.control("enable-jwm-session")
        self.assertFalse(journal.exists())
        self.assertEqual(self.override.read_bytes(), before)
        self.assert_default(PREVIOUS)
        self.control("enable-jwm-session")
        self.assertEqual(self.override.read_bytes(), before)
        self.assert_default(PREVIOUS)

    def test_session_query_failure_does_not_reassert_or_discard_backup(self):
        self.control("enable-jwm-session")
        journal = self.state / "jwm-files/jwm-session-default-v1/state.json"
        before = self.override.read_bytes(), journal.read_bytes(), self.generic.read_bytes()
        gio = self.bin / "gio"
        gio.write_text("#!/bin/sh\nexit 9\n", encoding="ascii")
        gio.chmod(0o755)
        status = json.loads(self.control("enable-jwm-session").stdout)
        self.assertTrue(status["query_error"])
        self.assertEqual(status["state"], "unverified")
        self.assertEqual(status["session_policy"], "automatic")
        self.assertEqual((self.override.read_bytes(), journal.read_bytes(), self.generic.read_bytes()), before)
        gio.unlink()
        self.control("enable-jwm-session")
        self.assertEqual((self.override.read_bytes(), journal.read_bytes(), self.generic.read_bytes()), before)
        self.assert_default(JWM)

    def test_session_fallback_and_unrelated_edits_keep_original_backup(self):
        self.control("enable-jwm-session")
        journal = self.state / "jwm-files/jwm-session-default-v1/state.json"
        saved = journal.read_bytes()
        put_value(self.override, "Default Applications", JWM + ";" + LATER + ";" + PREVIOUS + ";")
        put_value(self.override, "Default Applications", LATER + ";", "text/markdown")
        self.override.chmod(0o640)
        before = self.override.read_bytes()
        status = json.loads(self.control("enable-jwm-session").stdout)
        self.assertEqual(status["session_policy"], "automatic")
        self.assertEqual(self.override.read_bytes(), before)
        self.assertEqual(journal.read_bytes(), saved)
        self.assert_default(JWM)
        self.control("disable")
        self.assertEqual(values(self.override, "Default Applications"), [LATER, PREVIOUS])
        self.assertEqual(values(self.override, "Default Applications", "text/markdown"), [LATER])
        self.assertEqual(stat.S_IMODE(self.override.stat().st_mode), 0o640)
        self.assert_default(LATER)

    def test_interrupted_session_activation_keeps_external_choice_on_next_start(self):
        self.interrupted_control("enable-jwm-session", "file:enable:0")
        put_value(self.override, "Default Applications", LATER + ";")
        before = self.override.read_bytes()
        self.control("enable-jwm-session")
        self.assertEqual(self.override.read_bytes(), before)
        self.assert_default(LATER)
        self.control("recover")
        self.control("enable-jwm-session")
        self.assertEqual(self.override.read_bytes(), before)
        self.assert_default(LATER)

    def test_failed_explicit_enable_does_not_clear_persistent_opt_out(self):
        self.control("disable")
        launcher = self.apps / JWM
        original = launcher.read_bytes()
        launcher.write_bytes(original.replace(b"TryExec=jwm-files", b"TryExec=/jwm-test-missing-binary"))
        failed = self.control("enable", check=False)
        self.assertNotEqual(failed.returncode, 0)
        launcher.write_bytes(original)
        self.command(["update-desktop-database", str(self.apps)])
        status = json.loads(self.control("enable-jwm-session").stdout)
        self.assertEqual(status["session_policy"], "disabled")
        self.assertFalse(self.override.exists())
        self.assert_default(PREVIOUS)

    def test_jwm_session_failed_gio_rolls_back_exact_bytes(self):
        self.override.write_bytes(b"# original\n[Default Applications]\ntext/plain=old.desktop;\n")
        before = self.override.read_bytes()
        gio = self.bin / "gio"
        gio.write_text("#!/bin/sh\nprintf '%s\\n' 'Default application for inode/directory: old.desktop'\n")
        gio.chmod(0o755)
        result = self.control("enable-jwm-session", check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.override.read_bytes(), before)
        self.assertFalse((self.state / "jwm-files/jwm-session-default-v1/state.json").exists())

    def test_jwm_session_recovers_interrupted_scope_write(self):
        before = self.generic.read_bytes()
        self.interrupted_control("enable-jwm-session", "file:enable:0")
        self.assertTrue(self.override.exists())
        self.control("recover")
        self.assertFalse(self.override.exists())
        self.assertEqual(self.generic.read_bytes(), before)
        self.control("enable-jwm-session")
        self.assertFalse(self.override.exists())
        self.assert_default(PREVIOUS)
        self.control("uninstall")
        self.assertFalse(self.override.exists())

    def test_files_absent_before_enable_are_absent_after_disable(self):
        self.generic.unlink()
        self.control("enable")
        self.assert_default(JWM)
        self.control("disable")
        self.assertFalse(self.generic.exists())
        self.assertFalse(self.override.exists())
        self.assert_default(PREVIOUS)

    def test_repeated_enable_keeps_the_first_backup(self):
        before = self.generic.read_bytes()
        self.control("enable")
        self.control("enable")
        self.control("disable")
        self.assertEqual(self.generic.read_bytes(), before)
        self.assertFalse(self.override.exists())
        self.assert_default(PREVIOUS)

    def test_repeated_enable_does_not_take_back_a_later_user_choice(self):
        self.control("enable")
        put_value(self.override, "Default Applications", LATER + ";")
        before = self.generic.read_bytes(), self.override.read_bytes()
        state_file = self.state / "jwm-files" / "default-handler-v1" / "state.json"
        saved_state = state_file.read_bytes()
        self.control("enable")
        self.assertEqual((self.generic.read_bytes(), self.override.read_bytes()), before)
        self.assertEqual(state_file.read_bytes(), saved_state)
        self.assert_default(LATER)
        self.control("disable")
        self.assert_default(LATER)

    def test_later_user_choice_and_unrelated_keys_survive_disable(self):
        self.control("enable")
        put_value(self.override, "Default Applications", LATER + ";")
        put_value(self.generic, "Default Applications", "notes.desktop;", "text/markdown")
        self.control("disable")
        self.assertEqual(values(self.override, "Default Applications"), [LATER])
        self.assertEqual(values(self.generic, "Default Applications", "text/markdown"), ["notes.desktop"])
        self.assert_default(LATER)
        self.assertNotIn(JWM, values(self.generic, "Added Associations"))

    def test_later_fallback_edit_preserves_new_order_without_managed_id(self):
        self.override.write_text(f"[Default Applications]\n{MIME}={PREVIOUS};\n", encoding="utf-8")
        self.control("enable")
        put_value(self.override, "Default Applications", f"{JWM};{LATER};{PREVIOUS};")
        self.control("disable")
        self.assertEqual(values(self.override, "Default Applications"), [LATER, PREVIOUS])
        self.assert_default(LATER)

    def test_reformatted_managed_key_can_restore_without_overwriting_other_mime(self):
        self.override.write_text(f"[Default Applications]\n{MIME}={PREVIOUS};\n", encoding="utf-8")
        self.control("enable")
        # The existing media installer also serializes this file with ConfigParser.
        put_value(self.override, "Default Applications", "new-player.desktop;", "audio/mpeg")
        self.control("disable")
        self.assertEqual(values(self.override, "Default Applications"), [PREVIOUS])
        self.assertEqual(values(self.override, "Default Applications", "audio/mpeg"), ["new-player.desktop"])

    def test_later_added_associations_keep_user_additions(self):
        self.control("enable")
        put_value(self.generic, "Added Associations", f"{LATER};{JWM};{PREVIOUS};")
        self.control("disable")
        self.assertEqual(values(self.generic, "Added Associations"), [LATER, PREVIOUS])

    def test_preexisting_jwm_association_is_not_claimed_by_enable(self):
        put_value(self.generic, "Added Associations", f"{LATER};{JWM};")
        before = self.generic.read_bytes()
        self.control("enable")
        self.control("disable")
        self.assertEqual(self.generic.read_bytes(), before)
        self.assertIn(JWM, values(self.generic, "Added Associations"))

    def test_release_preserves_external_format_of_key_enable_did_not_write(self):
        # The association already exists; only the removal list needs an edit.
        original = (f"[Added Associations]\n{MIME}={JWM};\n"
                    f"[Removed Associations]\n{MIME}={JWM};{LATER};\n").encode()
        self.generic.write_bytes(original)
        self.control("enable")
        previous_line = f"{MIME}={JWM};\n".encode()
        external_line = f"{MIME} = {JWM};\r\n".encode()
        self.generic.write_bytes(self.generic.read_bytes().replace(previous_line, external_line))
        self.control("disable")
        self.assertEqual(self.generic.read_bytes(), original.replace(previous_line, external_line))

    def test_removed_associations_later_edit_is_preserved(self):
        put_value(self.generic, "Removed Associations", JWM + ";")
        self.control("enable")
        put_value(self.generic, "Removed Associations", "user-blocked.desktop;")
        self.control("disable")
        self.assertEqual(values(self.generic, "Removed Associations"), ["user-blocked.desktop"])

    def test_first_desktop_has_priority_without_changing_other_defaults(self):
        env = dict(self.env, XDG_CURRENT_DESKTOP="GNOME:JWM")
        gnome = self.config / "gnome-mimeapps.list"
        gnome.write_text(f"[Default Applications]\n{MIME}={LATER};\n", encoding="utf-8")
        self.override.write_text(f"[Default Applications]\n{MIME}={PREVIOUS};\n", encoding="utf-8")
        put_value(self.generic, "Default Applications", PREVIOUS + ";")
        before = {path: path.read_bytes() for path in [gnome, self.override, self.generic]}
        self.assert_default(LATER, env=env)
        self.control("enable", env)
        self.assert_default(JWM, env=env)
        self.assertEqual(values(gnome, "Default Applications"), [JWM, LATER])
        self.assertEqual(self.override.read_bytes(), before[self.override])
        self.assertEqual(values(self.generic, "Default Applications"), [PREVIOUS])
        self.control("disable", env)
        for path, original in before.items():
            self.assertEqual(path.read_bytes(), original)

    def test_no_current_desktop_uses_generic_default(self):
        env = dict(self.env, XDG_CURRENT_DESKTOP="")
        before = self.generic.read_bytes()
        self.control("enable", env)
        self.assert_default(JWM, env=env)
        self.assertIn(JWM, values(self.generic, "Default Applications"))
        self.assertFalse(self.override.exists())
        self.control("disable", env)
        self.assertEqual(self.generic.read_bytes(), before)

    def test_disable_uses_recorded_scope_after_desktop_changes(self):
        self.control("enable")
        new_scope = self.config / "gnome-mimeapps.list"
        new_scope.write_text(f"[Default Applications]\n{MIME}={LATER};\n", encoding="utf-8")
        before = new_scope.read_bytes()
        self.control("disable", dict(self.env, XDG_CURRENT_DESKTOP="GNOME"))
        self.assertFalse(self.override.exists())
        self.assertEqual(new_scope.read_bytes(), before)
        self.assert_default(PREVIOUS)

    def test_disable_still_restores_after_application_was_removed(self):
        before = self.generic.read_bytes()
        self.control("enable")
        (self.apps / JWM).unlink()
        self.stub.unlink()
        self.control("disable")
        self.assertEqual(self.generic.read_bytes(), before)
        self.assertFalse(self.override.exists())
        self.assert_default(PREVIOUS)

    def test_changed_inherited_default_is_revealed_when_no_original_user_key(self):
        self.control("enable")
        self.inherited.write_text(f"[Default Applications]\n{MIME}={LATER};\n", encoding="utf-8")
        self.control("disable")
        self.assert_default(LATER)
        self.assertFalse(self.override.exists())

    def test_user_deletion_of_managed_override_is_not_undone(self):
        self.override.write_text(f"[Default Applications]\n{MIME}={LATER};\n", encoding="utf-8")
        self.control("enable")
        self.override.unlink()
        self.control("disable")
        self.assertFalse(self.override.exists())
        self.assert_default(PREVIOUS)

    def test_new_enable_cycle_backs_up_the_current_preference(self):
        self.control("enable")
        self.control("disable")
        self.override.write_text(f"[Default Applications]\n{MIME}={LATER};\n", encoding="utf-8")
        original = self.override.read_bytes()
        self.control("enable")
        self.control("disable")
        self.assertEqual(self.override.read_bytes(), original)
        self.assert_default(LATER)

    def test_missing_application_refuses_enable_before_mime_writes(self):
        (self.apps / JWM).unlink()
        before = self.generic.read_bytes()
        result = self.control("enable", check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.generic.read_bytes(), before)
        self.assertFalse(self.override.exists())

    def test_failed_gio_selection_rolls_back_the_entire_activation(self):
        launcher = self.apps / JWM
        launcher.write_text(
            launcher.read_text(encoding="utf-8").replace(
                "TryExec=jwm-files", "TryExec=/jwm-test-uninstalled-executable"), encoding="utf-8")
        before = self.generic.read_bytes()
        result = self.control("enable", check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.generic.read_bytes(), before)
        self.assertFalse(self.override.exists())
        self.assert_default(PREVIOUS)

    def test_symlinked_mime_file_is_rejected_without_changing_target(self):
        external = self.root / "external-preference"
        self.generic.rename(external)
        self.generic.symlink_to(external)
        original = external.read_bytes()
        result = self.control("enable", check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertTrue(self.generic.is_symlink())
        self.assertEqual(external.read_bytes(), original)
        self.assertFalse(self.override.exists())

    def test_path_traversal_desktop_identifier_is_rejected(self):
        before = self.generic.read_bytes()
        result = self.control("enable", dict(self.env, XDG_CURRENT_DESKTOP="../escaped"), check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.generic.read_bytes(), before)
        self.assertFalse((self.root / "escaped-mimeapps.list").exists())

    def test_relative_xdg_config_home_is_rejected(self):
        before = self.generic.read_bytes()
        result = self.control("enable", dict(self.env, XDG_CONFIG_HOME="relative-config"), check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.generic.read_bytes(), before)
        self.assertFalse((self.root / "relative-config").exists())

    def test_ambiguous_duplicate_key_is_rejected_before_writes(self):
        self.override.write_text(
            f"[Default Applications]\n{MIME}={PREVIOUS};\n{MIME}={LATER};\n", encoding="utf-8")
        before = self.generic.read_bytes(), self.override.read_bytes()
        result = self.control("enable", check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual((self.generic.read_bytes(), self.override.read_bytes()), before)

    def test_interrupted_enable_recovers_both_possible_partial_writes(self):
        original = self.generic.read_bytes()
        for stage in ["journal:enable", "file:enable:0", "file:enable:1"]:
            with self.subTest(stage=stage):
                self.interrupted_control("enable", stage)
                self.control("recover")
                self.control("recover")
                self.assertEqual(self.generic.read_bytes(), original)
                self.assertFalse(self.override.exists())
                self.assert_default(PREVIOUS)

    def test_interruption_after_enable_commit_keeps_committed_setting(self):
        self.interrupted_control("enable", "commit:enable")
        self.control("recover")
        self.assert_default(JWM)
        self.control("disable")
        self.assert_default(PREVIOUS)

    def test_interrupted_disable_finishes_restoration(self):
        original = self.generic.read_bytes()
        for stage in ["journal:disable", "file:disable:0", "commit:disable"]:
            with self.subTest(stage=stage):
                self.control("enable")
                self.interrupted_control("disable", stage)
                self.control("recover")
                self.assertEqual(self.generic.read_bytes(), original)
                self.assertFalse(self.override.exists())
                self.assert_default(PREVIOUS)

    def test_recovering_disable_preserves_an_edit_made_after_interruption(self):
        self.control("enable")
        self.interrupted_control("disable", "journal:disable")
        put_value(self.override, "Default Applications", LATER + ";")
        self.control("recover")
        self.assertEqual(values(self.override, "Default Applications"), [LATER])
        self.assertNotIn(JWM, values(self.generic, "Added Associations"))
        self.assert_default(LATER)

    def test_recovery_after_partial_enable_keeps_a_new_user_edit(self):
        self.interrupted_control("enable", "file:enable:0")
        put_value(self.generic, "Default Applications", LATER + ";", "text/plain")
        self.control("recover")
        self.assertNotIn(JWM, values(self.generic, "Added Associations"))
        self.assertEqual(values(self.generic, "Default Applications", "text/plain"), [LATER])
        self.assertFalse(self.override.exists())

    def test_corrupt_journal_refuses_destructive_guessing(self):
        self.control("enable")
        state_file = self.state / "jwm-files" / "default-handler-v1" / "state.json"
        self.assertTrue(state_file.is_file())
        state_file.write_text('{"version": invalid', encoding="utf-8")
        before = self.generic.read_bytes(), self.override.read_bytes()
        result = self.control("disable", check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual((self.generic.read_bytes(), self.override.read_bytes()), before)

    def test_inconsistent_journal_structure_is_retained_without_mime_writes(self):
        self.control("enable")
        state_file = self.state / "jwm-files" / "default-handler-v1" / "state.json"
        original_state = state_file.read_bytes()
        original_mime = self.generic.read_bytes(), self.override.read_bytes()
        for variant in ["empty-baseline", "enabled-with-pending", "enable-pending-mismatch"]:
            with self.subTest(variant=variant):
                journal = json.loads(original_state)
                if variant == "empty-baseline":
                    journal["baseline"] = []
                elif variant == "enabled-with-pending":
                    journal["pending"] = journal["baseline"]
                else:
                    journal["phase"] = "enable"
                    journal["pending"] = journal["baseline"][:-1]
                corrupt = json.dumps(journal).encode()
                state_file.write_bytes(corrupt)
                try:
                    result = self.control("recover" if journal["phase"] == "enable" else "disable", check=False)
                    self.assertNotEqual(result.returncode, 0, result.stdout)
                    self.assertEqual(state_file.read_bytes(), corrupt)
                    self.assertEqual((self.generic.read_bytes(), self.override.read_bytes()), original_mime)
                finally:
                    # Keep each malformed-state variant independent even when
                    # testing an implementation which incorrectly accepts it.
                    state_file.write_bytes(original_state)
                    self.generic.write_bytes(original_mime[0])
                    self.override.write_bytes(original_mime[1])

    def test_uninstall_restores_then_cleans_only_owned_directory_references(self):
        put_value(self.generic, "Added Associations", f"{JWM};{PREVIOUS};")
        self.override.write_text(
            f"[Default Applications]\n{MIME}={JWM};{PREVIOUS};\n", encoding="utf-8")
        self.control("enable")
        inactive = self.config / "gnome-mimeapps.list"
        inactive.write_text(
            "# other desktop\n[Default Applications]\n"
            f"{MIME}={LATER};{JWM};\ntext/plain={JWM};\n", encoding="utf-8")
        legacy = self.apps / "mimeapps.list"
        legacy.write_text(
            f"[Default Applications]\n{MIME}={JWM};{PREVIOUS};\n"
            f"[Removed Associations]\n{MIME}={JWM};other.desktop;\n", encoding="utf-8")
        inherited = self.inherited.read_bytes()
        desktop = (self.apps / JWM).read_bytes()
        self.control("uninstall")
        for path in [self.generic, self.override, inactive, legacy]:
            for section in ["Default Applications", "Added Associations", "Removed Associations"]:
                self.assertNotIn(JWM, values(path, section), (path, section))
        self.assertEqual(values(self.override, "Default Applications"), [PREVIOUS])
        self.assertEqual(values(inactive, "Default Applications"), [LATER])
        self.assertEqual(values(inactive, "Default Applications", "text/plain"), [JWM])
        self.assertEqual(values(legacy, "Removed Associations"), ["other.desktop"])
        self.assertEqual(self.inherited.read_bytes(), inherited)
        self.assertEqual((self.apps / JWM).read_bytes(), desktop)
        self.assertTrue(self.stub.is_file())
        self.assert_default(PREVIOUS)

    def test_uninstall_without_state_removes_leftover_references(self):
        self.override.write_text(
            f"[Default Applications]\n{MIME}={JWM};{LATER};\n", encoding="utf-8")
        put_value(self.generic, "Added Associations", f"{JWM};{PREVIOUS};")
        self.control("uninstall")
        self.assertEqual(values(self.override, "Default Applications"), [LATER])
        self.assertEqual(values(self.generic, "Added Associations"), [PREVIOUS])
        self.assert_default(LATER)

    def test_uninstall_journal_recovers_even_without_an_installed_app(self):
        self.control("enable")
        self.interrupted_control("uninstall", "journal:uninstall")
        (self.apps / JWM).unlink()
        self.stub.unlink()
        self.control("recover")
        self.assertNotIn(JWM, values(self.generic, "Added Associations"))
        self.assertFalse(self.override.exists())
        self.assert_default(PREVIOUS)

    def test_uninstall_recovery_discovers_new_user_configuration_files(self):
        self.control("enable")
        self.interrupted_control("uninstall", "journal:uninstall")
        later_files = [self.apps / "gnome-mimeapps.list", self.config / "new-desktop-mimeapps.list"]
        for path in later_files:
            path.write_text(
                "# created after the interrupted uninstall\n[Default Applications]\n"
                f"{MIME}={LATER};{JWM};\ntext/plain={PREVIOUS};\n", encoding="utf-8")
        self.control("recover")
        for path in later_files:
            self.assertEqual(values(path, "Default Applications"), [LATER])
            self.assertEqual(values(path, "Default Applications", "text/plain"), [PREVIOUS])
            self.assertTrue(path.read_text(encoding="utf-8").startswith("# created after"))
        self.assertNotIn(JWM, values(self.generic, "Added Associations"))
        self.assert_default(PREVIOUS)


class LaunchStatusTests(unittest.TestCase):
    def setUp(self):
        loader = importlib.machinery.SourceFileLoader("launch_status_under_test", str(HELPER))
        spec = importlib.util.spec_from_loader(loader.name, loader)
        self.helper = importlib.util.module_from_spec(spec)
        loader.exec_module(self.helper)

    def probe(self, mode, launcher=None):
        calls = []
        owners = {"org.jwm.Files": ":1.5", "org.freedesktop.FileManager1": ":1.6"}

        def call(args, **kwargs):
            self.assertEqual(args[1:8], ["call", "--session", "--dest", "org.freedesktop.DBus",
                                        "--object-path", "/org/freedesktop/DBus", "--method"])
            self.assertFalse(kwargs["check"])
            method, name = args[8].rsplit(".", 1)[-1], args[-1]
            calls.append((method, name))
            if method == "GetNameOwner":
                owner = owners[name]
                if mode == "absent":
                    return subprocess.CompletedProcess(
                        args, 1, b"", b"GDBus.Error:org.freedesktop.DBus.Error.NameHasNoOwner: none")
                if mode == "changed" and calls.count((method, name)) > 1:
                    owner = ":1.99"
                return subprocess.CompletedProcess(args, 0, f"('{owner}',)\n".encode(), b"")
            self.assertEqual(method, "GetConnectionUnixProcessID")
            self.assertIn(name, owners.values())
            if mode == "replace" and len(calls) == 2:
                launcher.unlink()
                launcher.touch(mode=0o755)
            return subprocess.CompletedProcess(args, 0, f"(uint32 {os.getpid()},)\n".encode(), b"")

        with (patch.object(self.helper.shutil, "which", side_effect=lambda cmd:
                           "/usr/bin/gdbus" if cmd == "gdbus" else launcher),
              patch.object(self.helper.subprocess, "run", side_effect=call),
              patch.dict(os.environ, {"DBUS_SESSION_BUS_ADDRESS": "unix:path=/invalid"})):
            return self.helper.launch_status(), calls

    def test_stable_owner_executable_is_separate_from_shell_candidate(self):
        result, calls = self.probe("present")
        self.assertIsNone(result["path_candidate"])
        expected = {"state": "running", "pid": os.getpid(),
                    "executable": os.readlink("/proc/self/exe"), "matches_path_candidate": None}
        self.assertEqual(result["gtk_application"], expected)
        self.assertEqual(result["file_manager_service"], expected)
        self.assertEqual(len(calls), 6)

    def test_candidate_compares_files_across_symlinks_and_different_installs(self):
        with tempfile.TemporaryDirectory() as root:
            launcher = Path(root) / "jwm-files"
            launcher.symlink_to(os.readlink("/proc/self/exe"))
            linked, _ = self.probe("present", launcher)
            self.assertEqual(linked["path_candidate"], str(launcher))
            launcher.unlink()
            launcher.touch(mode=0o755)
            other, _ = self.probe("present", launcher)
        for name in ("gtk_application", "file_manager_service"):
            self.assertIs(linked[name]["matches_path_candidate"], True)
            self.assertIs(other[name]["matches_path_candidate"], False)

    def test_candidate_replaced_during_query_is_not_compared(self):
        with tempfile.TemporaryDirectory() as root:
            launcher = Path(root) / "jwm-files"
            launcher.symlink_to(os.readlink("/proc/self/exe"))
            result, _ = self.probe("replace", launcher)
        for name in ("gtk_application", "file_manager_service"):
            self.assertEqual(result[name]["state"], "running")
            self.assertIsNone(result[name]["matches_path_candidate"])

    def test_same_pid_exec_with_same_path_but_new_inode_is_unverified(self):
        real_stat = os.stat
        serial = 0

        def replaced(path, *args, **kwargs):
            nonlocal serial
            info = real_stat(path, *args, **kwargs)
            if path == Path(f"/proc/{os.getpid()}/exe"):
                serial += 1
                return os.stat_result((info.st_mode, serial, *info[2:]))
            return info

        with patch.object(self.helper.os, "stat", side_effect=replaced):
            result, _ = self.probe("present")
        for name in ("gtk_application", "file_manager_service"):
            self.assertEqual(result[name], {"state": "unverified"})

    def test_absent_owner_does_not_trigger_a_pid_lookup(self):
        result, calls = self.probe("absent")
        self.assertEqual(result["gtk_application"], {"state": "not_running"})
        self.assertEqual(result["file_manager_service"], {"state": "not_running"})
        self.assertEqual([method for method, _ in calls], ["GetNameOwner", "GetNameOwner"])

    def test_changed_owner_is_not_reported_as_a_verified_executable(self):
        result, _ = self.probe("changed")
        self.assertEqual(result["gtk_application"], {"state": "unverified"})
        self.assertEqual(result["file_manager_service"], {"state": "unverified"})

    def test_missing_bus_tool_does_not_go_through_the_settings_path(self):
        with (patch.object(self.helper.shutil, "which", return_value=None),
              patch.object(self.helper.subprocess, "run", side_effect=AssertionError),
              patch.object(self.helper, "profile", side_effect=AssertionError),
              patch("builtins.print") as output):
            self.assertEqual(self.helper.main(["launch-status", "--json"]), 0)
            result = json.loads(output.call_args.args[0])
        self.assertEqual(result["gtk_application"], {"state": "unavailable"})
        self.assertEqual(result["file_manager_service"], {"state": "unavailable"})


if __name__ == "__main__":
    if sys.argv[1:] == ["--gtk-dialog"]:
        if not shutil.which("gio"):
            sys.exit("The GTK dialog round trip requires gio")
        sys.argv[1:] = ["DefaultHandlerTests.gtk_dialog_round_trip"]
    unittest.main(verbosity=2)
