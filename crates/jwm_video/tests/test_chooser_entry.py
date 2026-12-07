"""Test the driver contract, not GTK or the X11 server."""
from contextlib import contextmanager
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import chooser_entry


class ChooserPasteTest(unittest.TestCase):
    def exercise(self, actual, clipboard_matches=True):
        target = "/fixture/中文 clip.srt"
        events = []
        entry = SimpleNamespace(getText=lambda *_: actual if "paste" in events else "")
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
            self.assertEqual(argv, ["xdotool", "key", "--clearmodifiers", "ctrl+a", "ctrl+v"])
            events.append("paste")

        def wait(predicate):
            result = predicate()
            if not result:
                raise AssertionError("test wait expired")
            return result

        with patch.object(chooser_entry, "clipboard", clipboard), patch.object(
            chooser_entry.subprocess, "run", run
        ):
            if clipboard_matches and actual == target:
                chooser_entry.paste_exact_fixture(wait, lambda: entry, target, "123")
            else:
                stage = "paste" if clipboard_matches else "clipboard"
                with self.assertRaisesRegex(AssertionError, f"stage={stage}, dialog=123"):
                    chooser_entry.paste_exact_fixture(wait, lambda: entry, target, "123")
        return events

    def test_paste_after_readback_keeps_owner_until_exact_value(self):
        self.assertEqual(self.exercise("/fixture/中文 clip.srt"), ["owned", "readback", "paste", "released"])

    def test_wrong_value_is_rejected_after_one_paste(self):
        self.assertEqual(self.exercise("/fixture/wrong.srt"), ["owned", "readback", "paste", "released"])

    def test_stale_clipboard_never_pastes(self):
        self.assertEqual(self.exercise("", clipboard_matches=False), ["owned", "readback", "released"])


if __name__ == "__main__":
    unittest.main()
