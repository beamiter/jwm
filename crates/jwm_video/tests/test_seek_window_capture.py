import sys
import unittest
from pathlib import Path

from PIL import Image, ImageDraw
from seek_window_capture import decode_ximage, ximage_format

sys.path.insert(0, str(Path(__file__).resolve().parents[3] / "scripts/knowledge-notes"))
from video_frame_witness import frame_id


def metadata(width=320, height=180, order=0, bpp=32):
    stride = (width * (bpp // 8) + 3) // 4 * 4
    return dict(width=width, height=height, xoffset=0, format=2, byte_order=order,
                bitmap_unit=32, bitmap_bit_order=order, bitmap_pad=32, depth=24,
                bytes_per_line=stride, bits_per_pixel=bpp, red_mask=0xff0000,
                green_mask=0xff00, blue_mask=0xff)


class WindowCaptureDecodeTests(unittest.TestCase):
    def test_all_marker_values_remain_exact(self):
        for frame in range(100):
            with Image.new("RGB", (320, 180)) as original:
                draw = ImageDraw.Draw(original)
                for color, x, y in (("red", 32, 24), ("lime", 264, 48), ("blue", 56, 112)):
                    draw.rectangle((x-12, y-12, x+11, y+11), fill=color)
                for source in (0, 1):
                    bits = [(frame >> i) & 1 for i in range(7)] + [source]
                    bits.append(sum(bits) % 2)
                    for i, bit in enumerate(bits):
                        x = 99+14*i
                        draw.rectangle((x, 68, x+11, 79), fill="magenta" if bit else "cyan")
                    # Channel ordering and bit/padding conversion are exact;
                    # the same old geometry+parity oracle reads each decode.
                    for order, rawmode in ((0, "BGRX"), (1, "XRGB")):
                        raw = original.tobytes("raw", rawmode)
                        with decode_ximage(raw, metadata(order=order)) as decoded:
                            self.assertEqual(original.tobytes(), decoded.tobytes())
                            self.assertEqual(frame_id(decoded), (frame, source))

    def test_padded_24bit_rows(self):
        m = metadata(width=3, height=2, bpp=24)
        raw = bytes([3, 2, 1, 6, 5, 4, 9, 8, 7, 123, 123, 123] * 2)
        self.assertEqual(decode_ximage(raw, m).tobytes(), bytes(range(1, 10))*2)

    def test_invalid_geometry_layout_and_length_are_rejected(self):
        for changes in (dict(width=1281), dict(height=901), dict(xoffset=1),
                        dict(format=1), dict(byte_order=2), dict(red_mask=0xff00),
                        dict(bytes_per_line=1), dict(depth=16)):
            with self.subTest(changes=changes), self.assertRaises(ValueError):
                ximage_format({**metadata(), **changes})
        with self.assertRaises(ValueError):
            decode_ximage(b"short", metadata())
