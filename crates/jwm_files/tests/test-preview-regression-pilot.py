#!/usr/bin/env python3
"""Offline counterexamples for the native preview regression oracle."""
import importlib.util
import os
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch


spec = importlib.util.spec_from_file_location(
    "regression", Path(__file__).with_name("preview-regression-pilot.py")
)
pilot = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pilot)


def event(request, phase):
    return {"id": request, "phase": phase}


class RegressionOracle(unittest.TestCase):
    def setUp(self):
        self.entries = [{"name": "old.png", "center_rgb": [228, 35, 39]},
                        {"name": "new.jpg", "center_rgb": [30, 68, 229]}]
        self.old = [self.entries[0]["center_rgb"]] * 5
        self.new = [self.entries[1]["center_rgb"]] * 5
        self.empty = [[25, 27, 30]] * 5

    def test_error_surface_rejects_even_one_retained_image_probe(self):
        self.assertTrue(pilot.cleared(self.empty, self.entries))
        self.assertFalse(pilot.cleared(self.empty[:4] + self.old[:1], self.entries))
        with self.assertRaisesRegex(RuntimeError, "reappeared"):
            pilot.retained(self.old, self.entries, None)
        pilot.retained(self.empty, self.entries, None)

    def test_old_frame_cannot_return_after_the_final_image(self):
        pilot.retained(self.new, self.entries, 1)
        # A neutral redraw is recorded separately from an identifiable old image.
        pilot.retained(self.empty, self.entries, 1)
        with self.assertRaisesRegex(RuntimeError, "Old image"):
            pilot.retained(self.old, self.entries, 1)
        with self.assertRaisesRegex(RuntimeError, "Old image"):
            pilot.retained(self.new[:4] + self.old[:1], self.entries, 1)
        self.assertEqual(pilot.marker(self.new, self.entries), 1)
        self.assertIsNone(pilot.marker(self.empty, self.entries))

    def test_acknowledgment_must_belong_to_the_latest_request(self):
        events = [event(1, "queued"), event(1, "bound"), event(2, "queued")]
        self.assertIsNone(pilot.latest_phase(events, 0, "bound"))
        events += [event(2, "error")]
        self.assertEqual(pilot.latest_phase(events, 0, "error"), 2)
        self.assertIsNone(pilot.latest_phase(events, 0, "error", minimum=3))
        pilot.assert_error(events, 2)
        with self.assertRaisesRegex(RuntimeError, "unbound"):
            pilot.assert_error(events + [event(2, "bound")], 2)

    def test_viewport_request_and_old_yellow_cannot_fake_the_unique_final_cyan(self):
        entries = [{"name": "yellow.png", "center_rgb": [235, 201, 25]},
                   {"name": "magenta.jpg", "center_rgb": [200, 42, 176]},
                   {"name": "cyan.png", "center_rgb": [26, 190, 203]}]
        yellow, cyan = [entries[0]["center_rgb"]] * 5, [entries[2]["center_rgb"]] * 5
        # An extra viewport request means nine queued IDs do not acknowledge
        # nine keys. The old yellow pixels may coexist with magenta's binding.
        before = [event(request, "queued") for request in range(2, 11)]
        before += [event(9, "bound"), event(9, "after_paint"), event(10, "bound")]
        self.assertIsNone(pilot.sampled_request(before, yellow, before, entries, 2, minimum=9))
        before += [event(10, "after_paint")]
        self.assertIsNone(pilot.sampled_request(before, yellow, before, entries, 2, minimum=9))
        final = before + [event(11, "queued"), event(11, "bound"), event(11, "after_paint")]
        self.assertEqual(pilot.sampled_request(final, cyan, final, entries, 2, minimum=9), 11)
        position, visited = 0, []
        for direction in pilot.REVERSE_STEPS:
            position += direction
            visited.append(position)
        self.assertEqual(position, 5)
        self.assertNotIn(5, visited[:-1])

    def test_bound_without_after_paint_is_not_a_pixel_receipt(self):
        before = [event(2, "queued"), event(2, "bound")]
        self.assertIsNone(pilot.sampled_request(before, self.new, before, self.entries, 1))
        after = before + [event(2, "after_paint")]
        self.assertIsNone(pilot.sampled_request(before, self.new, after, self.entries, 1))
        self.assertEqual(pilot.sampled_request(after, self.new, after, self.entries, 1), 2)

    def test_latest_generation_must_not_change_during_pixel_sampling(self):
        before = [event(2, "queued"), event(2, "bound"), event(2, "after_paint")]
        after = before + [event(3, "queued")]
        self.assertIsNone(pilot.sampled_request(before, self.new, after, self.entries, 1))
        after += [event(3, "bound"), event(3, "after_paint")]
        self.assertIsNone(pilot.sampled_request(before, self.new, after, self.entries, 1))

    def test_close_receipt_distinguishes_completed_work_from_late_binding(self):
        events = [event(1, "queued"), event(1, "worker_end"), event(1, "bound"),
                  event(1, "closed"), event(2, "queued"), event(2, "bound")]
        receipt = pilot.closed_receipt(events, 1)
        self.assertTrue(receipt["worker_finished_before_close"])
        self.assertTrue(receipt["bound_before_close"])
        self.assertFalse(receipt["stale_result_after_close"])
        with self.assertRaisesRegex(RuntimeError, "after closing"):
            pilot.closed_receipt(events + [event(1, "bound")], 1)
        pending = [event(5, "queued"), event(5, "read_end"), event(5, "closed"),
                   event(5, "worker_end"), event(5, "stale"), event(6, "bound")]
        receipt = pilot.closed_receipt(pending, 5)
        self.assertFalse(receipt["bound_before_close"])
        self.assertTrue(receipt["stale_result_after_close"])

    def test_close_requires_latest_generation_after_the_key_witness(self):
        previous = [event(2, "queued"), event(2, "closed")]
        through = previous + [event(3, "queued"), event(3, "decode_end"), event(3, "bound"),
                              event(4, "queued"), event(4, "worker_start")]
        self.assertIsNone(pilot.gesture_close_request(through, len(previous), 3))
        self.assertIsNone(pilot.gesture_close_request(through + [event(3, "closed")], len(previous), 3))
        closed = through + [event(4, "closed"), event(4, "worker_end"), event(4, "stale")]
        self.assertEqual(pilot.gesture_close_request(closed, len(previous), 3), 4)
        self.assertIsNone(pilot.gesture_close_request(closed, len(previous), 2))
        self.assertIsNone(pilot.gesture_close_request(closed + [event(5, "queued")], len(previous), 3))
        with self.assertRaisesRegex(RuntimeError, "Retired request 3"):
            pilot.closed_receipt(closed + [event(3, "bound")], 4, {3, 4})

    def test_partial_trace_line_is_not_a_completed_receipt(self):
        with tempfile.TemporaryDirectory() as temporary:
            trace = Path(temporary) / "trace"
            trace.write_bytes(b"unrelated diagnostic\nJWM preview trace id=1 phase=queued elapsed_us=0 mode=fit\n"
                              b"JWM preview trace id=1 phase=bound elapsed_us=10")
            self.assertEqual([e["phase"] for e in pilot.trace_events(trace)], ["queued"])

    def test_remote_or_unproven_loopback_display_is_rejected(self):
        with patch.dict(os.environ, {"DISPLAY": ":41", "JWM_FILE_PREVIEW_PRIVATE_DISPLAY": ":41"}, clear=True):
            self.assertEqual(pilot.pixels.private_display(), ":41")
        for display in ["user-desktop:0", "127.0.0.1:41"]:
            with patch.dict(os.environ, {"DISPLAY": display,
                                        "JWM_FILE_PREVIEW_PRIVATE_DISPLAY": display}, clear=True):
                with self.assertRaisesRegex(RuntimeError, "private Xvfb"):
                    pilot.pixels.private_display()

    def test_private_cookie_is_display_specific_and_complete(self):
        fields = [b"", b"41", b"MIT-MAGIC-COOKIE-1", bytes(range(16))]
        authority = b"\xff\xff" + b"".join(len(field).to_bytes(2, "big") + field for field in fields)
        self.assertTrue(pilot.pixels.private_cookie(authority, "41"))
        self.assertFalse(pilot.pixels.private_cookie(authority, "42"))
        self.assertFalse(pilot.pixels.private_cookie(authority[:-1], "41"))
        self.assertFalse(pilot.pixels.private_cookie(authority + b"trailing", "41"))


if __name__ == "__main__":
    unittest.main()
