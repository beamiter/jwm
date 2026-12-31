"""Test the driver contract, not GTK or the X11 server."""
from contextlib import contextmanager
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import chooser_entry


class ChooserFocusTest(unittest.TestCase):
    def setUp(self):
        self.atspi = SimpleNamespace(STATE_FOCUSED=1, STATE_EDITABLE=2,
                                     STATE_SHOWING=3, STATE_VISIBLE=4,
                                     STATE_SENSITIVE=5, ROLE_TEXT=6, WINDOW_COORDS=7)
        self.states = {1, 2, 4, 5}
        self.app = SimpleNamespace(get_toolkit_name=lambda: "GTK",
                                   get_toolkit_version=lambda: "4.6.9")
        self.rect = SimpleNamespace(width=644, height=32)
        self.entry = SimpleNamespace(
            name="GtkFileChooserEntry",
            getRole=lambda: self.atspi.ROLE_TEXT,
            getState=lambda: SimpleNamespace(contains=self.states.__contains__),
            getApplication=lambda: self.app,
            queryComponent=lambda: SimpleNamespace(getExtents=lambda coords: self.rect),
        )

    def focused(self):
        return chooser_entry.focused_location(self.entry, self.atspi, "123")

    def test_showing_entry_uses_existing_focus_and_editability_rules(self):
        self.states = {1, 2, 3}
        self.app = None
        with patch.object(chooser_entry.subprocess, "run") as run:
            self.assertTrue(self.focused())
            for state in [1, 2]:
                self.states.remove(state)
                self.assertFalse(self.focused())
                self.states.add(state)
            run.assert_not_called()

    def test_gtk46_entry_requires_focus_on_the_exact_dialog(self):
        with patch.object(chooser_entry.subprocess, "run") as run:
            run.return_value = SimpleNamespace(returncode=0, stdout="123\n")
            self.assertTrue(self.focused())
            self.assertEqual(run.call_args.args[0], ["xdotool", "getwindowfocus", "-f"])
            run.return_value.stdout = "321\n"
            self.assertFalse(self.focused())
            run.return_value = SimpleNamespace(returncode=1, stdout="123\n")
            self.assertFalse(self.focused())

    def test_hidden_disabled_or_unrelated_entries_do_not_get_a_fallback(self):
        with patch.object(chooser_entry.subprocess, "run") as run:
            for state in [1, 2, 4, 5]:
                self.states.remove(state)
                self.assertFalse(self.focused())
                self.states.add(state)
            for obj, name, value in [
                (self.entry, "name", "GtkSearchEntry"),
                (self.entry, "getRole", lambda: 999),
                (self.app, "get_toolkit_name", lambda: "Other"),
                (self.app, "get_toolkit_version", lambda: "4.16.9"),
                (self.app, "get_toolkit_version", lambda: None),
                (self.rect, "width", 0),
                (self.rect, "height", -1),
            ]:
                with patch.object(obj, name, value):
                    self.assertFalse(self.focused())
            run.assert_not_called()


class ChooserPasteTest(unittest.TestCase):
    def exercise(self, actual, clipboard_matches=True, retain_focus=True, prefilled=False):
        target = "/fixture/中文 clip.srt"
        events = []
        class Editable:
            @property
            def characterCount(self):
                return len(actual) if prefilled or "paste" in events else 0

            def getText(self, start, end):
                # Model the suspected unsupported sentinel independently of input.
                if end == -1:
                    return ""
                return actual[start:end]

        editable = Editable()
        entry = SimpleNamespace(
            queryText=lambda: editable,
            queryComponent=lambda: SimpleNamespace(getExtents=lambda coords: (
                self.assertEqual(coords, 1) or SimpleNamespace(x=20, y=30, width=200, height=30)
            )),
        )
        owner = SimpleNamespace(poll=lambda: None)

        @contextmanager
        def clipboard(payload):
            self.assertEqual(payload, target.encode())
            events.append("owned")
            try:
                yield owner
            finally:
                events.append("released")

        def run(argv, **_):
            if argv[0] == "xclip":
                events.append("readback")
                return SimpleNamespace(returncode=0, stdout=target.encode() if clipboard_matches else b"old")
            if argv[1] == "getwindowfocus":
                self.assertEqual(argv[-1], "-f")
                return SimpleNamespace(stdout="123")
            if argv[1] == "mousemove":
                self.assertEqual(argv, ["xdotool", "mousemove", "--window", "123", "120", "45", "click", "1"])
                events.append("click")
                return
            self.assertEqual(argv, ["xdotool", "key", "--clearmodifiers", "ctrl+a", "ctrl+v"])
            events.append("paste")

        def wait(predicate):
            result = predicate()
            if not result:
                raise AssertionError("test wait expired")
            return result

        with patch.object(chooser_entry, "clipboard", clipboard), patch.object(
            chooser_entry.subprocess, "run", run
        ), patch.object(chooser_entry.subprocess, "check_output", return_value="WIDTH=400\nHEIGHT=200\n"):
            def location():
                return entry if retain_focus or "click" not in events else SimpleNamespace()

            if prefilled:
                with self.assertRaisesRegex(AssertionError, "stage=confirm-focus"):
                    chooser_entry.paste_exact_fixture(wait, location, target, "123", 1)
            elif clipboard_matches and actual == target and retain_focus:
                chooser_entry.paste_exact_fixture(wait, location, target, "123", 1)
            else:
                stage = ("confirm-focus" if not retain_focus else
                         "paste" if clipboard_matches else "clipboard")
                with self.assertRaisesRegex(AssertionError, f"stage={stage}, dialog=123"):
                    chooser_entry.paste_exact_fixture(wait, location, target, "123", 1)
        return events

    def test_paste_after_readback_keeps_owner_until_exact_value(self):
        self.assertEqual(self.exercise("/fixture/中文 clip.srt"), ["click", "owned", "readback", "paste", "released"])

    def test_prefilled_target_cannot_prove_keyboard_input(self):
        self.assertEqual(self.exercise("/fixture/中文 clip.srt", prefilled=True), ["click"])

    def test_same_length_wrong_value_is_rejected_after_one_paste(self):
        self.assertEqual(self.exercise("/fixture/中文 drop.srt"), ["click", "owned", "readback", "paste", "released"])

    def test_matching_prefix_with_extra_text_is_rejected(self):
        self.assertEqual(self.exercise("/fixture/中文 clip.srt extra"), ["click", "owned", "readback", "paste", "released"])

    def test_observed_clipped_gtk_entry_has_safe_center(self):
        self.assertEqual(chooser_entry.entry_click_point((162, 13, 662, 34), (815, 326)), (493, 30))

    def test_offscreen_missing_or_empty_geometry_is_not_clicked(self):
        for rect in [(-20, 15, 32, 16), (120, 80, 0, 10), (390, 10, 30, 20), (1, 195, 10, 20)]:
            with self.subTest(rect=rect), self.assertRaises(AssertionError):
                chooser_entry.entry_click_point(rect, (400, 200))

    def test_paste_is_refused_if_click_changes_editable(self):
        self.assertEqual(self.exercise("", retain_focus=False), ["click"])

    def test_stale_clipboard_never_pastes(self):
        self.assertEqual(self.exercise("", clipboard_matches=False), ["click", "owned", "readback", "released"])


if __name__ == "__main__":
    unittest.main()
