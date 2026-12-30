import hashlib
import json
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from PIL import Image
from region_viewport_pixels import HEADER, STATUS, color
from region_zoom_failure import archive_zoom_failure, witness


class ZoomFailure(unittest.TestCase):
    def frame(self, phase):
        img = Image.new("RGB", (96, HEADER + STATUS + 96))
        for dy in range(-24, 24):
            for dx in range(-24, 24):
                img.putpixel((48 + dx, HEADER + 48 + dy), color(8000 + dx, 6000 + dy, phase))
        return img

    @patch("region_zoom_failure.witness", return_value={"returncode": 0})
    def test_preserves_last_tested_wrong_source_frame(self, captures):
        frame = self.frame(0)
        with tempfile.TemporaryDirectory() as root:
            archive_zoom_failure(root, frame, 123, "11", "22", 10, None,
                                 (8000, 6000), 17, {})
            receipt = json.loads((Path(root) / "candidate-zoom-timeout.json").read_text())
            path = Path(root) / "candidate-zoom-last-tested.png"
            self.assertEqual(Image.open(path).tobytes(), frame.tobytes())
            self.assertEqual(receipt["last_tested_frame"]["sha256"], hashlib.sha256(path.read_bytes()).hexdigest())
            self.assertEqual(receipt["last_tested_capture_ns"], 123)
            self.assertEqual(receipt["last_tested_frame"]["reference_matching_patch_pixels"], 2304)
            self.assertLess(receipt["last_tested_frame"]["candidate_matching_patch_pixels"], 2304)
            self.assertEqual([call.args[1] for call in captures.call_args_list], [
                ["xdotool", "getwindowfocus"],
                ["xdotool", "getwindowgeometry", "--shell", "11"],
                ["xdotool", "getwindowgeometry", "--shell", "22"],
            ])

    @patch("region_zoom_failure.witness", return_value={"error": "TimeoutExpired"})
    def test_missing_capture_and_failed_probe_remain_explicit(self, captures):
        with tempfile.TemporaryDirectory() as root:
            archive_zoom_failure(root, None, None, "11", "22", 10, 1,
                                 (8000, 6000), 17, {})
            receipt = json.loads((Path(root) / "candidate-zoom-timeout.json").read_text())
            self.assertIsNone(receipt["last_tested_frame"])
            self.assertEqual(receipt["primary_returncode"], 1)
            self.assertEqual(receipt["candidate_geometry_after_timeout"]["error"], "TimeoutExpired")
            self.assertFalse((Path(root) / "candidate-zoom-last-tested.png").exists())
            self.assertEqual(captures.call_count, 3)

    @patch("region_zoom_failure.subprocess.run")
    def test_probe_timeout_and_bounded_output(self, run):
        run.side_effect = subprocess.TimeoutExpired("xdotool", 2)
        self.assertEqual(witness({}, ["xdotool", "getwindowfocus"]), {"error": "TimeoutExpired"})
        self.assertEqual(run.call_args.kwargs["timeout"], 2)
        run.side_effect = None
        run.return_value = subprocess.CompletedProcess([], 1, b"x" * 5000, b"y" * 2000)
        receipt = witness({}, ["xdotool", "getwindowfocus"])
        self.assertEqual(receipt["returncode"], 1)
        self.assertEqual(len(receipt["stdout"]), 2048)
        self.assertEqual(len(receipt["stderr"]), 512)


if __name__ == "__main__":
    unittest.main()
