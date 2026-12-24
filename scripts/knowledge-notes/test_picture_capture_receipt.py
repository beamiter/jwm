import os
from pathlib import Path
import socket
import tempfile
import unittest
from picture_capture_receipt import (
    inspect_picture_launch, source_version, verify_picture_row, quadrant_witness,
    video_caret_left_count,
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
