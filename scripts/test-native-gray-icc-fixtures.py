#!/usr/bin/env python3
"""Offscreen correctness of fixtures and independent pixel acceptance oracle."""
import importlib.util
import os
from pathlib import Path
import tempfile
import unittest
from PIL import Image, ImageDraw

spec = importlib.util.spec_from_file_location("gray_icc", Path(__file__).with_name("test-native-gray-icc.py"))
icc = importlib.util.module_from_spec(spec)
spec.loader.exec_module(icc)


class GrayFixtureTests(unittest.TestCase):
    def test_gray_profile_curve_and_alpha_all_values(self):
        profile = icc.gray_profile()
        self.assertEqual(profile[16:20], b"GRAY")
        source = Image.new("LA", (256, 1))
        source.putdata([(i, 255-i) for i in range(256)])
        result = icc.lcms_reference(source, profile)
        for i, (r, g, b, alpha) in enumerate(zip(*[iter(result.tobytes())]*4)):
            y = i/255
            expected = round(255*(12.92*y if y<=.0031308 else 1.055*y**(1/2.4)-.055))
            # LittleCMS's dark ramp output can differ by up to 10 codes
            # from the exact sRGB transfer at 1..7. The native crop oracle
            # uses the pinned decoder instead; do not relax its byte gate.
            self.assertEqual(r,g)
            self.assertEqual(g,b)
            if i >= 8 or i == 0:
                self.assertLessEqual(max(abs(v-expected) for v in (r,g,b)), 1)
            self.assertEqual(alpha, 255-i)
        binary = os.environ.get("JWM_GRAY_ICC_REFERENCE")
        if binary:
            with tempfile.TemporaryDirectory() as directory:
                path=Path(directory)/"ramp.png"
                source.save(path,icc_profile=profile)
                baseline=icc.baseline_reference(path,binary)
                for i,(r,g,b,alpha) in enumerate(zip(*[iter(baseline.tobytes())]*4)):
                    y=i/255
                    expected=round(255*(12.92*y if y<=.0031308 else 1.055*y**(1/2.4)-.055))
                    self.assertLessEqual(max(abs(v-expected) for v in (r,g,b)),1)
                    self.assertEqual(alpha,255-i)

    def test_actual_encoded_fixtures_and_same_path_replacement(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory)/"gray.png"
            for mode in ("L","LA"):
                previous = None
                for value, expected in [(64,137),(128,188)]:
                    color=icc.large_fixture(path,mode,value)
                    self.assertEqual(color,(expected,)*3)
                    self.assertGreater(abs(expected-value),12)
                    self.assertNotEqual(icc.digest(path),previous)
                    previous=icc.digest(path)
                    with Image.open(path) as source:
                        self.assertEqual(source.size,(3840,2160))
                        self.assertEqual(source.mode,mode)
                        self.assertEqual(source.info["icc_profile"][16:20],b"GRAY")
                        self.assertEqual(source.getpixel((1920,1080)),value if mode=="L" else (value,255))
            expected,border=icc.crop_fixture(path)
            self.assertEqual(expected.size,(160,120))
            self.assertEqual(border,(137,137,137))
            with Image.open(path) as source:
                self.assertEqual(icc.lcms_reference(source,source.info["icc_profile"]).tobytes(),expected.tobytes())

    def test_profiled_border_rejects_ambiguous_or_incomplete_rectangles(self):
        border=(137,137,137)
        image=Image.new("RGB",(960,680),(20,20,20))
        draw=ImageDraw.Draw(image)
        draw.rectangle((400,300,559,419),outline=border,width=2)
        draw.line((5,5,300,5),fill=border,width=1)
        self.assertEqual(icc.gallery.profiled_border_bounds(image,border),(400,300,560,420))
        self.assertEqual(icc.gallery.profiled_border_bounds(image,border,(160,120)),(400,300,560,420))
        ambiguous=image.copy()
        ImageDraw.Draw(ambiguous).rectangle((50,300,209,419),outline=border,width=2)
        self.assertIsNone(icc.gallery.profiled_border_bounds(ambiguous,border,(160,120)))
        draw.rectangle((400,330,401,370),fill=(20,20,20))
        self.assertIsNone(icc.gallery.profiled_border_bounds(image,border,(160,120)))

    def test_profiled_crop_preserves_exact_alpha_and_rejects_color_mismatch(self):
        expected=Image.new("RGBA",(3,2),(137,137,137,89))
        actual=expected.copy()
        self.assertEqual(icc.gallery.compare_profiled_crop(actual,expected),0)
        actual.putpixel((1,0),(138,137,137,89))
        with self.assertRaises(AssertionError):
            icc.gallery.compare_profiled_crop(actual,expected)
        actual.putpixel((1,0),(137,137,137,90))
        with self.assertRaises(AssertionError):
            icc.gallery.compare_profiled_crop(actual,expected)


if __name__=="__main__":
    unittest.main()
