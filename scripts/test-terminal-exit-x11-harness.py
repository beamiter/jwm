#!/usr/bin/env python3
"""Offline contracts for the owned terminal-exit fixture; launches no X server."""
import contextlib
import hashlib
import importlib.util
import io
import os
from pathlib import Path
import signal
import subprocess
import unittest
from unittest.mock import Mock, call, patch
from PIL import Image

SPEC = importlib.util.spec_from_file_location("exit_fixture", Path(__file__).with_name("test-terminal-exit-x11.py"))
FIXTURE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(FIXTURE)


class ExitHarnessTests(unittest.TestCase):
    def test_cleanup_visits_every_group_and_handle_after_a_second_timeout(self):
        children = FIXTURE.FIXTURE.Children()
        server, blocked = Mock(pid=101), Mock(pid=102)
        server.poll.return_value = blocked.poll.return_value = None
        blocked.wait.side_effect = subprocess.TimeoutExpired("private child", 2)
        children.children.extend((server, blocked))
        output, guard = Mock(), Mock()
        output.close.side_effect = OSError("log flush failed")
        children.logs.append(output)
        children.guards.append(guard)
        with patch.object(os, "killpg") as kill:
            with self.assertRaisesRegex(RuntimeError, "pid 102.*log flush failed"):
                children.close()
        self.assertEqual(kill.call_args_list, [call(102, signal.SIGTERM),
                                                call(102, signal.SIGKILL),
                                                call(101, signal.SIGTERM)])
        server.wait.assert_called_once_with(timeout=2)
        guard.close.assert_called_once_with()

    def test_cleanup_reaps_a_concurrent_exit_and_preserves_the_primary_error(self):
        children = FIXTURE.FIXTURE.Children()
        child = Mock(pid=103)
        child.poll.return_value = None
        children.children.append(child)
        guard = Mock()
        guard.close.side_effect = OSError("guard close failed")
        children.guards.append(guard)
        with patch.object(os, "killpg", side_effect=ProcessLookupError), \
                contextlib.redirect_stderr(io.StringIO()) as warnings, \
                self.assertRaisesRegex(AssertionError, "original failure"):
            try:
                raise AssertionError("original failure")
            finally:
                children.close()
        child.wait.assert_called_once_with(timeout=2)
        self.assertIn("guard close failed", warnings.getvalue())

    def test_binary_digest_covers_every_chunk_and_tail(self):
        for content in (b"", b"jwm" * (1 << 17) + b"!"):
            with self.subTest(size=len(content)):
                self.assertEqual(FIXTURE.binary_digest(io.BytesIO(content)),
                                 hashlib.sha256(content).hexdigest())

    def test_isolated_display_accepts_a_restricted_environment(self):
        with patch.dict(os.environ, {"PATH": "/parent", "DISPLAY": ":1"}, clear=True):
            overrides = {"JWM_DESKTOP_CLOCK": "0", "JWM_X11_GESTURE_FALLBACK": "0",
                         "JWM_LOG_DIR": ""}
            self.assertEqual(FIXTURE.FIXTURE.isolated_environment({}), overrides)
            self.assertEqual(
                FIXTURE.FIXTURE.isolated_environment({"PATH": "/child", "DISPLAY": ":2"}),
                dict(overrides, PATH="/child"),
            )

    def test_isolated_display_does_not_inherit_the_login_desktop(self):
        inherited = {
            "XDG_CURRENT_DESKTOP": "jwm:GNOME", "DISPLAY": ":1", "WAYLAND_SOCKET": "5",
            "DBUS_SESSION_BUS_ADDRESS": "unix:path=/wrong", "NOTIFY_SOCKET": "/parent",
            "XDG_RUNTIME_DIR": "/run/parent", "JWM_COMPOSITOR_API": "external",
            "JWM_DESKTOP_CLOCK": "1", "JWM_X11_GESTURE_FALLBACK": "1",
            "JWM_LOG_DIR": "/parent/logs",
            "WINIT_UNIX_BACKEND": "wayland", "XDG_PICTURES_DIR": "/parent",
            "LP_NUM_THREADS": "3", "LIBGL_ALWAYS_SOFTWARE": "1", "PATH": "/bin",
        }
        with patch.dict(os.environ, inherited, clear=True):
            self.assertEqual(FIXTURE.FIXTURE.isolated_environment(), {
                "JWM_DESKTOP_CLOCK": "0", "JWM_X11_GESTURE_FALLBACK": "0",
                "JWM_LOG_DIR": "",
                "LP_NUM_THREADS": "3", "LIBGL_ALWAYS_SOFTWARE": "1", "PATH": "/bin",
            })

    def test_private_display_waits_for_the_whole_startup_line(self):
        for data, expected in ((b"123\n", "123"), (b"\n", None), (b"12", None),
                               (b"err\n", None), (b"3"*32 + b"\n", None)):
            with self.subTest(data=data):
                read, write = os.pipe()
                try:
                    os.write(write, data)
                    os.close(write)
                    # Reproduce Xvfb writing the number and newline separately.
                    read_one = os.read
                    with patch.object(os, "read", lambda fd, _: read_one(fd, 1)):
                        if expected is None:
                            with self.assertRaises(RuntimeError):
                                FIXTURE.FIXTURE.read_display_number(read, 1)
                        else:
                            self.assertEqual(FIXTURE.FIXTURE.read_display_number(read, 1), expected)
                finally:
                    os.close(read)

    def test_private_fixture_disables_implicit_and_explicit_shell(self):
        for text in ("", "[desktop_shell]\nenabled = true\n", "[behavior]\ncompositor = true\n"):
            disabled = FIXTURE.FIXTURE.disable_desktop_shell(text)
            self.assertFalse(FIXTURE.tomllib.loads(disabled)["desktop_shell"]["enabled"])
            self.assertEqual(FIXTURE.FIXTURE.disable_desktop_shell(disabled), disabled)

    def test_dri3_requires_a_render_node_and_an_isolated_display(self):
        desktop = FIXTURE.FIXTURE
        for path in (Path(__file__), Path("/dev/null")):
            with self.subTest(path=path), self.assertRaises(ValueError):
                desktop.checked_render_node(path)
        node = Path("/dev/dri/renderD128")
        with patch.object(desktop, "checked_render_node", return_value=node):
            for name in ("DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "XAUTHORITY"):
                with self.subTest(name=name), self.assertRaisesRegex(ValueError, "isolated environment"):
                    desktop.Children().xwayland({name: "inherited"}, Path("."), node)

    def test_rootful_xwayland_uses_supported_flags_and_checks_the_actual_output(self):
        desktop = FIXTURE.FIXTURE
        prefix = ["Xwayland", "-displayfd", "7"]
        tail = ["-noreset", "-nolisten", "tcp"]
        old = "-rootless  run rootless\n-other  use -geometry for rootful windows"
        modern = old + "\n-geometry WxH  set Xwayland window size when rootful"
        self.assertEqual(desktop.rootful_xwayland_argv(7, old), prefix + tail)
        self.assertEqual(desktop.rootful_xwayland_argv(7, modern),
                         prefix + ["-geometry", "1280x800"] + tail)
        details = "    DRI3\n  dimensions:    1280x800 pixels (339x212 millimeters)\n"
        desktop.check_private_xwayland(details)
        with self.assertRaisesRegex(RuntimeError, "1280x800"):
            desktop.check_private_xwayland(details.replace("1280x800", "1024x768"))
        with self.assertRaisesRegex(RuntimeError, "DRI3"):
            desktop.check_private_xwayland(details.replace("DRI3", "GLX"))

    def test_dri3_preflight_only_needs_the_selected_host(self):
        desktop = FIXTURE.FIXTURE
        node = Path("/dev/dri/renderD128")
        argv = ["desktop-ipc.py", "--preflight", "--jwm", __file__,
                "--backends", "wayland-x11", "--dri3-render-node", str(node)]
        with (patch.object(desktop.sys, "argv", argv),
              patch.object(desktop, "checked_render_node", return_value=node),
              patch.object(desktop.shutil, "which", side_effect=lambda name: name) as which,
              contextlib.redirect_stdout(io.StringIO())):
            self.assertEqual(desktop.main(), 0)
        self.assertEqual({call.args[0] for call in which.call_args_list},
                         {"dbus-run-session", "sway", "Xwayland", "xdpyinfo"})

    @staticmethod
    def ximage_metadata(**changes):
        metadata = {"width": 2, "height": 2, "xoffset": 0, "format": 2,
                    "byte_order": 0, "bitmap_unit": 32, "bitmap_bit_order": 0,
                    "bitmap_pad": 32, "depth": 24, "bytes_per_line": 8,
                    "bits_per_pixel": 32, "red_mask": 0xff0000,
                    "green_mask": 0xff00, "blue_mask": 0xff}
        return metadata | changes

    def test_ximage_little_endian_bgrx_and_big_endian_xrgb(self):
        expected = [(255, 0, 0), (0, 255, 0), (0, 0, 255), (255, 255, 255)]
        little = bytes([0, 0, 255, 77, 0, 255, 0, 77, 255, 0, 0, 77, 255, 255, 255, 77])
        big = bytes([77, 255, 0, 0, 77, 0, 255, 0, 77, 0, 0, 255, 77, 255, 255, 255])
        self.assertEqual(FIXTURE.decode_ximage(little, self.ximage_metadata()).tobytes(), bytes(channel for rgb in expected for channel in rgb))
        self.assertEqual(FIXTURE.decode_ximage(big, self.ximage_metadata(byte_order=1)).tobytes(), bytes(channel for rgb in expected for channel in rgb))

    def test_ximage_24bit_row_padding_and_alternate_masks(self):
        data = bytes([0, 0, 255, 0, 255, 0, 99, 99, 255, 0, 0, 255, 255, 255, 99, 99])
        image = FIXTURE.decode_ximage(data, self.ximage_metadata(bits_per_pixel=24))
        self.assertEqual(image.tobytes(), bytes([255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255]))
        image = FIXTURE.decode_ximage(bytes([255, 0, 0, 9, 0, 0, 255, 9]),
                                      self.ximage_metadata(height=1, red_mask=0xff, blue_mask=0xff0000))
        self.assertEqual(image.tobytes(), bytes([255, 0, 0, 0, 0, 255]))

    def test_ximage_rejects_unknown_formats_instead_of_guessing(self):
        for changes in ({"bits_per_pixel": 16}, {"byte_order": 2}, {"bitmap_bit_order": 3},
                        {"bytes_per_line": 7}, {"bytes_per_line": 100}, {"red_mask": 0xf800},
                        {"red_mask": 0xff}, {"xoffset": 1}, {"format": 1}, {"depth": 30},
                        {"bitmap_pad": 64}, {"width": 0}):
            with self.subTest(changes=changes), self.assertRaises(ValueError):
                FIXTURE.decode_ximage(bytes(16), self.ximage_metadata(**changes))
        with self.assertRaisesRegex(ValueError, "buffer length"):
            FIXTURE.decode_ximage(bytes(15), self.ximage_metadata())

    def test_producer_resolution_separates_native_xid_from_managed_id(self):
        producer = {"pid": 123, "xid": 8388644}
        windows = [{"id": 8388644, "pid": 999}, {"id": 4, "pid": 123}]
        self.assertEqual(FIXTURE.producer_row(windows, producer)["id"], 4)
        producer["id"] = 4
        self.assertEqual(FIXTURE.producer_row(windows, producer)["pid"], 123)
        self.assertIsNone(FIXTURE.producer_row([], producer))
        with self.assertRaisesRegex(AssertionError, "changed its managed"):
            FIXTURE.producer_row([{"id": 5, "pid": 123}], producer)
        with self.assertRaisesRegex(AssertionError, "multiple managed"):
            FIXTURE.producer_row([{"id": 4, "pid": 123}, {"id": 5, "pid": 123}], producer)

    def test_color_masks_distinguish_foreground_background_and_or(self):
        image = Image.new("RGB", (30, 10), (0, 0, 0))
        image.paste((224, 32, 32), (0, 0, 10, 10))
        image.paste((32, 64, 224), (10, 0, 20, 10))
        image.paste((32, 208, 64), (20, 0, 30, 10))
        for kind in ("term", "background", "or"):
            self.assertEqual(FIXTURE.color_pixels(image, kind), 100)
        self.assertEqual(FIXTURE.color_pixels(image, "term", (10, 0, 30, 10)), 0)

    def test_projection_tracks_cubic_exit_and_excludes_natural_roi_departure(self):
        terminal = {"x": 200, "y": 100, "w": 600, "h": 400, "border_w": 2}
        fullscreen = {"x": 0, "y": 0, "w": 1280, "h": 800}
        early = FIXTURE.overlap_during_capture(terminal, fullscreen, .01, .05)
        late = FIXTURE.overlap_during_capture(terminal, fullscreen, .45, .5)
        self.assertIsNotNone(early)
        self.assertIsNotNone(late)
        self.assertLess(late[3], early[3])
        self.assertIsNone(FIXTURE.overlap_during_capture(terminal, fullscreen, .9, 1.0))
        pip = {"x": 200, "y": 350, "w": 600, "h": 200}
        self.assertIsNotNone(FIXTURE.overlap_during_capture(terminal, pip, .01, .05))
        self.assertIsNone(FIXTURE.overlap_during_capture(terminal, pip, .45, .5))

    def test_measured_key_dispatch_interval_narrows_guaranteed_overlap(self):
        terminal = {"x": 200, "y": 100, "w": 600, "h": 400, "border_w": 2}
        background = {"x": 0, "y": 0, "w": 1280, "h": 800}
        instantaneous = FIXTURE.overlap_during_capture(terminal, background, .4, .45, 0)
        delayed = FIXTURE.overlap_during_capture(terminal, background, .4, .45, .2)
        self.assertGreaterEqual(delayed[1], instantaneous[1])
        self.assertEqual(delayed[3], instantaneous[3])
        # A very long key dispatch cannot fabricate late-frame coverage.
        self.assertIsNone(FIXTURE.overlap_during_capture(terminal, background, .8, .85, .7))

    def test_nonoverlapping_fixture_does_not_claim_sample(self):
        terminal = {"x": 20, "y": 50, "w": 300, "h": 400, "border_w": 2}
        background = {"x": 900, "y": 0, "w": 300, "h": 800}
        self.assertIsNone(FIXTURE.overlap_during_capture(terminal, background, 0, .1))

    def test_coverage_requires_early_middle_final_visible_and_completion(self):
        def samples(times):
            return [{"seconds": time, "checked": time < .75} for time in times]
        FIXTURE.assert_full_coverage(samples([.1, .4, .65, .8, 1.1]), .7, "full")
        for values in ([.1, .2, .3], [.1, .2, .3, 1.1], [.4, .5, .65, 1.1], [.1, .15, .65, 1.1]):
            with self.subTest(values=values), self.assertRaises(AssertionError):
                FIXTURE.assert_full_coverage(samples(values), .7, "incomplete")

    def test_overlap_horizon_adjusts_to_actual_pip_geometry(self):
        terminal = {"x": 200, "y": 100, "w": 600, "h": 400, "border_w": 2}
        full = {"x": 0, "y": 0, "w": 1280, "h": 800}
        pip = {"x": 200, "y": 350, "w": 600, "h": 200}
        self.assertLess(FIXTURE.overlap_horizon(terminal, pip), FIXTURE.overlap_horizon(terminal, full))

    def test_focus_journal_disabled_never_reads_clock(self):
        with patch.object(FIXTURE.time, "monotonic_ns", side_effect=AssertionError("clock read")) as clock:
            journal = FIXTURE.FocusJournal(False, clock=clock)
            journal.enter("above", "reveal")
            journal.record("submit")
            self.assertEqual(journal.snapshot()["records"], [])
            clock.assert_not_called()

    def test_focus_journal_retains_bounded_tail_and_reports_overwrite(self):
        ticks = iter([101, 102, 103, 104])
        journal = FIXTURE.FocusJournal(True, capacity=2, clock=lambda: next(ticks))
        journal.enter("above", "reveal")
        for attempt in range(3):
            journal.record("submit", attempt=attempt)
        data = journal.snapshot()
        self.assertEqual(data["total_records"], 4)
        self.assertEqual(data["overwritten_records"], 2)
        self.assertEqual([r["seq"] for r in data["records"]], [3, 4])
        self.assertEqual([r["monotonic_ns"] for r in data["records"]], [103, 104])
        self.assertEqual(data["records"][-1]["case"], "above")
        self.assertEqual(data["records"][-1]["phase"], "reveal")
        with self.assertRaises(ValueError):
            FIXTURE.FocusJournal(True, capacity=0)

    def test_window_journal_does_not_capture_client_content(self):
        self.assertEqual(FIXTURE.compact_window({"id": 6, "tags": 1, "is_focused": False,
                                                "title": "private", "content": "private"}),
                         {"id": 6, "tags": 1, "is_focused": False})
        self.assertIsNone(FIXTURE.compact_window(None))

    def test_failure_probes_preserve_primary_error_and_collect_later_probes(self):
        original = RuntimeError("terminal reveal focus: timed out")
        report = {}
        def unavailable():
            raise OSError("display closed")
        with self.assertRaises(RuntimeError) as caught:
            try:
                raise original
            except RuntimeError as error:
                FIXTURE.collect_failure(report, error, [("native", unavailable), ("managed", lambda: {"tags": 0})])
                raise
        self.assertIs(caught.exception, original)
        self.assertEqual(report["failure"]["message"], str(original))
        self.assertIn("display closed", report["failure_probes"]["native"]["error"])
        self.assertEqual(report["failure_probes"]["managed"]["value"], {"tags": 0})

    @staticmethod
    def wm_trace():
        return {"schema": 1, "enabled": True, "clock": "CLOCK_MONOTONIC", "capacity": 2048,
                "total_events": 5, "overwritten": 2, "export_omitted": 1,
                "records": [{"sequence": 4, "event": "toggle-hide"}, {"sequence": 5, "event": "toggle-complete"}]}

    def test_wm_trace_accepts_a_byte_bounded_tail_with_explicit_omission(self):
        trace = self.wm_trace()
        FIXTURE.validate_wm_trace(trace)
        report = {"status": "passed"}
        self.assertIsNone(FIXTURE.collect_wm_trace(report, lambda: trace))
        self.assertEqual(report["status"], "passed")
        self.assertEqual(report["wm_focus_trace"], trace)

    def test_wm_trace_rejects_disabled_empty_malformed_or_incomplete_exports(self):
        trace = self.wm_trace()
        invalid = [None, {}, trace | {"enabled": False}, trace | {"schema": True}, trace | {"schema": 2},
                   trace | {"clock": "unknown"}, trace | {"records": []}, trace | {"records": None},
                   trace | {"total_events": 4}, trace | {"export_omitted": -1}, trace | {"capacity": 1},
                   trace | {"records": [{"sequence": 3, "event": "hide"}, {"sequence": 5, "event": "done"}]},
                   trace | {"records": [{"sequence": 5, "event": "hide"}, {"sequence": 4, "event": "done"}]}]
        for value in invalid:
            with self.subTest(value=value):
                report = {"status": "passed"}
                self.assertIsNotNone(FIXTURE.collect_wm_trace(report, lambda: value))
                self.assertEqual(report["status"], "failed")
                self.assertEqual(report["failure"]["type"], "FocusTraceError")
                self.assertIn("wm_focus_trace_error", report)

    def test_unavailable_trace_fails_a_successful_arm_without_replacing_primary_failure(self):
        def unavailable():
            raise RuntimeError("IPC response exceeds frame bound")
        passed = {"status": "passed"}
        self.assertIn("frame bound", FIXTURE.collect_wm_trace(passed, unavailable))
        self.assertEqual(passed["status"], "failed")
        original = {"type": "RuntimeError", "message": "terminal reveal focus: timed out"}
        failed = {"status": "failed", "failure": original}
        self.assertIsNotNone(FIXTURE.collect_wm_trace(failed, unavailable))
        self.assertIs(failed["failure"], original)
        self.assertIn("frame bound", failed["wm_focus_trace_error"])

    def test_reveal_prelude_keeps_original_delivery_count_and_cadence(self):
        events = []
        def row(_):
            events.append("row")
            return {"tags": 1}
        FIXTURE.prepare_overlap_reveal({}, row, lambda: events.append("key"), lambda seconds: events.append(seconds))
        self.assertEqual(events, ["row", "key", 1.2, "key"])
        events.clear()
        FIXTURE.prepare_overlap_reveal({}, lambda _: {"tags": 0}, lambda: events.append("key"),
                                       lambda _: self.fail("hidden term must not add a sleep"))
        self.assertEqual(events, ["key"])

    def test_lost_first_chord_reproduces_hidden_terminal_at_reveal_wait(self):
        # Negative control: XTEST submission success is not delivery. With a
        # visible term and one dropped host chord, the second chord is a Hide.
        state, delivered, submissions = {"tags": 1, "is_focused": False}, [], []
        def hotkey():
            submissions.append(True)
            if len(submissions) == 1:
                return
            state.update(tags=0, is_focused=False)
            delivered.append("hide")
        FIXTURE.prepare_overlap_reveal({}, lambda _: state.copy(), hotkey, lambda _: None)
        self.assertEqual(len(submissions), 2)
        self.assertEqual(delivered, ["hide"])
        self.assertEqual(state, {"tags": 0, "is_focused": False})
        # This does not assert that historical CI dropped input; it fixes the
        # interpretation of the same state for the new diagnostic journals.

    def test_native_focus_divergence_fails_even_with_managed_success(self):
        term = {"id": 6, "pid": 123, "xid": 0x100001}
        observed = {"id": 6, "pid": 123, "tags": 1, "is_focused": True}
        FIXTURE.assert_terminal_focus(term, observed, term["xid"], True, True)
        with self.assertRaisesRegex(AssertionError, "native focus disagrees"):
            FIXTURE.assert_terminal_focus(term, observed, 0x200001, True, True)
        with self.assertRaisesRegex(AssertionError, "identity"):
            FIXTURE.assert_terminal_focus(term, observed | {"id": 7}, term["xid"], True, True)

    def focus_model(self, kind, drop_toggle=None):
        term = {"id": 6, "pid": 123, "xid": 0x100001}
        background = {"id": 7, "pid": 124, "xid": 0x200001, "kind": kind}
        state = {"id": 6, "pid": 123, "tags": 1, "is_focused": False}
        native = [background["xid"]]
        calls, pauses = [], []
        def row(producer):
            if producer["id"] == term["id"]:
                return state.copy()
            return {"is_focused": native[0] == background["xid"]}
        def command(name, args):
            self.assertEqual(name, "focus_window")
            focused = args["id"] == term["id"]
            state["is_focused"] = focused
            if focused:
                state["tags"] = 1
            native[0] = term["xid"] if focused else background["xid"]
        def toggle():
            calls.append(True)
            if len(calls) == drop_toggle:
                return
            visible = not bool(state["tags"])
            state.update(tags=int(visible), is_focused=visible)
            native[0] = term["xid"] if visible else background["xid"]
        def wait(predicate, label):
            value = predicate()
            if not value:
                raise RuntimeError(label + ": timed out")
            return value
        return (term, background, row, command, toggle, wait, lambda: native[0],
                FIXTURE.FocusJournal(True)), calls, pauses

    def test_controlled_focus_sequence_covers_focused_unfocused_and_reversal(self):
        expected = ["visible-focused", "focused-hide", "hidden-reveal", "visible-unfocused",
                    "unfocused-hide", "unfocused-hidden-reveal", "reverse-hide", "reverse-reveal", "reverse-settled"]
        for kind in ("above", "pip", "fullscreen"):
            with self.subTest(kind=kind):
                arguments, calls, pauses = self.focus_model(kind)
                observed = FIXTURE.exercise_focus_transitions(*arguments, settle=pauses.append)
                self.assertEqual([item["phase"] for item in observed], expected)
                self.assertEqual(len(calls), 6)
                self.assertEqual(pauses, [1.2] * 6)
                self.assertTrue(observed[-1]["terminal"]["is_focused"])

    def test_controlled_sequence_does_not_retry_a_lost_toggle(self):
        arguments, calls, pauses = self.focus_model("above", drop_toggle=1)
        with self.assertRaisesRegex(RuntimeError, "focused-hide: timed out"):
            FIXTURE.exercise_focus_transitions(*arguments, settle=pauses.append)
        self.assertEqual(len(calls), 1)

    def test_controlled_sequence_keeps_partial_observations_when_later_input_is_lost(self):
        arguments, calls, pauses = self.focus_model("pip", drop_toggle=2)
        observations = []
        report = {"focus_cases": [{"case": "pip", "observations": observations}]}
        with self.assertRaisesRegex(RuntimeError, "hidden-reveal: timed out"):
            FIXTURE.exercise_focus_transitions(*arguments, settle=pauses.append, observations=observations)
        retained = report["focus_cases"][0]["observations"]
        self.assertIs(retained, observations)
        self.assertEqual([item["phase"] for item in retained], ["visible-focused", "focused-hide"])
        self.assertEqual(retained[-1]["native_focus"], arguments[1]["xid"])
        self.assertEqual(arguments[-1].case, "pip")
        self.assertEqual(arguments[-1].phase, "hidden-reveal")
        self.assertEqual(len(calls), 2)

    def test_console_trace_summary_preserves_complete_artifact_arrays(self):
        python_records = [{"seq": 4}, {"seq": 5}]
        wm_records = [{"sequence": 8}, {"sequence": 9}]
        pixels = [{"case": "above", "frames": [{"seconds": .1}]}]
        report = {"samples": pixels, "focus_journal": {"records": python_records, "total_records": 5},
                  "wm_focus_trace": {"records": wm_records, "total_events": 9}}
        summary = FIXTURE.console_report(report)
        self.assertIs(report["focus_journal"]["records"], python_records)
        self.assertIs(report["wm_focus_trace"]["records"], wm_records)
        self.assertEqual(len(report["wm_focus_trace"]["records"]), 2)
        self.assertNotIn("records", summary["focus_journal"])
        self.assertNotIn("records", summary["wm_focus_trace"])
        self.assertEqual(summary["focus_journal"]["record_summary"]["first_sequence"], 4)
        self.assertEqual(summary["wm_focus_trace"]["record_summary"]["last_sequence"], 9)
        self.assertIs(summary["samples"], pixels)
        baseline = {"status": "passed", "samples": pixels}
        self.assertEqual(FIXTURE.console_report(baseline), baseline)

    def test_input_audit_observes_one_dispatch_without_changing_its_result(self):
        calls = []
        class Audit:
            report = {"errors": []}
            @staticmethod
            def observe(label):
                calls.append(label)
        def inject():
            calls.append("original-xdotool-command")
            return "submitted"
        self.assertEqual(FIXTURE.audited_input(inject, Audit(), "above/hide"), "submitted")
        self.assertEqual(calls, ["above/hide:before", "original-xdotool-command", "above/hide:after"])

    def test_input_audit_keeps_dispatch_exception_if_after_probe_also_fails(self):
        original = RuntimeError("original input failed")
        class Audit:
            def __init__(self):
                self.report = {"errors": []}
                self.calls = []
            def observe(self, label):
                self.calls.append(label)
                if label.endswith(":after-error"):
                    raise OSError("audit display closed")
        audit = Audit()
        calls = []
        def inject():
            calls.append("dispatch")
            raise original
        with self.assertRaises(RuntimeError) as caught:
            FIXTURE.audited_input(inject, audit, "above/hide")
        self.assertIs(caught.exception, original)
        self.assertEqual(calls, ["dispatch"])
        self.assertEqual(audit.calls, ["above/hide:before", "above/hide:after-error"])
        self.assertIn("audit display closed", audit.report["errors"][0])

    def test_input_receiver_keeps_modifierless_native_events_and_xkb_abi(self):
        # Public XKBstr.h has 16-bit base/latched groups; the old prose spec's
        # shorter example is not the ABI used by libX11 on the runners.
        self.assertEqual(FIXTURE.C.sizeof(FIXTURE.XkbState), 18)
        self.assertEqual(FIXTURE.XkbState.mods.offset, 6)
        event = FIXTURE.XEvent()
        event.key.type, event.key.window, event.key.keycode = 2, 0x1000001, 57
        event.key.state, event.key.time = 0, 456
        record = FIXTURE.input_event_record(event)
        self.assertEqual((record["event"], record["keycode"], record["state"]), ("key-press", 57, 0))
        self.assertEqual(record["server_time_ms"], 456)
        self.assertFalse(record["send_event"])
        event.key.type = 3
        self.assertEqual(FIXTURE.input_event_record(event)["event"], "key-release")
        event.type = 9
        self.assertIsNone(FIXTURE.input_event_record(event))

    def test_input_audit_cannot_silently_instrument_baseline(self):
        with (patch.object(FIXTURE.sys, "argv", ["test-terminal-exit-x11.py", "--focus-input-audit"]),
              patch.object(FIXTURE.subprocess, "Popen") as spawn,
              contextlib.redirect_stderr(io.StringIO())):
            with self.assertRaises(SystemExit):
                FIXTURE.main()
            spawn.assert_not_called()

    def test_zero_return_input_command_retains_skipped_token_warning(self):
        argv = ["xdotool", "key", "--clearmodifiers", "alt+shift+n"]
        env, records = {"DISPLAY": ":121"}, []
        warning = b"(symbol) No such key name 'bad'. Ignoring it.\n"
        result = FIXTURE.subprocess.CompletedProcess(argv, 0, b"", warning)
        with patch.object(FIXTURE.subprocess, "run", return_value=result) as run:
            self.assertEqual(FIXTURE.captured_input_command(argv, env, records, "above/hide"), b"")
        run.assert_called_once_with(argv, env=env, stdout=FIXTURE.subprocess.PIPE,
                                    stderr=FIXTURE.subprocess.PIPE, timeout=15)
        self.assertEqual(records[0]["returncode"], 0)
        self.assertEqual(records[0]["stderr"], warning.decode())
        self.assertEqual(records[0]["stderr_omitted_bytes"], 0)

    def test_input_command_export_bounds_do_not_truncate_return_value(self):
        records = []
        result = FIXTURE.subprocess.CompletedProcess(["xdotool"], 0, b"x" * 5000, b"y" * 6000)
        with patch.object(FIXTURE.subprocess, "run", return_value=result):
            self.assertEqual(FIXTURE.captured_input_command(["xdotool"], {}, records, "hide"), b"x" * 5000)
        self.assertEqual(len(records[0]["stdout"]), 4096)
        self.assertEqual(len(records[0]["stderr"]), 4096)
        self.assertEqual(records[0]["stdout_omitted_bytes"], 904)
        self.assertEqual(records[0]["stderr_omitted_bytes"], 1904)

    def test_receiver_finalization_reads_last_queued_event_before_atomic_export(self):
        event = FIXTURE.XEvent()
        event.key.type, event.key.keycode, event.key.state = 3, 57, 0
        calls, queue = [], []
        class Library:
            @staticmethod
            def XSync(display, discard):
                calls.append("sync")
                queue.append(event)
            @staticmethod
            def XEventsQueued(display, mode):
                self.assertEqual(mode, 0)
                return len(queue)
            @staticmethod
            def XNextEvent(display, destination):
                calls.append("drain")
                FIXTURE.C.memmove(destination, FIXTURE.C.byref(queue.pop(0)), FIXTURE.C.sizeof(FIXTURE.XEvent))
        with FIXTURE.tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "term-input.json"
            FIXTURE.finish_input_receiver(Library(), None, path, 123, 0x1000001, FIXTURE.deque(maxlen=256), 0)
            data = FIXTURE.json.loads(path.read_text())
            self.assertFalse(path.with_suffix(".tmp").exists())
        self.assertEqual(calls, ["sync", "drain"])
        self.assertEqual(data["total_events"], 1)
        self.assertEqual(data["events"][0]["event"], "key-release")
        self.assertEqual(data["events"][0]["keycode"], 57)

    def test_missing_display_tool_fails_before_any_process(self):
        with (patch.object(FIXTURE.shutil, "which", side_effect=lambda tool: None if tool == "Xephyr" else "/bin/tool"),
              patch.object(FIXTURE.C.util, "find_library", return_value="libX11.so.6"),
              patch.object(FIXTURE.sys, "argv", ["test-terminal-exit-x11.py", "--preflight"]),
              patch.object(FIXTURE.subprocess, "Popen") as spawn,
              contextlib.redirect_stderr(io.StringIO())):
            with self.assertRaises(SystemExit):
                FIXTURE.main()
            spawn.assert_not_called()

    def test_preflight_launches_nothing(self):
        with (patch.object(FIXTURE.shutil, "which", return_value="/bin/tool"),
              patch.object(FIXTURE.C.util, "find_library", return_value="libX11.so.6"),
              patch.object(FIXTURE.sys, "argv", ["test-terminal-exit-x11.py", "--preflight", "--jwm", "/bin/true", "--output", "/tmp/unused-exit-preflight"]),
              patch.object(FIXTURE.subprocess, "Popen") as spawn,
              patch.object(FIXTURE, "run_case") as run,
              contextlib.redirect_stdout(io.StringIO())):
            FIXTURE.main()
            spawn.assert_not_called()
            run.assert_not_called()


if __name__ == "__main__":
    unittest.main()
