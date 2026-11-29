#!/usr/bin/env python3
"""Opt-in Quick Preview pixel pilot for a private 24-bit Xvfb display."""

import argparse
import ctypes as c
import hashlib
import json
import os
import statistics
import subprocess as sp
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path


def xdo(*args):
    return sp.check_output(["xdotool", *args], text=True, timeout=8).strip()


def poll(condition, label, time_limit=8):
    deadline = time.monotonic() + time_limit
    while time.monotonic() < deadline:
        result = condition()
        if result is not None:
            return result
        time.sleep(0.007)
    raise RuntimeError(f"Timed out: {label}")


def find_window(pattern):
    try:
        windows = xdo("search", "--onlyvisible", "--name", pattern).splitlines()
    except sp.CalledProcessError as error:
        if error.returncode != 1:
            raise
        return None
    if len(windows) != 1:
        raise RuntimeError(f"Expected one owned window for {pattern!r}: {windows}")
    return int(windows[0])


def key(name):
    xdo("key", "--clearmodifiers", "--delay", "0", name)


@contextmanager
def running(binary, root):
    with tempfile.TemporaryDirectory(prefix="jwm-preview-xdg-") as xdg:
        env = os.environ | {
            "HOME": xdg,
            "XDG_STATE_HOME": xdg,
            "XDG_CONFIG_HOME": xdg,
            "XDG_DATA_HOME": xdg,
            "GDK_BACKEND": "x11",
            "GSK_RENDERER": "cairo",
            "GTK_A11Y": "none",
        }
        player = sp.Popen([binary, "--", root], env=env)
        try:
            yield player.pid
        finally:
            if player.poll() is None:
                player.terminate()
                try:
                    player.wait(timeout=3)
                except sp.TimeoutExpired:
                    player.kill()
                    player.wait(timeout=3)


def xlib():
    ptr, ul, ui, ii = c.c_void_p, c.c_ulong, c.c_uint, c.c_int
    lib = c.CDLL("libX11.so.6")
    funcs = {
        "XOpenDisplay": ([c.c_char_p], ptr),
        "XCloseDisplay": ([ptr], ii),
        "XGetGeometry": (
            [ptr, ul, c.POINTER(ul), c.POINTER(ii), c.POINTER(ii)]
            + [c.POINTER(ui)] * 4, ii
        ),
        "XGetImage": ([ptr, ul, ii, ii, ui, ui, ul, ii], ptr),
        "XGetPixel": ([ptr, ii, ii], ul),
        "XDestroyImage": ([ptr], ii),
    }
    for name, (args, result) in funcs.items():
        fn = getattr(lib, name)
        fn.argtypes, fn.restype = args, result
    return lib


@contextmanager
def capture():
    lib = xlib()
    display = lib.XOpenDisplay(None)
    if not display:
        raise RuntimeError("Private X11 display not available")
    try:
        yield lib, display
    finally:
        lib.XCloseDisplay(display)


def colors(exposure, window):
    lib, display = exposure
    root, x, y = c.c_ulong(), c.c_int(), c.c_int()
    width, height, border, depth = (c.c_uint() for _ in range(4))
    args = (root, x, y, width, height, border, depth)
    if not lib.XGetGeometry(display, window, *(c.byref(v) for v in args)):
        raise RuntimeError("Preview window disappeared")
    if depth.value not in (24, 32) or min(width.value, height.value) < 160:
        raise RuntimeError(f"Unsupported preview depth or size: {[v.value for v in args[3:]]}")
    # Window, not desktop pixels. At center the six markers are distinguishable.
    crop = lib.XGetImage(
        display, window, width.value // 2 - 2, height.value // 2 - 2,
        5, 5, 0x00FFFFFF, 2,
    )
    if not crop:
        raise RuntimeError("Preview backing image unavailable")
    try:
        rgbs = []
        for i, j in ((0, 0), (4, 0), (2, 2), (0, 4), (4, 4)):
            rgb = lib.XGetPixel(crop, i, j)
            rgbs.append(tuple((rgb >> shift) & 255 for shift in (16, 8, 0)))
        return rgbs
    finally:
        lib.XDestroyImage(crop)


def measure_burst(exposure, preview, entries, trial):
    """Start on verified red; request green, large blue, then yellow without waiting."""
    period_ns = 50_000_000
    names = [item["name"] for item in entries[:4]]
    expected = [tuple(item["center_rgb"]) for item in entries[:4]]
    sent = []
    observations = []
    final_seen = None

    def sample():
        nonlocal final_seen
        frame = colors(exposure, preview)
        stamp = time.monotonic_ns()
        match = next(
            (idx for idx, rgb in enumerate(expected)
             if all(max(abs(a - b) for a, b in zip(px, rgb)) <= 12 for px in frame)),
            None,
        )
        if match == 3 and len(sent) == 3 and final_seen is None:
            final_seen = stamp
        if final_seen is not None and match in (0, 1, 2):
            raise RuntimeError(f"Older frame {names[match]} appeared after the requested yellow")
        if not observations or observations[-1][1] != match:
            observations.append((stamp, match))
        return stamp

    sample()
    origin = time.monotonic_ns()
    for idx in range(3):
        # Poll during each gap. The observed dispatch gap is reported even if
        # scheduler delay or event injection makes it miss the intended cadence.
        due = origin + idx * period_ns
        while time.monotonic_ns() < due:
            sample()
            time.sleep(0.004)
        sent.append(time.monotonic_ns())
        key("ctrl+Page_Down")

    timeout = sent[-1] + 8_000_000_000
    quiet_ns = 350_000_000
    while True:
        stamp = sample()
        if final_seen is not None and stamp >= final_seen + quiet_ns:
            if observations[-1][1] != 3:
                raise RuntimeError("Requested yellow was not retained to the end of observation")
            break
        if stamp >= timeout:
            raise RuntimeError("Final requested yellow was not painted in time")
        time.sleep(0.004)
    # Dispatch timestamps are not compositor acknowledgments. Observation
    # timestamps are samples, not the actual instant a frame was painted.
    ref = sent[0]
    events = ",".join(f"{names[i + 1]}@{(t - ref) / 1e6:.3f}" for i, t in enumerate(sent))
    frames = ",".join(
        f"{('other' if idx is None else names[idx])}@{(t - ref) / 1e6:.3f}"
        for t, idx in observations
    )
    print(
        f"JWM Files preview burst: trial={trial + 1} dispatch_ms={events} "
        f"sample_ms={frames} final_after_ms={(final_seen - sent[-1]) / 1e6:.3f}"
    )


def wait_pixels(exposure, window, rgb):
    def matched():
        actual = colors(exposure, window)
        if all(max(abs(a - b) for a, b in zip(px, rgb)) <= 12 for px in actual):
            return time.monotonic_ns()
        return None
    return poll(matched, f"center RGB {rgb}")


def verified_fixture(directory):
    manifest = json.loads((directory / "manifest.json").read_text(encoding="utf-8"))
    if manifest["schema"] != "jwm-preview-task-fixture-1" or manifest["root"] != "images":
        raise ValueError("Wrong preview fixture schema")
    images = directory / "images"
    entries = sorted(manifest["images"], key=lambda item: item["name"])
    names = [item["name"] for item in entries]
    if len(names) != 6 or len(set(names)) != 6 or sorted(p.name for p in images.iterdir()) != names:
        raise ValueError("Wrong preview fixture directory")
    for item in entries:
        p = images / item["name"]
        if not p.is_file() or p.is_symlink() or Path(item["name"]).name != item["name"]:
            raise ValueError("Unexpected preview fixture path")
        if hashlib.sha256(p.read_bytes()).hexdigest() != item["sha256"]:
            raise ValueError(f"Preview fixture bytes changed: {p.name}")
    return images, entries


def measure(binary, fixture, trials, burst=False):
    owned = os.environ.get("JWM_FILE_PREVIEW_PRIVATE_DISPLAY")
    if not owned or not owned.startswith(":") or owned != os.environ.get("DISPLAY"):
        raise RuntimeError("Run only under a dedicated xvfb-run; see the protocol")
    images, entries = verified_fixture(fixture)
    rows = []
    with capture() as exposure:
        for trial in range(trials):
            with running(binary, images) as pid:
                window = poll(
                    lambda: find_window(r"^JWM Files · .*/images$"), "Files listing"
                )
                if int(xdo("getwindowpid", str(window))) != pid:
                    raise RuntimeError("Files listing is not owned by the pilot process")
                xdo("windowfocus", "--sync", str(window))
                # Same row click as the existing X11 smoke, after listing mapping.
                time.sleep(0.25)
                xdo("mousemove", "--window", str(window), "350", "72", "click", "1")
                start = time.monotonic_ns()
                key("space")
                preview = poll(lambda: find_window(r"^JWM Files · Preview$"), "Preview")
                if int(xdo("getwindowpid", str(preview))) != pid:
                    raise RuntimeError("Preview is not owned by the pilot process")
                stamp = wait_pixels(exposure, preview, entries[0]["center_rgb"])
                rows.append(("fresh", trial, entries[0]["name"], (stamp - start) / 1e6))
                xdo("windowfocus", "--sync", str(preview))
                if burst:
                    measure_burst(exposure, preview, entries, trial)
                    continue
                for item in entries[1:]:
                    start = time.monotonic_ns()
                    key("ctrl+Page_Down")
                    stamp = wait_pixels(exposure, preview, item["center_rgb"])
                    rows.append(("paced", trial, item["name"], (stamp - start) / 1e6))
    return rows


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("binary", type=Path)
    p.add_argument("fixture", type=Path)
    p.add_argument("--trials", type=int, default=3, choices=range(1, 11))
    p.add_argument("--burst", action="store_true", help="run the fast navigation arm instead")
    args = p.parse_args()
    rows = measure(
        args.binary.resolve(strict=True), args.fixture.resolve(strict=True),
        args.trials, burst=args.burst,
    )
    if args.burst:
        return
    for mode, trial, name, elapsed in rows:
        print(f"JWM Files preview pilot: {mode} trial={trial + 1} body={name} input-to-x11-pixels-ms={elapsed:.3f}")
    for mode in ("fresh", "paced"):
        timings = [row[3] for row in rows if row[0] == mode]
        ordered = sorted(timings)
        p95 = ordered[(95 * len(ordered) + 99) // 100 - 1]
        print(
            f"JWM Files preview pilot summary: {mode} n={len(timings)} "
            f"median_ms={statistics.median(timings):.3f} p95_ms={p95:.3f}"
        )


if __name__ == "__main__":
    main()
