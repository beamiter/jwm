#!/usr/bin/env python3
"""Offline negative controls for the native SFTP document acceptance oracle.

These tests exercise the evidence checker against real local files. They do
not claim a GTK, GIO default-application or SFTP end-to-end observation.
"""

import copy
import errno
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch


SCRIPT = Path(__file__).with_name("sftp-native-open.py")
SPEC = importlib.util.spec_from_file_location("sftp_native_open", SCRIPT)
native = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = native
SPEC.loader.exec_module(native)


class ReceiptTests(unittest.TestCase):
    NAME = "JWM 文档 % cafe\u0301.txt"
    # The differing tail is beyond the 128 KiB text-preview limit.
    PAYLOAD = (b"same visible prefix\n" * 8192) + b"complete document tail\n"
    REJECTION = (AssertionError, ValueError, KeyError, TypeError, OSError)

    def setUp(self):
        self.fixture = tempfile.TemporaryDirectory(prefix="jwm-sftp-oracle-")
        self.addCleanup(self.fixture.cleanup)
        self.root = Path(self.fixture.name)
        self.runtime = self.root / "run"
        self.runtime.mkdir(mode=0o700)
        self.slot = self.runtime / "jwm-files-remote-open-000"
        self.slot.mkdir(mode=0o700)
        self.document = self.slot / self.NAME
        self.document.write_bytes(self.PAYLOAD)
        self.document.chmod(0o400)
        self.receipt = native.read_document(self.document)

    def validate(self, receipt=None, runtime=None):
        return native.validate_receipt(
            self.receipt if receipt is None else receipt,
            self.runtime if runtime is None else runtime,
            self.NAME,
            self.PAYLOAD,
        )

    def test_complete_unicode_document_is_accepted(self):
        self.assertGreater(len(self.PAYLOAD), 128 * 1024)
        self.assertEqual(self.receipt["bytes"], len(self.PAYLOAD))
        self.assertEqual(self.receipt["sha256"], hashlib.sha256(self.PAYLOAD).hexdigest())
        self.assertEqual(self.receipt["name"], self.NAME)
        self.assertEqual(self.receipt["mode"], 0o400)
        self.validate()

    def test_forged_fields_are_rejected(self):
        mutations = {
            "name": "JWM 文档 % café.txt",  # Different native Unicode spelling.
            "bytes": len(self.PAYLOAD) - 1,
            "sha256": hashlib.sha256(self.PAYLOAD[:128 * 1024]).hexdigest(),
            "uid": os.getuid() + 1,
            "nlink": 2,
            "regular": False,
            "symlink": True,
            "parent_uid": os.getuid() + 1,
            "parent_mode": 0o755,
        }
        for key, value in mutations.items():
            with self.subTest(field=key):
                receipt = copy.deepcopy(self.receipt)
                receipt[key] = value
                with self.assertRaises(self.REJECTION):
                    self.validate(receipt)

    def test_mode_requires_exact_owner_read_only(self):
        for mode in (0, 0o444, 0o600, 0o640, 0o500, 0o4400):
            with self.subTest(mode=oct(mode)):
                receipt = copy.deepcopy(self.receipt)
                receipt["mode"] = mode
                with self.assertRaises(self.REJECTION):
                    self.validate(receipt)

    def test_changed_same_size_tail_is_rejected(self):
        changed = self.PAYLOAD[:-1] + b"!"
        self.assertEqual(len(changed), len(self.PAYLOAD))
        self.assertEqual(changed[:128 * 1024], self.PAYLOAD[:128 * 1024])
        self.document.chmod(0o600)
        self.document.write_bytes(changed)
        self.document.chmod(0o400)
        with self.assertRaises(self.REJECTION):
            self.validate()

    def test_current_permissions_are_rechecked(self):
        self.document.chmod(0o444)
        with self.assertRaises(self.REJECTION):
            self.validate()

    def test_parent_permissions_are_rechecked(self):
        self.slot.chmod(0o755)
        with self.assertRaises(self.REJECTION):
            self.validate()

    def test_hardlink_is_rejected(self):
        os.link(self.document, self.root / "second-link")
        receipt = native.read_document(self.document)
        self.assertEqual(receipt["nlink"], 2)
        with self.assertRaises(self.REJECTION):
            self.validate(receipt)

    def test_symlink_leaf_is_rejected(self):
        replacement = self.root / "outside-document"
        self.document.rename(replacement)
        self.document.symlink_to(replacement)
        with self.assertRaises(self.REJECTION):
            receipt = native.read_document(self.document)
            self.validate(receipt)

    def test_snapshot_cannot_escape_runtime_via_parent_symlink(self):
        moved = self.root / "moved-slot"
        self.slot.rename(moved)
        self.slot.symlink_to(moved, target_is_directory=True)
        with self.assertRaises(self.REJECTION):
            receipt = native.read_document(self.document)
            self.validate(receipt)

    def test_unrelated_runtime_is_rejected(self):
        unrelated = self.root / "unrelated"
        unrelated.mkdir(mode=0o700)
        with self.assertRaises(self.REJECTION):
            self.validate(runtime=unrelated)

    def test_non_snapshot_directory_is_rejected(self):
        other_slot = self.runtime / "unrelated-application"
        self.slot.rename(other_slot)
        receipt = native.read_document(other_slot / self.NAME)
        with self.assertRaises(self.REJECTION):
            self.validate(receipt)

    def test_relative_receipt_path_is_rejected(self):
        receipt = copy.deepcopy(self.receipt)
        receipt["path"] = str(self.document.relative_to(self.runtime))
        with self.assertRaises(self.REJECTION):
            self.validate(receipt)

    def test_each_default_handler_invocation_has_a_distinct_receipt(self):
        directory = self.root / "receipts"
        directory.mkdir(mode=0o700)
        native.write_receipt(directory, self.document)
        native.write_receipt(directory, self.document)
        events = native.receipts(self.root)
        invocations = native.launches(self.root)
        self.assertEqual(len(events), 2, "a later launch must never overwrite an earlier receipt")
        self.assertEqual(len(invocations), 2)
        self.assertEqual(len(list(directory.glob("receipt-*.json"))), 2)
        self.assertEqual({entry["event_id"] for entry in events},
                         {entry["event_id"] for entry in invocations})
        for event in events:
            self.validate(event)

    def test_failed_handler_read_still_records_the_application_launch(self):
        directory = self.root / "receipts"
        directory.mkdir(mode=0o700)
        missing = self.slot / "already-cancelled-and-removed.txt"
        with self.assertRaises(FileNotFoundError):
            native.write_receipt(directory, missing)
        launches = list(directory.glob("launch-*.json"))
        self.assertEqual(len(launches), 1,
                         "a failed handler read must not masquerade as no default-app launch")
        self.assertEqual(json.loads(launches[0].read_text(encoding="utf-8"))["path"], str(missing))
        self.assertEqual(native.receipts(self.root), [])
        with self.assertRaises(AssertionError):
            native.quiet_no_handoff(self.root, seconds=0.01)

    def test_real_anonymous_stage_is_observed_and_released(self):
        try:
            fd = os.open(self.slot, os.O_RDWR | os.O_TMPFILE, 0o600)
        except OSError as error:
            if error.errno in (errno.EOPNOTSUPP, errno.EISDIR, errno.EINVAL):
                self.skipTest("this local filesystem does not support O_TMPFILE")
            raise
        try:
            os.write(fd, b"incomplete real transfer")
            found = [entry for entry in native.snapshot_fds(os.getpid(), self.runtime)
                     if entry["fd"] == fd]
            self.assertEqual(len(found), 1)
            self.assertEqual(found[0]["bytes"], len(b"incomplete real transfer"))
            self.assertTrue(found[0]["regular"])
            self.assertEqual(found[0]["nlink"], 0)
        finally:
            os.close(fd)
        self.assertFalse(any(entry["fd"] == fd
                             for entry in native.snapshot_fds(os.getpid(), self.runtime)))

    def test_staging_observer_ignores_unrelated_open_files(self):
        unrelated = self.root / "not-a-snapshot"
        unrelated.write_bytes(b"unrelated bytes")
        with unrelated.open("rb") as source:
            self.assertFalse(any(entry["fd"] == source.fileno()
                                 for entry in native.snapshot_fds(os.getpid(), self.runtime)))


class ProcessOwnershipTests(unittest.TestCase):
    def test_process_table_skips_procfs_exit_between_readdir_and_read(self):
        def gone():
            raise ProcessLookupError(errno.ESRCH, "process exited between readdir and stat read")

        stat_fields = "R 33 " + " ".join(["0"] * 17) + " 123"
        entries = [
            SimpleNamespace(parent=SimpleNamespace(name="41"), read_text=gone),
            SimpleNamespace(parent=SimpleNamespace(name="42"), read_text=lambda: f"42 (live helper) {stat_fields}"),
        ]
        with patch.object(native.Path, "glob", return_value=entries):
            self.assertEqual(native.process_table(), {42: (33, "R", 123)})

    def child(self):
        proc = subprocess.Popen(["/usr/bin/python3", "-c", "import signal; signal.pause()"],
                                start_new_session=True)

        def cleanup():
            if proc.poll() is None:
                proc.kill()
            proc.wait(timeout=3)

        self.addCleanup(cleanup)
        return proc

    def test_cleanup_terminates_owned_child_and_preserves_unrelated_sentinel(self):
        owned, unrelated = self.child(), self.child()
        identities = {}
        native.observe_children(owned.pid, identities)
        self.assertIn(owned.pid, identities)
        self.assertNotIn(unrelated.pid, identities)
        native.stop_owned_processes(owned, identities)
        self.assertIsNotNone(owned.returncode)
        self.assertIsNone(unrelated.poll(), "fixture cleanup must not signal an unrelated process")

    def test_stale_process_identity_does_not_signal_live_pid(self):
        unrelated = self.child()
        current_start = native.process_table()[unrelated.pid][2]
        stale_identity = {unrelated.pid: current_start + 1}
        native.stop_owned_processes(None, stale_identity)
        self.assertIsNone(unrelated.poll(), "a reused PID must not inherit an old cleanup identity")

    def test_reused_parent_pid_does_not_adopt_unrelated_children(self):
        identities = {100: 20}
        reused_tree = {100: (1, "S", 30), 101: (100, "S", 31)}
        with patch.object(native, "process_table", return_value=reused_tree):
            native.observe_children(100, identities)
        self.assertEqual(identities, {100: 20},
                         "old root identity and its cleanup boundary must remain unchanged")


class NativeFixtureContractTests(unittest.TestCase):
    def test_display_oracle_distinguishes_unicode_row_from_literal_escape_decoy(self):
        self.assertNotEqual(native.NAME, native.DISPLAY_NAME)
        self.assertEqual(native.LITERAL_ESCAPE_NAME, native.DISPLAY_NAME)
        self.assertNotEqual(native.DISPLAY_NAME, native.LITERAL_ESCAPE_DISPLAY)
        self.assertIn(native.LITERAL_ESCAPE_NAME, native.DECOYS)
        self.assertNotEqual(native.DECOYS[native.LITERAL_ESCAPE_NAME], native.SMALL)

        class Label:
            def __init__(self, name, focused=False):
                self.name, self.focused = name, focused

            def get_name(self):
                return self.name

            def get_role(self):
                return "label"

            def get_state_set(self):
                return SimpleNamespace(contains=lambda state: state == "showing" or
                                       (state == "focused" and self.focused))

            def get_parent(self):
                return None

        atspi = SimpleNamespace(Role=SimpleNamespace(LABEL="label", LIST="list", FRAME="frame"),
                                StateType=SimpleNamespace(SHOWING="showing", FOCUSED="focused"))
        decoy = Label(native.LITERAL_ESCAPE_DISPLAY, focused=True)
        unescaped = Label(native.NAME)
        target = Label(native.DISPLAY_NAME)
        nodes = [decoy, unescaped, target]
        with patch.object(native.shared, "application", return_value=object()), \
                patch.object(native.shared, "descendants", side_effect=lambda _: iter(nodes)):
            self.assertIs(native.shared.document_row(atspi, 123), target)
            self.assertFalse(native.shared.exact_focused(atspi, 123),
                             "focus on the literal-backslash decoy cannot select the Unicode file")
            target.focused = True
            self.assertTrue(native.shared.exact_focused(atspi, 123))
            nodes.remove(target)
            self.assertIsNone(native.shared.document_row(atspi, 123))

    def test_control_socket_budget_accepts_107_bytes_and_rejects_108(self):
        self.assertEqual(native.control_socket_budget(Path("/tmp/" + "x" * 29)), 107)
        with self.assertRaises(AssertionError):
            native.control_socket_budget(Path("/tmp/" + "x" * 30))

    def test_control_socket_budget_counts_native_bytes_instead_of_characters(self):
        root = Path("/tmp/" + "é" * 14 + "x")
        self.assertEqual(native.control_socket_budget(root), 107)
        with self.assertRaises(AssertionError):
            native.control_socket_budget(Path(str(root) + "é"))


class WaylandEvidenceTests(unittest.TestCase):
    @staticmethod
    def trace(presses, *, close=True):
        lines = [f"[123.000] wl_keyboard@42.key(7, 100, {code}, 1)" for code in presses]
        if close:
            lines.append("[123.010] xdg_toplevel@12.close()")
        return "\n".join(lines)

    def test_key_batches_require_fixed_wtype_order_and_control_modifier(self):
        self.assertTrue(native.wayland_key_delivered(self.trace((1, 2, 3)), ("Escape", "Home")))
        self.assertTrue(native.wayland_key_delivered(self.trace((2,)), ("Return",)))
        self.assertFalse(native.wayland_key_delivered(self.trace((3, 2)), ("Escape", "Home")))
        self.assertFalse(native.wayland_key_delivered(self.trace((1, 2, 2)), ("Return",)))
        self.assertFalse(native.wayland_key_delivered(self.trace((2,)), ("ctrl+f",)))
        modified = "[123.000] wl_keyboard@42.modifiers(7, 4, 0, 0, 0)\n" + self.trace((2,))
        self.assertTrue(native.wayland_key_delivered(modified, ("ctrl+f",)))
        released = self.trace((2,)).replace(", 2, 1)", ", 2, 0)")
        self.assertFalse(native.wayland_key_delivered(released, ("space",)))

    def test_requires_each_case_keys_and_one_native_close(self):
        open_keys = [["ctrl+f"], ["Escape", "Home"], ["Return"]]
        cancel_keys = open_keys + [["Tab"], ["space"]] + open_keys
        for case, batches in (("open", open_keys), ("disconnect", open_keys), ("cancel", cancel_keys)):
            self.assertTrue(native.verify_wayland_input(self.trace(()), case, batches)["xdg_toplevel_close"])
            with self.assertRaises(AssertionError):
                native.verify_wayland_input(self.trace((), close=False), case, batches)
            with self.assertRaises(AssertionError):
                native.verify_wayland_input(self.trace(()), case, batches + [["Return"]])
        with self.assertRaises(AssertionError):
            native.verify_wayland_input(self.trace(()), "cancel", [b for b in cancel_keys if b != ["space"]])

    def test_reconnect_requires_f5_two_returns_and_distinct_replacement_bytes(self):
        self.assertNotEqual(len(native.RECONNECTED), len(native.LARGE))
        self.assertNotEqual(hashlib.sha256(native.RECONNECTED).digest(), hashlib.sha256(native.LARGE).digest())
        keys = [["ctrl+f"], ["Escape", "Home"], ["Return"], ["F5"],
                ["ctrl+f"], ["Escape", "Home"], ["Return"]]
        self.assertTrue(native.verify_wayland_input(self.trace(()), "reconnect", keys)["xdg_toplevel_close"])
        for drop in ("F5", "Return"):
            bad_keys = keys.copy()
            bad_keys.remove([drop])
            with self.assertRaises(AssertionError):
                native.verify_wayland_input(self.trace(()), "reconnect", bad_keys)

    def test_window_selection_ignores_xwayland_and_other_pids(self):
        exact = {"pid": 42, "app_id": "org.jwm.Files", "name": "JWM Files · real", "id": 2}
        foreign = {**exact, "pid": 41, "id": 3}
        wrong_app = {**exact, "app_id": None, "id": 4}
        tree = {"nodes": [wrong_app], "floating_nodes": [foreign, exact]}
        self.assertIs(native.sway_files_window(tree, 42), exact)
        self.assertIsNone(native.sway_files_window(tree, 43))
        tree["nodes"].append({**exact, "id": 5})
        with self.assertRaises(AssertionError):
            native.sway_files_window(tree, 42)


class CancelFocusTests(unittest.TestCase):
    class Button:
        def __init__(self, name="取消打开", role="button", showing=True, focused=False):
            self.name, self.role = name, role
            self.showing, self.focused = showing, focused

        def get_name(self):
            return self.name

        def get_role(self):
            return self.role

        def get_state_set(self):
            states = {"showing": self.showing, "focused": self.focused}
            return SimpleNamespace(contains=lambda state: states.get(state, False))

    def setUp(self):
        self.now = 0.0
        self.keys = []
        self.atspi = SimpleNamespace(Role=SimpleNamespace(PUSH_BUTTON="button"),
                                     StateType=SimpleNamespace(SHOWING="showing", FOCUSED="focused"))

    def sleep(self, seconds):
        self.now += seconds

    def focus(self, nodes, **kwargs):
        options = dict(press_key=self.keys.append, sleep=self.sleep, clock=lambda: self.now)
        options.update(kwargs)
        with patch.object(native.shared, "application", return_value=object()), \
                patch.object(native.shared, "descendants", side_effect=lambda _: iter(nodes)):
            return native.focus_cancel_button(self.atspi, 123, **options)

    def test_native_tab_ignores_wrong_and_hidden_controls_until_exact_button_focused(self):
        target = self.Button()
        nodes = [self.Button(name="取消", focused=True),
                 self.Button(role="label", focused=True),
                 self.Button(showing=False, focused=True), target]

        def keypress(key):
            self.keys.append(key)
            target.focused = len(self.keys) == 3

        evidence = self.focus(nodes, press_key=keypress, max_tabs=3)
        self.assertEqual(self.keys, ["Tab"] * 3)
        self.assertEqual(evidence["tab_keys"], 3)
        self.assertTrue(target.focused)

    def test_native_tab_stops_at_key_budget_without_activating_any_control(self):
        with self.assertRaises(AssertionError):
            self.focus([self.Button()], max_tabs=3)
        self.assertEqual(self.keys, ["Tab"] * 3)

    def test_missing_exact_button_stops_at_deadline_without_sending_keys(self):
        with self.assertRaises(AssertionError):
            self.focus([self.Button(name="取消", focused=True)], seconds=0.1)
        self.assertEqual(self.keys, [])
        self.assertGreaterEqual(self.now, 0.1)

    def test_only_transient_accessibility_errors_are_retried(self):
        class TransientAccessibilityError(Exception):
            pass

        with self.subTest("transient accessibility lookup is retried"):
            with patch.object(native, "cancel_button",
                              side_effect=[TransientAccessibilityError("stale"), self.Button(focused=True)]):
                evidence = self.focus([], transient_errors=(TransientAccessibilityError,))
            self.assertEqual(evidence["tab_keys"], 0)

        with self.subTest("programming errors propagate"):
            with patch.object(native, "cancel_button", side_effect=ValueError("bad observer")):
                with self.assertRaises(ValueError):
                    self.focus([], transient_errors=(TransientAccessibilityError,))

        with self.subTest("keyboard errors propagate even if their type matches"):
            def broken_keypress(key):
                raise TransientAccessibilityError("input failure")

            with self.assertRaises(TransientAccessibilityError):
                self.focus([self.Button()], press_key=broken_keypress,
                           transient_errors=(TransientAccessibilityError,))


if __name__ == "__main__":
    unittest.main()
