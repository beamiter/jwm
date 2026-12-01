#!/usr/bin/env python3
"""Owned native large-raster region pixels, navigation and RSS witnesses."""

import argparse
import io
import json
import os
import signal
import subprocess
import sys
import tempfile
import time
import threading
import hashlib
from pathlib import Path
from PIL import Image

p = argparse.ArgumentParser()
p.add_argument("--binary", type=Path, required=True)
p.add_argument("--evidence", type=Path, required=True)
p.add_argument("--under-bus", action="store_true")
a = p.parse_args()
if not a.under_bus:
    with tempfile.TemporaryDirectory(
        prefix="jwm-region-bus-", dir="/dev/shm"
    ) as directory:
        env = dict(os.environ, GIO_USE_VFS="local")
        for key in (
            "DISPLAY",
            "XAUTHORITY",
            "WAYLAND_DISPLAY",
            "WAYLAND_SOCKET",
            "AT_SPI_BUS_ADDRESS",
        ):
            env.pop(key, None)
        for key in (
            "HOME",
            "XDG_DATA_HOME",
            "XDG_CONFIG_HOME",
            "XDG_CACHE_HOME",
            "XDG_STATE_HOME",
            "XDG_RUNTIME_DIR",
        ):
            private = Path(directory) / key
            private.mkdir(mode=0o700)
            env[key] = str(private)
        raise SystemExit(
            subprocess.call(
                [
                    "dbus-run-session",
                    "--",
                    sys.executable,
                    __file__,
                    *sys.argv[1:],
                    "--under-bus",
                ],
                env=env,
            )
        )
a.evidence.mkdir(parents=True, exist_ok=True)


def color(x, y):
    return (x % 251, y % 251, (x // 251 + y // 251) % 251)


with tempfile.TemporaryDirectory(
    prefix="jwm-region-native-", dir="/dev/shm"
) as directory:
    root = Path(directory)
    runtime = root / "run"
    runtime.mkdir(mode=0o700)
    log = (a.evidence / "runtime.log").open("w")
    server = subprocess.Popen(
        [
            "Xvfb",
            "-displayfd",
            "1",
            "-noreset",
            "-screen",
            "0",
            "1280x900x24",
            "-nolisten",
            "tcp",
        ],
        stdout=subprocess.PIPE,
        stderr=log,
    )
    display = ":" + server.stdout.readline().decode().strip()
    server.stdout.close()
    env = dict(
        os.environ,
        DISPLAY=display,
        HOME=str(root),
        XDG_RUNTIME_DIR=str(runtime),
        XDG_DATA_HOME=str(root / "data"),
        XDG_CONFIG_HOME=str(root / "config"),
        XDG_CACHE_HOME=str(root / "cache"),
        XDG_STATE_HOME=str(root / "state"),
        GIO_USE_VFS="local",
    )
    for key in ["WAYLAND_DISPLAY", "WAYLAND_SOCKET"]:
        env.pop(key, None)

    def cmd(*args):
        return (
            subprocess.check_output(
                list(map(str, args)), env=env, stderr=subprocess.PIPE
            )
            .decode()
            .strip()
        )

    def wait(fn, label):
        until = time.monotonic() + 15
        while time.monotonic() < until:
            try:
                value = fn()
                if value:
                    return value
            except (subprocess.CalledProcessError, FileNotFoundError):
                pass
            time.sleep(0.025)
        if "wid" in globals():
            shot(wid, "failure")
        raise AssertionError(label)

    def shot(wid, name=None):
        frame = Image.open(
            io.BytesIO(
                subprocess.check_output(["import", "-window", wid, "png:-"], env=env)
            )
        ).convert("RGB")
        if name:
            frame.save(a.evidence / (name + ".png"))
        return frame

    def keys(*keys):
        cmd("xdotool", "key", "--clearmodifiers", *keys)
        time.sleep(0.1)

    def exact(wid, cx, cy, rotation=0, mirror=False):
        frame = shot(wid)
        x0, y0 = frame.width // 2, 108 + (frame.height - 108 - 32) // 2
        for dy in range(-24, 24):
            for dx in range(-24, 24):
                if rotation == 0:
                    sx, sy = cx + dx, cy + dy
                elif mirror:
                    sx, sy = cx + dy, cy + dx
                else:
                    sx, sy = cx + dy, cy - dx - 1
                if frame.getpixel((x0 + dx, y0 + dy)) != color(sx, sy):
                    return False
        return True

    report = {
        "binary": str(a.binary.resolve()),
        "binary_sha256": hashlib.sha256(a.binary.read_bytes()).hexdigest(),
        "probe_sha256": hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
        "rss_scope": "viewer kernel VmHWM; decoder VmHWM sampled every5ms, not a simultaneous aggregate peak",
        "source_dimensions": [16000, 12000],
        "source_pixels": 192000000,
        "fixture_storage": "owned tmpfs generated immediately before use; warm source; no cold claim",
        "cases": [],
    }
    children = []
    try:
        w, h = 16000, 12000
        for fmt in ["ppm", "bmp"]:
            path = root / ("owned-large." + fmt)
            with path.open("wb") as stream:
                if fmt == "ppm":
                    stream.write(f"P6\n{w} {h}\n255\n".encode())
                else:
                    import struct

                    stream.write(
                        b"BM"
                        + struct.pack("<IHHI", 54 + w * h * 3, 0, 0, 54)
                        + struct.pack(
                            "<IiiHHIIiiII", 40, w, h, 1, 24, 0, w * h * 3, 0, 0, 0, 0
                        )
                    )
                red = bytes(x % 251 for x in range(w))
                blue = {
                    block: bytes((x // 251 + block) % 251 for x in range(w))
                    for block in range((h - 1) // 251 + 1)
                }
                for row in range(h):
                    y = row if fmt == "ppm" else h - 1 - row
                    rgb = bytearray(w * 3)
                    rgb[0::3] = red if fmt == "ppm" else blue[y // 251]
                    rgb[1::3] = bytes([y % 251]) * w
                    rgb[2::3] = blue[y // 251] if fmt == "ppm" else red
                    stream.write(rgb)
            digest = hashlib.sha256()
            with path.open("rb") as stream:
                for block in iter(lambda: stream.read(1024 * 1024), b""):
                    digest.update(block)
            source_hash = digest.hexdigest()
            started = time.monotonic()
            proc = subprocess.Popen(
                [a.binary, "--", path], env=env, stdout=log, stderr=log
            )
            children.append(proc)
            wid = wait(
                lambda: cmd(
                    "xdotool", "search", "--onlyvisible", "--pid", proc.pid
                ).splitlines()[0],
                "window",
            )
            cmd("xdotool", "windowfocus", "--sync", wid)
            wait(
                lambda: (lambda p: p[0] > 100 and p[1] > 100 and p[2] < 100)(
                    shot(wid).getpixel((480, 378))
                ),
                "overview",
            )
            peaks = {"worker": 0}
            stopped = threading.Event()

            def child_ids():
                return {
                    int(pid)
                    for path in Path(f"/proc/{proc.pid}/task").glob("*/children")
                    for pid in path.read_text().split()
                }

            def monitor():
                while not stopped.is_set():
                    try:
                        for pid in child_ids():
                            status = Path(f"/proc/{pid}/status").read_text()
                            value = int(
                                next(
                                    line.split()[1]
                                    for line in status.splitlines()
                                    if line.startswith("VmHWM:")
                                )
                            )
                            peaks["worker"] = max(peaks["worker"], value)
                    except (FileNotFoundError, StopIteration, ProcessLookupError):
                        pass
                    time.sleep(0.005)

            sampling = threading.Thread(target=monitor, daemon=True)
            sampling.start()
            keys("1")
            wait(
                lambda: exact(wid, 8000, 6000), "actual1:1 exact visible region " + fmt
            )
            shot(wid, fmt + "-actual")
            held = []

            def hold_region():
                until = time.monotonic() + 5
                while time.monotonic() < until:
                    try:
                        for pid in child_ids():
                            command = Path(f"/proc/{pid}/cmdline").read_bytes()
                            if (
                                b"--isolated-image-decode" in command
                                and b"\x00region\x00" in command
                                and command.rstrip(b"\x00")
                                .split(b"\x00")[-1]
                                .startswith(b"8703,")
                            ):
                                os.kill(pid, signal.SIGSTOP)
                                held.append(pid)
                                return
                    except (FileNotFoundError, ProcessLookupError):
                        pass
                    time.sleep(0.002)

            observer = threading.Thread(target=hold_region, daemon=True)
            observer.start()
            cmd(
                "xdotool",
                "mousemove",
                "--window",
                wid,
                800,
                378,
                "mousedown",
                1,
                "mousemove",
                "--window",
                wid,
                200,
                378,
                "mouseup",
                1,
            )
            wait(lambda: held, "owned visible-region worker not observed")
            cmd(
                "xdotool",
                "mousemove",
                "--window",
                wid,
                200,
                378,
                "mousedown",
                1,
                "mousemove",
                "--window",
                wid,
                800,
                378,
                "mouseup",
                1,
            )
            wait(
                lambda: (
                    not Path(f"/proc/{held[0]}").exists() and exact(wid, 8000, 6000)
                ),
                "obsolete held region was not cancelled/reaped",
            )
            observer.join(1)
            cmd(
                "xdotool",
                "mousemove",
                "--window",
                wid,
                800,
                378,
                "mousedown",
                1,
                "mousemove",
                "--window",
                wid,
                200,
                378,
                "mouseup",
                1,
            )
            wait(lambda: exact(wid, 8600, 6000), "panned exact source region " + fmt)
            shot(wid, fmt + "-pan")
            keys("r")
            wait(lambda: exact(wid, 8600, 6000, 1), "rotated exact region " + fmt)
            shot(wid, fmt + "-rotate")
            keys("h")
            wait(
                lambda: exact(wid, 8600, 6000, 1, True), "mirrored exact region " + fmt
            )
            shot(wid, fmt + "-mirror")
            status = Path(f"/proc/{proc.pid}/status").read_text()
            rss = int(
                next(
                    line.split()[1]
                    for line in status.splitlines()
                    if line.startswith("VmHWM:")
                )
            )
            assert rss < 240 * 1024, ("unbounded viewer RSS", rss)
            report["cases"].append(
                {
                    "format": fmt,
                    "exact_pixel_patch_samples": 48 * 48,
                    "actual_pan_rotate_mirror": True,
                    "viewer_peak_rss_kib": rss,
                    "worker_peak_rss_kib_sampled": peaks["worker"],
                    "worker_sample_interval_ms": 5,
                    "held_obsolete_worker_reaped": True,
                    "workflow_seconds": time.monotonic() - started,
                    "source_bytes": path.stat().st_size,
                    "source_sha256": source_hash,
                }
            )
            # Path replacement invalidates the already shown version, without mixing pixels.
            replacement = path.with_name("replacement." + fmt)
            replacement.write_bytes(b"not an image")
            replacement.replace(path)
            keys("h")

            def invalidated():
                patch = shot(wid).crop((450, 350, 510, 410))
                return (
                    sum(max(p) - min(p) < 10 for p in patch.getdata())
                    > patch.width * patch.height * 0.9
                )

            wait(invalidated, "replacement invalidation")
            shot(wid, fmt + "-replacement-refused")
            stopped.set()
            sampling.join(1)
            keys("ctrl+w")
            wait(lambda: proc.poll() is not None, "close")
            path.unlink()
        (a.evidence / "report.json").write_text(json.dumps(report, indent=2) + "\n")
        print(json.dumps(report))
    finally:
        for proc in reversed(children + [server]):
            if proc.poll() is None:
                proc.terminate()
            try:
                proc.wait(3)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
        log.close()
