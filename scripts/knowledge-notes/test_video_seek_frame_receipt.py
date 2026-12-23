import unittest

from video_seek_frame_receipt import FrameWitnessEvidence, observe_seek_frame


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

    def test_diagnostics_preserve_single_sample_and_rejection(self):
        for pixel, reason in (((35, 0), "matched"), ((34, 0), "wrong_marker"),
                              ((35, 1), "wrong_marker"), (None, "unrecognizable")):
            calls = []
            details = {}
            result = observe_seek_frame(
                1_400_000_000, 0, 8, iter((10, 15)).__next__,
                lambda: calls.append("owner") or True,
                lambda: calls.append("sample") or pixel, details=details,
            )
            self.assertEqual(calls, ["owner", "sample", "owner"])
            self.assertEqual(bool(result), reason == "matched")
            self.assertEqual(details["outcome"], reason)
            self.assertTrue(details["owned_before"] and details["owned_after"])
            if pixel is not None:
                self.assertEqual((details["observed_frame"], details["observed_source"]), pixel)

    def test_state_failures_never_become_a_pixel_pass(self):
        exact = {"PlaybackStatus": "Paused", "Position": 1_400_000,
                 "Metadata": {"mpris:trackid": "/private/fixture-track"}}
        wrong = exact | {"Position": 1_360_000}
        for states, reason, samples in (((wrong, exact), "pre_state_mismatch", 0),
                                        ((exact, wrong), "post_state_mismatch", 1)):
            calls = []
            details = {}
            self.assertIsNone(observe_seek_frame(
                1_400_000_000, 0, 8, iter((10, 15)).__next__, lambda: True,
                lambda: calls.append("sample") or (35, 0),
                read_state=iter(states).__next__, details=details,
            ))
            self.assertEqual(len(calls), samples)
            self.assertEqual(details["outcome"], reason)
            self.assertNotIn("/private/fixture-track", repr(details))

    def test_capture_error_propagates_and_retains_bounded_reason(self):
        witness = FrameWitnessEvidence()
        witness.begin("set_a", 1_400_000_000)

        def failed():
            raise RuntimeError("private stderr")

        with self.assertRaisesRegex(RuntimeError, "private stderr"):
            witness.poll(lambda details: observe_seek_frame(
                1_400_000_000, 0, 8, iter((10, 15)).__next__, lambda: True,
                failed, details=details))
        stage = witness.report()["stages"]["set_a"]
        self.assertEqual(stage["counts"], {"capture_error": 1})
        self.assertNotIn("private stderr", repr(stage))

    def test_stage_receipt_is_bounded_and_keeps_wrong_marker(self):
        witness = FrameWitnessEvidence()
        witness.begin("set_a", 1_400_000_000)
        witness.poll(lambda d: d.update(outcome="wrong_marker", observed_frame=34))
        for _ in range(1000):
            witness.poll(lambda d: d.update(outcome="pre_state_mismatch"))
        stage = witness.report()["stages"]["set_a"]
        self.assertEqual(stage["counts"], {"wrong_marker": 1, "pre_state_mismatch": 1000})
        self.assertEqual(stage["last_by_outcome"]["wrong_marker"]["observed_frame"], 34)
        self.assertEqual(len(stage["last_by_outcome"]), 2)
        witness.complete()
        witness.begin("set_b", 2_600_000_000)
        self.assertTrue(stage["completed"])
        self.assertFalse(witness.report()["stages"]["set_b"]["completed"])
        with self.assertRaises(ValueError):
            witness.begin("set_a", 1_400_000_000)

    def test_failed_samples_retain_only_one_owned_bounded_png(self):
        import hashlib
        import json
        from pathlib import Path
        from tempfile import TemporaryDirectory

        png = b"\x89PNG\r\n\x1a\n" + b"fixture-test"
        witness = FrameWitnessEvidence()
        witness.begin("set_a", 1_400_000_000)

        def sample(details, *, owned=True, outcome="unrecognizable", payload=png, width=960):
            details.update(outcome=outcome, owned_before=owned, owned_after=owned,
                           sample_start_ns=11, sample_end_ns=15,
                           image={"width": width, "height": 640, "reason": "anchor_missing",
                                  "_fixture_png": payload})

        # Image bytes must never enter the JSON snapshot, even on rejection.
        for opts in ({"owned": False}, {"width": 1281}, {"payload": png + bytes(2 * 1024 * 1024)},
                     {"payload": b"not a png"}, {"outcome": "capture_error"}):
            witness.poll(lambda d: sample(d, **opts))
            self.assertNotIn("failure_image", witness.report())
            json.dumps(witness.report())
        witness.poll(sample)
        report = witness.report()
        self.assertEqual(report["failure_image"]["sha256"], hashlib.sha256(png).hexdigest())
        self.assertEqual(report["failure_image"]["stage"], "set_a")
        json.dumps(report)
        with TemporaryDirectory() as folder:
            target = Path(folder) / "failure.png"
            witness.write_failure_image(target)
            self.assertEqual(target.read_bytes(), png)
            with self.assertRaises(FileExistsError):
                witness.write_failure_image(target)
            # A later failed ownership check invalidates the retained image.
            witness.poll(lambda d: sample(d, owned=False, outcome="owner_after"))
            self.assertNotIn("failure_image", witness.report())
            witness.write_failure_image(Path(folder) / "unowned.png")
            self.assertFalse((Path(folder) / "unowned.png").exists())
        witness.poll(sample)
        witness.complete()
        self.assertNotIn("failure_image", witness.report())
        witness.begin("set_b", 2_600_000_000)
        self.assertNotIn("failure_image", witness.report())
