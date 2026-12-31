#!/usr/bin/env python3
"""Actual Picture X11 gray ICC paint, crop, and replacement acceptance."""
import argparse
import ctypes
import hashlib
import importlib.util
from io import BytesIO
import json
import os
from pathlib import Path
import subprocess
import struct
import sys
import tempfile

from PIL import Image, ImageCms

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("picture_gallery", HERE / "test-native-image-gallery.py")
gallery = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gallery)
pixels = gallery.pixels


def gray_profile():
    """Real LittleCMS D50 gray gamma-1 profile, not an RGB profile relabel."""
    lib = ctypes.CDLL("liblcms2.so.2")
    ptr = ctypes.c_void_p
    u32 = ctypes.c_uint32
    def function(name, args, result):
        f = getattr(lib, name)
        f.argtypes = args
        f.restype = result
        return f
    white = function("cmsD50_xyY", [], ptr)()
    curve = function("cmsBuildGamma", [ptr, ctypes.c_double], ptr)(None, 1.0)
    assert white and curve
    free_curve = function("cmsFreeToneCurve", [ptr], None)
    close = function("cmsCloseProfile", [ptr], ctypes.c_int)
    save = function("cmsSaveProfileToMem", [ptr, ptr, ctypes.POINTER(u32)], ctypes.c_int)
    profile = None
    try:
        profile = function("cmsCreateGrayProfile", [ptr, ptr], ptr)(white, curve)
        assert profile
        size = u32()
        assert save(profile, None, ctypes.byref(size)) and 132 <= size.value <= 1024 * 1024
        data = ctypes.create_string_buffer(size.value)
        assert save(profile, data, ctypes.byref(size))
        return data.raw[:size.value]
    finally:
        if profile:
            assert close(profile)
        free_curve(curve)


def lcms_reference(image, profile):
    luminance = image.getchannel("L")
    rgb = ImageCms.profileToProfile(luminance, BytesIO(profile), ImageCms.createProfile("sRGB"),
                                    renderingIntent=1, outputMode="RGB")
    rgba = rgb.convert("RGBA")
    if image.mode == "LA":
        rgba.putalpha(image.getchannel("A"))
    return rgba


def baseline_reference(path, binary):
    with tempfile.TemporaryDirectory(prefix="jwm-gray-oracle-") as temporary:
        raw = Path(temporary) / "rgba"
        subprocess.run([binary, path, raw], check=True, timeout=12)
        data = raw.read_bytes()
    assert len(data) >= 8
    width, height = struct.unpack("<II", data[:8])
    assert 0 < width <= 8192 and 0 < height <= 8192 and width*height <= 8_388_608
    assert len(data) == 8 + width*height*4
    return Image.frombytes("RGBA", (width,height), data[8:])


def crop_fixture(path, binary=None):
    profile = gray_profile()
    source = Image.new("LA", (160, 120), (64, 255))
    for y in range(2, source.height - 2):
        for x in range(2, source.width - 2):
            source.putpixel((x, y), ((x * 13 + y * 9) % 256, (x * 7 + y * 3) % 256))
    source.save(path, icc_profile=profile)
    expected = baseline_reference(path, binary) if binary else lcms_reference(source, profile)
    border = expected.getpixel((0, 0))[:3]
    assert all(abs(c - 64) >= 40 for c in border)
    assert len(set(source.getchannel("A").tobytes())) == 256
    assert expected.getchannel("A").tobytes() == source.getchannel("A").tobytes()
    return expected, border


def large_fixture(path, mode, value):
    profile = gray_profile()
    sample = (value, 255) if mode == "LA" else value
    source = Image.new(mode, (3840, 2160), sample)
    # The middle of the fit remains wholly opaque and uniform. Distinct
    # margins ensure this is not a flat placeholder for the whole image.
    if mode == "LA":
        source.paste((31, 0), (0, 0, 320, 2160))
        source.paste((201, 96), (3520, 0, 3840, 2160))
    else:
        source.paste(31, (0, 0, 320, 2160))
        source.paste(201, (3520, 0, 3840, 2160))
    expected = lcms_reference(Image.new(mode, (1, 1), sample), profile).getpixel((0, 0))[:3]
    assert abs(expected[0] - value) >= 35
    source.save(path, icc_profile=profile, format="PNG")
    return expected


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def show(exposure, args, home, source, expected, label):
    log = args.output_dir / f"{label}.log"
    with log.open("wb") as stream:
        viewer = subprocess.Popen([args.viewer, "--", source], stdout=stream, stderr=stream,
                                  env=gallery.image_env(home))
        try:
            window = gallery.wait_window(viewer, log)
            assert int(pixels.xdo("getwindowpid", str(window))) == viewer.pid
            pixels.xdo("windowsize", "--sync", str(window), "960", "680")
            pixels.xdo("windowfocus", "--sync", str(window))
            pixels.wait_pixels(exposure, window, expected)
            actual = pixels.colors(exposure, window)
            assert all(max(abs(a-b) for a,b in zip(sample,expected)) <= 12 for sample in actual)
            assert int(pixels.xdo("getwindowpid", str(window))) == viewer.pid
            gallery.save(window, args.output_dir / f"{label}.png")
            return {"source_sha256": digest(source), "expected_srgb": expected,
                    "actual_srgb_samples": actual, "mode": label}
        finally:
            gallery.close_viewer(viewer)


def verify(args):
    os.environ["JWM_FILE_PREVIEW_PRIVATE_DISPLAY"] = os.environ["DISPLAY"]
    pixels.private_display()
    args.output_dir.mkdir(parents=True, exist_ok=True)
    cases = []
    with tempfile.TemporaryDirectory(prefix="jwm-picture-gray-icc-") as directory:
        home = Path(directory)
        runtime = home / "runtime"
        runtime.mkdir(mode=0o700)
        os.environ["XDG_RUNTIME_DIR"] = str(runtime)
        with pixels.capture() as exposure:
            for mode in ("L", "LA"):
                source = home / "gray.png"
                expected = large_fixture(source, mode, 64)
                cases.append(show(exposure, args, home, source, expected, f"{mode}-4k"))
                stage = home / "staged.png"
                replacement = large_fixture(stage, mode, 128)
                assert replacement != expected
                stage.replace(source)
                cases.append(show(exposure, args, home, source, replacement, f"{mode}-replacement"))
                assert cases[-1]["source_sha256"] != cases[-2]["source_sha256"]
            crop = gallery.verify_crop(args, home, fixture=lambda path: crop_fixture(path,args.reference))
    (args.output_dir / "report.json").write_text(json.dumps({
        "status": "passed", "backend": "private X11", "cases": cases, "crop": crop
    }, indent=2) + "\n")
    print("PASS profiled 4K grayscale/gray-alpha Picture and independent rotated crop")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--viewer", type=Path, required=True)
    parser.add_argument("--reference", type=Path, required=True,
                        help="exact pinned pre-optimization decoder reference")
    parser.add_argument("--output-dir", type=Path, required=True)
    parser.add_argument("--private-child", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    args.viewer = args.viewer.resolve(strict=True)
    args.reference = args.reference.resolve(strict=True)
    args.output_dir = args.output_dir.resolve()
    if args.private_child:
        verify(args)
        return
    env = os.environ.copy()
    for key in ("DISPLAY", "XAUTHORITY", "DBUS_SESSION_BUS_ADDRESS", "AT_SPI_BUS_ADDRESS",
                "WAYLAND_DISPLAY", "WAYLAND_SOCKET"):
        env.pop(key, None)
    subprocess.run(["xvfb-run", "-a", "-s", "-screen 0 1280x900x24 -nolisten tcp",
                    "dbus-run-session", "--", sys.executable, __file__, *sys.argv[1:],
                    "--private-child"], check=True, env=env, timeout=180)


if __name__ == "__main__":
    main()
