"""Test the driver contract, not GTK or the X11 server."""
from contextlib import contextmanager
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import chooser_entry


class ChooserPasteTest(unittest.TestCase):
    def exercise(self, actual, clipboard_matches=True, retain_focus=True):
        target = "/fixture/中文 clip.srt"
        events = []
        class Editable:
            @property
            def characterCount(self):
                return len(actual) if "paste" in events else 0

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

            if clipboard_matches and actual == target and retain_focus:
                chooser_entry.paste_exact_fixture(wait, location, target, "123", 1)
            else:
                stage = ("confirm-focus" if not retain_focus else
                         "paste" if clipboard_matches else "clipboard")
                with self.assertRaisesRegex(AssertionError, f"stage={stage}, dialog=123"):
                    chooser_entry.paste_exact_fixture(wait, location, target, "123", 1)
        return events

    def test_paste_after_readback_keeps_owner_until_exact_value(self):
        self.assertEqual(self.exercise("/fixture/中文 clip.srt"), ["click", "owned", "readback", "paste", "released"])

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
