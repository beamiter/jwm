import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch
from notes_key_sequence import SaveObservation, persist_before_follow, send_key


class SequenceTests(unittest.TestCase):
    def test_save_exact_expected_bytes_before_return(self):
        with tempfile.TemporaryDirectory() as d:
            note = Path(d) / "note.md"
            note.write_bytes(b"starting")
            calls = []
            def tool(*args):
                calls.append(args)
                if args == ("getwindowfocus",):
                    return "20"
                self.assertEqual(args, ("key", "--clearmodifiers", "ctrl+s"))
                note.write_bytes(b"edited")
            with patch("notes_key_sequence.xdotool", side_effect=tool):
                outcome = persist_before_follow("20", note, b"starting", b"edited", lambda: None)
            self.assertGreaterEqual(outcome.exact_bytes_seen_ns, outcome.save_sent_ns)
            self.assertEqual(calls[-1][-1], "ctrl+s")

    def test_slow_persistence_not_attributed_to_shortcut(self):
        self.assertTrue(SaveObservation(0, 15, 699_999_999).predates_autosave)
        self.assertFalse(SaveObservation(0, 15, 700_000_000).predates_autosave)

    def test_no_keystroke_if_focus_moved(self):
        with patch("notes_key_sequence.xdotool", return_value="21") as tool:
            with self.assertRaisesRegex(RuntimeError, "lost focus"):
                send_key("20", "ctrl+Return")
            tool.assert_called_once_with("getwindowfocus")
