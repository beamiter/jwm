#!/usr/bin/env python3
"""Isolate in-memory JPEG decode and predecoded RGBA-to-X11 pixels."""
import argparse
import importlib.util
import os
import subprocess
import time
from pathlib import Path

spec = importlib.util.spec_from_file_location(
    "preview_pixels", Path(__file__).with_name("preview-x11-pixel-pilot.py")
)
pixels = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pixels)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("fixture", type=Path)
    parser.add_argument("--trials", type=int, choices=range(1, 11), default=3)
    args = parser.parse_args()
    owned = os.environ.get("JWM_FILE_PREVIEW_PRIVATE_DISPLAY", "")
    if not owned.startswith(":") or owned != os.environ.get("DISPLAY"):
        parser.error("use a dedicated Xvfb display")
    images, entries = pixels.verified_fixture(args.fixture)
    blue = next(item for item in entries if item["name"] == "03-large-blue.jpg")
    env = os.environ | {"GDK_BACKEND": "x11", "GSK_RENDERER": "cairo", "GTK_A11Y": "none"}
    child = subprocess.Popen(
        [args.binary.resolve(), images / blue["name"], str(args.trials)], env=env
    )
    try:
        def ready():
            if child.poll() is not None:
                raise RuntimeError(f"stage probe exited with status {child.returncode}")
            return pixels.find_window(r"^JWM preview stage pilot$")
        window = pixels.poll(ready, "stage probe", time_limit=45)
        if int(pixels.xdo("getwindowpid", str(window))) != child.pid:
            raise RuntimeError("stage window belongs to a different process")
        pixels.xdo("windowfocus", "--sync", str(window))
        with pixels.capture() as exposure:
            for trial in range(args.trials):
                order = [("f", "fit"), ("o", "original")]
                if trial % 2:
                    order.reverse()
                for key, mode in order:
                    pixels.key("r")
                    pixels.wait_pixels(exposure, window, [222, 30, 42])
                    start = time.monotonic_ns()
                    pixels.key(key)
                    end = pixels.wait_pixels(exposure, window, blue["center_rgb"])
                    print(f"predecoded_key_to_x11 trial={trial+1} mode={mode} ms={(end-start)/1e6:.3f}", flush=True)
    finally:
        child.terminate()
        try:
            child.wait(timeout=3)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait()


if __name__ == "__main__":
    main()
