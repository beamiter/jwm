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

    def test_foreground_raise_is_owner_checked(self):
        from notes_key_sequence import raise_owned_window
        calls = []
        def driver(*args):
            calls.append(args)
            if args == ("getwindowfocus",):
                return "20"
        raise_owned_window("20", 42, lambda _: 42, driver=driver)
        self.assertEqual(calls, [("windowraise","20"),("windowfocus","--sync","20"),("getwindowfocus",)])
        calls.clear()
        with self.assertRaises(RuntimeError):
            raise_owned_window("20",42,lambda _:7,driver=driver)
        self.assertEqual(calls, [])

    def test_physical_click_only_after_pointer_and_focus_witness(self):
        from notes_key_sequence import click_owned_center
        for target in ("20", "21", "missing"):
            calls = []
            def driver(*args):
                calls.append(args)
                if args == ("getwindowfocus",):
                    return "20"
                if args == ("getmouselocation","--shell"):
                    return "X=480\nY=220\nSCREEN=0\n"+("WINDOW="+target if target!="missing" else "")
            if target == "20":
                click_owned_center("20",(480,220),42,lambda _:42,driver=driver)
                self.assertEqual(calls.count(("click","1")),1)
            else:
                with self.assertRaises(RuntimeError):
                    click_owned_center("20",(480,220),42,lambda _:42,driver=driver)
                self.assertNotIn(("click","1"),calls)
            self.assertEqual(calls.count(("mousemove","--window","20","480","220")),1)

    def test_zero_requires_independent_server_witness_and_nonzero_mismatch_never_uses_it(self):
        from notes_key_sequence import click_owned_center
        for target, verified, expected_click in [
            ("0", True, True), ("0", False, False), ("21", True, False),
        ]:
            calls = []
            witnesses = []
            def driver(*args):
                calls.append(args)
                if args == ("getwindowfocus",):
                    return "20"
                if args == ("getmouselocation", "--shell"):
                    return f"X=353\nY=279\nSCREEN=0\nWINDOW={target}"
            def root_witness(window, center):
                witnesses.append((window, center))
                return verified
            if expected_click:
                click_owned_center("20", (353, 279), 42, lambda _: 42,
                                   driver=driver, root_witness=root_witness)
                self.assertEqual(calls.count(("click", "1")), 1)
            else:
                with self.assertRaises(RuntimeError):
                    click_owned_center("20", (353, 279), 42, lambda _: 42,
                                       driver=driver, root_witness=root_witness)
                self.assertNotIn(("click", "1"), calls)
            self.assertEqual(len(witnesses), int(target == "0"))
