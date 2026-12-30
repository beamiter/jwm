#!/usr/bin/env python3
"""Offline validation of the real-frame JPEG oracle, not a GUI test."""
from pathlib import Path
import tempfile
import unittest

from PIL import Image, ImageOps
from picture_orientation_fixture import ORDER, SIZE, matches, write_fixtures


class PictureOrientationFixture(unittest.TestCase):
    def test_same_jpeg_payload_and_exact_exif_witnesses(self):
        with tempfile.TemporaryDirectory() as work:
            paths = write_fixtures(Path(work) / "images")
            payloads = []
            raws = []
            for orientation, path in paths.items():
                data = path.read_bytes()
                self.assertEqual(data[:4], b"\xff\xd8\xff\xe1")
                end = 4 + int.from_bytes(data[4:6], "big")
                payloads.append(data[:2] + data[end:])
                with Image.open(path) as stored:
                    self.assertEqual(stored.getexif()[274], orientation)
                    self.assertEqual(stored.size, SIZE)
                    raws.append(stored.tobytes())
                    rendered = ImageOps.exif_transpose(stored).convert("RGB")
                frame = Image.new("RGB", (520, 480), (44, 44, 44))
                frame.paste(rendered, (79, 103))
                self.assertTrue(matches(frame, orientation, actual_size=True))
                for other in ORDER:
                    if other != orientation:
                        self.assertFalse(matches(frame, other, actual_size=True))
                fit = rendered.resize((rendered.width * 2, rendered.height * 2))
                self.assertTrue(matches(fit, orientation, actual_size=False))
                self.assertFalse(matches(fit, orientation, actual_size=True))
                # One incorrect interior pixel or additional matching-colored
                # pixels outside the extent must not get a pass.
                corrupted = frame.copy()
                corrupted.putpixel((79 + rendered.width // 4, 103 + rendered.height // 4),
                                   (0, 0, 0))
                self.assertFalse(matches(corrupted, orientation, actual_size=True))
                stray = frame.copy()
                stray.putpixel((0, 0), rendered.getpixel((10, 10)))
                self.assertFalse(matches(stray, orientation, actual_size=True))
            self.assertEqual(len(set(payloads)), 1)
            self.assertEqual(len(set(raws)), 1)


if __name__ == "__main__":
    unittest.main()
