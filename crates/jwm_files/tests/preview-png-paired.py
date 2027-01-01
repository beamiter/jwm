#!/usr/bin/env python3
"""Opaque PNG Fit fixture and strict paired native preview receipt summary."""
import argparse
import hashlib
import importlib.util
import json
import math
import re
import statistics
from pathlib import Path

from PIL import Image, ImageDraw

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("corpus", HERE / "make-preview-benchmark-corpus.py")
corpus = importlib.util.module_from_spec(spec)
spec.loader.exec_module(corpus)
pilot_spec = importlib.util.spec_from_file_location("pilot", HERE / "preview-x11-pixel-pilot.py")
pilot = importlib.util.module_from_spec(pilot_spec)
pilot_spec.loader.exec_module(pilot)
SIZE = (3840, 2160)
COLORS = {"gray": (146, 146, 146), "rgb": (30, 68, 229)}
ALPHA_COLORS = {"gray-alpha": (146, 146, 146)}
RGBA_COLORS = {"rgba": (30, 68, 229)}
FRACTIONAL_COLORS = {"rgb-fractional": (30, 68, 229)}
FRACTIONAL_SIZE = (3839, 2159)
FRACTIONAL_RGBA_COLORS = {"rgba-fractional": (30, 68, 229)}
FRACTIONAL_GRAY_COLORS = {"gray-fractional": (146, 146, 146), "gray-alpha-fractional": (146, 146, 146)}
# Keep the >=8x fractional work but use a portrait raster: the window
# center is above the content center when preview chrome is present.
FRACTIONAL_RGBA_SIZE = (2047, 4095)
# Portrait output matches the existing 448px native viewport height.
# 1792x3584 stays below the 8,388,608-pixel production envelope.
LARGE_SQUARE_SIZE = (1792, 3584)
LARGE_SQUARE_LAYOUTS = {f"{name}-square8": color for name, color in (COLORS | ALPHA_COLORS | RGBA_COLORS).items()}
# 1800x4480 produces an exact 180x448 10x Fit while staying below
# the unchanged 8,388,608-pixel envelope (8,064,000 source pixels).
ADDITIONAL_SQUARE_SIZE = (1800, 4480)
ADDITIONAL_SQUARE_LAYOUTS = {f"{name}-square10": color for name, color in (COLORS | ALPHA_COLORS | RGBA_COLORS).items()}
SIMD_SQUARE12_SIZE = (1536, 5376)
SIMD_SQUARE_LAYOUTS = {"rgba-square8": LARGE_SQUARE_LAYOUTS["rgba-square8"], "rgba-square12": RGBA_COLORS["rgba"]}
ALL_COLORS = COLORS | ALPHA_COLORS | RGBA_COLORS | FRACTIONAL_COLORS | FRACTIONAL_RGBA_COLORS | FRACTIONAL_GRAY_COLORS | LARGE_SQUARE_LAYOUTS | ADDITIONAL_SQUARE_LAYOUTS | SIMD_SQUARE_LAYOUTS
FRACTIONAL_LAYOUTS = FRACTIONAL_COLORS | FRACTIONAL_RGBA_COLORS | FRACTIONAL_GRAY_COLORS
FRACTIONAL_STREAM_LAYOUTS = FRACTIONAL_COLORS | FRACTIONAL_RGBA_COLORS | {"gray-alpha-fractional": FRACTIONAL_GRAY_COLORS["gray-alpha-fractional"]}
GRAY_ALPHA_LAYOUTS = ALPHA_COLORS | {"gray-alpha-fractional": FRACTIONAL_GRAY_COLORS["gray-alpha-fractional"], "gray-alpha-square8": LARGE_SQUARE_LAYOUTS["gray-alpha-square8"], "gray-alpha-square10": ADDITIONAL_SQUARE_LAYOUTS["gray-alpha-square10"]}
RGBA_LAYOUTS = RGBA_COLORS | FRACTIONAL_RGBA_COLORS | SIMD_SQUARE_LAYOUTS | {"rgba-square8": LARGE_SQUARE_LAYOUTS["rgba-square8"], "rgba-square10": ADDITIONAL_SQUARE_LAYOUTS["rgba-square10"]}
ALL_ALPHA = GRAY_ALPHA_LAYOUTS | RGBA_LAYOUTS
SEQUENCE = ("baseline", "candidate", "candidate", "baseline")
TRIALS = 3


def source_size(layout):
    if layout == "rgba-square12":
        return SIMD_SQUARE12_SIZE
    if layout in LARGE_SQUARE_LAYOUTS:
        return LARGE_SQUARE_SIZE
    if layout in ADDITIONAL_SQUARE_LAYOUTS:
        return ADDITIONAL_SQUARE_SIZE
    if layout in FRACTIONAL_RGBA_COLORS | FRACTIONAL_GRAY_COLORS:
        return FRACTIONAL_RGBA_SIZE
    return FRACTIONAL_SIZE if layout in FRACTIONAL_COLORS else SIZE


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def fixture(root, layout):
    root.mkdir(mode=0o700)
    images = root / "images"
    images.mkdir()
    entries = []
    for index, (name, size, rgb) in enumerate(corpus.SPECS, 1):
        if index == 3:
            name, size, rgb = ("03-large-alpha.png" if layout in ALL_ALPHA else "03-large-opaque.png",
                               source_size(layout), ALL_COLORS[layout])
        image = corpus.fixture_image(index, size, rgb)
        if index == 3 and layout in ("gray", "gray-fractional", "gray-square8", "gray-square10"):
            image = image.convert("L")
        if index == 3 and layout in ALL_ALPHA:
            image = image.convert("RGBA" if layout in RGBA_LAYOUTS else "LA")
            draw = ImageDraw.Draw(image)
            for x, luma, alpha in pilot.ALPHA_PATCHES:
                cx, cy = round(x * size[0]), round(pilot.ALPHA_Y * size[1])
                dx, dy = size[0] // 40, size[1] // 40
                draw.rectangle((cx-dx, cy-dy, cx+dx, cy+dy), fill=(luma, luma, luma, alpha) if layout in RGBA_LAYOUTS else (luma, alpha))
        path = images / name
        if path.suffix == ".png":
            image.save(path, compress_level=6)
        else:
            image.save(path, quality=83, subsampling=2, progressive=False)
        if not 0 < path.stat().st_size <= corpus.BYTE_LIMIT or size[0] * size[1] > corpus.PIXEL_LIMIT:
            raise ValueError("fixture exceeds the production preview envelope")
        with Image.open(path) as read:
            read.load()
            if index == 3:
                mode = {"rgba-square12": "RGBA", "gray-square10": "L", "rgb-square10": "RGB", "gray-alpha-square10": "LA", "rgba-square10": "RGBA", "gray-square8": "L", "rgb-square8": "RGB", "gray-alpha-square8": "LA", "rgba-square8": "RGBA", "gray": "L", "rgb": "RGB", "gray-alpha": "LA", "rgba": "RGBA", "rgb-fractional": "RGB", "rgba-fractional": "RGBA", "gray-fractional": "L", "gray-alpha-fractional": "LA"}[layout]
                if read.mode != mode or "transparency" in read.info or read.size != size:
                    raise ValueError("wrong packed PNG layout")
                if layout in ALL_ALPHA and any(
                        read.getpixel((round(x*size[0]), round(pilot.ALPHA_Y*size[1]))) !=
                        ((luma,luma,luma,alpha) if layout in RGBA_LAYOUTS else (luma,alpha))
                        for x, luma, alpha in pilot.ALPHA_PATCHES):
                    raise ValueError("alpha patch changed")
            rgb_sample = read.convert("RGB").getpixel((size[0] // 2, size[1] // 2))
            if max(abs(a - b) for a, b in zip(rgb, rgb_sample)) > 8:
                raise ValueError("fixture marker changed")
        entries.append(dict(name=name, size=list(size), bytes=path.stat().st_size,
                            sha256=digest(path), center_rgb=list(rgb), bars=index))
        if index == 3 and layout in GRAY_ALPHA_LAYOUTS:
            entries[-1]["gray_alpha"] = True
        if index == 3 and layout in RGBA_LAYOUTS:
            entries[-1]["rgba_alpha"] = True
    (root / "manifest.json").write_text(json.dumps({
        "schema": "jwm-preview-task-fixture-1", "root": "images", "images": entries,
    }, indent=2) + "\n")


TRACE = re.compile(r"JWM preview trace id=(\d+) phase=(\w+) elapsed_us=(\d+)\s*(.*)")


# All timestamps below belong to the same request and monotonic origin.
# Do not subtract the external pixel observer's clock from this trace to
# attribute a GPU, GTK or scheduling duration.
TIMELINE = ("queued", "worker_start", "read_end", "decode_end", "worker_end",
            "main_received", "bound", "before_paint", "after_paint")
INTERVALS = {
    "queue_to_worker": ("queued", "worker_start"),
    "worker": ("worker_start", "worker_end"),
    "worker_to_main": ("worker_end", "main_received"),
    "main_to_bound": ("main_received", "bound"),
    "bound_to_before_paint": ("bound", "before_paint"),
    "paint": ("before_paint", "after_paint"),
    "queued_to_after_paint": ("queued", "after_paint"),
}

def first_decode(trace, source=SIZE, streaming=None):
    events = [m.groups() for line in trace.splitlines() if (m := TRACE.fullmatch(line))]
    # The first bound raster is the initial large image. Reject a cached or
    # full-size decode, rather than counting a different path as the optimization.
    request = next((rid for rid, phase, _, _ in events if phase == "bound"), None)
    scoped = [(phase, int(us), detail) for rid, phase, us, detail in events if rid == request]
    phases = [phase for phase, _, _ in scoped]
    for phase in TIMELINE:
        if phases.count(phase) != 1:
            raise ValueError(f"missing or ambiguous initial {phase}")
    if any(phase in phases for phase in ("cache_hit", "disk_cache_hit", "prefetch_hit")):
        raise ValueError("initial raster was cached or prefetched")
    positions = [phases.index(p) for p in TIMELINE]
    if positions != sorted(positions):
        raise ValueError("initial raster phases out of order")
    fields = dict(re.findall(r"(\w+)=([^\s]+)", next(d for p, _, d in scoped if p == "decode_end")))
    if fields.get("backend") != "png" or fields.get("source") != f"{source[0]}x{source[1]}":
        raise ValueError("wrong PNG source or backend")
    if streaming is True and fields.get("streamed") != "true":
        raise ValueError("candidate did not stream PNG bands")
    if streaming is False and fields.get("streamed", "false") != "false":
        raise ValueError("baseline unexpectedly streamed PNG bands")
    w, h = map(int, fields["output"].split("x"))
    if not (0 < w < source[0] and 0 < h < source[1]):
        raise ValueError("not a downsampled PNG")
    decode, resize = int(fields["decode_us"]), int(fields["resize_us"])
    if decode < 0 or resize < 0:
        raise ValueError("negative stage latency")
    timestamps = {phase: us for phase, us, _ in scoped if phase in TIMELINE}
    values = [timestamps[p] for p in TIMELINE]
    if values != sorted(values):
        raise ValueError("initial raster timestamps out of order")
    intervals = {name + "_us": timestamps[end] - timestamps[start]
                 for name, (start, end) in INTERVALS.items()}
    return {"output": [w, h], "decode_us": decode, "resize_us": resize,
            "decode_resize_us": decode + resize, **intervals}


def allocation_receipt(trace, source=SIZE):
    """Admission diagnostics for the same successful cold request.

    A viewport notice is not proof of final allocation; the actual admitted
    fit bucket is recorded separately. Missing notice/wait remains unknown,
    not zero latency. This does not change the original pixel/timeline gate.
    """
    decoded = first_decode(trace, source)
    events = [m.groups() for line in trace.splitlines() if (m := TRACE.fullmatch(line))]
    request = next(rid for rid, phase, _, _ in events if phase == "bound")
    scoped = [(phase, int(us), detail) for rid, phase, us, detail in events if rid == request]
    names = ("queued", "fit_wait", "fit_notice", "fit_ready", "worker_admitted", "worker_start")
    selected = {}
    for name in names:
        hits = [(us, detail) for phase, us, detail in scoped if phase == name]
        if len(hits) > 1 or (not hits and name not in ("fit_wait", "fit_notice")):
            raise ValueError(f"missing or ambiguous allocation {name}")
        if hits:
            selected[name] = hits[0]
    q, r, a, w = (selected[name][0] for name in
                  ("queued", "fit_ready", "worker_admitted", "worker_start"))
    if not q <= r <= a <= w:
        raise ValueError("allocation admission timestamps out of order")

    def bucket(name):
        match = re.fullmatch(r"width=(\d+) height=(\d+)", selected[name][1])
        if not match:
            raise ValueError("invalid allocation geometry")
        size = tuple(map(int, match.groups()))
        if any(not 0 < x <= 8192 or x % 64 for x in size):
            raise ValueError("invalid allocation bucket")
        return size

    ready = bucket("fit_ready")
    sw, sh = source
    bw, bh = ready
    if sw <= bw and sh <= bh:
        expected = [sw, sh]
    elif bw * sh <= bh * sw:
        expected = [bw, max(1, sh * bw // sw)]
    else:
        expected = [max(1, sw * bh // sh), bh]
    if decoded["output"] != expected:
        raise ValueError("decoded raster does not match the admitted allocation")
    result = {"ready_bucket": list(ready), "queue_to_ready_us": r-q,
              "ready_to_admitted_us": a-r, "admitted_to_worker_us": w-a}
    for name in ("fit_wait", "fit_notice"):
        if name not in selected:
            result[name] = None
            continue
        stamp = selected[name][0]
        if not q <= stamp <= r:
            raise ValueError(f"allocation {name} outside admission interval")
        result[name] = {"queue_us": stamp-q, "until_ready_us": r-stamp}
        if name == "fit_notice":
            result[name]["bucket"] = list(bucket(name))
    return result


# These are serial intervals of the external observer, not exclusive
# product computation stages. The app can render while each is running.
OBSERVER = ("input", "discovery", "ownership", "pixel_poll")


def observer_receipt(portion, sample, cold):
    records = [r for r in portion if r["event"] == "observer"]
    if len(records) != 1:
        raise ValueError("missing or duplicated external observer receipt")
    record = records[0]
    if (record.get("mode"), record.get("body")) != (sample["mode"], sample["body"]):
        raise ValueError("observer receipt does not identify the initial sample")
    values = [record.get(name + "_ns") for name in OBSERVER]
    if any(type(value) is not int or value < 0 for value in values):
        raise ValueError("invalid external observer interval")
    if not math.isclose(sum(values) / 1e6, cold, rel_tol=0, abs_tol=1e-6):
        raise ValueError("external observer intervals do not sum to the sample")
    return {f"observer_{name}_ns": value for name, value in zip(OBSERVER, values)}


def receipt(report, manifest, binary_sha, layout, allocation=False, streaming=None):
    rows = [json.loads(line) for line in (report / "events.jsonl").read_text().splitlines()]
    if not rows or rows[-1] != {"event": "status", "status": "passed"}:
        raise ValueError("incomplete native trial")
    if (report / "manifest.json").read_bytes() != manifest.read_bytes():
        raise ValueError("fixture mismatch")
    run = rows[0]
    if any(run.get(k) != v for k, v in {
        "event": "run", "schema": 1, "scenario": "large", "trials": TRIALS,
        "binary_sha256": binary_sha, "backend": "x11", "renderer": "cairo",
        "geometry": "1280 800", "prefetch": "0", "trace": "1",
    }.items()):
        raise ValueError("wrong measurement settings")
    expected = json.loads(manifest.read_text())["images"][2]
    alpha = layout in ALL_ALPHA
    if (expected["name"] != ("03-large-alpha.png" if alpha else "03-large-opaque.png")
            or expected["center_rgb"] != list(ALL_COLORS[layout])
            or (expected.get("gray_alpha") is True) != (layout in GRAY_ALPHA_LAYOUTS)
            or (expected.get("rgba_alpha") is True) != (layout in RGBA_LAYOUTS)):
        raise ValueError("wrong fixture layout")
    source = source_size(layout)
    if layout in (FRACTIONAL_LAYOUTS | LARGE_SQUARE_LAYOUTS) and expected.get("size") != list(source):
        raise ValueError("wrong special source geometry")
    samples = []
    for trial in range(1, TRIALS + 1):
        portion = [r for r in rows if r.get("trial") == trial]
        measured = [r for r in portion if r["event"] == "sample"]
        if [r.get("mode") for r in measured] != ["fresh-large", "away", "revisit-large"]:
            raise ValueError("missing or duplicated native sample")
        if [r.get("body") for r in measured] != [expected["name"], "04-yellow.png", expected["name"]]:
            raise ValueError("incorrect displayed image sequence")
        if len([r for r in portion if r["event"] == "verified_cache_hit"
                and r.get("body") == expected["name"]]) != 1:
            raise ValueError("missing revisit cache receipt")
        cold = measured[0]["elapsed_ms"]
        if not isinstance(cold, (float, int)) or not math.isfinite(cold) or cold <= 0:
            raise ValueError("invalid cold sample")
        if alpha:
            witnesses = [r for r in portion if r["event"] == "alpha_pixels"]
            if [(r.get("mode"), r.get("body")) for r in witnesses] != [
                    ("fresh-large", expected["name"]), ("revisit-large", expected["name"])]:
                raise ValueError("missing or mismatched alpha pixel witness")
            for witness in witnesses:
                pilot.validate_alpha_pixels(witness["pixels"])
        trace = (report / f"trial-{trial}.stderr").read_text()
        sample = {"ms": cold, **first_decode(trace, source, streaming),
                  **observer_receipt(portion, measured[0], cold)}
        if allocation:
            sample["allocation"] = allocation_receipt(trace, source)
        samples.append(sample)
    return samples


def summary(root, alpha=False, rgba=False, fractional=False, fractional_rgba=False, fractional_gray=False, square_gray=False, allocation=False, streaming=False, fractional_streaming=False, large_square_streaming=False, additional_square_streaming=False, simd_square=False):
    hashes = {variant: digest(root / variant) for variant in set(SEQUENCE)}
    if len(set(hashes.values())) != 2:
        raise ValueError("identical before/after binaries")
    result = {}
    for layout in (SIMD_SQUARE_LAYOUTS if simd_square else ADDITIONAL_SQUARE_LAYOUTS if additional_square_streaming else LARGE_SQUARE_LAYOUTS if large_square_streaming else FRACTIONAL_STREAM_LAYOUTS if fractional_streaming else COLORS | ALPHA_COLORS | RGBA_COLORS if streaming else {"gray": COLORS["gray"], **ALPHA_COLORS} if square_gray else FRACTIONAL_GRAY_COLORS if fractional_gray else FRACTIONAL_RGBA_COLORS if fractional_rgba else FRACTIONAL_COLORS if fractional else RGBA_COLORS if rgba else ALPHA_COLORS if alpha else COLORS):
        groups = {variant: [] for variant in hashes}
        manifest = root / layout / "manifest.json"
        for index, variant in enumerate(SEQUENCE, 1):
            args = (root / f"{layout}-{index}", manifest, hashes[variant], layout)
            if simd_square:
                samples = receipt(*args, streaming=True)
            elif streaming or fractional_streaming or large_square_streaming or additional_square_streaming:
                samples = receipt(*args, streaming=(variant == "candidate"))
            else:
                samples = receipt(*args, allocation=True) if allocation and variant == "candidate" else receipt(*args)
            groups[variant].extend(samples)
        # Different geometry is not a same-work comparison.
        outputs = {tuple(row["output"]) for group in groups.values() for row in group}
        if len(outputs) != 1:
            raise ValueError("different fitted output geometry")
        if simd_square and next(iter(outputs)) != ((224, 448) if layout == "rgba-square8" else (128, 448)):
            raise ValueError("SIMD square fixture did not exercise the exact reduction")
        if large_square_streaming and next(iter(outputs)) != (224, 448):
            raise ValueError("large-square fixture did not exercise the 8x reduction")
        if additional_square_streaming and next(iter(outputs)) != (180, 448):
            raise ValueError("additional-square fixture did not exercise the 10x reduction")
        if square_gray or streaming:
            if next(iter(outputs)) != (768, 432):
                raise ValueError("gray/gray-alpha fixture did not exercise the 5x square reduction")
        if layout in ("rgb", "rgba"):
            w, h = next(iter(outputs))
            if (SIZE[0] % w or SIZE[1] % h or SIZE[0] // w != SIZE[1] // h
                    or SIZE[0] // w not in (2, 3, 4, 5, 6)):
                raise ValueError("RGB/RGBA fixture did not exercise a fixed square reduction")
        if layout in FRACTIONAL_LAYOUTS:
            w, h = next(iter(outputs))
            sw, sh = source_size(layout)
            minimum = 8 if layout in FRACTIONAL_RGBA_COLORS | FRACTIONAL_GRAY_COLORS else 3
            if not (0 < w < sw and 0 < h < sh and sw // w >= minimum
                    and (sw % w or sh % h)):
                raise ValueError("fractional fixture did not exercise the weighted path")
        result[layout] = {}
        for variant, samples in groups.items():
            times = sorted(row["ms"] for row in samples)
            result[layout][variant] = {
                "n": len(times), "p50_ms": statistics.median(times),
                "p95_ms": times[math.ceil(.95 * len(times)) - 1], "samples": samples,
            }
            for stage in ("decode", "resize", *INTERVALS):
                values = sorted(row[f"{stage}_us"] / 1000 for row in samples)
                result[layout][variant][f"{stage}_ms"] = {
                    "p50": statistics.median(values),
                    "p95": values[math.ceil(.95 * len(values)) - 1],
                }
            for stage in OBSERVER:
                values = sorted(row[f"observer_{stage}_ns"] / 1e6 for row in samples)
                result[layout][variant][f"observer_{stage}_ms"] = {
                    "p50": statistics.median(values),
                    "p95": values[math.ceil(.95 * len(values)) - 1],
                }
            if allocation and variant == "candidate":
                admissions = [row["allocation"] for row in samples]
                report = result[layout][variant]["allocation_ms"] = {}
                for field in ("queue_to_ready_us", "ready_to_admitted_us", "admitted_to_worker_us"):
                    values = sorted(row[field] / 1000 for row in admissions)
                    report[field.removesuffix("_us")] = {
                        "p50": statistics.median(values), "p95": values[math.ceil(.95 * len(values)) - 1],
                    }
                for phase in ("fit_wait", "fit_notice"):
                    values = sorted(row[phase]["until_ready_us"] / 1000 for row in admissions if row[phase] is not None)
                    report[phase + "_until_ready"] = {
                        "n": len(values), "missing": len(admissions)-len(values),
                        "p50": statistics.median(values) if values else None,
                        "p95": values[math.ceil(.95 * len(values)) - 1] if values else None,
                    }
    return result


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("root", type=Path)
    p.add_argument("--fixture", choices=ALL_COLORS)
    layouts = p.add_mutually_exclusive_group()
    layouts.add_argument("--alpha", action="store_true")
    layouts.add_argument("--rgba", action="store_true")
    layouts.add_argument("--fractional", action="store_true")
    layouts.add_argument("--fractional-rgba", action="store_true")
    layouts.add_argument("--fractional-gray", action="store_true")
    layouts.add_argument("--square-gray", action="store_true")
    layouts.add_argument("--streaming", action="store_true")
    layouts.add_argument("--fractional-streaming", action="store_true")
    layouts.add_argument("--large-square-streaming", action="store_true")
    layouts.add_argument("--additional-square-streaming", action="store_true")
    layouts.add_argument("--simd-square", action="store_true")
    p.add_argument("--allocation", action="store_true", help="require candidate admission receipts")
    args = p.parse_args()
    if args.fixture:
        fixture(args.root, args.fixture)
    else:
        print(json.dumps(summary(args.root, alpha=args.alpha, rgba=args.rgba, fractional=args.fractional, fractional_rgba=args.fractional_rgba, fractional_gray=args.fractional_gray, square_gray=args.square_gray, allocation=args.allocation, streaming=args.streaming, fractional_streaming=args.fractional_streaming, large_square_streaming=args.large_square_streaming, additional_square_streaming=args.additional_square_streaming, simd_square=args.simd_square), indent=2))


if __name__ == "__main__":
    main()
