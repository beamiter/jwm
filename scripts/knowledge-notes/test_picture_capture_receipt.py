import os
from pathlib import Path
import socket
import tempfile
import unittest
from picture_capture_receipt import (
    inspect_picture_launch, source_version, verify_picture_row, quadrant_witness,
    video_caret_left_count, picker_snapshot, capture_owned_picker_failure,
)


class PictureReceipt(unittest.TestCase):
    def test_private_launch_identity_and_socket(self):
        caller, reply = socket.socketpair(socket.AF_UNIX, socket.SOCK_DGRAM)
        with tempfile.TemporaryDirectory() as temp, caller, reply:
            root = Path(temp)
            binary = root / "jwm-image-viewer"
            binary.touch()
            source = root / "picture.jpg"
            source.write_bytes(b"fixture")
            fixture = dict(path=source, source_version=source_version(source))
            proc = root / "42"
            (proc / "fd").mkdir(parents=True)
            (proc / "exe").symlink_to(binary)
            (proc / "status").write_text("PPid:\t21\n")
            (proc / "fd" / "4").symlink_to(f"/proc/self/fd/{reply.fileno()}")
            args = [b"jwm-image-viewer",b"--knowledge-capture",b"4",fixture["source_version"].encode(),b"--",os.fsencode(source)]
            (proc / "cmdline").write_bytes(b"\0".join(args)+b"\0")
            self.assertEqual(inspect_picture_launch(42,21,binary,fixture,root)["parent_pid"],21)
            with self.assertRaises(ValueError):
                inspect_picture_launch(42,22,binary,fixture,root)
            source.rename(root / "old")
            source.write_bytes(b"fixture")
            with self.assertRaises(ValueError):
                inspect_picture_launch(42,21,binary,fixture,root)

    def test_exact_row_and_independent_existing_records(self):
        fixture = dict(path="/tmp/test.jpg",document="doc",source_version="ab"*56,
                       frame={"width":32,"height":64},region={"left":9,"top":17,"right":26,"bottom":49})
        anchor = {"version":1,"frame":fixture["frame"],"selection":{"region":fixture["region"]}}
        uri = "jwm-knowledge:excerpt/"+"a"*32
        previous = {"old": ("old", b"/tmp/old", b"other", {})}
        value = ("doc", b"/tmp/test.jpg", bytes.fromhex("ab"*56+"cd"*32), anchor)
        rows = previous | {"a"*32:value}
        self.assertEqual(verify_picture_row(rows,previous,uri,fixture),anchor)
        for invalid in ({"a"*32:value}, rows | {"unexpected":value},
                        rows | {"a"*32:("wrong",*value[1:])}):
            with self.assertRaises(ValueError):
                verify_picture_row(invalid,previous,uri,fixture)

    def test_mixed_frame_stage_is_explicit_and_single_use(self):
        from video_seek_frame_receipt import FrameWitnessEvidence
        with self.assertRaises(ValueError):
            FrameWitnessEvidence().begin("mixed_video_after_restart", 1_400_000_000)
        receipt = FrameWitnessEvidence(mixed_picture=True)
        receipt.begin("mixed_video_after_restart", 1_400_000_000)
        self.assertEqual(receipt.stages["mixed_video_after_restart"]["expected_frame"],35)
        with self.assertRaises(ValueError):
            receipt.begin("mixed_video_after_restart", 1_400_000_000)

    def test_caret_moves_by_exact_suffix(self):
        video = "jwm-knowledge:excerpt/"+"a"*32
        picture = "jwm-knowledge:excerpt/"+"b"*32
        link = f"[来源]({video})"
        suffix = f"\n[来源]({picture})"
        self.assertEqual(video_caret_left_count(("note"+link+suffix).encode(),video),2+len(suffix))
        with self.assertRaises(ValueError):
            video_caret_left_count((link+link).encode(),video)

    def test_picker_snapshot_is_bounded_owner_checked_and_redacts_unknown_text(self):
        from types import SimpleNamespace
        from enum import Enum, auto
        Role = Enum("Role", "DIALOG FRAME WINDOW PUSH_BUTTON LIST_ITEM TEXT LABEL")
        State = Enum("State", "FOCUSED SHOWING SENSITIVE")
        atspi = SimpleNamespace(Role=Role, StateType=State)

        class Node:
            def __init__(self, role, label, pid=42):
                self.role, self.label, self.pid = role, label, pid
            def get_process_id(self): return self.pid
            def get_role(self): return self.role
            def get_name(self): return self.label
            def get_state_set(self):
                return SimpleNamespace(contains=lambda value: value in (State.SHOWING, State.FOCUSED))

        root = Node(Role.FRAME, "private note title")
        chooser = Node(Role.DIALOG, "选择已收录的 Picture 文件")
        report = picker_snapshot(root,42,lambda _: iter([root,chooser]),atspi)
        self.assertTrue(report["root_matches"])
        self.assertEqual(report["nodes"][0]["label"], "other")
        self.assertEqual(report["nodes"][1]["label"], "picture_picker")
        self.assertTrue(report["nodes"][1]["showing"])
        self.assertNotIn("private note title", str(report))
        wrong = picker_snapshot(root,21,lambda _: self.fail("must not traverse wrong root"),atspi)
        self.assertFalse(wrong["root_matches"])
        bounded = picker_snapshot(root,42,lambda _: iter([chooser]*500),atspi)
        self.assertTrue(bounded["truncated"])
        self.assertEqual(len(bounded["nodes"]),24)

    def test_failure_screenshot_checks_owner_on_both_sides_and_never_overwrites(self):
        try:
            from PIL import Image
        except ImportError:
            self.skipTest("Pillow is installed in native marked fixture job")
        from io import BytesIO
        stream = BytesIO()
        Image.new("RGB",(64,32),"red").save(stream,format="PNG")
        png = stream.getvalue()
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp)/"failure.png"
            self.assertEqual(capture_owned_picker_failure("123",42,lambda _: 7,path,
                                                           sample=lambda: self.fail("wrong owner must not capture"))["outcome"],"owner_before")
            pids = iter([42,7])
            self.assertEqual(capture_owned_picker_failure("123",42,lambda _: next(pids),path,
                                                           sample=lambda:png)["outcome"],"owner_after")
            self.assertFalse(path.exists())
            result = capture_owned_picker_failure("123",42,lambda _:42,path,sample=lambda:png)
            self.assertEqual(result["outcome"],"saved")
            self.assertEqual((result["width"],result["height"]),(64,32))
            self.assertEqual(path.read_bytes(),png)
            self.assertEqual(capture_owned_picker_failure("123",42,lambda _:42,path,
                                                           sample=lambda:png)["outcome"],"unavailable")
            self.assertEqual(path.read_bytes(),png)

    def test_oriented_quadrants_not_mirrored_or_flat(self):
        try:
            from PIL import Image, ImageOps
        except ImportError:
            self.skipTest("Pillow is installed by the native marked fixture job")
        fixture = Path(__file__).resolve().parents[2] / "crates/jwm_content_image/tests/fixtures/preview-oriented-quadrants.jpg"
        with Image.open(fixture) as raw:
            image = ImageOps.exif_transpose(raw).convert("RGB")
        self.assertEqual(image.size,(32,64))
        self.assertIsNotNone(quadrant_witness(image))
        self.assertIsNone(quadrant_witness(ImageOps.mirror(image)))
        self.assertIsNone(quadrant_witness(Image.new("RGB",image.size,"blue")))


if __name__ == "__main__":
    unittest.main()
