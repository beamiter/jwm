import hashlib
from pathlib import Path
import tempfile
import unittest

from PIL import Image
from region_viewport_pixels import HEADER, STATUS, archive_pan, color, full_pixel_oracle, inspect_frame, patches, refusal_oracle


class ViewportPixels(unittest.TestCase):
    size = (960, 680)
    center = (8600, 6000)

    def painted(self, phase=17):
        width, height = self.size
        # Construct the expected image from the original 1:1 center oracle,
        # independent of the tile patch/intersection routine being tested.
        x0, y0 = width // 2, HEADER + (height - HEADER - STATUS) // 2
        values = bytes(
            channel
            for y in range(HEADER, height - STATUS)
            for x in range(width)
            for channel in color(self.center[0] + x-x0, self.center[1] + y-y0, phase)
        )
        frame = Image.new("RGB", self.size)
        image = Image.frombytes("RGB", (width, height - HEADER - STATUS), values)
        frame.paste(image, (0, HEADER))
        return frame

    def test_full_oracle_rejects_wrong_image_and_checks_viewport_edges(self):
        matches = full_pixel_oracle(self.size, self.center, 17)
        frame = self.painted()
        self.assertTrue(matches(frame))
        frame.putpixel((0, HEADER - 1), (255, 255, 255))
        self.assertTrue(matches(frame), "chrome must not affect the image check")
        self.assertFalse(full_pixel_oracle(self.size, self.center, 18)(frame))
        for dx, dy in ((251, -251), (-251, 251)):
            wrong_center = (self.center[0] + dx, self.center[1] + dy)
            self.assertFalse(full_pixel_oracle(self.size, wrong_center, 17)(frame))
            self.assertTrue(inspect_frame(frame, wrong_center, 17)[1])
        for coordinate in ((0, HEADER), (959, 679 - STATUS)):
            mutated = frame.copy()
            r, g, b = mutated.getpixel(coordinate)
            mutated.putpixel(coordinate, (r ^ 255, g, b))
            self.assertFalse(matches(mutated), coordinate)
        with self.assertRaises(ValueError):
            matches(frame.convert("RGBA"))
        with self.assertRaises(ValueError):
            matches(frame.resize((958, 680)))

    def test_known_six_cells_from_one_frame_and_wrong_source(self):
        frame = self.painted()
        cells, missing = inspect_frame(frame, self.center, 17)
        self.assertEqual(cells, [(x, y) for y in (11, 12) for x in (15, 16, 17)])
        self.assertFalse(missing)
        self.assertEqual(inspect_frame(frame, self.center, 16)[1], cells)
        self.assertEqual(inspect_frame(frame, (8000, 6000), 17)[1],
                         inspect_frame(frame, (8000, 6000), 17)[0])

    def test_off_center_tile_missing_even_when_old_center_matches(self):
        frame = self.painted()
        missing_cell = (17, 12)
        for key, _, (x, y), (w, h) in patches(self.size, self.center):
            if key == missing_cell:
                frame.paste((0, 0, 0), (x, y, x+w, y+h))
        for dy in range(-24, 24):
            for dx in range(-24, 24):
                self.assertEqual(frame.getpixel((480+dx, 378+dy)),
                                 color(8600+dx, 6000+dy, 17))
        self.assertEqual(inspect_frame(frame, self.center, 17)[1], [missing_cell])

    def test_archive_is_the_frame_that_passed(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "pan.png"
            self.assertIsNone(archive_pan(self.painted(16), self.center, 17, path))
            self.assertFalse(path.exists())
            original = self.painted()
            proof = archive_pan(original, self.center, 17, path)
            self.assertEqual(proof["png_sha256"], hashlib.sha256(path.read_bytes()).hexdigest())
            self.assertEqual(len(proof["cells"]), 6)
            with Image.open(path) as archived:
                self.assertEqual(archived.tobytes(), original.tobytes())

    def test_refusal_requires_same_message_and_every_viewport_pixel(self):
        frame = Image.new("RGB", self.size, (3, 4, 5))
        x0, y0 = 480, 378
        # Colored subpixel antialiasing is valid; the old near-gray check
        # would reject this same correct refusal.
        frame.paste((7, 47, 96), (x0-115, y0-8, x0+115, y0+8))
        matches = refusal_oracle(frame, (8600, 2250))
        self.assertEqual(matches(frame), (True, 0))
        blank = Image.new("RGB", self.size, (3, 4, 5))
        self.assertFalse(matches(blank)[0])
        with self.assertRaises(ValueError):
            refusal_oracle(blank, (8600, 2250))
        wrong = frame.copy()
        wrong.putpixel((0, HEADER), (123, 45, 67))
        self.assertFalse(matches(wrong)[0])
        with self.assertRaises(ValueError):
            refusal_oracle(wrong, (8600, 2250))
        stale = frame.copy()
        stale.putpixel((x0, y0), color(8600, 2250))
        self.assertEqual(matches(stale), (False, 1))
        chrome = frame.copy()
        chrome.putpixel((0, 0), (255, 255, 255))
        self.assertEqual(matches(chrome), (True, 0))
        with self.assertRaises(ValueError):
            matches(frame.resize((958, 680)))

    def test_rejects_invalid_geometry(self):
        with self.assertRaises(ValueError):
            list(patches((960, 681), self.center))
        with self.assertRaises(ValueError):
            list(patches(self.size, (10, 10)))
        with self.assertRaises(ValueError):
            inspect_frame(Image.new("L", self.size), self.center)


if __name__ == "__main__":
    unittest.main()
