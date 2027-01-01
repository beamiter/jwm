#!/usr/bin/env python3
"""Offscreen fixture and packet checks, not a GUI run."""
import importlib.util
from pathlib import Path
import tempfile
import unittest
from PIL import Image

spec=importlib.util.spec_from_file_location("rgba",Path(__file__).with_name("test-native-sse-cairo.py"))
rgba=importlib.util.module_from_spec(spec)
spec.loader.exec_module(rgba)

class RgbaFixtures(unittest.TestCase):
    def test_layout_and_independent_pixels(self):
        with tempfile.TemporaryDirectory() as d:
            path=Path(d)/"rgba.png"
            for mode in rgba.BANDS:
                original=rgba.fixture(path,mode)
                with Image.open(path) as image:
                    self.assertEqual(image.mode,"RGBA")
                    self.assertEqual(image.size,rgba.SIZE)
                    self.assertEqual(image.tobytes(),original.tobytes())
                    for i,color in enumerate(rgba.BANDS[mode]):
                        self.assertEqual(image.getpixel((i*768+384,1080)),color)
                small=rgba.fixture(path,mode,rgba.PACKED_SIZE)
                self.assertLess(len(small.tobytes()),4*1024*1024)
    def test_worker_oracle_rejects_bad_packet(self):
        for mode in rgba.BANDS:
            good=rgba.packet_oracle(mode)
            self.assertEqual(rgba.check_packet(good,mode),rgba.digest(good))
            for bad in (good[:-1],good[:4]+b"\0"*4+good[8:]):
                with self.assertRaises(AssertionError):rgba.check_packet(bad,mode)
            bad=bytearray(good);bad[12]^=1
            with self.assertRaises(AssertionError):rgba.check_packet(bad,mode)
    def test_backing_pixel_witness(self):
        bg=(17,25,36)
        mixed=rgba.BANDS["mixed"]
        valid=[[tuple(c*a//255+(b*(255-a)+127)//255 for c,b in zip((r,g,b),bg))]*81
               for r,g,b,a in mixed]
        self.assertTrue(rgba.check_patches(valid,"mixed"))
        self.assertFalse(rgba.check_patches([[bg]*81]*5,"mixed"))
        for i in (1,2,4):
            bad=[row.copy() for row in valid];bad[i][40]=(0,0,0)
            self.assertFalse(rgba.check_patches(bad,"mixed"))
        opaque=[[color[:3]]*81 for color in rgba.BANDS["opaque"]]
        self.assertTrue(rgba.check_patches(opaque,"opaque"))
        opaque[4][80]=(0,0,0)
        self.assertFalse(rgba.check_patches(opaque,"opaque"))

if __name__=="__main__":unittest.main()
