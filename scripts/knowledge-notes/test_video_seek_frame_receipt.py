import unittest

from video_seek_frame_receipt import observe_seek_frame


class VideoSeekFrameReceiptTests(unittest.TestCase):
    def observe(self, pixel, owner=(True, True), target=1_400_000_000, ns=(10, 15)):
        return observe_seek_frame(target, 0, 8, iter(ns).__next__,
                                  iter(owner).__next__, lambda: pixel)

    def test_exact_target_source_and_capture_interval(self):
        for target, frame in ((1_400_000_000, 35), (2_600_000_000, 65)):
            receipt = self.observe((frame, 0), target=target)
            self.assertEqual(receipt["frame"], frame)
            self.assertEqual(receipt["source"], 0)
            self.assertEqual(receipt["sample_start_ns_after_seek"], 2)
            self.assertEqual(receipt["sample_end_ns_after_seek"], 7)

    def test_wrong_source_adjacent_frame_and_no_pixels_do_not_pass(self):
        for pixel in ((35, 1), (34, 0), (36, 0), None):
            self.assertIsNone(self.observe(pixel))

    def test_owner_change_even_with_exact_pixels(self):
        for owner in ((False, True), (True, False)):
            with self.assertRaises(RuntimeError):
                self.observe((35, 0), owner=owner)

    def test_invalid_target_and_timestamp_fail_closed(self):
        with self.assertRaises(ValueError):
            self.observe((35, 0), target=1_400_000_001)
        for ns in ((7, 15), (10, 9)):
            with self.assertRaises(RuntimeError):
                self.observe((35, 0), ns=ns)

    def test_exact_pixels_need_same_paused_track_and_position_when_bracketed(self):
        exact = {"PlaybackStatus": "Paused", "Position": 1_400_000,
                 "Metadata": {"mpris:trackid": "/track/original"}}
        for changed in (
            exact | {"PlaybackStatus": "Playing"},
            exact | {"Position": 1_400_001},
            exact | {"Metadata": {"mpris:trackid": "/track/replaced"}},
            exact | {"Metadata": {}},
        ):
            for states in ((exact, changed), (changed, exact)):
                receipt = observe_seek_frame(
                    1_400_000_000, 0, 8, iter((10, 15)).__next__,
                    lambda: True, lambda: (35, 0), read_state=iter(states).__next__,
                )
                self.assertIsNone(receipt)
        receipt = observe_seek_frame(
            1_400_000_000, 0, 8, iter((10, 15)).__next__,
            lambda: True, lambda: (35, 0), read_state=lambda: exact,
        )
        self.assertEqual(receipt["frame"], 35)
