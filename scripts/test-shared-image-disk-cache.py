#!/usr/bin/env python3
"""Exercise the opt-in image disk cache through actual private X11 windows."""
import argparse
from contextlib import contextmanager
import importlib.util
import json
import os
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
PILOT = ROOT / "crates/jwm_files/tests/preview-x11-pixel-pilot.py"
spec = importlib.util.spec_from_file_location("preview_pixels", PILOT)
pixels = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pixels)


@contextmanager
def app(binary, path, env, log_path):
    with log_path.open("wb") as log:
        process = subprocess.Popen([binary, "--", path], env=env, stderr=log)
        try:
            yield process
        finally:
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait(timeout=3)


def own_window(title, label, process):
    window = pixels.poll(lambda: pixels.find_window(title), label)
    assert int(pixels.xdo("getwindowpid", str(window))) == process.pid
    return window


def viewer(exposure, binary, source, env, color, log, hit):
    with app(binary, source, env, log) as process:
        def visible():
            assert process.poll() is None, log.read_text(errors="replace")
            try:
                found = pixels.xdo("search", "--onlyvisible", "--class", r"^org.jwm.ImageViewer$")
            except subprocess.CalledProcessError as error:
                if error.returncode != 1:
                    raise
                return None
            assert len(found.splitlines()) == 1
            return int(found)

        window = pixels.poll(visible, "Viewer window")
        pixels.wait_pixels(exposure, window, color)
        assert (b"JWM Viewer image disk cache hit" in log.read_bytes()) == hit


def preview(exposure, binary, source, env, color, log, hit):
    with app(binary, source.parent, env, log) as process:
        listing = own_window(r"^JWM Files · .*/disk-cache-images$", "Files listing", process)
        pixels.xdo("windowfocus", "--sync", str(listing))
        time.sleep(0.25)
        pixels.xdo("mousemove", "--window", str(listing), "350", "72", "click", "1")
        pixels.key("space")
        window = own_window(r"^JWM Files · Preview$", "Files Quick Preview", process)
        pixels.wait_pixels(exposure, window, color)
        if hit is not None:
            assert (b"phase=disk_cache_hit" in log.read_bytes()) == hit


def linear_rgb_profile():
    from PIL import ImageCms

    # Keep the sRGB primaries and white point but assign linear transfer
    # curves. Little CMS also supplies an independent reference transform.
    data = bytearray(ImageCms.ImageCmsProfile(ImageCms.createProfile("sRGB")).tobytes())
    count = struct.unpack_from(">I", data, 128)[0]
    seen = set()
    curve = struct.pack(">4sIIH", b"curv", 0, 1, 256)
    for index in range(count):
        tag, start, length = struct.unpack_from(">4sII", data, 132 + index * 12)
        if tag in (b"rTRC", b"gTRC", b"bTRC"):
            assert length >= len(curve) and start + length <= len(data)
            data[start:start + length] = curve.ljust(length, b"\0")
            seen.add(tag)
    assert len(seen) == 3
    return bytes(data)


def verify(args):
    from io import BytesIO
    from PIL import Image, ImageCms
    os.environ["JWM_FILE_PREVIEW_PRIVATE_DISPLAY"] = os.environ["DISPLAY"]
    pixels.private_display()
    args.output_dir.mkdir(parents=True, exist_ok=True)
    cases = []
    with tempfile.TemporaryDirectory(prefix="jwm-cache-interop-") as temporary:
        home = Path(temporary)
        images = home / "disk-cache-images"
        images.mkdir()
        source = images / "disk-cache-fixture.png"
        source_rgb = (64, 128, 16)
        replacement = (20, 203, 72)
        profile = linear_rgb_profile()
        fixture = Image.new("RGB", (480, 320), source_rgb)
        srgb = ImageCms.createProfile("sRGB")
        original = ImageCms.profileToProfile(fixture, BytesIO(profile), srgb,
                                             renderingIntent=1, outputMode="RGB").getpixel((0, 0))
        assert all(abs(a - b) >= 40 for a, b in zip(source_rgb, original))
        fixture.save(source, icc_profile=profile)
        runtime = home / "runtime"
        runtime.mkdir(mode=0o700)
        env = dict(os.environ, HOME=str(home), XDG_RUNTIME_DIR=str(runtime),
                   XDG_STATE_HOME=str(home / "state"), XDG_CONFIG_HOME=str(home / "config"),
                   XDG_DATA_HOME=str(home / "data"), GTK_A11Y="none", GDK_BACKEND="x11",
                   GIO_USE_VFS="local", GSK_RENDERER="cairo", GTK_USE_PORTAL="0",
                   JWM_IMAGE_DISK_CACHE="1", JWM_IMAGE_DISK_CACHE_TRACE="1",
                   JWM_FILE_PREVIEW_TRACE="1", JWM_FILE_PREVIEW_PREFETCH="0")
        for variable in ("WAYLAND_DISPLAY", "WAYLAND_SOCKET", "JWM_IPC_SOCKET"):
            env.pop(variable, None)
        with pixels.capture() as exposure:
            env["XDG_CACHE_HOME"] = str(home / "viewer-cache")
            viewer(exposure, args.viewer, source, env, original, args.output_dir / "viewer-seed.log", False)
            entries = list((Path(env["XDG_CACHE_HOME"]) / "jwm-image-rasters-v1").glob("raster-*"))
            assert len(entries) == 1
            preview(exposure, args.files, source, env, original, args.output_dir / "files-from-viewer.log", True)
            cases.append("viewer-to-files")

            env["XDG_CACHE_HOME"] = str(home / "files-cache")
            preview(exposure, args.files, source, env, original, args.output_dir / "files-seed.log", None)
            viewer(exposure, args.viewer, source, env, original, args.output_dir / "viewer-from-files.log", True)
            cases.append("files-to-viewer")

            staging = images / "replacement"
            Image.new("RGB", (480, 320), replacement).save(staging, format="PNG")
            staging.replace(source)
            viewer(exposure, args.viewer, source, env, replacement, args.output_dir / "viewer-replacement.log", False)
            preview(exposure, args.files, source, env, replacement, args.output_dir / "files-replacement.log", True)
            cases.append("replacement-invalidation")
            tiff = images / "profiled.tiff"
            fixture.save(tiff, icc_profile=profile)
            viewer(exposure, args.viewer, tiff, env, original, args.output_dir / "viewer-profiled-tiff.log", False)
            cases.append("viewer-profiled-tiff-fallback")
    (args.output_dir / "report.json").write_text(json.dumps({
        "status": "passed", "cases": cases, "renderer": "private X11",
        "linear_profile_samples": source_rgb, "reference_srgb_samples": original,
        "viewer": str(args.viewer), "files": str(args.files),
    }, indent=2) + "\n")
    print("PASS cross-process ICC-managed Viewer/Files disk cache, source replacement and TIFF fallback")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--viewer", type=Path, required=True)
    parser.add_argument("--files", type=Path, required=True)
    parser.add_argument("--output-dir", type=Path, required=True)
    parser.add_argument("--private-child", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    args.viewer = args.viewer.resolve(strict=True)
    args.files = args.files.resolve(strict=True)
    if args.private_child:
        verify(args)
        return
    env = os.environ.copy()
    for variable in ("DISPLAY", "XAUTHORITY", "DBUS_SESSION_BUS_ADDRESS", "WAYLAND_DISPLAY"):
        env.pop(variable, None)
    with tempfile.TemporaryDirectory(prefix="jwm-cache-session-") as temporary:
        home = Path(temporary)
        runtime = home / "runtime"
        runtime.mkdir(mode=0o700)
        env.update(HOME=str(home), XDG_RUNTIME_DIR=str(runtime),
                   XDG_STATE_HOME=str(home / "state"), XDG_CONFIG_HOME=str(home / "config"),
                   XDG_DATA_HOME=str(home / "data"), XDG_CACHE_HOME=str(home / "cache"),
                   GIO_USE_VFS="local")
        subprocess.run(
            ["xvfb-run", "-a", "-s", "-screen 0 1280x800x24 -nolisten tcp", "dbus-run-session",
             "--", sys.executable, __file__, *sys.argv[1:], "--private-child"],
            check=True, env=env, timeout=100,
        )


if __name__ == "__main__":
    main()
