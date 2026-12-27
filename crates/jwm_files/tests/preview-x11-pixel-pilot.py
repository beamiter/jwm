#!/usr/bin/env python3
"""Opt-in Quick Preview pixel pilot for a private 24-bit Xvfb display."""

import argparse
import ctypes as c
import hashlib
import json
import os
import re
import shutil
import stat
import statistics
import subprocess as sp
import tempfile
import time
from contextlib import ExitStack, contextmanager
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
def running(binary, root, stderr=None, extra_env=None):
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
        env.update(extra_env or {})
        player = sp.Popen([binary, "--", root], env=env, stderr=stderr)
        try:
            yield player
        finally:
            if player.poll() is None:
                player.terminate()
                try:
                    player.wait(timeout=3)
                except sp.TimeoutExpired:
                    player.kill()
                    player.wait(timeout=3)


def private_display():
    """Require an explicit private display; TCP also needs a live owned Xvfb.

    Linux sandboxes can give different tools different Unix socket namespaces.
    The loopback route is accepted only with the wrapper's process and private
    authority receipts, never merely because DISPLAY happens to use loopback.
    """
    display = os.environ.get("DISPLAY", "")
    if os.environ.get("JWM_FILE_PREVIEW_PRIVATE_DISPLAY") != display or not display:
        raise RuntimeError("Run only on an explicitly owned private Xvfb display")
    if re.fullmatch(r":\d+(?:\.\d+)?", display):
        return display
    match = re.fullmatch(r"127\.0\.0\.1:(\d+)(?:\.\d+)?", display)
    pid = os.environ.get("JWM_FILE_PREVIEW_PRIVATE_XVFB_PID", "")
    authority = os.environ.get("JWM_FILE_PREVIEW_PRIVATE_XAUTHORITY", "")
    if (match is None or not pid.isdecimal() or int(pid) <= 0
            or not authority or authority != os.environ.get("XAUTHORITY")):
        raise RuntimeError("Loopback X11 requires the private Xvfb process and authority receipts")
    auth = Path(authority)
    info = auth.lstat()
    process = Path("/proc") / pid
    if (not auth.is_absolute() or not stat.S_ISREG(info.st_mode)
            or info.st_uid != os.getuid() or stat.S_IMODE(info.st_mode) != 0o600
            or info.st_size > 4096 or process.stat().st_uid != os.getuid()
            or Path(os.readlink(process / "exe")).name != "Xvfb"):
        raise RuntimeError("The claimed Xvfb or its authority file is not privately owned")
    command = os.fsdecode((process / "cmdline").read_bytes()).rstrip("\0").split("\0")
    pairs = set(zip(command, command[1:]))
    required = {("-auth", authority), ("-listen", "tcp"),
                ("-nolisten", "local"), ("-nolisten", "unix")}
    if (f":{match[1]}" not in command or "-ac" in command
            or not required.issubset(pairs)):
        raise RuntimeError("The claimed Xvfb does not match this private display and cookie")
    if not private_cookie(auth.read_bytes(), match[1]):
        raise RuntimeError("The private authority receipt has no matching MIT cookie")
    return display


def private_cookie(raw, number):
    """The TCP wrapper writes one FamilyWild record; never log its cookie."""
    if len(raw) < 2 or int.from_bytes(raw[:2], "big") != 65535:
        return False
    offset, fields = 2, []
    for _ in range(4):
        if offset + 2 > len(raw):
            return False
        size = int.from_bytes(raw[offset:offset + 2], "big")
        offset += 2
        if offset + size > len(raw):
            return False
        fields.append(raw[offset:offset + size])
        offset += size
    return (offset == len(raw) and fields[0] == b"" and fields[1] == number.encode("ascii")
            and fields[2] == b"MIT-MAGIC-COOKIE-1" and len(fields[3]) == 16)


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


def window_size(exposure, window):
    lib, display = exposure
    root, x, y = c.c_ulong(), c.c_int(), c.c_int()
    width, height, border, depth = (c.c_uint() for _ in range(4))
    args = (root, x, y, width, height, border, depth)
    if not lib.XGetGeometry(display, window, *(c.byref(v) for v in args)):
        raise RuntimeError("Preview window disappeared")
    if depth.value not in (24, 32) or min(width.value, height.value) < 160:
        raise RuntimeError(f"Unsupported preview depth or size: {[v.value for v in args[3:]]}")
    return width.value, height.value


def colors(exposure, window):
    lib, display = exposure
    width, height = window_size(exposure, window)
    # Window, not desktop pixels. At center the six markers are distinguishable.
    crop = lib.XGetImage(
        display, window, width // 2 - 2, height // 2 - 2,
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


def verify_large_marker(pixel, width, height, rgb, bars):
    """Locate the colored rectangle in the capture, then check its asymmetric bars."""
    def near(x, y, color):
        return max(abs(a - b) for a, b in zip(pixel(x, y), color)) <= 16

    cx, cy = width // 2, height // 2
    if not near(cx, cy, rgb):
        raise RuntimeError("Large JPEG center did not retain its color")
    # The center column is beyond the three bars. Its contiguous segment
    # fixes the marker's vertical bounds independent of GTK toolbar height.
    top = bottom = cy
    while top > 0 and near(cx, top - 1, rgb):
        top -= 1
    while bottom + 1 < height and near(cx, bottom + 1, rgb):
        bottom += 1
    row = (top + bottom) // 2
    left = right = cx
    while left > 0 and near(left - 1, row, rgb):
        left -= 1
    while right + 1 < width and near(right + 1, row, rgb):
        right += 1
    if right - left < 64 or bottom - top < 48:
        raise RuntimeError("Large JPEG marker too small for the bar checks")
    # Fixture rectangle is [1/8,7/8] × [1/6,5/6] of the image. Probe the
    # middle of each bar and the following blue gap, away from JPEG edges.
    y = round(top + ((17 / 24 - 1 / 6) / (2 / 3)) * (bottom - top))
    for i in range(bars):
        for offset, color in [(0.22, (255, 255, 255)), (0.27, rgb)]:
            x = round(left + ((offset + 0.10 * i - 1 / 8) / 0.75) * (right - left))
            if not near(x, y, color):
                raise RuntimeError(f"Wrong marker bar or gap {i + 1} in large JPEG")
    return left, top, right, bottom


# Coordinates are in the source image, away from the center/bar probes.
ALPHA_PATCHES = ((0.19, 0, 0), (0.29, 255, 0), (0.39, 0, 128),
                 (0.61, 255, 128), (0.71, 0, 255), (0.81, 255, 255))
ALPHA_Y = 0.30


def validate_alpha_pixels(pixels):
    if len(pixels) != len(ALPHA_PATCHES) or any(
            len(pixel) != 3 or any(type(v) is not int or not 0 <= v <= 255 for v in pixel)
            for pixel in pixels):
        raise ValueError("invalid alpha pixel witness")
    clear_black, clear_white, half_black, half_white, black, white = pixels
    for c in range(3):
        if (abs(clear_black[c] - clear_white[c]) > 4 or black[c] > 4
                or white[c] < 251 or abs(half_black[c] - clear_black[c] * 127 / 255) > 5
                or abs(half_white[c] - (128 + clear_white[c] * 127 / 255)) > 5):
            raise ValueError("straight grayscale alpha composition mismatch")


def alpha_pixels(pixel, bounds):
    left, top, right, bottom = bounds
    y = round(top + ((ALPHA_Y - 1 / 6) / (2 / 3)) * (bottom - top))
    samples = [pixel(round(left + ((x - 1 / 8) / 0.75) * (right - left)), y)
               for x, _, _ in ALPHA_PATCHES]
    validate_alpha_pixels(samples)
    return samples


def check_window_bars(exposure, window, item):
    lib, display = exposure
    width, height = window_size(exposure, window)
    image = lib.XGetImage(display, window, 0, 0, width, height, 0x00FFFFFF, 2)
    if not image:
        raise RuntimeError("Preview backing image unavailable for bar check")
    try:
        def pixel(x, y):
            value = lib.XGetPixel(image, x, y)
            return tuple((value >> shift) & 255 for shift in (16, 8, 0))
        bounds = verify_large_marker(pixel, width, height, item["center_rgb"], item["bars"])
        if item.get("gray_alpha") is True or item.get("rgba_alpha") is True:
            return alpha_pixels(pixel, bounds)
    finally:
        lib.XDestroyImage(image)


def revisit_receipt(path, offset):
    with path.open("rb") as trace:
        trace.seek(offset)
        events = re.findall(rb"JWM preview trace id=(\d+) phase=(\w+)", trace.read())
    bound = [request for request, phase in events if phase == b"bound"]
    if not bound:
        raise RuntimeError("Revisit produced no bound trace for the sampled image")
    phases = [phase for request, phase in events if request == bound[-1]]
    if b"cache_hit" not in phases or b"decode_end" in phases or b"read_end" in phases:
        raise RuntimeError(f"Large JPEG revisit missed the decoded cache: {phases!r}")
    return int(bound[-1])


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
        f"sample_ms={frames} final_after_ms={(final_seen - sent[-1]) / 1e6:.3f}", flush=True,
    )
    return {
        "dispatch_ms": [(t - ref) / 1e6 for t in sent],
        "observations": [[(t - ref) / 1e6, names[idx] if idx is not None else None]
                         for t, idx in observations],
        "final_after_ms": (final_seen - sent[-1]) / 1e6,
    }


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


def rewrite_same_size(path, alternate):
    """Rewrite a disposable JPEG in place. Legal JPEG comments fill the size gap."""
    previous = path.stat()
    body = alternate.read_bytes()
    if not body.startswith(b"\xff\xd8"):
        raise ValueError("Expected the alternate fixture to be JPEG")
    remaining = previous.st_size - len(body)
    if remaining < 4:
        raise ValueError("The alternate JPEG must leave room for a comment")
    with path.open("r+b") as out:
        out.write(body[:2])
        while remaining:
            # Each comment includes a two-byte marker, two-byte length and payload.
            total = min(65_537, remaining)
            if 0 < remaining - total < 4:
                total -= 4
            out.write(b"\xff\xfe" + (total - 2).to_bytes(2, "big") + bytes(total - 4))
            remaining -= total
        out.write(body[2:])
    current = path.stat()
    if (previous.st_dev, previous.st_ino, previous.st_size) != (
        current.st_dev, current.st_ino, current.st_size
    ):
        raise RuntimeError("The rewrite failed to preserve the selected inode and length")
    return hashlib.sha256(path.read_bytes()).hexdigest()


def file_sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as executable:
        for chunk in iter(lambda: executable.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def measure(binary, fixture, trials, scenario, emit, report):
    images, entries = verified_fixture(fixture)
    timings = {}

    def sample(mode, trial, item, start, stamp):
        elapsed = (stamp - start) / 1e6
        emit("sample", mode=mode, trial=trial, body=item["name"], elapsed_ms=elapsed)
        print(f"JWM Files preview pilot: {mode} trial={trial} body={item['name']} "
              f"input-to-x11-pixels-ms={elapsed:.3f}", flush=True)
        timings.setdefault(mode, []).append(elapsed)

    with capture() as exposure:
        for trial in range(1, trials + 1):
            with ExitStack() as session:
                stderr = None
                trace_path = None
                if report and os.environ.get("JWM_FILE_PREVIEW_TRACE") == "1":
                    trace_path = report / f"trial-{trial}.stderr"
                    stderr = session.enter_context(trace_path.open("xb"))
                listing = images
                if scenario == "rewrite":
                    sandbox = Path(session.enter_context(tempfile.TemporaryDirectory()))
                    listing = shutil.copytree(images, sandbox / "images")
                pid = session.enter_context(running(binary, listing, stderr)).pid
                emit("trial", trial=trial, pid=pid)
                window = poll(
                    lambda: find_window(r"^JWM Files · .*/images$"), "Files listing"
                )
                if int(xdo("getwindowpid", str(window))) != pid:
                    raise RuntimeError("Files listing is not owned by the pilot process")
                xdo("windowfocus", "--sync", str(window))
                time.sleep(0.25)
                xdo("mousemove", "--window", str(window), "350", "72", "click", "1")
                if scenario in ("large", "rewrite"):
                    # Select the third row with native list keys before starting the clock.
                    key("Down")
                    key("Down")
                    first, mode = entries[2], "fresh-large"
                else:
                    first, mode = entries[0], "fresh"
                emit("gesture", trial=trial, mode=mode, body=first["name"])
                start = time.monotonic_ns()
                key("space")
                key_returned = time.monotonic_ns()
                preview = poll(lambda: find_window(r"^JWM Files · Preview$"), "Preview")
                window_found = time.monotonic_ns()
                if int(xdo("getwindowpid", str(preview))) != pid:
                    raise RuntimeError("Preview is not owned by the pilot process")
                owner_verified = time.monotonic_ns()
                stamp = wait_pixels(exposure, preview, first["center_rgb"])
                sample(mode, trial, first, start, stamp)
                if scenario == "large":
                    # Observe the existing commands; no extra input, X11
                    # calls or waits before the successful pixel sample.
                    emit("observer", mode=mode, trial=trial, body=first["name"],
                         input_ns=key_returned-start,
                         discovery_ns=window_found-key_returned,
                         ownership_ns=owner_verified-window_found,
                         pixel_poll_ns=stamp-owner_verified)
                if scenario in ("large", "rewrite"):
                    alpha = check_window_bars(exposure, preview, first)
                    if alpha is not None:
                        emit("alpha_pixels", trial=trial, mode=mode, body=first["name"], pixels=alpha)
                xdo("windowfocus", "--sync", str(preview))
                if scenario == "burst":
                    emit("burst", trial=trial, **measure_burst(exposure, preview, entries, trial - 1))
                    continue
                if scenario in ("large", "rewrite"):
                    steps = [("away", "ctrl+Page_Down", entries[3]),
                             ("revisit-large", "ctrl+Page_Up", entries[2])]
                else:
                    steps = [("paced", "ctrl+Page_Down", item) for item in entries[1:]]
                for mode, gesture, item in steps:
                    if scenario == "rewrite" and mode == "revisit-large":
                        alternate = entries[4]
                        digest = rewrite_same_size(listing / item["name"], listing / alternate["name"])
                        emit("rewritten", trial=trial, body=item["name"], sha256=digest,
                             bytes=item["bytes"], expected_rgb=alternate["center_rgb"])
                        item = dict(item, center_rgb=alternate["center_rgb"])
                        mode = "revisit-rewritten"
                        # Let the watcher commit its refreshed listing before the native key.
                        time.sleep(0.75)
                    offset = trace_path.stat().st_size if trace_path else 0
                    emit("gesture", trial=trial, mode=mode, body=item["name"])
                    start = time.monotonic_ns()
                    key(gesture)
                    stamp = wait_pixels(exposure, preview, item["center_rgb"])
                    sample(mode, trial, item, start, stamp)
                    if mode == "revisit-large":
                        alpha = check_window_bars(exposure, preview, item)
                        if alpha is not None:
                            emit("alpha_pixels", trial=trial, mode=mode, body=item["name"], pixels=alpha)
                        if trace_path:
                            request = revisit_receipt(trace_path, offset)
                            emit("verified_cache_hit", trial=trial, request_id=request, body=item["name"])
    return timings


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("binary", type=Path)
    p.add_argument("fixture", type=Path)
    p.add_argument("--trials", type=int, default=3, choices=range(1, 11))
    arms = p.add_mutually_exclusive_group()
    arms.add_argument("--burst", action="store_true", help="run the fast navigation arm instead")
    arms.add_argument("--large", action="store_true", help="open the large JPEG first and revisit")
    arms.add_argument("--rewrite", action="store_true", help="verify a same-inode replacement on return")
    p.add_argument("--report", type=Path, help="create a new directory for incremental receipts")
    args = p.parse_args()
    scenario = next((mode for mode in ("large", "rewrite", "burst") if getattr(args, mode)), "paced")
    with ExitStack() as output:
        log = None
        if args.report:
            args.report.mkdir(parents=True, exist_ok=False)
            log = output.enter_context((args.report / "events.jsonl").open("x", encoding="utf-8"))

        def emit(event, **fields):
            if log:
                print(json.dumps({"event": event, **fields}, ensure_ascii=False), file=log, flush=True)

        try:
            private_display()
            binary = args.binary.resolve(strict=True)
            fixture = args.fixture.resolve(strict=True)
            if args.report:
                (args.report / "manifest.json").write_bytes((fixture / "manifest.json").read_bytes())
                digest = file_sha256(binary)
                emit("run", schema=1, scenario=scenario, trials=args.trials, binary=str(binary),
                     binary_sha256=digest, git_sha=os.environ.get("GITHUB_SHA"),
                     renderer="cairo", backend="x11", geometry=xdo("getdisplaygeometry"),
                     prefetch=os.environ.get("JWM_FILE_PREVIEW_PREFETCH", "1"),
                     trace=os.environ.get("JWM_FILE_PREVIEW_TRACE", "0"))
            timings = measure(binary, fixture, args.trials, scenario, emit, args.report)
        except Exception as error:
            emit("status", status="failed", error=str(error))
            raise
        emit("status", status="passed")
    if not args.burst:
        for mode, values in timings.items():
            ordered = sorted(values)
            p95 = ordered[(95 * len(ordered) + 99) // 100 - 1]
            print(f"JWM Files preview pilot summary: {mode} n={len(values)} "
                  f"median_ms={statistics.median(values):.3f} p95_ms={p95:.3f}")


if __name__ == "__main__":
    main()
