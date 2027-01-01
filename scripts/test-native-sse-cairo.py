#!/usr/bin/env python3
"""Paired real Viewer worker packets and private X11 backing-pixel acceptance."""
import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import time

from PIL import Image

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("gallery", HERE / "test-native-image-gallery.py")
gallery = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gallery)
pixels = gallery.pixels
SIZE = (3840, 2160)
PACKED_SIZE = (1000, 500)
BANDS = {
    "mixed": ((229, 31, 71, 0), (192, 31, 80, 128), (137, 67, 221, 255),
              (71, 223, 54, 255), (238, 60, 173, 64)),
    "opaque": ((229, 31, 71, 255), (192, 31, 80, 255), (137, 67, 221, 255),
               (71, 223, 54, 255), (238, 60, 173, 255)),
}
CENTERS = (130, 305, 480, 655, 830)
Y = 340
RADIUS = 4


def digest(data):
    return hashlib.sha256(data).hexdigest()


def fixture(path, mode, size=SIZE):
    width, height = size
    image = Image.new("RGBA", size)
    for i, rgba in enumerate(BANDS[mode]):
        image.paste(rgba,
                    (i * width // 5, 0, (i + 1) * width // 5, height))
    image.save(path, format="PNG")
    with Image.open(path) as decoded:
        assert decoded.mode == "RGBA" and decoded.size == size
        assert not decoded.info, decoded.info
        assert decoded.tobytes() == image.tobytes()
    assert path.stat().st_size < 8 * 1024 * 1024
    return image


def packet_oracle(mode):
    width, height = SIZE
    row = b"".join((int.from_bytes(bytes([a, r*a//255, g*a//255, b*a//255]), "big")
                    .to_bytes(4, sys.byteorder)) * (width // 5) for r, g, b, a in BANDS[mode])
    return b"IMG1" + struct.pack("<II", width, height) + row * height


def check_packet(raw, mode):
    expected = packet_oracle(mode)
    assert len(raw) == len(expected), (len(raw), len(expected))
    assert raw[:12] == expected[:12], raw[:12]
    assert raw == expected, "Cairo packet differs from independent byte oracle"
    return digest(raw)


def worker(binary, source, mode, packed_source, packed_original):
    # A separate actual full Display worker, using the same parent-pid and
    # read-only stdin protocol as decode_for_view with disk cache disabled.
    with source.open("rb") as stream:
        result = subprocess.run([binary, "--isolated-image-decode", str(os.getpid()), "full", "png"],
                                stdin=stream, capture_output=True, timeout=15, check=True)
    full_hash = check_packet(result.stdout, mode)
    # Prove that the real common decoder returns canonical RGBA samples,
    # not a profiled RGB or reduced-size fallback. The independent
    # 1000x500 fixture stays within the existing 4 MiB RAW cache limit.
    with packed_source.open("rb") as stream:
        packed = subprocess.run([binary, "--isolated-image-decode", str(os.getpid()),
                                 "full", "png", "cache-samples"], stdin=stream,
                                capture_output=True, timeout=15, check=True).stdout
    tag = b"RAW4"
    assert packed[:12] == tag + struct.pack("<II", *PACKED_SIZE), packed[:12]
    assert packed[12:] == packed_original, "common decoder did not preserve packed samples"
    return {"full_display": full_hash, "packed": digest(packed)}


def check_patches(patches, mode):
    """Independently check opaque and alpha-composited interior colors.

    Cairo can round the background contribution by one code. Exact cross-arm
    comparison below additionally requires all 405 backing pixels identical.
    """
    if len(patches) != 5 or any(len(patch) != 81 for patch in patches):
        return False
    background = patches[0][0]
    for patch, (r, g, b, alpha) in zip(patches, BANDS[mode]):
        source = (r, g, b)
        for rgb in patch:
            if alpha == 255:
                if rgb != source:
                    return False
            elif alpha == 0:
                if rgb != background:
                    return False
            elif any(abs(channel - (color*alpha//255 + (bg*(255-alpha)+127)//255)) > 1
                     for channel, bg, color in zip(rgb, background, source)):
                return False
    return mode == "opaque" or background != BANDS[mode][0][:3]


def capture_patches(exposure, window):
    lib, display = exposure
    # One coherent XGetImage covers all five patches, not sequential frames.
    left, right = CENTERS[0]-RADIUS, CENTERS[-1]+RADIUS+1
    top = Y-RADIUS
    image = lib.XGetImage(display, window, left, top, right-left, 9, 0xffffff, 2)
    if not image:
        return None
    try:
        patches = []
        for center in CENTERS:
            patch = []
            for y in range(9):
                for x in range(center-RADIUS, center+RADIUS+1):
                    value = lib.XGetPixel(image, x-left, y)
                    patch.append(tuple((value >> shift)&255 for shift in (16, 8, 0)))
            patches.append(patch)
        return patches
    finally:
        lib.XDestroyImage(image)


def one(exposure, binary, source, mode, label, home, output):
    source_hash = digest(source.read_bytes())
    log = output / f"{label}.log"
    with log.open("wb") as stream:
        started = time.monotonic_ns()
        viewer = subprocess.Popen([binary, "--", source], stdout=stream, stderr=stream,
                                  env=gallery.image_env(home))
        try:
            window = gallery.wait_window(viewer, log)
            assert int(pixels.xdo("getwindowpid", str(window))) == viewer.pid
            pixels.xdo("windowsize", "--sync", str(window), "960", "680")
            pixels.xdo("windowfocus", "--sync", str(window))
            def correct():
                if pixels.window_size(exposure, window) != (960,680):
                    return None
                patches = capture_patches(exposure, window)
                if patches is not None and check_patches(patches, mode):
                    return time.monotonic_ns(), patches
                return None
            completed, patches = pixels.poll(correct, "exact RGBA/alpha interior pixels", 15)
            assert int(pixels.xdo("getwindowpid", str(window))) == viewer.pid
            assert digest(source.read_bytes()) == source_hash
            gallery.save(window, output / f"{label}.png")
            receipt = {"mode": mode, "source_sha256": source_hash, "arm": label.split("-")[0],
                       "size": [960,680], "patches": patches, "launch_to_pixels_ms":
                       (completed-started)/1e6}
            (output/f"{label}.json").write_text(json.dumps(receipt)+"\n")
            return receipt
        finally:
            gallery.close_viewer(viewer)


def verify(args):
    os.environ["JWM_FILE_PREVIEW_PRIVATE_DISPLAY"] = os.environ["DISPLAY"]
    pixels.private_display()
    args.output_dir.mkdir(parents=True, exist_ok=True)
    binaries = {"A": args.before, "B": args.after}
    report = {}
    with tempfile.TemporaryDirectory(prefix="picture-sse-cairo-") as directory:
        root = Path(directory)
        runtime = root / "runtime"
        runtime.mkdir(mode=0o700)
        os.environ["XDG_RUNTIME_DIR"] = str(runtime)
        with pixels.capture() as exposure:
            for mode in BANDS:
                images = root / mode
                images.mkdir()
                source = images / "rgba.png"
                fixture(source, mode)
                packed_source = root / f"{mode}-packed.png"
                packed_original = fixture(packed_source, mode, PACKED_SIZE).tobytes()
                packets = {arm: worker(binary, source, mode, packed_source, packed_original) for arm, binary in binaries.items()}
                assert packets["A"] == packets["B"]
                # Separate worker evidence does not by itself prove UI route.
                (args.output_dir / f"{mode}-packets.json").write_text(json.dumps({
                    "source_sha256": digest(source.read_bytes()), "source_mode": "RGBA", "alpha_pattern": mode,
                    "source_size": SIZE, "packed_source_size": PACKED_SIZE,
                    "packed_source_sha256": digest(packed_source.read_bytes()), "packet_sha256": packets})+"\n")
                receipts = []
                for i, arm in enumerate("ABBA" * 2):
                    home = root / f"{mode}-{i}"
                    home.mkdir()
                    receipts.append(one(exposure, binaries[arm], source, mode, f"{arm}-{mode}-{i}",
                                        home, args.output_dir))
                    assert receipts[-1]["patches"] == receipts[0]["patches"]
                    assert receipts[-1]["source_sha256"] == receipts[0]["source_sha256"]
                report[mode] = {"packet_sha256": packets, "receipts": receipts}
    (args.output_dir / "report.json").write_text(json.dumps(report)+"\n")
    print("PASS exact full worker packets and 16 private X11 RGBA/alpha paint receipts")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--before", type=Path, required=True)
    parser.add_argument("--after", type=Path, required=True)
    parser.add_argument("--output-dir", type=Path, required=True)
    parser.add_argument("--private-child", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    args.before = args.before.resolve(strict=True)
    args.after = args.after.resolve(strict=True)
    args.output_dir = args.output_dir.resolve()
    if args.private_child:
        verify(args)
        return
    env = os.environ.copy()
    for name in ("DISPLAY", "XAUTHORITY", "DBUS_SESSION_BUS_ADDRESS", "AT_SPI_BUS_ADDRESS",
                 "WAYLAND_DISPLAY", "WAYLAND_SOCKET"):
        env.pop(name, None)
    subprocess.run(["xvfb-run", "-a", "-s", "-screen 0 1280x900x24 -nolisten tcp",
                    "dbus-run-session", "--", sys.executable, __file__, *sys.argv[1:],
                    "--private-child"], check=True, env=env, timeout=300)


if __name__ == "__main__":
    main()
