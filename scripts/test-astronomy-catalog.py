#!/usr/bin/env python3
"""Check reproducible catalogue generation without downloading or rendering."""
import importlib.util
import json
import math
from pathlib import Path
import unittest

from PIL import Image

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location(
    "prepare_nebulae", ROOT / "scripts/prepare-astronomy-nebulae.py"
)
prepare = importlib.util.module_from_spec(spec)
spec.loader.exec_module(prepare)


class CatalogueGeneration(unittest.TestCase):
    def setUp(self):
        self.targets = json.loads((prepare.ASSETS / "deep-sky-catalog.json").read_text())
        self.expected = (
            prepare.RUST.read_text(),
            (prepare.SHADERS / "deep_sky_catalog.glsl").read_text(),
        )

    def test_committed_cpu_and_gpu_catalogues_match(self):
        self.assertEqual(prepare.generated(self.targets), self.expected)

    def test_credit_wrap_fits_the_tour_caption_clearance(self):
        # Width breakpoints in physical pixels. Includes the original title,
        # the linked credit and the optional second line of M31's credit.
        with Image.open(prepare.ASSETS / "deep-sky-atlas.jpg") as atlas:
            for target in self.targets:
                layout, cuts = prepare.credit_layout(atlas, prepare.geometry(target))
                title, text, tail, split = layout
                left, centre, right = cuts
                self.assertTrue(0 < left <= centre <= right <= text)
                self.assertTrue(0 <= split <= tail)
                for width, rows in ((900, 3), (480, 4), (390, 5), (320, 6),
                                    (720, 3), (380, 4), (304, 5)):
                    compact = width in (720, 380, 304)
                    capacity = (width - 16) * 17 / 14 if compact else width - 32
                    parts = [text]
                    if text > capacity:
                        parts = [centre, text - centre]
                        if max(parts) > capacity:
                            parts = [left, right - left, text - right]
                    if tail:
                        parts.extend([tail] if tail <= capacity else [split, tail - split])
                    self.assertLessEqual(len(parts) + 1, rows, (target["id"], width))
                    # The shader leaves 6px margins when a segment is long.
                    available = (width - 12) * (17 / 14 if compact else 1)
                    self.assertLessEqual(max(title, *parts), available, (target["id"], width))

    def test_float_sum_algorithm_does_not_change_catalogue_bytes(self):
        # Model the interpreter's change in float summation without requiring
        # two installed Python versions or changing the process's builtins.
        prepare.sum = math.fsum
        try:
            self.assertEqual(prepare.generated(self.targets), self.expected)
        finally:
            del prepare.sum


if __name__ == "__main__":
    unittest.main()
