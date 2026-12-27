#!/usr/bin/env python3
"""Offline negative controls for native opaque PNG comparison receipts."""
import importlib.util
import json
import tempfile
import unittest
from pathlib import Path

from PIL import Image

HERE = Path(__file__).resolve().parent


def load(name):
    spec = importlib.util.spec_from_file_location(name, HERE / (name + ".py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


paired = load("preview-png-paired")
pilot = load("preview-x11-pixel-pilot")


def trace():
    details = {"read_end": "bytes=100",
               "decode_end": "backend=png source=3840x2160 output=640x360 decode_us=10 resize_us=20",
               "before_paint": "frame=1", "after_paint": "frame=1"}
    return "\n".join(f"JWM preview trace id=1 phase={phase} elapsed_us={i*100} {details.get(phase, '')}"
                     for i, phase in enumerate(paired.TIMELINE))


class PngPaired(unittest.TestCase):
    def test_fixture_modes_envelope_and_marker(self):
        with tempfile.TemporaryDirectory() as directory:
            for layout in paired.COLORS:
                root = Path(directory) / layout
                paired.fixture(root, layout)
                images, entries = pilot.verified_fixture(root)
                item = entries[2]
                self.assertEqual(item["size"], list(paired.SIZE))
                self.assertLessEqual(item["bytes"], paired.corpus.BYTE_LIMIT)
                with Image.open(images / item["name"]) as image:
                    self.assertEqual(image.mode, "L" if layout == "gray" else "RGB")
                    preview = image.convert("RGB").resize((640, 360))
                surface = Image.new("RGB", (720, 480), (25, 27, 30))
                surface.paste(preview, (40, 60))
                pilot.verify_large_marker(lambda x, y: surface.getpixel((x, y)), *surface.size, item["center_rgb"], 3)

    def test_initial_decode_not_cache_or_original(self):
        self.assertEqual(paired.first_decode(trace()), {"output": [640, 360], "decode_us": 10, "resize_us": 20,
                          "decode_resize_us": 30, "queue_to_worker_us": 100,
                          "worker_us": 300, "worker_to_main_us": 100, "main_to_bound_us": 100,
                          "bound_to_before_paint_us": 100, "paint_us": 100,
                          "queued_to_after_paint_us": 800})
        for wrong in [
            trace().replace("worker_start elapsed_us=100", "worker_start elapsed_us=900"),
            trace().replace("before_paint elapsed_us=700", "before_paint elapsed_us=500"),
            trace().replace("id=1 phase=worker_end", "id=2 phase=worker_end"),
            trace() + "\nJWM preview trace id=1 phase=before_paint elapsed_us=700 frame=1",
            trace().replace("backend=png", "backend=jpeg"),
            trace().replace("resize_us=20", "resize_us=-20"),
            trace().replace("output=640x360", "output=3840x2160"),
            trace().replace("source=3840x2160", "source=640x360"),
            trace().replace("id=1 phase=after_paint", "id=2 phase=after_paint"),
            trace().replace("phase=read_end", "phase=cache_hit"),
            trace() + "\nJWM preview trace id=1 phase=disk_cache_hit elapsed_us=1 ",
            trace() + "\nJWM preview trace id=1 phase=prefetch_hit elapsed_us=1 ",
        ]:
            with self.assertRaises(ValueError):
                paired.first_decode(wrong)

    def test_summary_demands_same_supported_rgb_geometry_and_separate_stages(self):
        from unittest.mock import patch
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for variant in paired.SEQUENCE:
                (root / variant).write_bytes(variant.encode())
            def sample(w, h):
                return {"ms": 50, "output": [w, h], "decode_us": 10,
                        "resize_us": 20, "decode_resize_us": 30,
                        **{name + "_us": 100 for name in paired.INTERVALS}}
            valid = [sample(768, 432)] * 3
            with patch.object(paired, "receipt", return_value=valid):
                summary = paired.summary(root)
            for variant in paired.SEQUENCE:
                v = summary["rgb"][variant]
                self.assertEqual(v["n"], 6)
                self.assertEqual(v["decode_ms"], {"p50": .01, "p95": .01})
                self.assertEqual(v["resize_ms"], {"p50": .02, "p95": .02})
                for stage in paired.INTERVALS:
                    self.assertEqual(v[stage + "_ms"], {"p50": .1, "p95": .1})
            for wrong in ([sample(480, 270)] * 3, [sample(769, 432)] * 3):
                with patch.object(paired, "receipt", return_value=wrong):
                    with self.assertRaises(ValueError):
                        paired.summary(root)
            with patch.object(paired, "receipt", return_value=[valid[0], valid[1], sample(960, 540)]):
                with self.assertRaises(ValueError):
                    paired.summary(root)

    def test_receipt_rejects_missing_image_and_trial(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            manifest = root / "manifest.json"
            image = {"name": "03-large-opaque.png", "center_rgb": [146, 146, 146]}
            manifest.write_text(json.dumps({"images": [{}, {}, image]}))
            report = root / "report"
            report.mkdir()
            (report / "manifest.json").write_bytes(manifest.read_bytes())
            rows = [dict(event="run", schema=1, scenario="large", trials=3,
                         binary_sha256="abc", backend="x11", renderer="cairo",
                         geometry="1280 800", prefetch="0", trace="1")]
            for i in range(1, 4):
                for mode, body in (("fresh-large", image["name"]), ("away", "04-yellow.png"),
                                   ("revisit-large", image["name"])):
                    rows.append(dict(event="sample", mode=mode, body=body, trial=i, elapsed_ms=50))
                rows.append(dict(event="verified_cache_hit", trial=i, body=image["name"]))
                (report / f"trial-{i}.stderr").write_text(trace())
            rows.append(dict(event="status", status="passed"))
            log = report / "events.jsonl"
            def write():
                log.write_text("\n".join(map(json.dumps, rows)))
            write()
            self.assertEqual(len(paired.receipt(report, manifest, "abc", "gray")), 3)
            rows[1]["body"] = "wrong.png"
            write()
            with self.assertRaises(ValueError):
                paired.receipt(report, manifest, "abc", "gray")
            rows[1]["body"] = image["name"]
            rows.pop(1)
            write()
            with self.assertRaises(ValueError):
                paired.receipt(report, manifest, "abc", "gray")


if __name__ == "__main__":
    unittest.main()
