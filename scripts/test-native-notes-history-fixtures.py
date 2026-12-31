#!/usr/bin/env python3
"""Offline controls for generated history fixtures and modal pixel gates."""
import hashlib
import importlib.util
from pathlib import Path
import tempfile
import unittest
from PIL import Image, ImageDraw

spec = importlib.util.spec_from_file_location("history", Path(__file__).with_name("test-native-notes-history.py"))
history = importlib.util.module_from_spec(spec)
spec.loader.exec_module(history)


class FixtureTests(unittest.TestCase):
    def test_exact_history_shape_and_digests(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)/"notes"
            path, expected = history.create_fixture(root,128,16)
            original = history.inventory(root)
            self.assertEqual(len(original),2048)
            self.assertEqual(sum("/.pending-" in name for name in original),127)
            self.assertEqual(path.read_bytes(),history.CURRENT)
            self.assertIn(b"version 0014",expected[1])
            self.assertTrue(expected[1].startswith(b"\xef\xbb\xbf"))
            self.assertEqual(expected[1].count(b"\r\n"),2)
            self.assertTrue(all(name.endswith(value+".v") for name,value in original.items()))
            self.assertTrue(all((root/name).stat().st_mode & 0o777 == 0o600 for name in original))
            key="p-"+hashlib.sha256(b"target.txt").hexdigest()
            self.assertEqual(len(list((root/".jwm-history"/key).glob("*.v"))),16)

    def test_full_row_witness_rejects_wrong_or_ambiguous_selection(self):
        samples=[[history.PANEL]*3 for _ in range(4)]
        samples[1]=[history.SELECT]*3
        self.assertTrue(history.row_matches(samples,1))
        self.assertFalse(history.row_matches(samples,0))
        samples[0]=[history.SELECT]*3
        self.assertFalse(history.row_matches(samples,1))
        samples[0]=[history.PANEL]*3
        samples[1][2]=history.PANEL
        self.assertFalse(history.row_matches(samples,1))

    def test_modal_pixel_gate_rejects_empty_preview(self):
        image=Image.new("RGB",history.SIZE,history.PANEL)
        draw=ImageDraw.Draw(image)
        draw.rectangle((680,203,760,203),fill=history.SELECT)
        with self.assertRaises(AssertionError):
            history.check_modal(image,0)
        draw.rectangle((190,350,220,358),fill=(210,210,210))
        first=history.check_modal(image,0)
        draw.rectangle((190,350,220,358),fill=history.PANEL)
        draw.rectangle((190,360,230,368),fill=(210,210,210))
        second=history.check_modal(image,0)
        self.assertNotEqual(first[1],second[1])
        with self.assertRaises(AssertionError):
            history.check_modal(image,1)


if __name__=="__main__":
    unittest.main()
