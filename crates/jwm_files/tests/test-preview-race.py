"""Counterexamples for partial captures and a golden transcript of the close/reopen gestures."""
import importlib.util
import json
from pathlib import Path
import sys
import tempfile
import unittest
from contextlib import contextmanager, ExitStack
from unittest.mock import Mock, patch

import preview_race as race


spec = importlib.util.spec_from_file_location("pilot", Path(__file__).with_name("preview-regression-pilot.py"))
pilot = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pilot)


class EvidenceTests(unittest.TestCase):
    def gtk(self, path, rows, reserved, dropped=0):
        raw = bytearray(race.WORDS.size * 4097)
        race.WORDS.pack_into(raw, 0, int.from_bytes(b"JWMRACE1", sys.byteorder), 1, 64, 4096, dropped, reserved, 0, 0)
        for seq, stamp, code, fields in rows:
            race.WORDS.pack_into(raw, seq * 64, seq, stamp, code, *(fields + [0] * (5 - len(fields))))
        path.write_bytes(raw)

    def test_hole_and_overflow_do_not_invent_events(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp, "session.gtk.bin")
            self.gtk(path, [(1, 100, 10, [2, 19]), (3, 102, 15, [19, 20])], reserved=4, dropped=1)
            rows, stats = race.decode_gtk(path)
            self.assertEqual([row["event"] for row in rows], ["close_request", "stale"])
            self.assertEqual(rows[-1]["current_or_zero"], 20)
            self.assertEqual(stats, {"dropped": 1, "reserved": 4, "holes": [2, 4], "committed": 2,
                                     "counts_match": False})

    def test_incomplete_gtk_and_x11_leave_dispatch_and_original_raw_evidence(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "s.gtk.bin").write_bytes(b"short")
            (root / "s.driver.bin").write_bytes(race.DRIVER.pack(100, 0, race.KEYS["Escape"], 0, 0, 0))
            (root / "s.x11.jsonl").write_text('{"mono_ns":101,"event":"KeyPress","source":"device"}\n{"partial')
            with self.assertRaisesRegex(ValueError, "incomplete"):
                race.dump_records(root, "s")
            rows = list(map(json.loads, (root / "s.timeline.jsonl").read_text().splitlines()))
            self.assertEqual([(r["event"], r.get("phase")) for r in rows], [("Escape", "begin"), ("KeyPress", None)])
            self.assertEqual((root / "s.gtk.bin").read_bytes(), b"short")
            self.assertTrue(json.loads((root / "s.counts.json").read_text())["errors"])

    def test_close_reopen_selects_the_same_row_at_distinct_single_click_points(self):
        open_x, open_y = pilot.FIRST_ROW_OPEN
        reopen_x, reopen_y = pilot.FIRST_ROW_REOPEN
        self.assertEqual(open_y, reopen_y)
        self.assertGreaterEqual(abs(reopen_x - open_x), 40)

    def test_only_startup_gets_a_longer_deadline_and_an_exited_owner_fails_immediately(self):
        process = Mock(pid=123)
        inputs = Mock()
        inputs.xdo.return_value = "123"
        budgets = []

        def poll(condition, label, time_limit=8):
            budgets.append(time_limit)
            return condition()

        with patch.object(pilot.pixels, "poll", poll), patch.object(pilot.pixels, "find_window", return_value=11) as find:
            process.poll.return_value = None
            self.assertEqual(pilot.initial_listing(process, inputs), 11)
            self.assertEqual(pilot.owned_window("preview", 123, inputs), 11)
            inputs.xdo.return_value = "456"
            with self.assertRaisesRegex(RuntimeError, "different process"):
                pilot.initial_listing(process, inputs)
            find.reset_mock()
            process.poll.return_value = 17
            with self.assertRaisesRegex(RuntimeError, "exited with status 17"):
                pilot.initial_listing(process, inputs)
            find.assert_not_called()
        self.assertEqual(budgets, [30, 8, 30, 30])

    def test_original_and_recorded_dispatch_exact_close_reopen_transcript(self):
        for traced in (False, True):
            with self.subTest(traced=traced), tempfile.TemporaryDirectory() as tmp, ExitStack() as stack:
                root = Path(tmp)
                calls = []
                def xdo(*args):
                    calls.append(args)
                    return "123" if args[0] == "getwindowpid" else ""
                stack.enter_context(patch.object(pilot.pixels, "xdo", xdo))
                @contextmanager
                def record(pixels, *unused):
                    yield race.RecordedInputs(pixels, bytearray(race.DRIVER.size * 40)) if traced else pixels, {}
                stack.enter_context(patch.object(race, "recorder", record))
                @contextmanager
                def running(*args, **kwargs):
                    yield Mock(pid=123, poll=lambda: None)
                stack.enter_context(patch.object(pilot.pixels, "running", running))
                stack.enter_context(patch.object(pilot.pixels, "find_window", side_effect=[11, 22, None, 33]))
                stack.enter_context(patch.object(pilot.time, "sleep", lambda n: calls.append(("sleep", n))))
                stack.enter_context(patch.object(pilot, "wait_bound", side_effect=[1, 2, 5]))
                gate = [{"id": 3, "phase": phase} for phase in ("queued", "worker_start", "read_end")]
                reflow = gate + [{"id": 4, "phase": phase} for phase in ("queued", "closed")]
                final = reflow + [{"id": 3, "phase": "worker_end"}, {"id": 4, "phase": "stale"}]
                def trace(*unused):
                    if key("Escape") in calls:
                        return final if calls.count(key("space")) > 1 else reflow
                    if calls.count(key("ctrl+Page_Down")) == 2:
                        return gate
                    return []
                stack.enter_context(patch.object(pilot, "trace_events", side_effect=trace))
                stack.enter_context(patch.object(pilot, "observe", return_value={}))
                stack.enter_context(patch.object(pilot, "rss", return_value=None))
                def key(k):
                    return ("key", "--clearmodifiers", "--delay", "0", k)
                emit = Mock()
                pilot.close_reopen(None, None, [{}] * 3 + [{"name": "yellow"}], root, 1,
                                   "read_end", emit, None)
                self.assertEqual(emit.call_args.args, ("reopened_pixels",))
                final_receipt = emit.call_args.kwargs
                self.assertEqual((final_receipt["gate_request_id"], final_receipt["old_request_id"],
                                  final_receipt["request_id"]), (3, 4, 5))
                self.assertTrue(final_receipt["stale_result_after_close"])
                first_click = ("mousemove", "--window", "11", "350", "72", "click", "1")
                reopen_click = ("mousemove", "--window", "11", "390", "72", "click", "1")
                self.assertEqual(calls, [
                    ("getwindowpid", "11"), ("windowfocus", "--sync", "11"), ("sleep", 0.25),
                    first_click, key("space"), ("getwindowpid", "22"), ("windowfocus", "--sync", "22"),
                    key("ctrl+Page_Down"), key("ctrl+Page_Down"), key("Escape"),
                    ("windowfocus", "--sync", "11"), reopen_click, key("Down"), key("Down"), key("Down"),
                    key("space"), ("getwindowpid", "33"),
                ])


if __name__ == "__main__":
    unittest.main()
