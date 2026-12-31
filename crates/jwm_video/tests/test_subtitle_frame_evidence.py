import tempfile
import unittest
from pathlib import Path
from subtitle_frame_evidence import observe_late_frames


class FrameEvidenceTest(unittest.TestCase):
    def test_same_owned_window_two_read_only_observations_and_first_untouched(self):
        with tempfile.TemporaryDirectory() as d:
            root=Path(d); first=root/"plain.png"; first.write_bytes(b"first")
            calls=[]; delays=[]; ticks=iter(range(8))
            def capture(window, target):
                calls.append(window);target.write_bytes(b"late")
            result=observe_late_frames(window="42",expected_pid=17,directory=root,name="plain",
                owner=lambda _:17,screenshot=capture,classify=lambda _:("in-cue",0),
                state=lambda:{"position_us":2400000,"paused":True,"same_track":True},
                sleep=delays.append,clock=lambda:next(ticks))
            self.assertEqual(calls,["42","42"])
            self.assertEqual(delays,[0,.2])
            self.assertEqual([r["frame_band"] for r in result],["in-cue","in-cue"])
            self.assertEqual(first.read_bytes(),b"first")
            self.assertEqual(len(list(root.glob("plain-frame-followup-*.png"))),2)

    def test_changed_owner_discards_capture_and_never_retries(self):
        with tempfile.TemporaryDirectory() as d:
            root=Path(d);owners=iter([17,18])
            result=observe_late_frames(window="42",expected_pid=17,directory=root,name="plain",
                owner=lambda _:next(owners),screenshot=lambda _,p:p.write_bytes(b"wrong"),
                classify=lambda _:self.fail("unowned image"),state=lambda:self.fail("unowned state"),
                sleep=lambda _:None)
            self.assertEqual(len(result),1)
            self.assertFalse(result[0]["owner_after"])
            self.assertEqual(list(root.iterdir()),[])

    def test_unowned_window_and_capture_error_are_not_success(self):
        with tempfile.TemporaryDirectory() as d:
            root=Path(d)
            for pid in (18,17):
                def bad(_,path):
                    path.write_bytes(b"partial")
                    raise RuntimeError("private path")
                result=observe_late_frames(window="42",expected_pid=17,directory=root,name="plain",
                    owner=lambda _:pid,screenshot=bad,
                    classify=lambda _:self.fail("not observed"),state=lambda:self.fail("not observed"),
                    sleep=lambda _:None)
                self.assertEqual(len(result),1)
                self.assertNotIn("private",str(result))
                self.assertEqual(list(root.iterdir()),[])

    def test_refuses_existing_receipt_without_overwriting(self):
        with tempfile.TemporaryDirectory() as d:
            root=Path(d);target=root/"plain-frame-followup-1.png"
            target.write_bytes(b"existing")
            result=observe_late_frames(window="42",expected_pid=17,directory=root,name="plain",
                owner=lambda _:17,screenshot=lambda *_:self.fail("existing receipt"),
                classify=lambda _:self.fail("not observed"),state=lambda:self.fail("not observed"),
                sleep=lambda _:None)
            self.assertEqual(result[0]["error_type"],"FileExistsError")
            self.assertEqual(target.read_bytes(),b"existing")
