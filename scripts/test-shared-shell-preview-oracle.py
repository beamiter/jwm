#!/usr/bin/env python3
"""Offline checks for the deep acceptance fixture's captured-client oracle."""
import importlib.util
from pathlib import Path
from types import SimpleNamespace
import unittest
from PIL import Image
from fixtures.shell_screenshots import activity_center, pixel_data, screenshot_path

spec = importlib.util.spec_from_file_location(
    "shared_shell", Path(__file__).with_name("test-shared-sidebar-shell-x11.py")
)
fixture = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fixture)


class ScreenshotTests(unittest.TestCase):
    def test_activity_follows_the_free_gap_and_ignores_other_updates(self):
        before = Image.new("RGBA", (1280, 90), "#303030")
        noise = before.copy()
        for box in [(20, 12, 52, 40), (640, 20, 710, 29), (420, 46, 560, 88)]:
            noise.paste("#eeeeee", box)
        self.assertIsNone(activity_center(before, noise))
        for left in [318, 416, 800]:
            after = noise.copy()
            after.paste("#225ada", (left, 11, left + 164, 41))
            self.assertEqual(activity_center(before, after), (left + 82, 26))
            after.paste("#478832", (1000, 11, 1140, 41))
            self.assertIsNone(activity_center(before, after))

    def test_result_paths_resolve_inside_and_outside_the_repository(self):
        root = Path("/tmp/jwm")
        for name in ("artifacts/shared-shell/desktop.png", "/tmp/jwm-evidence/桌面.png"):
            with self.subTest(name=name):
                destination = root / name
                self.assertEqual(screenshot_path(destination, root), name)

    def test_legacy_and_current_pillow_preserve_rgb_thresholds(self):
        values = [(11, 11, 11), (0, 12, 0), (15, 0, 1), (0, 0, 16)]
        image = Image.new("RGB", (2, 2))
        image.putdata(values)
        for source in (image, SimpleNamespace(getdata=lambda: values)):
            pixels = pixel_data(source)
            self.assertEqual(list(pixels), values)
            self.assertEqual(sum(max(pixel) >= 12 for pixel in pixels), 3)
            self.assertEqual(sum(max(pixel) >= 16 for pixel in pixels), 1)


class PreviewOracleTests(unittest.TestCase):
    def test_unchanged_marker_does_not_count(self):
        marker = Image.new("RGB", (100, 100), (224, 48, 64))
        self.assertEqual(fixture.changed_preview_marker_pixels(marker, marker, (224, 48, 64)), 0)

    def test_unrelated_hover_or_wrong_client_damage_does_not_count(self):
        before = Image.new("RGB", (100, 100), "white")
        for color in [(0, 0, 0), (32, 192, 96), (160, 160, 160)]:
            after = Image.new("RGB", before.size, color)
            self.assertEqual(fixture.changed_preview_marker_pixels(before, after, (224, 48, 64)), 0)

    def test_only_new_matching_client_pixels_count(self):
        before = Image.new("RGB", (100, 100), "white")
        after = before.copy()
        after.paste((224, 48, 64), (0, 0, 50, 100))
        count = fixture.changed_preview_marker_pixels(before, after, (224, 48, 64))
        self.assertEqual(count, 5000)
        self.assertFalse(count > 5000)
        after.putpixel((50, 0), (224, 48, 64))
        self.assertEqual(fixture.changed_preview_marker_pixels(before, after, (224, 48, 64)), 5001)


if __name__ == "__main__":
    unittest.main()
