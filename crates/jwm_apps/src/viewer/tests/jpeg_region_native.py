#!/usr/bin/env python3
"""Native 1:1 navigation of an oversized ordinary JPEG, never a fitted surrogate."""
import argparse
import hashlib
import io
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time

from PIL import Image, ImageDraw
from region_viewport_pixels import HEADER, STATUS, patches

SIZE = (8192, 8194)  # Just beyond the ordinary 64 Mi-pixel decoder gate.


def fixture(path):
    # Uniform aligned 8x8 blocks have identical gray JPEG reconstruction.
    image = Image.new("L", SIZE)
    draw = ImageDraw.Draw(image)
    for y in range(0, SIZE[1], 256):
        for x in range(0, SIZE[0], 256):
            shade = 40 + ((x // 256) * 29 + (y // 256) * 47) % 180
            draw.rectangle((x, y, min(x + 255, SIZE[0] - 1),
                            min(y + 255, SIZE[1] - 1)), fill=shade)
    image.save(path, "JPEG", quality=100, progressive=False)
    image.close()
    # Independent decoder used only for the source-space exact pixel oracle.
    decoded = Image.open(path)
    decoded.load()
    assert decoded.size == SIZE and decoded.mode == "L"
    return decoded


def source_crop(decoded, frame_size, center):
    list(patches(frame_size, center, SIZE))
    width, height = frame_size
    top = center[1] + HEADER - (HEADER + height - STATUS) // 2
    left = center[0] - width // 2
    return decoded.crop((left, top, left + width, top + height - HEADER - STATUS)).convert("RGB")


def run(args):
    args.evidence.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="jwm-jpeg-native-") as directory:
        root = Path(directory)
        path = root / "large.jpg"
        decoded = fixture(path)
        before = path.stat()
        version = lambda st: (st.st_dev, st.st_ino, st.st_size, st.st_mtime_ns, st.st_ctime_ns)
        env = dict(os.environ, GIO_USE_VFS="local")
        for key in ("HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_DATA_HOME",
                    "XDG_STATE_HOME", "XDG_RUNTIME_DIR"):
            private = root / key
            private.mkdir(mode=0o700)
            env[key] = str(private)
        for key in ("WAYLAND_DISPLAY", "WAYLAND_SOCKET", "AT_SPI_BUS_ADDRESS"):
            env.pop(key, None)
        report = {"source_dimensions": SIZE, "source_bytes": before.st_size,
                  "source_sha256": hashlib.sha256(path.read_bytes()).hexdigest(),
                  "binary_sha256": hashlib.sha256(args.binary.read_bytes()).hexdigest(),
                  "probe_sha256": hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
                  "scope": "private native X11 software window; synthetic input, not physical display",
                  "frames": []}
        with (args.evidence / "runtime.log").open("w") as log:
            proc = subprocess.Popen([str(args.binary.resolve()), "--", str(path)],
                                    env=env, stdout=log, stderr=log)
            try:
                def cmd(*argv):
                    return subprocess.check_output(list(map(str, argv)), env=env,
                                                   stderr=subprocess.PIPE).decode().strip()

                def shot(window):
                    data = subprocess.check_output(["import", "-window", window, "png:-"], env=env)
                    return Image.open(io.BytesIO(data)).convert("RGB")

                def wait(check, label):
                    until = time.monotonic() + 15
                    while time.monotonic() < until:
                        assert proc.poll() is None, (label, proc.returncode)
                        try:
                            value = check()
                            if value:
                                return value
                        except subprocess.CalledProcessError:
                            pass
                        time.sleep(.025)
                    raise AssertionError(label)

                def one_window():
                    windows = cmd("xdotool", "search", "--onlyvisible", "--pid", proc.pid).splitlines()
                    return windows[0] if len(windows) == 1 else None

                window = wait(one_window, "one native JPEG Viewer window")
                cmd("xdotool", "windowfocus", "--sync", window)
                assert cmd("xdotool", "getwindowfocus") == window
                size = shot(window).size
                viewport = (0, HEADER, size[0], size[1] - STATUS)

                def capture(center, name, started):
                    expected = source_crop(decoded, size, center).tobytes()
                    def match():
                        frame = shot(window)
                        return frame if frame.size == size and frame.crop(viewport).tobytes() == expected else None
                    frame = wait(match, name)
                    report["frames"].append({"name": name, "center": center,
                        "exact_viewport_pixels": size[0] * (size[1] - HEADER - STATUS),
                        "capture_ms": (time.monotonic_ns() - started) / 1e6})
                    frame.save(args.evidence / f"{name}.png")
                    return frame

                center = (SIZE[0] // 2, SIZE[1] // 2)
                capture(center, "center", time.monotonic_ns())
                # Visible source shifts by exactly 600 px; cache and old scan
                # must never paint the previous source coordinates as current.
                started = time.monotonic_ns()
                cmd("xdotool", "mousemove", "--window", window, 800, 378, "mousedown", 1,
                    "mousemove", "--window", window, 200, 378, "mouseup", 1)
                pan = (center[0] + 600, center[1])
                previous = capture(pan, "pan", started)
                started = time.monotonic_ns()
                cmd("xdotool", "key", "--clearmodifiers", "1")
                capture(center, "return", started)
                # Explicit Fit uses the entire 1/8 DCT raster, not a
                # scaled center crop. Verify all 1024 full source block
                # interiors using independently decoded source values.
                started = time.monotonic_ns()
                cmd("xdotool", "key", "--clearmodifiers", "f")
                scale = min(size[0] / SIZE[0], (viewport[3] - viewport[1]) / SIZE[1])
                left = (size[0] - SIZE[0] * scale) / 2
                origin_y = (viewport[1] + viewport[3] - SIZE[1] * scale) / 2
                probes = []
                for sy in range(128, SIZE[1] - 128, 256):
                    for sx in range(128, SIZE[0] - 127, 256):
                        shade = decoded.getpixel((sx, sy))
                        x = round(left + sx * scale)
                        y = round(origin_y + sy * scale)
                        probes.append((x, y, (shade, shade, shade)))
                assert len(probes) == 1024
                def fit_exact():
                    frame = shot(window)
                    if frame.size != size:
                        return None
                    return frame if all(
                        frame.getpixel((x + dx, y + dy)) == expected
                        for x, y, expected in probes
                        for dx in range(-2, 3) for dy in range(-2, 3)
                    ) else None
                frame = wait(fit_exact, "whole JPEG DCT Fit exact distant interiors")
                report["fit"] = {"exact_interior_pixels": len(probes) * 25,
                                  "source_blocks": len(probes),
                                  "capture_ms": (time.monotonic_ns() - started) / 1e6}
                frame.save(args.evidence / "fit.png")
                started = time.monotonic_ns()
                cmd("xdotool", "key", "--clearmodifiers", "1")
                capture(center, "return-after-fit", started)
                started = time.monotonic_ns()
                cmd("xdotool", "key", "--clearmodifiers", "f")
                frame = wait(fit_exact, "cached whole JPEG Fit before replacement")
                report["fit_revisit_ms"] = (time.monotonic_ns() - started) / 1e6
                frame.save(args.evidence / "fit-revisit.png")
                assert version(path.stat()) == version(before)
                # Same-size path replacement must not expose any original image.
                replacement = root / "replacement"
                with replacement.open("wb") as stream:
                    stream.write(b"not the original JPEG")
                    stream.truncate(before.st_size)
                replacement.replace(path)
                assert path.stat().st_ino != before.st_ino and path.stat().st_size == before.st_size
                with Image.open(args.replacement_reference) as reference:
                    reference_pixels = reference.convert("RGB").crop(viewport).tobytes()
                    assert reference.size == size
                def refused():
                    frame = shot(window)
                    return frame if frame.size == size and frame.crop(viewport).tobytes() == reference_pixels else None
                frame = wait(refused, "same-name replacement exact refusal")
                frame.save(args.evidence / "replacement-refused.png")
                assert frame.crop(viewport).tobytes() != previous.crop(viewport).tobytes()
                cmd("xdotool", "key", "--clearmodifiers", "ctrl+w")
                assert proc.wait(timeout=10) == 0
                report["same_size_replacement_refused"] = True
                report["closed"] = True
                (args.evidence / "report.json").write_text(json.dumps(report, indent=2) + "\n")
                print(json.dumps(report))
            finally:
                decoded.close()
                if proc.poll() is None:
                    proc.terminate()
                    try:
                        proc.wait(timeout=3)
                    except subprocess.TimeoutExpired:
                        proc.kill()
                        proc.wait()


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--evidence", required=True, type=Path)
    parser.add_argument("--replacement-reference", required=True, type=Path)
    run(parser.parse_args())
