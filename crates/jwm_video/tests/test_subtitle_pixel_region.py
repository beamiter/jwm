"""Exercise the subtitle oracle without an X server or GTK."""

import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

from subtitle_pixel_region import HEIGHT, MARKERS, PATCH, WIDTH, fixture_filter, screenshot_clock, subtitle_pixels


class Screenshot:
    def __init__(self, width, height, channels=4):
        self.width, self.height, self.channels = width, height, channels
        self.stride = self.width * channels + 7
        self.pixels = bytearray(self.stride * height)

    def get_width(self):
        return self.width

    def get_height(self):
        return self.height

    def get_n_channels(self):
        return self.channels

    def get_rowstride(self):
        return self.stride

    def get_pixels(self):
        return self.pixels

    def box(self, x, y, w, h, color):
        row = bytes((*color, 255)[:self.channels]) * w
        for index in range(y, y + h):
            offset = index * self.stride + x * self.channels
            self.pixels[offset:offset + len(row)] = row

    def fixture(self, left, top, scale=1, mirror=False):
        for i, (_, x, y) in enumerate(MARKERS):
            if mirror:
                x = WIDTH - x
            color = [0] * 3
            color[i] = 255
            self.box(left + (x - PATCH // 2) * scale, top + (y - PATCH // 2) * scale,
                     PATCH * scale, PATCH * scale, color)


class SubtitleOracle(unittest.TestCase):
    def test_offset_scaled_video_counts_cue_not_sidebar(self):
        image = Screenshot(860, 420)
        image.box(0, 0, 100, 420, (255, 255, 255))
        image.fixture(120, 30, 2)
        self.assertEqual(subtitle_pixels(image), (0, (122, 32, 758, 388)))
        image.box(310, 332, 50, 10, (240, 240, 240))
        self.assertEqual(subtitle_pixels(image), (500, (122, 32, 758, 388)))

    def test_black_frame_beside_bright_ui_is_not_evidence(self):
        image = Screenshot(500, 220)
        image.box(0, 0, 100, 220, (255, 255, 255))
        with self.assertRaisesRegex(ValueError, "fiducial missing"):
            subtitle_pixels(image)

    def test_mirrored_frame_refused(self):
        image = Screenshot(500, 220)
        image.fixture(120, 20, mirror=True)
        with self.assertRaisesRegex(ValueError, "aspect or orientation"):
            subtitle_pixels(image)

    def test_unrelated_marker_is_not_silently_selected(self):
        image = Screenshot(500, 220)
        image.fixture(120, 20)
        image.box(50, 10, PATCH, PATCH, (255, 0, 0))
        with self.assertRaisesRegex(ValueError, "ambiguous"):
            subtitle_pixels(image)

    @unittest.skipUnless(shutil.which("ffmpeg"), "optional ffmpeg round-trip")
    def test_real_h264_roundtrip(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "fixture.mp4"
            subprocess.run(["ffmpeg", "-v", "error", "-filter_threads", "1", "-f", "lavfi", "-i",
                            fixture_filter(), "-t", "3", "-threads", "1", "-c:v", "libx264",
                            "-pix_fmt", "yuv420p", str(path)], check=True, timeout=15)
            for timestamp, expected in ((.2, "outside-seek"), (1.4, "early"),
                                        (2.0, "outside-seek"), (2.4, "in-cue"),
                                        (2.8, "outside-seek")):
                with self.subTest(timestamp=timestamp):
                    decoded = subprocess.check_output(
                        ["ffmpeg", "-v", "error", "-filter_threads", "1", "-i", str(path),
                         "-ss", str(timestamp), "-frames:v", "1", "-threads", "1",
                         "-f", "rawvideo", "-pix_fmt", "rgb24", "-"], timeout=15)
                    image = Screenshot(WIDTH, HEIGHT, 3)
                    self.assertEqual(len(decoded), WIDTH * HEIGHT * 3)
                    for row in range(HEIGHT):
                        src, dst = row * WIDTH * 3, row * image.stride
                        image.pixels[dst:dst + WIDTH * 3] = decoded[src:src + WIDTH * 3]
                    count, box = subtitle_pixels(image)
                    self.assertEqual((count, box), (0, (2, 2, 318, 178)))
                    self.assertEqual(screenshot_clock(image, box), expected)


if __name__ == "__main__":
    unittest.main()
