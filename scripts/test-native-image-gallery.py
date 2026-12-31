#!/usr/bin/env python3
"""Drive the native image grid, filmstrip and crop export on owned X11."""
import argparse
import hashlib
import importlib.util
import json
import math
import os
from pathlib import Path
import platform
import statistics
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location(
    "preview_pixels", ROOT / "crates/jwm_files/tests/preview-x11-pixel-pilot.py"
)
pixels = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pixels)


def matches(exposure, window, points):
    lib, display = exposure
    left, right = min(x for x, _, _ in points), max(x for x, _, _ in points)
    top, bottom = min(y for _, y, _ in points), max(y for _, y, _ in points)
    image = lib.XGetImage(display, window, left, top, right-left+1, bottom-top+1, 0xFFFFFF, 2)
    if not image:
        return None
    try:
        for x, y, color in points:
            packed = lib.XGetPixel(image, x-left, y-top)
            rgb = tuple((packed >> shift) & 255 for shift in (16, 8, 0))
            if any(abs(a - b) > 8 for a, b in zip(rgb, color)):
                return None
    finally:
        lib.XDestroyImage(image)
    return time.monotonic_ns()


def colors(index):
    return (48 + index * 79 % 180, 37 + index * 47 % 198, 35 + index * 101 % 190)


def save(window, path):
    subprocess.run(["import", "-window", str(window), str(path)], check=True, timeout=5)


def image_env(home):
    env = dict(os.environ, HOME=str(home), XDG_CACHE_HOME=str(home / "cache"),
               XDG_STATE_HOME=str(home / "state"), XDG_CONFIG_HOME=str(home / "config"),
               XDG_DATA_HOME=str(home / "data"), GIO_USE_VFS="local", JWM_IMAGE_DISK_CACHE="0")
    for variable in ("WAYLAND_DISPLAY", "WAYLAND_SOCKET", "JWM_IPC_SOCKET"):
        env.pop(variable, None)
    return env


def wait_window(viewer, log):
    def window():
        assert viewer.poll() is None, log.read_text(errors="replace")
        result = subprocess.run(["xdotool", "search", "--onlyvisible", "--class",
                                 r"^org.jwm.ImageViewer$"], capture_output=True,
                                text=True, timeout=4)
        if result.returncode:
            return None
        windows = result.stdout.splitlines()
        assert len(windows) == 1
        return int(windows[0])
    return pixels.poll(window, "Viewer window")


def close_viewer(viewer):
    viewer.terminate()
    try:
        viewer.wait(timeout=3)
    except subprocess.TimeoutExpired:
        viewer.kill()
        viewer.wait(timeout=3)


def run_one(exposure, args, home, images, trial):
    log = args.output_dir / f"viewer-{trial}.log"
    suffix = "jpg" if args.fixture == "jpeg-4k" else "png"
    env = image_env(home)
    def title(window):
        return subprocess.check_output(["xprop", "-id", str(window), "_NET_WM_NAME"],
                                       text=True, timeout=4)

    with log.open("wb") as stream:
        viewer = subprocess.Popen([args.viewer, "--", images / f"frame00.{suffix}"],
                                  stdout=stream, stderr=stream, env=env)
        try:
            window = wait_window(viewer, log)
            pixels.xdo("windowsize", "--sync", str(window), "960", "680")
            pixels.xdo("windowfocus", "--sync", str(window))
            pixels.poll(lambda: True if pixels.window_size(exposure, window) == (960, 680) else None,
                        "stable capture bounds")
            pixels.wait_pixels(exposure, window, colors(0))
            # Default chrome leaves a 540-pixel body at (0,108); this page has
            # four complete rows of six tiles. Each probe lies inside its image.
            visible = [(80 + 160 * (index % 6), 161 + 132 * (index // 6), colors(index))
                       for index in range(24)]
            started = time.monotonic_ns()
            pixels.key("g")
            completed = pixels.poll(lambda: matches(exposure, window, visible),
                                    "all 24 first-page thumbnails", 12)
            first_page_ms = (completed - started) / 1e6
            if trial == 0:
                save(window, args.output_dir / "grid.png")
                pixels.key("End")
                pixels.poll(lambda: matches(exposure, window, [(880, 557, colors(71))]),
                            "last gallery tile after keyboard navigation")
                assert f"frame00.{suffix}" in title(window), "Grid navigation changed the open photo"
                pixels.key("Return")
                pixels.poll(lambda: True if f"frame71.{suffix}" in title(window) else None, "open last tile")
                pixels.wait_pixels(exposure, window, colors(71))
                pixels.key("t")
                # The eight visible strip tiles at the end are 64–71.
                last_neighbor = (780, 580, colors(70))
                pixels.poll(lambda: matches(exposure, window, [last_neighbor]), "painted strip neighbor")
                save(window, args.output_dir / "filmstrip.png")
                pixels.xdo("mousemove", "--window", str(window), "780", "580", "click", "1")
                pixels.poll(lambda: True if f"frame70.{suffix}" in title(window) else None, "open strip tile")
                pixels.wait_pixels(exposure, window, colors(70))
                for key in ("g", "Home", "Escape"):
                    pixels.key(key)
                pixels.wait_pixels(exposure, window, colors(70))
                assert f"frame70.{suffix}" in title(window)

                from PIL import Image
                replacement = (229, 71, 173)
                pixels.key("g")
                pixels.key("End")
                pixels.key("Left")
                pixels.poll(lambda: matches(exposure, window, [(720, 557, colors(70))]),
                            "original thumbnail ready before replacement")
                staged = images / f"replacement.{suffix}"
                Image.new("RGB", (640, 400), replacement).save(staged)
                staged.replace(images / f"frame70.{suffix}")
                pixels.poll(lambda: matches(exposure, window, [(720, 557, replacement)]),
                            "revalidated thumbnail after same-path replacement")
                pixels.key("Return")
                pixels.wait_pixels(exposure, window, replacement)
            return first_page_ms
        finally:
            close_viewer(viewer)


def verify_mirror(exposure, args, home):
    from PIL import Image, ImageDraw
    source = home / "mirror.png"
    colors = [(231, 45, 68), (42, 173, 93), (44, 115, 236), (209, 197, 58)]
    image = Image.new("RGB", (640, 400))
    draw = ImageDraw.Draw(image)
    for index, color in enumerate(colors):
        x, y = 320 * (index % 2), 200 * (index // 2)
        draw.rectangle((x, y, x+319, y+199), fill=color)
    image.save(source)
    before = hashlib.sha256(source.read_bytes()).digest()
    log = args.output_dir / "mirror.log"
    with log.open("wb") as stream:
        viewer = subprocess.Popen([args.viewer, "--", source],
                                  stdout=stream, stderr=stream, env=image_env(home))
        try:
            window = wait_window(viewer, log)
            pixels.xdo("windowfocus", "--sync", str(window))
            positions = [(380, 265), (580, 265), (380, 490), (580, 490)]
            for key, order in (("", [0, 1, 2, 3]), ("h", [1, 0, 3, 2]),
                               ("v", [3, 2, 1, 0]), ("r", [1, 3, 0, 2]),
                               ("h", [3, 1, 2, 0])):
                if key:
                    pixels.key(key)
                points = [(x, y, colors[color]) for (x, y), color in zip(positions, order)]
                pixels.poll(lambda: matches(exposure, window, points), f"mirror {key or 'initial picture'}")
            save(window, args.output_dir / "mirror.png")
            assert hashlib.sha256(source.read_bytes()).digest() == before
        finally:
            close_viewer(viewer)


def profiled_border_bounds(rgb, border, size=None):
    """Find a complete rectangle, not unrelated matching gray UI pixels."""
    import re
    from PIL import ImageChops

    masks = [channel.point(lambda px, expected=expected: 255 if abs(px - expected) <= 1 else 0)
             for channel, expected in zip(rgb.split(), border)]
    mask = ImageChops.multiply(ImageChops.multiply(*masks[:2]), masks[2])
    width, height = mask.size
    raw = mask.tobytes()
    spans = {}
    for y in range(height):
        for match in re.finditer(rb"\xff{80,}", raw[y*width:(y+1)*width]):
            left, right = match.span()
            spans.setdefault((left, right), []).append(y)
    candidates = []
    for (left, right), ys in spans.items():
        top, bottom = ys[0], ys[-1] + 1
        w, h = right-left, bottom-top
        if h < 80 or (size is not None and (w, h) != size):
            continue
        if size is None and abs(w / h - 4 / 3) > .03:
            continue
        if all(raw[y*width+left] and raw[y*width+right-1] for y in range(top,bottom)):
            candidates.append((left, top, right, bottom))
    # A thicker border can produce nested witnesses; only a unique outer
    # rectangle may own them. Distinct rectangles are ambiguous.
    outer = [box for box in candidates if all(box[0] <= other[0] and box[1] <= other[1]
             and box[2] >= other[2] and box[3] >= other[3] for other in candidates)]
    return outer[0] if len(outer) == 1 else None


def compare_profiled_crop(cropped, expected):
    assert cropped.mode == "RGBA" and cropped.size == expected.size
    assert cropped.getchannel("A").tobytes() == expected.getchannel("A").tobytes(), "cropped alpha changed"
    color_error = max(abs(a-b) for a,b in zip(cropped.convert("RGB").tobytes(),
                                             expected.convert("RGB").tobytes()))
    assert color_error == 0, f"ICC crop color error {color_error}"
    return color_error


def verify_crop(args, home, fixture=None):
    from io import BytesIO
    from PIL import Image, ImageChops, ImageCms

    source = home / "crop source.png"
    digest = lambda path: hashlib.sha256(path.read_bytes()).hexdigest()
    if fixture is None:
        border = (225, 33, 147)
        image = Image.new("RGBA", (160, 120), (*border, 255))
        for y in range(2, image.height - 2):
            for x in range(2, image.width - 2):
                image.putpixel((x, y), ((x * 13 + y) % 200, (y * 9 + x) % 240,
                                        (x * 5 + 3 * y) % 240, (x * 7 + y * 3) % 256))
        image.save(source)
    else:
        # The separate ICC test supplies independent color-managed
        # expected pixels. The ordinary exact RGBA fixture is unchanged.
        image, border = fixture(source)
    source_digest = digest(source)
    output = home / "cropped export.png"
    log = args.output_dir / "crop.log"

    with log.open("wb") as stream:
        viewer = subprocess.Popen([args.viewer, "--", source], stdout=stream, stderr=stream,
                                  env=image_env(home))
        try:
            window = wait_window(viewer, log)
            pixels.xdo("windowsize", "--sync", str(window), "960", "680")
            pixels.xdo("windowfocus", "--sync", str(window))
            if fixture is not None:
                assert int(pixels.xdo("getwindowpid", str(window))) == viewer.pid

            def shot():
                data = subprocess.check_output(["import", "-window", str(window), "png:-"], timeout=5)
                return Image.open(BytesIO(data)).convert("RGB")

            def painted_bounds(size=None):
                rgb = shot()
                if fixture is not None:
                    return profiled_border_bounds(rgb, border, size)
                masks = [channel.point(lambda px, expected=expected: 255 if px == expected else 0)
                         for channel, expected in zip(rgb.split(), border)]
                box = ImageChops.multiply(ImageChops.multiply(*masks[:2]), masks[2]).getbbox()
                return box if box and (size is None or (box[2] - box[0], box[3] - box[1]) == size) else None

            pixels.poll(painted_bounds, "initial crop fixture pixels", 12)
            pixels.key("1")
            pixels.poll(lambda: painted_bounds((160, 120)), "ordinary original pixels before crop", 12)
            pixels.key("r")
            pixels.key("h")
            left, top, _, _ = pixels.poll(lambda: painted_bounds((120, 160)), "rotated and mirrored source")
            pixels.key("c")
            x0, y0, x1, y1 = 14, 17, 94, 111
            pixels.xdo("mousemove", "--window", str(window), str(left + x0), str(top + y0), "mousedown", "1")
            pixels.xdo("mousemove", "--window", str(window), str(left + x1), str(top + y1), "mouseup", "1")
            save(window, args.output_dir / "crop-selection.png")

            def export(path):
                pixels.key("Return")
                time.sleep(.2)
                pixels.key("ctrl+a")
                pixels.xdo("type", "--clearmodifiers", "--delay", "1", str(path))
                pixels.key("Return")

            pixels.key("Return")
            time.sleep(.15)
            pixels.key("Escape")
            assert not (home / "crop source-crop.png").exists()
            export(output)
            pixels.poll(lambda: True if output.exists() else None, "atomic cropped PNG")
            transpose = getattr(Image, "Transpose", Image)
            expected = image.transpose(transpose.ROTATE_270).transpose(
                transpose.FLIP_LEFT_RIGHT).crop((x0, y0, x1, y1))
            with Image.open(output) as cropped:
                assert cropped.mode == "RGBA" and cropped.size == expected.size
                if fixture is None:
                    assert cropped.tobytes() == expected.tobytes(), "cropped pixels or alpha changed"
                else:
                    # Independent pinned pre-optimization decoder supplies
                    # exact color and alpha; no tolerance on export bytes.
                    color_error = compare_profiled_crop(cropped, expected)
                profile_name = ImageCms.getProfileName(BytesIO(cropped.info["icc_profile"])).strip()
                assert profile_name.lower().startswith("srgb"), profile_name
            assert digest(source) == source_digest, "crop modified its source"
            save(window, args.output_dir / "crop-saved.png")

            protected = home / "protected.png"
            protected.write_bytes(b"keep me")
            export(protected)
            time.sleep(.45)
            assert protected.read_bytes() == b"keep me"
            assert digest(source) == source_digest

            replacement = home / "replacement.png"
            Image.new("RGB", image.size, (0, 210, 90)).save(replacement)
            os.replace(replacement, source)
            stale = home / "stale.png"
            export(stale)
            time.sleep(.45)
            assert not stale.exists(), "a changed source was exported from a stale selection"
            (args.output_dir / "crop.png").write_bytes(output.read_bytes())
            receipt = {"size": list(expected.size), "sha256": digest(output), "straight_alpha_exact": True,
                       "icc_profile": profile_name}
            if fixture is not None:
                receipt.update(maximum_color_error=color_error, source_sha256=source_digest,
                               overwrite_refused=True, stale_source_refused=True)
            return receipt
        finally:
            close_viewer(viewer)


def percentiles(values):
    ordered = sorted(values)
    return {f"p{p}_ms": ordered[math.ceil(len(ordered) * p / 100) - 1] for p in (50, 95, 99)}


def memory_soak(viewer, current, duration, switch):
    started = time.monotonic()
    interval = 30 if duration >= 3600 else 5
    command_at = started
    samples = []
    latencies = []

    def sample():
        process = Path(f"/proc/{viewer.pid}")
        status = (process / "status").read_text()
        rss = next(int(line.split()[1]) for line in status.splitlines() if line.startswith("VmRSS:"))
        children = set()
        for task in (process / "task").iterdir():
            try:
                children.update((task / "children").read_text().split())
            except FileNotFoundError:
                # Decoder and directory workers can finish between these reads.
                continue
        receipt = {"elapsed_seconds": time.monotonic() - started, "viewer_rss_kib": rss,
                   "active_children": len(children), "verified_switches": len(latencies)}
        samples.append(receipt)
        print(json.dumps({"memory_sample": receipt}), flush=True)

    sample()
    next_sample = started + interval
    while time.monotonic() < started + duration:
        current = (current + 1) % 72
        latencies.append(switch("Right", current))
        if time.monotonic() >= next_sample:
            sample()
            next_sample += interval
        command_at += 1
        time.sleep(max(0, command_at - time.monotonic()))
    sample()
    # Warmup has already completed through the sequential and paced round
    # trips. Use the ends of the measured interval, alongside raw peak RSS.
    count = min(10, max(1, len(samples) // 2))
    early = statistics.median(s["viewer_rss_kib"] for s in samples[:count])
    late = statistics.median(s["viewer_rss_kib"] for s in samples[-count:])
    return {
        "scope": "owned X11 actual navigation, one command per second, viewer PID RSS",
        "elapsed_seconds": samples[-1]["elapsed_seconds"],
        "samples": samples,
        "early_median_kib": early,
        "late_median_kib": late,
        "median_growth_percent": (late / early - 1) * 100,
        "peak_kib": max(s["viewer_rss_kib"] for s in samples),
        "switches": {"samples_ms": latencies, **percentiles(latencies)},
    }


def measure_switches(exposure, args, home, images):
    suffix = "jpg" if args.fixture == "jpeg-4k" else "png"
    log = args.output_dir / "switches.log"
    with log.open("wb") as stream:
        viewer = subprocess.Popen([args.viewer, "--", images / f"frame00.{suffix}"],
                                  stdout=stream, stderr=stream, env=image_env(home))
        try:
            window = wait_window(viewer, log)
            pixels.xdo("windowsize", "--sync", str(window), "960", "680")
            pixels.xdo("windowfocus", "--sync", str(window))
            pixels.wait_pixels(exposure, window, colors(0))

            def switch(key, target):
                started = time.monotonic_ns()
                pixels.key(key)
                reached = pixels.poll(lambda: matches(exposure, window, [(480, 375, colors(target))]),
                                      f"rendered image {target}")
                return (reached - started) / 1e6

            # A round trip ensures the initial directory scan has resolved
            # the next image before we start timing normal navigation.
            switch("Right", 1)
            switch("Left", 0)
            consecutive = [switch("Right", target) for target in range(1, args.switch_trials + 1)]
            neighbors = []
            for step in range(args.switch_trials):
                time.sleep(.18)
                direction = step % 2 == 0
                neighbors.append(switch("Right" if direction else "Left", args.switch_trials + int(direction)))
            result = {
                "scope": "owned X11 key request to verified image pixels after initial directory scan",
                "consecutive": {"samples_ms": consecutive, **percentiles(consecutive)},
                "paced_neighbors": {"between_commands_ms": 180, "samples_ms": neighbors, **percentiles(neighbors)},
            }
            if args.memory_soak_seconds:
                result["memory_soak"] = memory_soak(
                    viewer, args.switch_trials + len(neighbors) % 2, args.memory_soak_seconds, switch)
            return result
        finally:
            close_viewer(viewer)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--viewer", type=Path, required=True)
    parser.add_argument("--output-dir", type=Path, required=True)
    parser.add_argument("--trials", type=int, default=3, choices=range(1, 31))
    parser.add_argument("--switch-trials", type=int, default=0, choices=range(65),
                        help="Measure sequential and paced adjacent navigation")
    parser.add_argument("--navigation-only", action="store_true",
                        help="Run the switching benchmark against either repository version")
    parser.add_argument("--source-revision", help="Revision used to build the measured binary")
    parser.add_argument("--memory-soak-seconds", type=int, default=0,
                        help="Keep navigating for this many seconds and record viewer RSS")
    parser.add_argument("--fixture", choices=("png", "png-square10", "png-square20", "jpeg-4k"), default="png")
    parser.add_argument("--private-child", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.navigation_only and not args.switch_trials:
        parser.error("--navigation-only requires --switch-trials greater than zero")
    if args.memory_soak_seconds and not (args.navigation_only and 10 <= args.memory_soak_seconds <= 86400):
        parser.error("A memory soak requires --navigation-only and a duration of 10 to 86400 seconds")
    args.viewer = args.viewer.resolve(strict=True)
    if not args.private_child:
        with tempfile.TemporaryDirectory(prefix="jwm-gallery-display-") as temporary:
            home = Path(temporary)
            runtime = home / "runtime"
            runtime.mkdir(mode=0o700)
            env = dict(os.environ, HOME=str(home), XDG_RUNTIME_DIR=str(runtime), GIO_USE_VFS="local")
            for name in ("DISPLAY", "XAUTHORITY", "WAYLAND_DISPLAY", "DBUS_SESSION_BUS_ADDRESS"):
                env.pop(name, None)
            subprocess.run(["xvfb-run", "-a", "-s", "-screen 0 1280x900x24 -nolisten tcp",
                            "dbus-run-session", "--", sys.executable, __file__,
                            *sys.argv[1:], "--private-child"], check=True, env=env,
                           timeout=180 + args.memory_soak_seconds)
        return
    from PIL import Image
    os.environ["JWM_FILE_PREVIEW_PRIVATE_DISPLAY"] = os.environ["DISPLAY"]
    pixels.private_display()
    args.output_dir.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="jwm-gallery-files-") as temporary:
        home = Path(temporary)
        images = home / "photos"
        images.mkdir()
        dimensions = {"jpeg-4k": (3840, 2160), "png-square10": (1920, 1080), "png-square20": (3840, 2160), "png": (640, 400)}[args.fixture]
        suffix = "jpg" if args.fixture == "jpeg-4k" else "png"
        for index in range(72):
            Image.new("RGB", dimensions, colors(index)).save(images / f"frame{index:02}.{suffix}")
        with pixels.capture() as exposure:
            if not args.navigation_only:
                samples = [run_one(exposure, args, home, images, trial) for trial in range(args.trials)]
                verify_mirror(exposure, args, home)
                crop = verify_crop(args, home)
            switching = measure_switches(exposure, args, home, images) if args.switch_trials else None
    data = {"status": "passed", "fixture": {"kind": args.fixture, "dimensions": dimensions, "files": 72},
            "source_revision": args.source_revision,
            "physical_refresh_verified": False,
            "binary_sha256": hashlib.sha256(args.viewer.read_bytes()).hexdigest()}
    if args.fixture in ("png-square10", "png-square20"):
        # Worker thumbnail edge is 192. Both fixtures have the same expected
        # raster; only their source dimensions and exact factors differ.
        data["fixture"]["expected_thumbnail"] = [192, 108]
        data["fixture"]["square_factor"] = dimensions[0] // 192
    if not args.navigation_only:
        data.update({"cases": ["grid", "end-enter", "filmstrip click", "escape", "source replacement", "mirror", "crop export"],
                     "scope": "warm files, fresh viewer process, key to all 24 first-page X11 window pixels",
                     "crop": crop, "samples_ms": samples, **percentiles(samples)})
    if switching:
        data["switching"] = switching
        cpu = next((line.split(":", 1)[1].strip() for line in Path("/proc/cpuinfo").read_text().splitlines()
                    if line.startswith("model name")), platform.machine())
        data["environment"] = {"cpu": cpu, "architecture": platform.machine(), "kernel": platform.release()}
    (args.output_dir / "report.json").write_text(json.dumps(data, indent=2) + "\n")
    print(json.dumps(data))


if __name__ == "__main__":
    main()
