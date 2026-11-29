#!/usr/bin/env python3
"""Offline checks for the pixel oracle and the cache evidence receipt."""
import importlib.util
import json
import os
import sys
import tempfile
import unittest
from unittest.mock import patch
from pathlib import Path

from PIL import Image, ImageOps


def script(name):
    spec = importlib.util.spec_from_file_location(name, Path(__file__).with_name(name + ".py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


pilot = script("preview-x11-pixel-pilot")
corpus = script("make-preview-benchmark-corpus")


class Receipts(unittest.TestCase):
    def test_timeout_preserves_finished_samples(self):
        def interrupted(binary, fixture, trials, scenario, emit, report):
            emit("sample", trial=1, mode="paced", elapsed_ms=17.0)
            emit("gesture", trial=2, mode="paced")
            raise RuntimeError("sample timed out")

        with tempfile.TemporaryDirectory() as tmp:
            fixture = Path(tmp)
            (fixture / "manifest.json").write_text("{}")
            report = fixture / "report"
            argv = ["pilot", sys.executable, str(fixture), "--report", str(report)]
            with (patch.object(sys, "argv", argv),
                  patch.dict(os.environ, {"DISPLAY": ":41", "JWM_FILE_PREVIEW_PRIVATE_DISPLAY": ":41"}),
                  patch.object(pilot, "xdo", return_value="1280 800"),
                  patch.object(pilot, "measure", side_effect=interrupted),
                  self.assertRaisesRegex(RuntimeError, "timed out")):
                pilot.main()
            rows = [json.loads(line) for line in (report / "events.jsonl").read_text().splitlines()]
            self.assertEqual([r["event"] for r in rows], ["run", "sample", "gesture", "status"])
            self.assertEqual(rows[-1]["status"], "failed")
            self.assertEqual((report / "manifest.json").read_text(), "{}")

    def test_marker_with_asymmetric_bars(self):
        _, size, blue = corpus.SPECS[2]
        preview = corpus.fixture_image(3, size, blue).resize((364, 273))
        surface = Image.new("RGB", (680, 440), (25, 27, 30))
        for image, matches in [(preview, True), (ImageOps.mirror(preview), False),
                               (Image.new("RGB", preview.size, blue), False)]:
            surface.paste(image, (158, 133))
            def pixel(x, y):
                return surface.getpixel((x, y))
            if matches:
                pilot.verify_large_marker(pixel, *surface.size, blue, 3)
            else:
                with self.assertRaises(RuntimeError):
                    pilot.verify_large_marker(pixel, *surface.size, blue, 3)

    def test_cache_hit_is_for_displayed_request(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "trace"
            def events(*pairs):
                return "".join(f"JWM preview trace id={n} phase={phase} elapsed_us=1\n"
                               for n, phase in pairs).encode()
            previous = events((1, "decode_end"), (1, "bound"))
            path.write_bytes(previous + events((2, "cache_hit"), (2, "bound")))
            self.assertEqual(pilot.revisit_receipt(path, len(previous)), 2)
            path.write_bytes(previous + events((2, "cache_hit"), (3, "decode_end"), (3, "bound")))
            with self.assertRaises(RuntimeError):
                pilot.revisit_receipt(path, len(previous))

    def test_same_size_rewrite_changes_decoded_color(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "large.jpg"
            alternate = Path(tmp) / "replacement.jpg"
            # Ensure more than one full JPEG comment is required.
            path.write_bytes(bytes(80_000))
            Image.new("RGB", (16, 16), (200, 42, 176)).save(alternate)
            previous = path.stat()
            pilot.rewrite_same_size(path, alternate)
            self.assertEqual((previous.st_ino, previous.st_size),
                             (path.stat().st_ino, path.stat().st_size))
            with Image.open(path) as changed, Image.open(alternate) as expected:
                self.assertEqual(changed.getpixel((8, 8)), expected.getpixel((8, 8)))


if __name__ == "__main__":
    unittest.main()
