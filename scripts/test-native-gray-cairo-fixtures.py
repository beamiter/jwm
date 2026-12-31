#!/usr/bin/env python3
"""Offscreen acceptance checks; these do not open a display."""
import importlib.util
from pathlib import Path
import tempfile
import unittest
from PIL import Image

spec = importlib.util.spec_from_file_location("gray", Path(__file__).with_name("test-native-gray-cairo.py"))
gray = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gray)


class GrayCairoFixtures(unittest.TestCase):
    def test_source_layout_and_bands(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory)/"gray.png"
            for mode in gray.BANDS:
                actual = gray.fixture(path, mode)
                with Image.open(path) as decoded:
                    self.assertEqual(decoded.tobytes(), actual.tobytes())
                    self.assertEqual(decoded.mode, mode)
                    self.assertEqual(decoded.size, gray.SIZE)
                    for i, (luma, alpha) in enumerate(gray.BANDS[mode]):
                        self.assertEqual(decoded.getpixel((i*768+384,1080)),
                                         luma if mode == "L" else (luma, alpha))
                packed = gray.fixture(path, mode, gray.PACKED_SIZE)
                self.assertLess(len(packed.tobytes()), 4*1024*1024)
                self.assertEqual(packed.size, gray.PACKED_SIZE)

    def test_full_worker_oracle_rejects_bad_geometry_hidden_and_partial_alpha(self):
        for mode in gray.BANDS:
            good = gray.packet_oracle(mode)
            self.assertEqual(gray.check_packet(good, mode), gray.digest(good))
            with self.assertRaises(AssertionError):
                gray.check_packet(good[:-1], mode)
            with self.assertRaises(AssertionError):
                gray.check_packet(good[:4]+b"\0\0\0\0"+good[8:], mode)
            bad = bytearray(good)
            bad[12] ^= 1
            with self.assertRaises(AssertionError):
                gray.check_packet(bad, mode)

    def test_surface_samples_reject_placeholder_wrong_alpha_and_missing_pixel(self):
        background = (17, 25, 36)
        bands = gray.BANDS["LA"]
        valid = [[tuple(l*a//255 + (bg*(255-a)+127)//255 for bg in background)]*81
                 for l,a in bands]
        self.assertTrue(gray.check_patches(valid, "LA"))
        self.assertFalse(gray.check_patches([[background]*81]*5, "LA"))
        for band in (1,2,4):
            wrong = [patch.copy() for patch in valid]
            wrong[band][40] = (0,0,0)
            self.assertFalse(gray.check_patches(wrong, "LA"))
        valid[0].pop()
        self.assertFalse(gray.check_patches(valid, "LA"))
        opaque = [[(l,l,l)]*81 for l,a in gray.BANDS["L"]]
        self.assertTrue(gray.check_patches(opaque, "L"))
        opaque[4][80] = (185,184,184)
        self.assertFalse(gray.check_patches(opaque, "L"))


if __name__ == "__main__":
    unittest.main()
