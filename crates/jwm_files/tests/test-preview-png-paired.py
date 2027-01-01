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
    def test_allocation_receipt_is_scoped_bounded_and_optional(self):
        def event(phase, us, detail="", rid=1):
            return f"JWM preview trace id={rid} phase={phase} elapsed_us={us} {detail}"
        ready = event("fit_ready", 60, "width=640 height=384")
        admitted = event("worker_admitted", 70)
        required = "\n".join((trace(), ready, admitted))
        result = paired.allocation_receipt(required)
        self.assertEqual(result["queue_to_ready_us"], 60)
        self.assertEqual(result["ready_to_admitted_us"], 10)
        self.assertEqual(result["admitted_to_worker_us"], 30)
        self.assertIsNone(result["fit_wait"])
        self.assertIsNone(result["fit_notice"])
        optional = "\n".join((required, event("fit_wait", 2),
                              event("fit_notice", 50, "width=704 height=448"),
                              event("fit_ready", 99, "width=64 height=64", rid=2)))
        result = paired.allocation_receipt(optional)
        self.assertEqual(result["fit_wait"], {"queue_us": 2, "until_ready_us": 58})
        self.assertEqual(result["fit_notice"], {"queue_us": 50, "until_ready_us": 10,
                                               "bucket": [704, 448]})
        for wrong in (trace(), required + "\n" + ready,
                      required.replace("width=640 height=384", "width=576 height=384"),
                      required.replace("width=640 height=384", "width=641 height=384"),
                      required.replace("elapsed_us=70", "elapsed_us=105"),
                      required + "\n" + event("fit_notice", 90, "width=640 height=384"),
                      required + "\n" + event("fit_wait", 3) + "\n" + event("fit_wait", 4)):
            with self.subTest(wrong=wrong), self.assertRaises(ValueError):
                paired.allocation_receipt(wrong)
        # Even complete admission records cannot waive an original gate.
        with self.assertRaises(ValueError):
            paired.allocation_receipt(required.replace("phase=after_paint", "phase=stale"))

    def test_paired_admission_summary_requires_candidate_only(self):
        from unittest.mock import patch
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for variant in paired.SEQUENCE:
                (root / variant).write_bytes(variant.encode())
            baseline = dict(paired.first_decode(trace()), output=[768, 432], ms=50,
                            **{f"observer_{name}_ns": 12_500_000 for name in paired.OBSERVER})
            def receipt(report, manifest, digest, layout, allocation=False):
                candidate = report.name.endswith(("-2", "-3"))
                self.assertEqual(allocation, candidate)
                row = dict(baseline)
                if allocation:
                    row["allocation"] = {
                        "queue_to_ready_us": 40, "ready_to_admitted_us": 10,
                        "admitted_to_worker_us": 20, "fit_wait": None,
                        "fit_notice": {"until_ready_us": 5},
                    }
                return [row] * 3
            with patch.object(paired, "receipt", side_effect=receipt):
                result = paired.summary(root, square_gray=True, allocation=True)
            for row in result.values():
                self.assertNotIn("allocation_ms", row["baseline"])
                actual = row["candidate"]["allocation_ms"]
                self.assertEqual(actual["queue_to_ready"], {"p50": .04, "p95": .04})
                self.assertEqual(actual["fit_wait_until_ready"],
                                 {"n": 0, "missing": 6, "p50": None, "p95": None})
                self.assertEqual(actual["fit_notice_until_ready"],
                                 {"n": 6, "missing": 0, "p50": .005, "p95": .005})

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

    def test_large_square_streaming_requires_exact_source_and_8x_fit(self):
        from unittest.mock import patch
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for layout in paired.LARGE_SQUARE_LAYOUTS:
                paired.fixture(root / layout, layout)
                images, entries = pilot.verified_fixture(root / layout)
                item = entries[2]
                self.assertEqual(item["size"], [1792, 3584])
                self.assertLessEqual(item["bytes"], paired.corpus.BYTE_LIMIT)
                with Image.open(images / item["name"]) as image:
                    self.assertEqual(image.mode, {"gray-square8":"L","gray-alpha-square8":"LA","rgb-square8":"RGB","rgba-square8":"RGBA"}[layout])
                    for header in (64, 80, 120, 144):
                        surface = Image.new("RGB", (800, 480), (25, 27, 30))
                        height = surface.height - header
                        width = image.width * height // image.height
                        preview = image.convert("RGBA").resize((width, height), Image.Resampling.BOX)
                        surface.paste(preview, ((800-width)//2, header), preview.getchannel("A"))
                        pixel = lambda x,y: surface.getpixel((x,y))
                        bounds = pilot.verify_large_marker(pixel, *surface.size, item["center_rgb"], 3)
                        if layout in paired.ALL_ALPHA:
                            pilot.alpha_pixels(pixel,bounds)
            source_trace = trace().replace("3840x2160","1792x3584").replace("640x360","224x448")
            got = paired.first_decode(source_trace, paired.LARGE_SQUARE_SIZE, streaming=False)
            with self.assertRaises(ValueError):
                paired.first_decode(source_trace, paired.LARGE_SQUARE_SIZE, streaming=True)
            streamed = source_trace.replace("backend=png","backend=png streamed=true")
            self.assertEqual(paired.first_decode(streamed,paired.LARGE_SQUARE_SIZE,streaming=True)["output"],[224,448])
            for variant in paired.SEQUENCE:
                (root / variant).write_bytes(variant.encode())
            sample = dict(got, ms=50,
                          **{f"observer_{name}_ns": 12_500_000 for name in paired.OBSERVER})
            def receipt(report, manifest, digest, layout, streaming=None):
                self.assertEqual(streaming, report.name.endswith(("-2","-3")))
                return [sample] * 3
            with patch.object(paired,"receipt",side_effect=receipt):
                result=paired.summary(root,large_square_streaming=True)
                self.assertEqual(set(result),set(paired.LARGE_SQUARE_LAYOUTS))
                sample["output"]=[224,447]
                with self.assertRaises(ValueError):
                    paired.summary(root,large_square_streaming=True)

    def test_additional_square_streaming_requires_exact_source_and_10x_fit(self):
        from unittest.mock import patch
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for layout in paired.ADDITIONAL_SQUARE_LAYOUTS:
                paired.fixture(root / layout, layout)
                images, entries = pilot.verified_fixture(root / layout)
                item = entries[2]
                self.assertEqual(item["size"], [1800, 4480])
                self.assertLessEqual(item["bytes"], paired.corpus.BYTE_LIMIT)
                with Image.open(images / item["name"]) as image:
                    self.assertEqual(image.mode, {"gray-square10":"L","gray-alpha-square10":"LA","rgb-square10":"RGB","rgba-square10":"RGBA"}[layout])
                    for header in (64, 80, 120, 144):
                        surface = Image.new("RGB", (800, 480), (25, 27, 30))
                        height = surface.height - header
                        width = image.width * height // image.height
                        preview = image.convert("RGBA").resize((width, height), Image.Resampling.BOX)
                        surface.paste(preview, ((800-width)//2, header), preview.getchannel("A"))
                        pixel = lambda x,y: surface.getpixel((x,y))
                        bounds = pilot.verify_large_marker(pixel, *surface.size, item["center_rgb"], 3)
                        if layout in paired.ALL_ALPHA:
                            pilot.alpha_pixels(pixel,bounds)
            source_trace = trace().replace("3840x2160","1800x4480").replace("640x360","180x448")
            got = paired.first_decode(source_trace, paired.ADDITIONAL_SQUARE_SIZE, streaming=False)
            with self.assertRaises(ValueError):
                paired.first_decode(source_trace, paired.ADDITIONAL_SQUARE_SIZE, streaming=True)
            streamed = source_trace.replace("backend=png","backend=png streamed=true")
            self.assertEqual(paired.first_decode(streamed,paired.ADDITIONAL_SQUARE_SIZE,streaming=True)["output"],[180,448])
            for variant in paired.SEQUENCE:
                (root / variant).write_bytes(variant.encode())
            sample = dict(got, ms=50,
                          **{f"observer_{name}_ns": 12_500_000 for name in paired.OBSERVER})
            def receipt(report, manifest, digest, layout, streaming=None):
                self.assertEqual(streaming, report.name.endswith(("-2","-3")))
                return [sample] * 3
            with patch.object(paired,"receipt",side_effect=receipt):
                result=paired.summary(root,additional_square_streaming=True)
                self.assertEqual(set(result),set(paired.ADDITIONAL_SQUARE_LAYOUTS))
                sample["output"]=[180,447]
                with self.assertRaises(ValueError):
                    paired.summary(root,additional_square_streaming=True)

    def test_simd_square_requires_both_streamed_and_exact_fit(self):
        from unittest.mock import patch
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            outputs = {"rgba-square8": (224, 448), "rgba-square12": (128, 448)}
            for layout in outputs:
                paired.fixture(root / layout, layout)
                images, entries = pilot.verified_fixture(root / layout)
                item = entries[2]
                self.assertEqual(item["size"], list(paired.source_size(layout)))
                self.assertLessEqual(item["bytes"], paired.corpus.BYTE_LIMIT)
                self.assertTrue(item["rgba_alpha"])
                with Image.open(images / item["name"]) as image:
                    self.assertEqual(image.mode, "RGBA")
                    for header in (64, 80, 120, 144):
                        surface = Image.new("RGB", (800, 480), (25, 27, 30))
                        height = surface.height - header
                        width = image.width * height // image.height
                        preview = image.resize((width, height), Image.Resampling.BOX)
                        surface.paste(preview, ((800-width)//2, header), preview.getchannel("A"))
                        pixel = lambda x,y: surface.getpixel((x,y))
                        bounds = pilot.verify_large_marker(pixel, *surface.size, item["center_rgb"], 3)
                        pilot.alpha_pixels(pixel,bounds)
            for variant in paired.SEQUENCE:
                (root / variant).write_bytes(variant.encode())
            def receipt(report, manifest, digest, layout, streaming=None):
                self.assertIs(streaming, True)
                src = "x".join(map(str,paired.source_size(layout)))
                dst = "x".join(map(str,outputs[layout]))
                source_trace = trace().replace("3840x2160",src).replace("640x360",dst)
                with self.assertRaises(ValueError):
                    paired.first_decode(source_trace, paired.source_size(layout), streaming=True)
                got = paired.first_decode(source_trace.replace("backend=png","backend=png streamed=true"),
                                          paired.source_size(layout), streaming=True)
                return [dict(got, ms=50, **{f"observer_{name}_ns": 12_500_000 for name in paired.OBSERVER})] * 3
            with patch.object(paired,"receipt",side_effect=receipt):
                self.assertEqual(set(paired.summary(root,simd_square=True)),set(outputs))
                outputs["rgba-square12"]=(128,447)
                with self.assertRaises(ValueError):
                    paired.summary(root,simd_square=True)

    def test_fractional_fixture_and_strict_geometry(self):
        from unittest.mock import patch
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            fixture = root / "rgb-fractional"
            paired.fixture(fixture, "rgb-fractional")
            images, entries = pilot.verified_fixture(fixture)
            item = entries[2]
            self.assertEqual(item["size"], list(paired.FRACTIONAL_SIZE))
            with Image.open(images / item["name"]) as image:
                self.assertEqual(image.mode, "RGB")
                preview = image.resize((768, 431))
            surface = Image.new("RGB", (848, 551), (25,27,30))
            surface.paste(preview, (40,60))
            pilot.verify_large_marker(lambda x,y: surface.getpixel((x,y)), *surface.size,
                                      item["center_rgb"], 3)
            source_trace = trace().replace("3840x2160", "3839x2159").replace("640x360", "768x431")
            got = paired.first_decode(source_trace, paired.FRACTIONAL_SIZE)
            self.assertEqual(got["output"], [768,431])
            with self.assertRaises(ValueError):
                paired.first_decode(source_trace)
            for variant in paired.SEQUENCE:
                (root / variant).write_bytes(variant.encode())
            def sample(w,h):
                return dict(got, output=[w,h], ms=50,
                            **{f"observer_{name}_ns": 12_500_000 for name in paired.OBSERVER})
            with patch.object(paired, "receipt", return_value=[sample(768,431)]*3):
                self.assertEqual(paired.summary(root, fractional=True)["rgb-fractional"]["baseline"]["n"], 6)
            for wrong in ([sample(1919,1079)]*3, [sample(768,431),sample(769,432),sample(768,431)]):
                with patch.object(paired, "receipt", return_value=wrong), self.assertRaises(ValueError):
                    paired.summary(root, fractional=True)

    def test_fractional_rgba_fixture_and_strict_geometry(self):
        from unittest.mock import patch
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            paired.fixture(root / "rgba-fractional", "rgba-fractional")
            images, entries = pilot.verified_fixture(root / "rgba-fractional")
            item = entries[2]
            self.assertEqual(item["size"], list(paired.FRACTIONAL_RGBA_SIZE))
            self.assertIs(item["rgba_alpha"], True)
            with Image.open(images / item["name"]) as image:
                self.assertEqual(image.mode, "RGBA")
                # Reproduce the real layout: the centered image is in the body,
                # not the whole window; GTK chrome shifts the content down.
                for header in (64, 80, 120, 144):
                    surface = Image.new("RGB", (800, 480), (25, 27, 30))
                    height = surface.height - header
                    width = image.width * height // image.height
                    preview = image.resize((width, height), Image.Resampling.BOX)
                    surface.paste(preview, ((800 - width) // 2, header), preview.getchannel("A"))
                    pixel = lambda x,y: surface.getpixel((x,y))
                    bounds = pilot.verify_large_marker(pixel,*surface.size,item["center_rgb"],3)
                    pilot.alpha_pixels(pixel,bounds)
            source_trace = trace().replace("3840x2160","2047x4095").replace("640x360","223x448")
            got = paired.first_decode(source_trace, paired.FRACTIONAL_RGBA_SIZE)
            for variant in paired.SEQUENCE:
                (root / variant).write_bytes(variant.encode())
            def sample(w,h):
                return dict(got, output=[w,h], ms=50,
                            **{f"observer_{name}_ns":12_500_000 for name in paired.OBSERVER})
            with patch.object(paired,"receipt",return_value=[sample(223,448)]*3):
                self.assertEqual(paired.summary(root,fractional_rgba=True)["rgba-fractional"]["baseline"]["n"],6)
            with patch.object(paired,"receipt",return_value=[sample(341,682)]*3), self.assertRaises(ValueError):
                paired.summary(root,fractional_rgba=True)

    def test_fractional_gray_fixtures_and_strict_geometry(self):
        from unittest.mock import patch
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for layout, mode in (("gray-fractional","L"),("gray-alpha-fractional","LA")):
                paired.fixture(root / layout, layout)
                images, entries = pilot.verified_fixture(root / layout)
                item = entries[2]
                self.assertEqual(item["size"], list(paired.FRACTIONAL_RGBA_SIZE))
                self.assertEqual(item.get("gray_alpha", False), mode == "LA")
                with Image.open(images / item["name"]) as image:
                    self.assertEqual(image.mode, mode)
                    for header in (64,80,120,144):
                        surface = Image.new("RGB",(800,480),(25,27,30))
                        height = surface.height - header
                        width = image.width * height // image.height
                        preview = image.convert("RGBA").resize((width,height),Image.Resampling.BOX)
                        surface.paste(preview,((800-width)//2,header),preview.getchannel("A"))
                        pixel = lambda x,y: surface.getpixel((x,y))
                        bounds = pilot.verify_large_marker(pixel,*surface.size,item["center_rgb"],3)
                        if mode == "LA":
                            pilot.alpha_pixels(pixel,bounds)
            source_trace = trace().replace("3840x2160","2047x4095").replace("640x360","223x448")
            got = paired.first_decode(source_trace,paired.FRACTIONAL_RGBA_SIZE)
            for variant in paired.SEQUENCE:
                (root / variant).write_bytes(variant.encode())
            def sample(w,h):
                return dict(got,output=[w,h],ms=50,
                            **{f"observer_{name}_ns":12_500_000 for name in paired.OBSERVER})
            with patch.object(paired,"receipt",return_value=[sample(223,448)]*3):
                result = paired.summary(root,fractional_gray=True)
                self.assertEqual(set(result),set(paired.FRACTIONAL_GRAY_COLORS))
                self.assertTrue(all(v["baseline"]["n"]==6 for v in result.values()))
            with patch.object(paired,"receipt",return_value=[sample(341,682)]*3), self.assertRaises(ValueError):
                paired.summary(root,fractional_gray=True)

    def test_fractional_gray_alpha_receipt_requires_both_witnesses(self):
        self.check_alpha_receipt("gray-alpha-fractional","gray_alpha",[146,146,146])

    def test_previous_wide_fixture_can_miss_window_center_with_chrome(self):
        # The failed baseline had decoded 8191x1023 -> 768x95 and reached
        # after-paint. Model that raster with 80px of top chrome; the
        # unchanged window-center gate must reject the wrong sample.
        image = paired.corpus.fixture_image(3, (8191,1023), (30,68,229))
        preview = image.resize((768,95), Image.Resampling.BOX)
        surface = Image.new("RGB", (800,480), (25,27,30))
        surface.paste(preview, (16,80+(400-95)//2))
        pixel = lambda x,y: surface.getpixel((x,y))
        self.assertEqual(preview.getpixel((384,47)), (30,68,229))
        with self.assertRaisesRegex(RuntimeError, "center did not retain"):
            pilot.verify_large_marker(pixel,*surface.size,(30,68,229),3)

    def test_gray_alpha_layout_and_composition(self):
        self.check_alpha_layout_and_composition("gray-alpha", "LA", "gray_alpha")

    def test_rgba_layout_and_composition(self):
        self.check_alpha_layout_and_composition("rgba", "RGBA", "rgba_alpha")

    def check_alpha_layout_and_composition(self, layout, mode, marker):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory) / layout
            paired.fixture(root, layout)
            images, entries = pilot.verified_fixture(root)
            item = entries[2]
            self.assertIs(item[marker], True)
            self.assertNotIn("rgba_alpha" if marker == "gray_alpha" else "gray_alpha",item)
            with Image.open(images / item["name"]) as image:
                self.assertEqual(image.mode, mode)
                self.assertEqual(image.getchannel("A").getextrema(), (0, 255))
                preview = image.convert("RGBA").resize((640, 360))
            for bg in ((25, 27, 30), (247, 246, 245)):
                surface = Image.new("RGB", (720, 480), bg)
                surface.paste(preview, (40, 60), preview.getchannel("A"))
                pixel = lambda x, y: surface.getpixel((x, y))
                bounds = pilot.verify_large_marker(pixel, *surface.size, item["center_rgb"], 3)
                witness = pilot.alpha_pixels(pixel, bounds)
                for index, replacement in ((0, (255,255,255)), (2, bg), (3, bg), (4, bg), (5, bg)):
                    wrong = list(witness)
                    wrong[index] = replacement
                    # A nearly white opaque white or nearly black opaque black
                    # may intentionally be within the same four-level tolerance.
                    if max(abs(a-b) for a,b in zip(witness[index], replacement)) > 10:
                        with self.assertRaises(ValueError):
                            pilot.validate_alpha_pixels(wrong)

    def test_alpha_receipt_requires_both_pixel_witnesses(self):
        self.check_alpha_receipt("gray-alpha", "gray_alpha", [146,146,146])

    def test_rgba_receipt_requires_both_pixel_witnesses(self):
        self.check_alpha_receipt("rgba", "rgba_alpha", [30,68,229])

    def test_fractional_rgba_receipt_requires_both_pixel_witnesses(self):
        self.check_alpha_receipt("rgba-fractional", "rgba_alpha", [30,68,229])

    def check_alpha_receipt(self, layout, marker, rgb):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            manifest = root / "manifest.json"
            image = {"name": "03-large-alpha.png", "center_rgb": rgb, marker: True}
            if layout in ("rgba-fractional", "gray-alpha-fractional"):
                image["size"] = list(paired.FRACTIONAL_RGBA_SIZE)
            manifest.write_text(json.dumps({"images": [{}, {}, image]}))
            report = root / "report"
            report.mkdir()
            (report / "manifest.json").write_bytes(manifest.read_bytes())
            rows = [dict(event="run", schema=1, scenario="large", trials=3,
                         binary_sha256="abc", backend="x11", renderer="cairo",
                         geometry="1280 800", prefetch="0", trace="1")]
            pixels = [[20,20,20],[20,20,20],[10,10,10],[138,138,138],[0,0,0],[255,255,255]]
            for i in range(1,4):
                for mode, body in (("fresh-large", image["name"]), ("away","04-yellow.png"),
                                   ("revisit-large",image["name"])):
                    rows.append(dict(event="sample", mode=mode, body=body, trial=i, elapsed_ms=50))
                    if mode != "away":
                        rows.append(dict(event="alpha_pixels", mode=mode, body=body, trial=i, pixels=pixels))
                    if mode == "fresh-large":
                        rows.append(dict(event="observer", mode=mode, body=body, trial=i,
                                         input_ns=5_000_000, discovery_ns=15_000_000,
                                         ownership_ns=5_000_000, pixel_poll_ns=25_000_000))
                rows.append(dict(event="verified_cache_hit", trial=i, body=image["name"]))
                (report / f"trial-{i}.stderr").write_text(trace().replace("3840x2160", "2047x4095").replace("640x360", "223x448") if layout in ("rgba-fractional", "gray-alpha-fractional") else trace())
            rows.append(dict(event="status", status="passed"))
            def write(records):
                (report / "events.jsonl").write_text("\n".join(map(json.dumps, records)))
            write(rows)
            self.assertEqual(len(paired.receipt(report, manifest, "abc", layout)), 3)
            for wrong in ([r for i,r in enumerate(rows) if i!=2],
                          [dict(r,pixels=[[255,255,255]]*6) if i==2 else r for i,r in enumerate(rows)],
                          [dict(r,body="wrong.png") if i==2 else r for i,r in enumerate(rows)]):
                write(wrong)
                with self.assertRaises(ValueError):
                    paired.receipt(report, manifest, "abc", layout)

    def test_streaming_requires_cold_candidate_witness(self):
        original = trace()
        streamed = original.replace("resize_us=20", "resize_us=20 streamed=true")
        self.assertEqual(paired.first_decode(original, streaming=False),
                         paired.first_decode(streamed, streaming=True))
        for wrong, mode in ((original, True), (streamed, False),
                            (streamed.replace("streamed=true", "streamed=false"), True)):
            with self.assertRaises(ValueError):
                paired.first_decode(wrong, streaming=mode)

    def test_streaming_summary_requires_all_four_layouts_and_flags(self):
        from unittest.mock import patch
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for v in paired.SEQUENCE:
                (root / v).write_bytes(v.encode())
            seen = []
            def receipt(report, manifest, digest, layout, streaming=None):
                index = int(report.name.rsplit("-", 1)[1])
                self.assertEqual(streaming, paired.SEQUENCE[index - 1] == "candidate")
                seen.append((layout, index))
                sample = dict(paired.first_decode(trace()), output=[768, 432], ms=50,
                              **{f"observer_{k}_ns": 1000 for k in paired.OBSERVER})
                return [sample] * 3
            with patch.object(paired, "receipt", side_effect=receipt):
                result = paired.summary(root, streaming=True)
                self.assertEqual(set(result), {"gray", "gray-alpha", "rgb", "rgba"})
                self.assertEqual(len(seen), 16)
                self.assertEqual(result["rgba"]["candidate"]["n"], 6)

    def test_fractional_streaming_summary_requires_three_layouts_and_flags(self):
        from unittest.mock import patch
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for v in paired.SEQUENCE:
                (root / v).write_bytes(v.encode())
            seen = []
            def receipt(report, manifest, digest, layout, streaming=None):
                index = int(report.name.rsplit("-", 1)[1])
                self.assertEqual(streaming, paired.SEQUENCE[index - 1] == "candidate")
                seen.append((layout, index))
                output = [768, 431] if layout == "rgb-fractional" else [223, 448]
                sample = dict(paired.first_decode(trace()), output=output, ms=50,
                              **{f"observer_{k}_ns": 1000 for k in paired.OBSERVER})
                return [sample] * 3
            with patch.object(paired, "receipt", side_effect=receipt):
                result = paired.summary(root, fractional_streaming=True)
                self.assertEqual(set(result), {"rgb-fractional", "rgba-fractional", "gray-alpha-fractional"})
                self.assertEqual(len(seen), 12)
                self.assertEqual(result["rgba-fractional"]["candidate"]["n"], 6)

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

    def test_square_gray_summary_requires_exact_fivefold_work(self):
        from unittest.mock import patch
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for v in paired.SEQUENCE:
                (root / v).write_bytes(v.encode())
            def sample(w, h):
                return dict(paired.first_decode(trace()), output=[w, h], ms=50,
                            **{f"observer_{name}_ns": 12_500_000 for name in paired.OBSERVER})
            with patch.object(paired, "receipt", return_value=[sample(768, 432)]*3):
                result = paired.summary(root, square_gray=True)
                self.assertEqual(set(result), {"gray", "gray-alpha"})
                for layout in result:
                    self.assertEqual(result[layout]["candidate"]["n"], 6)
            for invalid in ([sample(640, 360)]*3, [sample(768, 431)]*3,
                            [sample(768, 432), sample(769, 432), sample(768, 432)]):
                with patch.object(paired, "receipt", return_value=invalid), self.assertRaises(ValueError):
                    paired.summary(root, square_gray=True)

    def test_summary_demands_same_supported_rgb_geometry_and_separate_stages(self):
        from unittest.mock import patch
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for variant in paired.SEQUENCE:
                (root / variant).write_bytes(variant.encode())
            def sample(w, h):
                return {"ms": 50, "output": [w, h], "decode_us": 10,
                        "resize_us": 20, "decode_resize_us": 30,
                        **{name + "_us": 100 for name in paired.INTERVALS},
                        **{f"observer_{name}_ns": 12_500_000 for name in paired.OBSERVER}}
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
                for stage in paired.OBSERVER:
                    self.assertEqual(v[f"observer_{stage}_ms"], {"p50": 12.5, "p95": 12.5})
            for wrong in ([sample(480, 270)] * 3, [sample(769, 432)] * 3):
                with patch.object(paired, "receipt", return_value=wrong):
                    with self.assertRaises(ValueError):
                        paired.summary(root)
            with patch.object(paired, "receipt", return_value=[valid[0], valid[1], sample(960, 540)]):
                with self.assertRaises(ValueError):
                    paired.summary(root)

    def test_observer_receipt_is_exact_nonnegative_and_scoped(self):
        sample = dict(mode="fresh-large", body="03-large-opaque.png")
        valid = dict(event="observer", **sample, input_ns=5_000_000,
                     discovery_ns=15_000_000, ownership_ns=5_000_000,
                     pixel_poll_ns=25_000_000)
        self.assertEqual(paired.observer_receipt([valid], sample, 50),
                         {"observer_input_ns": 5_000_000,
                          "observer_discovery_ns": 15_000_000,
                          "observer_ownership_ns": 5_000_000,
                          "observer_pixel_poll_ns": 25_000_000})
        for records in ([], [valid, valid], [dict(valid, body="wrong.png")],
                        [dict(valid, mode="away")], [dict(valid, input_ns=-1)],
                        [dict(valid, input_ns=True)], [dict(valid, input_ns=1.5)],
                        [dict(valid, pixel_poll_ns=24_999_000)]):
            with self.subTest(records=records), self.assertRaises(ValueError):
                paired.observer_receipt(records, sample, 50)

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
                    if mode == "fresh-large":
                        rows.append(dict(event="observer", mode=mode, body=body, trial=i,
                                         input_ns=5_000_000, discovery_ns=15_000_000,
                                         ownership_ns=5_000_000, pixel_poll_ns=25_000_000))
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
