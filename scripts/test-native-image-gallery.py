#!/usr/bin/env python3
"""Drive the native image grid and filmstrip in an owned X11 display."""
import argparse
import hashlib
import importlib.util
import json
import math
import os
from pathlib import Path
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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--viewer", type=Path, required=True)
    parser.add_argument("--output-dir", type=Path, required=True)
    parser.add_argument("--trials", type=int, default=3, choices=range(1, 31))
    parser.add_argument("--fixture", choices=("png", "jpeg-4k"), default="png")
    parser.add_argument("--private-child", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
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
                            *sys.argv[1:], "--private-child"], check=True, env=env, timeout=180)
        return
    from PIL import Image
    os.environ["JWM_FILE_PREVIEW_PRIVATE_DISPLAY"] = os.environ["DISPLAY"]
    pixels.private_display()
    args.output_dir.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="jwm-gallery-files-") as temporary:
        home = Path(temporary)
        images = home / "photos"
        images.mkdir()
        dimensions = (3840, 2160) if args.fixture == "jpeg-4k" else (640, 400)
        suffix = "jpg" if args.fixture == "jpeg-4k" else "png"
        for index in range(72):
            Image.new("RGB", dimensions, colors(index)).save(images / f"frame{index:02}.{suffix}")
        with pixels.capture() as exposure:
            samples = [run_one(exposure, args, home, images, trial) for trial in range(args.trials)]
            verify_mirror(exposure, args, home)
    ordered = sorted(samples)
    data = {"status": "passed", "cases": ["grid", "end-enter", "filmstrip click", "escape", "source replacement", "mirror"],
            "scope": "warm files, fresh viewer process, key to all 24 first-page X11 window pixels",
            "fixture": {"kind": args.fixture, "dimensions": dimensions, "files": 72},
            "physical_refresh_verified": False, "samples_ms": samples,
            "p95_ms": ordered[math.ceil(.95 * len(ordered))-1],
            "binary_sha256": hashlib.sha256(args.viewer.read_bytes()).hexdigest()}
    (args.output_dir / "report.json").write_text(json.dumps(data, indent=2) + "\n")
    print(json.dumps(data))


if __name__ == "__main__":
    main()
