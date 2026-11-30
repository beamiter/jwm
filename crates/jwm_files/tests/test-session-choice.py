#!/usr/bin/env python3
"""Check startup respects choices made through real desktop MIME tools.

All operations use the existing private HOME/XDG fixture. These tests exercise
fresh helper processes and real GIO/xdg-mime resolution, including choices in
generic files which a higher-priority JWM session override otherwise masks.
"""

import base64
import hashlib
import importlib.util
import json
from pathlib import Path
import shutil
import stat
import sys
import unittest


_spec = importlib.util.spec_from_file_location(
    "private_default_handler_fixture", Path(__file__).with_name("test-default-handler.py"))
_fixture = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(_fixture)
JWM = _fixture.JWM
PREVIOUS = _fixture.PREVIOUS
LATER = _fixture.LATER
MIME = _fixture.MIME


@unittest.skipUnless(shutil.which("gio"), "real gio is required for session-choice tests")
class SessionChoiceTests(unittest.TestCase):
    def new_profile(self):
        # Composition deliberately avoids inheriting and rerunning every test
        # from test-default-handler.py when unittest discovers this module.
        case = _fixture.DefaultHandlerTests("test_status_is_read_only_before_enable")
        case.setUp()
        self.addCleanup(case.doCleanups)
        return case

    def setUp(self):
        self.case = self.new_profile()

    def assert_suspended(self, case):
        report = json.loads(case.control("status").stdout)
        self.assertEqual(report["session_policy"], "disabled")

    def assert_existing_choice_preserved(self, case, path, value, group="Default Applications", env=None):
        _fixture.put_value(path, group, value)
        before = {file: file.read_bytes() for file in (case.generic, path) if file.is_file()}
        for _ in range(3):
            case.control("enable-jwm-session", env)
            self.assertEqual({file: file.read_bytes() for file in before}, before)
        self.assertFalse((case.state / "jwm-files/jwm-session-default-v1/state.json").exists())
        self.assert_suspended(case)

    def test_first_start_preserves_explicit_user_choices_at_each_applicable_path(self):
        for location in ("config-scope", "config-generic", "data-scope", "data-generic", "secondary"):
            with self.subTest(location=location):
                case = self.new_profile()
                paths = {
                    "config-scope": case.override,
                    "config-generic": case.generic,
                    "data-scope": case.apps / "jwm-mimeapps.list",
                    "data-generic": case.apps / "mimeapps.list",
                    "secondary": case.config / "gnome-mimeapps.list",
                }
                env = dict(case.env, XDG_CURRENT_DESKTOP="JWM:GNOME")
                self.assert_existing_choice_preserved(case, paths[location], LATER + ";", env=env)

    def test_first_start_preserves_unavailable_and_explicit_empty_choices(self):
        for value in ("uninstalled-file-manager.desktop;", "", JWM + ";"):
            with self.subTest(value=value):
                case = self.new_profile()
                self.assert_existing_choice_preserved(case, case.override, value)

    def test_first_start_preserves_explicit_removed_jwm_association(self):
        for directory in ("config", "data"):
            with self.subTest(directory=directory):
                case = self.new_profile()
                path = case.generic if directory == "config" else case.apps / "mimeapps.list"
                self.assert_existing_choice_preserved(
                    case, path, JWM + ";", group="Removed Associations")
                self.assertFalse(case.override.exists())

    def test_inactive_desktop_choice_does_not_prevent_jwm_initialization(self):
        case = self.case
        inactive = case.config / "gnome-mimeapps.list"
        _fixture.put_value(inactive, "Default Applications", LATER + ";")
        before = inactive.read_bytes()
        case.control("enable-jwm-session")
        case.assert_default(JWM)
        self.assertEqual(inactive.read_bytes(), before)

    def assert_tool_choice_revealed(self, command):
        case = self.case
        case.control("enable-jwm-session")
        case.assert_default(JWM)
        case.command(command)
        # This is the important MIME-priority precondition: checking GIO alone
        # cannot see the user's new choice until our scoped override is gone.
        case.assert_default(JWM)
        generic = case.generic.read_bytes()
        self.assertEqual(_fixture.values(case.generic, "Default Applications"), [LATER])
        case.control("enable-jwm-session")
        case.assert_default(LATER)
        self.assertEqual(case.generic.read_bytes(), generic)
        self.assert_suspended(case)
        for _ in range(2):
            case.control("enable-jwm-session")
            case.assert_default(LATER)
            self.assertEqual(case.generic.read_bytes(), generic)

    def test_real_gio_choice_hidden_by_session_override_is_revealed(self):
        self.assert_tool_choice_revealed(["gio", "mime", MIME, LATER])

    @unittest.skipUnless(shutil.which("xdg-mime"), "xdg-mime is required for this integration test")
    def test_real_xdg_mime_choice_hidden_by_session_override_is_revealed(self):
        self.assert_tool_choice_revealed(["xdg-mime", "default", LATER, MIME])

    def changed_jwm_first_scope(self, case, explicit=False):
        case.control("enable-jwm-session")
        if explicit:
            case.control("enable")
        # Changing a fallback does not select another manager: JWM remains the
        # first candidate until the later desktop-tool selection below.
        _fixture.put_value(case.override, "Default Applications", JWM + ";" + PREVIOUS + ";")
        _fixture.put_value(case.override, "Default Applications", PREVIOUS + ";", "text/markdown")
        case.override.chmod(0o640)
        self.assertEqual(_fixture.values(case.override, "Default Applications"), [JWM, PREVIOUS])
        case.assert_default(JWM)

    def assert_changed_scope_choice_revealed(self, case, generic, explicit=False):
        case.assert_default(LATER)
        self.assertEqual(case.generic.read_bytes(), generic)
        self.assertEqual(_fixture.values(case.override, "Default Applications"), [])
        self.assertEqual(_fixture.values(case.override, "Default Applications", "text/markdown"), [PREVIOUS])
        self.assertEqual(stat.S_IMODE(case.override.stat().st_mode), 0o640)
        self.assert_suspended(case)
        self.assertFalse((case.state / "jwm-files/jwm-session-default-v1/state.json").exists())
        if explicit:
            self.assertTrue((case.state / "jwm-files/default-handler-v1/state.json").exists())
            self.assertTrue((case.data / "dbus-1/services/org.freedesktop.FileManager1.service").exists())
        for _ in range(2):
            case.control("enable-jwm-session")
            case.assert_default(LATER)
            self.assertEqual(case.generic.read_bytes(), generic)

    def test_later_gio_choice_releases_automatic_scope_with_changed_fallbacks(self):
        for explicit in (False, True):
            with self.subTest(explicit=explicit):
                case = self.new_profile()
                self.changed_jwm_first_scope(case, explicit)
                case.command(["gio", "mime", MIME, LATER])
                generic = case.generic.read_bytes()
                case.assert_default(JWM)
                case.control("enable-jwm-session")
                self.assert_changed_scope_choice_revealed(case, generic, explicit)
                case.control("disable")
                case.assert_default(LATER)
                case.control("enable-jwm-session")
                case.assert_default(LATER)

    @unittest.skipUnless(shutil.which("xdg-mime"), "xdg-mime is required for this integration test")
    def test_later_xdg_choice_releases_automatic_scope_with_changed_fallbacks(self):
        case = self.case
        self.changed_jwm_first_scope(case)
        case.command(["xdg-mime", "default", LATER, MIME])
        generic = case.generic.read_bytes()
        case.assert_default(JWM)
        case.control("enable-jwm-session")
        self.assert_changed_scope_choice_revealed(case, generic)

    def test_changed_fallback_release_recovers_each_persistent_boundary(self):
        for explicit in (False, True):
            for stage in ("policy:disable", "journal:disable", "file:disable:0", "commit:disable"):
                for recovery in ("recover", "enable-jwm-session"):
                    with self.subTest(explicit=explicit, stage=stage, recovery=recovery):
                        case = self.new_profile()
                        self.changed_jwm_first_scope(case, explicit)
                        case.command(["gio", "mime", MIME, LATER])
                        generic = case.generic.read_bytes()
                        case.interrupted_control("enable-jwm-session", stage)
                        case.control(recovery)
                        self.assert_changed_scope_choice_revealed(case, generic, explicit)

    def test_pending_automatic_release_preserves_new_non_jwm_scoped_choice(self):
        for changed_fallback in (False, True):
            for stage in ("journal:disable", "file:disable:0"):
                for recovery in ("recover", "enable-jwm-session"):
                    with self.subTest(changed_fallback=changed_fallback, stage=stage, recovery=recovery):
                        case = self.new_profile()
                        if changed_fallback:
                            self.changed_jwm_first_scope(case)
                        else:
                            case.control("enable-jwm-session")
                            _fixture.put_value(case.override, "Default Applications", PREVIOUS + ";", "text/markdown")
                            case.override.chmod(0o640)
                        case.command(["gio", "mime", MIME, LATER])
                        generic = case.generic.read_bytes()
                        case.interrupted_control("enable-jwm-session", stage)
                        # The scoped selection now deliberately outranks the
                        # generic choice. Keep even its retained JWM fallback
                        # and formatting, including after the old key was gone.
                        _fixture.put_value(case.override, "Default Applications", PREVIOUS + ";" + JWM + ";")
                        case.override.write_bytes(case.override.read_bytes().replace(
                            b"inode/directory = ", b"inode/directory\t=\t"))
                        chosen = case.override.read_bytes()
                        case.control(recovery)
                        case.assert_default(PREVIOUS)
                        self.assertEqual(case.override.read_bytes(), chosen)
                        self.assertEqual(case.generic.read_bytes(), generic)
                        self.assertEqual(stat.S_IMODE(case.override.stat().st_mode), 0o640)
                        self.assert_suspended(case)
                        case.control("enable-jwm-session")
                        self.assertEqual(case.override.read_bytes(), chosen)

    def test_later_data_directory_choice_is_revealed_without_rewriting_it(self):
        case = self.case
        case.inherited.unlink()
        case.control("enable-jwm-session")
        legacy = case.apps / "mimeapps.list"
        _fixture.put_value(legacy, "Default Applications", LATER + ";")
        before = legacy.read_bytes()
        case.assert_default(JWM)
        case.control("enable-jwm-session")
        case.assert_default(LATER)
        self.assertEqual(legacy.read_bytes(), before)
        self.assert_suspended(case)

    def test_later_secondary_desktop_choice_is_revealed(self):
        case = self.case
        env = dict(case.env, XDG_CURRENT_DESKTOP="JWM:GNOME")
        case.control("enable-jwm-session", env)
        secondary = case.config / "gnome-mimeapps.list"
        _fixture.put_value(secondary, "Default Applications", LATER + ";")
        before = secondary.read_bytes()
        case.assert_default(JWM, env=env)
        case.control("enable-jwm-session", env)
        case.assert_default(LATER, env=env)
        self.assertEqual(secondary.read_bytes(), before)
        self.assert_suspended(case)

    def test_external_gio_choice_during_first_activation_is_preserved(self):
        loader = (
            "import importlib.machinery, importlib.util, subprocess, sys\n"
            "loader = importlib.machinery.SourceFileLoader('session_choice_probe', sys.argv[1])\n"
            "spec = importlib.util.spec_from_loader(loader.name, loader)\n"
            "module = importlib.util.module_from_spec(spec)\n"
            "loader.exec_module(module)\n"
            "def choose(stage):\n"
            "    if stage == sys.argv[2]:\n"
            "        subprocess.run(['gio', 'mime', 'inode/directory', sys.argv[3]], "
            "check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)\n"
            "module.checkpoint = choose\n"
            "sys.exit(module.main(['enable-jwm-session', '--json']))\n"
        )
        for stage in ("journal:enable", "file:enable:0"):
            with self.subTest(stage=stage):
                case = self.new_profile()
                case.command([sys.executable, "-c", loader, str(_fixture.HELPER), stage, LATER], check=False)
                self.assertEqual(_fixture.values(case.generic, "Default Applications"), [LATER])
                generic = case.generic.read_bytes()
                case.assert_default(LATER)
                self.assert_suspended(case)
                case.control("enable-jwm-session")
                case.assert_default(LATER)
                self.assertEqual(case.generic.read_bytes(), generic)

    def test_generic_choice_after_both_transactions_preserves_explicit_service(self):
        for desktop in ("JWM", "GNOME"):
            with self.subTest(explicit_desktop=desktop):
                case = self.new_profile()
                case.control("enable-jwm-session")
                explicit_env = dict(case.env, XDG_CURRENT_DESKTOP=desktop)
                case.control("enable", explicit_env)
                journal = case.state / "jwm-files/default-handler-v1/state.json"
                service = case.data / "dbus-1/services/org.freedesktop.FileManager1.service"
                original = journal.read_bytes(), service.read_bytes()
                case.command(["gio", "mime", MIME, LATER])
                generic = case.generic.read_bytes()
                case.assert_default(JWM)
                case.control("enable-jwm-session")
                case.assert_default(LATER)
                self.assertEqual((journal.read_bytes(), service.read_bytes()), original)
                self.assertEqual(case.generic.read_bytes(), generic)
                self.assert_suspended(case)
                self.assertEqual(json.loads(case.control("status").stdout)["state"], "user-modified")
                if desktop == "GNOME":
                    case.assert_default(JWM, env=explicit_env)
                case.control("disable")
                case.assert_default(LATER)
                self.assertFalse(service.exists())
                case.control("enable-jwm-session")
                case.assert_default(LATER)

    def test_latest_same_scope_explicit_enable_keeps_its_deliberate_jwm_choice(self):
        case = self.case
        case.control("enable-jwm-session")
        case.command(["gio", "mime", MIME, LATER])
        case.control("enable", expected_default=JWM)
        journal = case.state / "jwm-files/default-handler-v1/state.json"
        session = case.state / "jwm-files/jwm-session-default-v1/state.json"
        original = journal.read_bytes(), session.read_bytes(), case.generic.read_bytes(), case.override.read_bytes()
        case.control("enable-jwm-session")
        case.assert_default(JWM)
        self.assertEqual((journal.read_bytes(), session.read_bytes(), case.generic.read_bytes(),
                          case.override.read_bytes()), original)

    def test_other_scope_explicit_enable_does_not_cancel_jwm_generic_choice(self):
        case = self.case
        case.control("enable-jwm-session")
        case.command(["gio", "mime", MIME, LATER])
        gnome = dict(case.env, XDG_CURRENT_DESKTOP="GNOME")
        case.control("enable", gnome, expected_default=LATER)
        case.control("enable-jwm-session")
        case.assert_default(LATER)
        case.assert_default(JWM, env=gnome)
        self.assert_suspended(case)

    def test_unrelated_generic_edits_keep_the_original_automatic_backup(self):
        case = self.case
        case.control("enable-jwm-session")
        journal = case.state / "jwm-files/jwm-session-default-v1/state.json"
        original = journal.read_bytes()
        _fixture.put_value(case.generic, "Default Applications", LATER + ";", "text/plain")
        _fixture.put_value(case.generic, "Added Associations", LATER + ";")
        generic = case.generic.read_bytes()
        case.control("enable-jwm-session")
        case.assert_default(JWM)
        self.assertEqual(journal.read_bytes(), original)
        self.assertEqual(case.generic.read_bytes(), generic)

    def test_actual_media_defaults_upgrade_writer_preserves_folder_opt_out(self):
        case = self.case
        case.control("enable-jwm-session")
        case.command(["gio", "mime", MIME, LATER])
        case.control("enable-jwm-session")
        case.assert_default(LATER)
        policy = case.state / "jwm-files/session-policy-v1.json"
        saved = policy.read_bytes()
        generic = case.generic.read_bytes()
        repository = _fixture.ROOT.parents[1]
        # These are the same entries supplied by install_jwm_media_defaults.
        case.command([
            sys.executable, str(repository / "scripts/set-jwm-defaults.py"), str(case.override),
            str(repository / "bridge/dist/jwm-player.desktop"),
            str(repository / "bridge/dist/jwm-video.desktop"),
            str(repository / "crates/jwm_apps/dist/org.jwm.Notes.desktop"),
            str(repository / "crates/jwm_apps/dist/org.jwm.ImageViewer.desktop"),
        ])
        self.assertEqual(_fixture.values(case.override, "Default Applications"), [])
        case.control("enable-jwm-session")
        case.assert_default(LATER)
        self.assertEqual(policy.read_bytes(), saved)
        self.assertEqual(case.generic.read_bytes(), generic)

    def legacy_session(self, case):
        """A v1 compatibility fixture predating observed user-choice metadata."""
        original = (b"# original user settings\r\n[Default Applications]\r\n"
                    + f"{MIME}={PREVIOUS};\r\ntext/plain={LATER};\r\n".encode())
        installed = original.replace(
            f"{MIME}={PREVIOUS};".encode(), f"{MIME}={JWM};{PREVIOUS};".encode())
        case.override.write_bytes(installed)
        case.override.chmod(0o640)

        def snapshot(data):
            return {"data": base64.b64encode(data).decode("ascii"), "mode": 0o640,
                    "sha256": hashlib.sha256(data).hexdigest()}

        journal = case.state / "jwm-files/jwm-session-default-v1/state.json"
        for directory in (case.state, journal.parent.parent, journal.parent):
            directory.mkdir(mode=0o700, exist_ok=True)
        journal.write_text(json.dumps({
            "version": 1, "phase": "enabled", "scope_file": str(case.override),
            "profile": {"config_home": str(case.config), "data_home": str(case.data)},
            "baseline": [{"path": str(case.override), "before": snapshot(original),
                          "after": snapshot(installed), "keys": ["Default Applications"]}],
            "pending": [],
        }), encoding="utf-8")
        journal.chmod(0o600)
        return original, installed, journal

    def test_legacy_auto_override_relinquishes_old_fallback_for_new_generic_choice(self):
        case = self.case
        self.legacy_session(case)
        case.assert_default(JWM)
        case.command(["gio", "mime", MIME, LATER])
        generic = case.generic.read_bytes()
        case.assert_default(JWM)
        case.control("enable-jwm-session")
        # Restoring the legacy PREVIOUS scope key would still mask LATER.
        case.assert_default(LATER)
        self.assertEqual(_fixture.values(case.override, "Default Applications"), [])
        self.assertEqual(_fixture.values(case.override, "Default Applications", "text/plain"), [LATER])
        self.assertTrue(case.override.read_bytes().startswith(b"# original user settings\r\n"))
        self.assertEqual(stat.S_IMODE(case.override.stat().st_mode), 0o640)
        self.assertEqual(case.generic.read_bytes(), generic)
        self.assert_suspended(case)
        case.control("disable")
        case.control("enable-jwm-session")
        case.assert_default(LATER)

    def test_legacy_scope_external_choice_is_never_replaced_by_old_backup(self):
        case = self.case
        self.legacy_session(case)
        _fixture.put_value(case.override, "Default Applications", LATER + ";" + JWM + ";")
        edited = case.override.read_bytes()
        case.control("enable-jwm-session")
        case.assert_default(LATER)
        self.assertEqual(case.override.read_bytes(), edited)
        self.assert_suspended(case)
        case.control("enable-jwm-session")
        self.assertEqual(case.override.read_bytes(), edited)

    def test_damaged_observations_are_retained_without_any_preference_writes(self):
        case = self.case
        case.control("enable-jwm-session")
        journal = case.state / "jwm-files/jwm-session-default-v1/state.json"
        original = json.loads(journal.read_bytes())
        variants = {
            "wrong-container": {},
            "wrong-profile-path": [{"path": str(case.root / "outside/mimeapps.list"),
                                    "default": [LATER], "removed": False}],
            "wrong-default-type": [{"path": str(case.generic), "default": LATER, "removed": False}],
            "wrong-removal-type": [{"path": str(case.generic), "default": None, "removed": "false"}],
            "duplicate-path": [{"path": str(case.generic), "default": None, "removed": False}] * 2,
        }
        for variant, observations in variants.items():
            with self.subTest(variant=variant):
                state = {**original, "observed_choices": observations}
                journal.write_text(json.dumps(state), encoding="utf-8")
                before = case.profile_snapshot()
                for action in ("status", "enable-jwm-session", "disable", "recover"):
                    result = case.control(action, check=False)
                    self.assertNotEqual(result.returncode, 0, (variant, action, result.stdout))
                    self.assertEqual(json.loads(result.stdout)["state"], "error")
                    self.assertEqual(case.profile_snapshot(), before)

    def test_damaged_policy_is_retained_and_cannot_rearm_startup(self):
        case = self.case
        case.control("disable")
        policy = case.state / "jwm-files/session-policy-v1.json"
        original = json.loads(policy.read_bytes())
        variants = {
            "unknown-version": {**original, "version": 999},
            "not-disabled": {**original, "disabled": False},
            "invalid-pending": {**original, "pending_action": "enable"},
            "invalid-target": {**original, "target": "all-users"},
            "invalid-generation": {**original, "generation": ""},
            "invalid-drop": {**original, "drop_session_override": "false"},
            "wrong-profile": {**original, "profile": {
                "config_home": str(case.root / "other-config"), "data_home": str(case.data)}},
        }
        for variant, data in variants.items():
            with self.subTest(variant=variant):
                policy.write_text(json.dumps(data), encoding="utf-8")
                before = case.profile_snapshot()
                for action in ("status", "enable-jwm-session", "enable", "recover"):
                    result = case.control(action, check=False)
                    self.assertNotEqual(result.returncode, 0, (variant, action, result.stdout))
                    self.assertEqual(json.loads(result.stdout)["state"], "error")
                    self.assertEqual(case.profile_snapshot(), before)

    def test_policy_from_other_xdg_profile_cannot_be_applied(self):
        case = self.case
        case.control("disable")
        for variable in ("XDG_CONFIG_HOME", "XDG_DATA_HOME"):
            with self.subTest(variable=variable):
                destination = case.root / ("other-" + variable.lower())
                destination.mkdir(mode=0o700)
                env = dict(case.env, **{variable: str(destination)})
                before = case.profile_snapshot()
                result = case.control("enable-jwm-session", env, check=False)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("different XDG", json.loads(result.stdout)["error"])
                self.assertEqual(case.profile_snapshot(), before)

    def interrupted_legacy_operation(self, case, operation, stage):
        # Simulate the old two-independent-journals protocol without the new
        # group coordinator. All writes remain inside this disposable profile.
        loader = (
            "import importlib.machinery, importlib.util, os, sys\n"
            "loader = importlib.machinery.SourceFileLoader('legacy_pending_probe', sys.argv[1])\n"
            "spec = importlib.util.spec_from_loader(loader.name, loader)\n"
            "module = importlib.util.module_from_spec(spec)\n"
            "loader.exec_module(module)\n"
            "def interrupt(stage):\n"
            "    if stage == sys.argv[3]: os._exit(73)\n"
            "module.checkpoint = interrupt\n"
            "settings = module.profile()\n"
            "if sys.argv[2] == 'enable': module.enable(settings, None)\n"
            "else: module.begin_release(settings, module.load_state(settings), 'disable')\n"
        )
        result = case.command([sys.executable, "-c", loader, str(_fixture.HELPER), operation, stage], check=False)
        self.assertEqual(result.returncode, 73, result.stdout + result.stderr)

    def test_both_legacy_enable_journals_pending_recover_in_dependency_order(self):
        case = self.case
        generic = case.generic.read_bytes()
        case.interrupted_control("enable-jwm-session", "file:enable:0")
        self.interrupted_legacy_operation(case, "enable", "file:enable:2")
        status = json.loads(case.control("status").stdout)
        self.assertEqual(status["state"], "interrupted")
        self.assertEqual(status["managed_by"], "both")
        case.control("recover", expected_transaction=status["transaction"])
        case.assert_default(PREVIOUS)
        self.assertEqual(case.generic.read_bytes(), generic)
        self.assertFalse(case.override.exists())
        self.assertFalse((case.data / "dbus-1/services/org.freedesktop.FileManager1.service").exists())
        case.control("enable-jwm-session")
        case.assert_default(PREVIOUS)
        self.assert_suspended(case)

    def test_legacy_manual_disable_migrates_to_persistent_group_release(self):
        case = self.case
        case.control("enable-jwm-session")
        case.control("enable")
        self.interrupted_legacy_operation(case, "disable", "journal:disable")
        self.assertFalse((case.state / "jwm-files/session-policy-v1.json").exists())
        case.command(["gio", "mime", MIME, LATER])
        status = json.loads(case.control("status").stdout)
        case.control("recover", expected_transaction=status["transaction"])
        case.assert_default(LATER)
        self.assertFalse(case.override.exists())
        self.assertFalse((case.data / "dbus-1/services/org.freedesktop.FileManager1.service").exists())
        self.assert_suspended(case)
        case.control("enable-jwm-session")
        case.assert_default(LATER)

    def test_legacy_pending_auto_enable_recovery_reveals_later_generic_choice(self):
        for action in ("recover", "enable-jwm-session"):
            with self.subTest(action=action):
                case = self.new_profile()
                _, _, journal = self.legacy_session(case)
                interrupted = json.loads(journal.read_bytes())
                interrupted["phase"] = "enable"
                interrupted["pending"] = interrupted["baseline"]
                journal.write_text(json.dumps(interrupted), encoding="utf-8")
                case.command(["gio", "mime", MIME, LATER])
                generic = case.generic.read_bytes()
                case.control(action)
                case.assert_default(LATER)
                self.assertEqual(case.generic.read_bytes(), generic)
                self.assertEqual(_fixture.values(case.override, "Default Applications"), [])
                self.assert_suspended(case)
                case.control("enable-jwm-session")
                case.assert_default(LATER)

    def test_legacy_pending_auto_disable_recovery_reveals_later_generic_choice(self):
        for stage in ("journal:disable", "file:disable:0"):
            for action in ("recover", "enable-jwm-session"):
                with self.subTest(stage=stage, action=action):
                    case = self.new_profile()
                    self.legacy_session(case)
                    case.interrupted_control("disable", stage)
                    case.command(["gio", "mime", MIME, LATER])
                    generic = case.generic.read_bytes()
                    case.control(action)
                    case.assert_default(LATER)
                    self.assertEqual(case.generic.read_bytes(), generic)
                    self.assertEqual(_fixture.values(case.override, "Default Applications"), [])
                    self.assert_suspended(case)
                    case.control("enable-jwm-session")
                    case.assert_default(LATER)

    def late_gio_during_legacy_release(self, case, stop=""):
        self.legacy_session(case)
        receipt = case.root / "later-generic-choice.bin"
        loader = (
            "import importlib.machinery, importlib.util, os, subprocess, sys\n"
            "from pathlib import Path\n"
            "loader = importlib.machinery.SourceFileLoader('late_choice_probe', sys.argv[1])\n"
            "spec = importlib.util.spec_from_loader(loader.name, loader)\n"
            "module = importlib.util.module_from_spec(spec)\n"
            "loader.exec_module(module)\n"
            "def choose(stage):\n"
            "    if stage == 'file:disable:0':\n"
            "        subprocess.run(['gio', 'mime', 'inode/directory', sys.argv[2]], "
            "check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)\n"
            "        generic = Path(os.environ['XDG_CONFIG_HOME']) / 'mimeapps.list'\n"
            "        Path(sys.argv[3]).write_bytes(generic.read_bytes())\n"
            "    if stage == sys.argv[4]: os._exit(73)\n"
            "module.checkpoint = choose\n"
            "sys.exit(module.main(['disable', '--json']))\n"
        )
        result = case.command([sys.executable, "-c", loader, str(_fixture.HELPER),
                               LATER, str(receipt), stop], check=False)
        self.assertEqual(result.returncode, 73 if stop else 0, result.stdout + result.stderr)
        return receipt.read_bytes()

    def assert_late_release_choice(self, case, generic):
        case.assert_default(LATER)
        self.assertEqual(case.generic.read_bytes(), generic)
        self.assertEqual(_fixture.values(case.override, "Default Applications"), [])
        self.assertEqual(_fixture.values(case.override, "Default Applications", "text/plain"), [LATER])
        self.assertTrue(case.override.read_bytes().startswith(b"# original user settings\r\n"))
        self.assertEqual(stat.S_IMODE(case.override.stat().st_mode), 0o640)
        self.assertFalse((case.state / "jwm-files/jwm-session-default-v1/state.json").exists())
        self.assert_suspended(case)
        case.control("enable-jwm-session")
        case.assert_default(LATER)
        self.assertEqual(case.generic.read_bytes(), generic)

    def test_late_generic_choice_during_release_is_reconciled_before_commit(self):
        case = self.case
        generic = self.late_gio_during_legacy_release(case)
        self.assert_late_release_choice(case, generic)

    def test_late_generic_choice_reconciliation_can_resume_after_interruption(self):
        for recovery in ("recover", "enable-jwm-session"):
            with self.subTest(recovery=recovery):
                case = self.new_profile()
                generic = self.late_gio_during_legacy_release(case, "reconcile:disable:0")
                report = json.loads(case.control("status").stdout)
                self.assertEqual(report["state"], "interrupted")
                self.assertEqual(report["session_policy"], "disabled")
                case.control(recovery)
                self.assert_late_release_choice(case, generic)

    def test_policy_only_review_token_cannot_recover_a_later_disable_cycle(self):
        case = self.case
        case.interrupted_control("disable", "policy:disable")
        first = json.loads(case.control("status").stdout)["transaction"]
        case.control("recover", expected_transaction=first)
        case.interrupted_control("disable", "policy:disable")
        second = json.loads(case.control("status").stdout)["transaction"]
        self.assertNotEqual(first, second)
        before = case.profile_snapshot()
        stale = case.control("recover", expected_transaction=first, check=False)
        self.assertNotEqual(stale.returncode, 0)
        self.assertEqual(case.profile_snapshot(), before)
        case.control("recover", expected_transaction=second)
        self.assert_suspended(case)


if __name__ == "__main__":
    unittest.main(verbosity=2)
