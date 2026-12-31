#!/usr/bin/env python3
"""Display-independent negative controls for the native Original receipt."""
import importlib.util
from pathlib import Path
import tempfile
import unittest
from PIL import Image

spec=importlib.util.spec_from_file_location("original",Path(__file__).with_name("preview-packed-original.py"))
original=importlib.util.module_from_spec(spec)
spec.loader.exec_module(original)


def trace():
    return "\n".join(f"JWM preview trace id=19 phase={phase} elapsed_us={i*10} {details}".rstrip()
                     for i,(phase,details) in enumerate([
        ("queued","mode=original"), ("worker_start",""), ("read_end","bytes=42"),
        ("decode_end","backend=png source=3840x2160 output=3840x2160 streamed=false decode_us=23"),
        ("worker_end",""), ("main_received",""), ("bound",""), ("before_paint","frame=4"), ("after_paint","frame=4")]))


class Original(unittest.TestCase):
    def test_exact_receipt_and_wrong_work(self):
        good=trace()
        self.assertEqual(original.original_receipt(good),{
            "request_id":"19","source":[3840,2160],"output":[3840,2160],"decode_us":23,"queued_to_after_paint_us":80})
        for bad in (good.replace("mode=original","mode=fit"),
                    good.replace("output=3840x2160","output=720x400"),
                    good.replace("streamed=false","streamed=true"),
                    good.replace("backend=png","backend=libjpeg"),
                    good.replace("phase=after_paint","phase=before_paint"),
                    good.replace("elapsed_us=80","elapsed_us=1"),
                    good+"\n"+good,
                    good+"\nJWM preview trace id=19 phase=cache_hit elapsed_us=30",
                    good+"\nJWM preview trace id=19 phase=stale elapsed_us=90"):
            with self.subTest(bad=bad):
                with self.assertRaises(ValueError):
                    original.original_receipt(bad)

    def test_exact_patch(self):
        rgb=(31,167,83)
        pixel=(31<<16)|(167<<8)|83
        self.assertTrue(original.match_patch([pixel]*81,rgb))
        self.assertFalse(original.match_patch([pixel]*80,rgb))
        self.assertFalse(original.match_patch([pixel]*80+[pixel+1],rgb))

    def test_fixture_geometry_mode_and_distinct_markers(self):
        with tempfile.TemporaryDirectory() as raw:
            for layout,(mode,large,fit,_,_) in original.LAYOUTS.items():
                root=Path(raw)/layout
                digest=original.fixture(root,layout)
                self.assertEqual(set(digest),{"01-source.png","02-next.png"})
                image=root/"01-source.png"
                self.assertEqual(digest[image.name],original.sha(image))
                with Image.open(image) as im:
                    self.assertEqual(im.mode,mode)
                    self.assertEqual(im.size,(3840,2160))
                    self.assertEqual(im.getpixel((360,1000)),large)
                    self.assertEqual(im.getpixel((1920,1000)),fit)
                    self.assertNotEqual(large,fit)
                    if mode=="LA":
                        self.assertEqual(im.getpixel((3100,500)),(231,0))
                        self.assertEqual(im.getpixel((3300,500)),(129,127))

if __name__=="__main__":
    unittest.main()
