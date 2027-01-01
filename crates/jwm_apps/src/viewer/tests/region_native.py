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
from region_viewport_pixels import archive_pan, blue, color, full_pixel_oracle, inspect_frame, refusal_oracle
from region_zoom_failure import archive_zoom_failure

p = argparse.ArgumentParser()
p.add_argument("--binary", type=Path, required=True)
p.add_argument("--evidence", type=Path, required=True)
p.add_argument("--under-bus", action="store_true")
p.add_argument("--tiff-only", action="store_true", help="exercise navigation-only oversized TIFF")
p.add_argument("--tiff-dense-directory", action="store_true",
               help="use >4096 LONG tile entries, preserving the original marker geometry")
p.add_argument("--replacement-reference", type=Path, help="same-build PPM replacement-refused screenshot for TIFF")
p.add_argument("--two-windows", action="store_true", help="verify independent Views in one Viewer process")
p.add_argument("--sample-x11-pan", action="store_true",
               help="sample the direct X server pixels for the two-window pan")
p.add_argument("--sample-x11-zoom", action="store_true",
               help="time a separate full-pixel candidate 1:1 entry before untimed pan")
a = p.parse_args()
if a.tiff_only != (a.replacement_reference is not None):
    p.error("--tiff-only requires --replacement-reference from the PPM native test")
if a.tiff_dense_directory and not a.tiff_only:
    p.error("--tiff-dense-directory requires --tiff-only")
if a.tiff_only and a.two_windows:
    p.error("--tiff-only cannot be combined with --two-windows")
if a.sample_x11_pan and not a.two_windows:
    p.error("--sample-x11-pan requires --two-windows")
if a.sample_x11_zoom and (not a.two_windows or a.sample_x11_pan):
    p.error("--sample-x11-zoom requires --two-windows without --sample-x11-pan")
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


def write_fixture(path, fmt, w, h, phase=0):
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
        blue_rows = {
            block: bytes(blue(x, block, phase) for x in range(w))
            for block in range((h - 1) // 251 + 1)
        }
        for row in range(h):
            y = row if fmt == "ppm" else h - 1 - row
            rgb = bytearray(w * 3)
            rgb[0::3] = red if fmt == "ppm" else blue_rows[y // 251]
            rgb[1::3] = bytes([y % 251]) * w
            rgb[2::3] = blue_rows[y // 251] if fmt == "ppm" else red
            stream.write(rgb)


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
            "2400x900x24" if a.two_windows else "1280x900x24",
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
    # The opt-in debug host trace travels only to the owned fixture log.
    # It cannot admit a frame or change the existing input/timeout gates.
    if a.two_windows:
        env["JWM_PICTURE_ZOOM_TRACE"] = "1"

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

    def exact_in_frame(frame, cx, cy, rotation=0, mirror=False, phase=0):
        x0, y0 = frame.width // 2, 108 + (frame.height - 108 - 32) // 2
        for dy in range(-24, 24):
            for dx in range(-24, 24):
                if rotation == 0:
                    sx, sy = cx + dx, cy + dy
                elif mirror:
                    sx, sy = cx + dy, cy + dx
                else:
                    sx, sy = cx + dy, cy - dx - 1
                if frame.getpixel((x0 + dx, y0 + dy)) != color(sx, sy, phase):
                    return False
        return True

    def exact(wid, cx, cy, rotation=0, mirror=False, phase=0):
        return exact_in_frame(shot(wid), cx, cy, rotation, mirror, phase)

    def visible_exact(wid, cx, cy, name, phase=0):
        # Require the old center check and every tile sample in the same frame.
        frame = shot(wid)
        if not exact_in_frame(frame, cx, cy, phase=phase):
            return None
        return archive_pan(frame, (cx, cy), phase, a.evidence / (name + ".png"))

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
    def dual_windows(children, w, h):
        paths = [root / "reference.ppm", root / "candidate.bmp"]
        phase = 17
        write_fixture(paths[0], "ppm", w, h)
        write_fixture(paths[1], "bmp", w, h, phase)
        primary = subprocess.Popen(
            [a.binary, "--", paths[0]], env=env, stdout=log, stderr=log
        )
        children.append(primary)

        def visible():
            try:
                return set(cmd("xdotool", "search", "--onlyvisible", "--pid", primary.pid).splitlines())
            except subprocess.CalledProcessError as error:
                if error.returncode == 1:
                    return set()
                raise

        def only_new(previous):
            current = visible()
            new = current - previous
            return next(iter(new)) if previous <= current and len(new) == 1 else None

        def focus(window):
            cmd("xdotool", "windowfocus", "--sync", window)
            assert cmd("xdotool", "getwindowfocus") == window

        def overview(window):
            r, g, b = shot(window).getpixel((480, 378))
            return r > 100 and g > 100 and b < 120

        reference = wait(lambda: only_new(set()), "one reference window")
        cmd("xdotool", "windowmove", "--sync", reference, 30, 30)
        wait(lambda: overview(reference), "reference overview")
        focus(reference)
        keys("1")
        wait(lambda: exact(reference, 8000, 6000), "reference exact 1:1 patch")

        forwarded = subprocess.Popen(
            [a.binary, "--", paths[1]], env=env, stdout=log, stderr=log
        )
        children.append(forwarded)
        assert forwarded.wait(timeout=15) == 0, "secondary did not forward cleanly"
        candidate = wait(lambda: only_new({reference}), "two windows on primary PID")
        assert primary.poll() is None and visible() == {reference, candidate}
        cmd("xdotool", "windowmove", "--sync", candidate, 1220, 30)
        def rectangle(window):
            values = dict(line.split("=", 1) for line in
                          cmd("xdotool", "getwindowgeometry", "--shell", window).splitlines()
                          if "=" in line)
            return tuple(int(values[key]) for key in ("X", "Y", "WIDTH", "HEIGHT"))
        left, right = rectangle(reference), rectangle(candidate)
        assert left[0] + left[2] <= right[0] and right[0] + right[2] <= 2400, (left, right)
        wait(lambda: overview(candidate), "candidate overview")
        focus(candidate)
        zoom_timing = None
        if a.sample_x11_zoom:
            from region_x11_capture import X11Capture

            assert right[2:] == (960, 680), right
            center = (8000, 6000)
            matches = full_pixel_oracle(right[2:], center, phase)
            with X11Capture(display) as probe:
                frame, _, _ = probe.frame(right)
                assert not exact_in_frame(frame, *center, phase=phase), "already at 1:1"
                started = time.monotonic_ns()
                cmd("xdotool", "key", "--clearmodifiers", "1")
                key_returned = time.monotonic_ns()
                first_center = None
                polls = 0
                while time.monotonic_ns() - key_returned < 15_000_000_000:
                    frame, capture_start, reply = probe.frame(right)
                    polls += 1
                    if exact_in_frame(frame, *center, phase=phase):
                        if first_center is None:
                            first_center = reply
                        if matches(frame):
                            zoom_timing = {
                                "scope": "xdotool launch to XGetImage reply; not scanout",
                                "source_center": center,
                                "visible_pixels": 960 * (680 - 108 - 32),
                                "polls": polls,
                                "key_command_ns": key_returned - started,
                                "first_matching_center_ns": first_center - started,
                                "first_all_pixels_ns": reply - started,
                                "accepted_capture_roundtrip_ns": reply - capture_start,
                            }
                            break
                    time.sleep(0.004)
                if zoom_timing is None:
                    frame.save(a.evidence / "candidate-zoom-timeout.png")
                    raise AssertionError("candidate 1:1 view did not reach exact pixels in 15s")
                path = a.evidence / "candidate-zoom-exact.png"
                frame.save(path)
                zoom_timing["png_sha256"] = hashlib.sha256(path.read_bytes()).hexdigest()
            assert rectangle(candidate) == right, "candidate moved during 1:1 capture"
        else:
            keys("1")
        last_tested = None
        last_capture_ns = None

        def candidate_exact():
            nonlocal last_tested, last_capture_ns
            last_tested = shot(candidate)
            last_capture_ns = time.monotonic_ns()
            return exact_in_frame(last_tested, 8000, 6000, phase=phase)

        try:
            wait(candidate_exact, "candidate exact distinct 1:1 patch")
        except AssertionError:
            try:
                archive_zoom_failure(
                    a.evidence, last_tested, last_capture_ns, reference, candidate,
                    primary.pid, primary.poll(), (8000, 6000), phase, env,
                )
            except Exception as error:
                # A failed diagnostic must never replace the original gate.
                print(f"candidate zoom evidence failed: {type(error).__name__}", file=log)
            raise
        assert exact(reference, 8000, 6000) and not exact(candidate, 8000, 6000)
        shot(reference, "reference-before")
        shot(candidate, "candidate-before")

        def drag():
            cmd("xdotool", "mousemove", "--window", candidate, 800, 378, "mousedown", 1,
                "mousemove", "--window", candidate, 200, 378, "mouseup", 1)

        timing = None
        if a.sample_x11_pan:
            from region_x11_capture import X11Capture

            with X11Capture(display) as probe:
                frame, _, _ = probe.frame(right)
                assert exact_in_frame(frame, 8000, 6000, phase=phase)
                assert not exact_in_frame(frame, 8600, 6000, phase=phase)
                started = time.monotonic_ns()
                drag()
                drag_returned = time.monotonic_ns()
                first_center = None
                polls = 0
                while time.monotonic_ns() - drag_returned < 15_000_000_000:
                    frame, capture_start, reply = probe.frame(right)
                    polls += 1
                    if exact_in_frame(frame, 8600, 6000, phase=phase):
                        if first_center is None:
                            first_center = reply
                        sample_cells, missing = inspect_frame(frame, (8600, 6000), phase)
                        if len(sample_cells) == 6 and not missing:
                            timing = {
                                "scope": "before xdotool launch to first matching XGetImage reply; not first paint or scanout",
                                "polls": polls,
                                "drag_command_ns": drag_returned - started,
                                "first_matching_center_ns": first_center - started,
                                "first_all_cells_ns": reply - started,
                                "accepted_capture_roundtrip_ns": reply - capture_start,
                            }
                            cells = archive_pan(frame, (8600, 6000), phase,
                                                a.evidence / "candidate-pan.png")
                            break
                    time.sleep(0.004)
                if timing is None:
                    frame.save(a.evidence / "candidate-pan-timeout.png")
                    sample_cells, missing = inspect_frame(frame, (8600, 6000), phase)
                    (a.evidence / "candidate-pan-timeout.json").write_text(json.dumps({
                        "polls": polls, "visible_cells": sample_cells, "missing": missing,
                        "center_seen": first_center is not None,
                    }, indent=2) + "\n")
                    raise AssertionError("all six panned cells did not match within the existing 15s gate")
            assert rectangle(candidate) == right, "candidate moved during capture"
        else:
            drag()
            cells = wait(lambda: visible_exact(candidate, 8600, 6000, "candidate-pan", phase=phase),
                         "all visible candidate cells correct in one frame")
        assert exact(reference, 8000, 6000), "candidate pan changed the reference"

        focus(candidate)
        keys("ctrl+w")
        wait(lambda: visible() == {reference} and primary.poll() is None, "candidate-only close")
        assert exact(reference, 8000, 6000), "candidate close changed the reference"
        focus(reference)
        keys("r")
        wait(lambda: exact(reference, 8000, 6000, 1), "remaining reference still responds")
        shot(reference, "reference-rotate")
        keys("ctrl+w")
        wait(lambda: primary.poll() == 0, "last window closed the primary")
        report["two_windows"] = {
            "primary_pid": primary.pid, "secondary_pid": forwarded.pid,
            "native_xids": [reference, candidate],
            "reference_geometry": left, "candidate_geometry": right,
            "exact_pixels_per_patch": 48 * 48,
            "candidate_pan_proof": cells,
            "candidate_pan_timing": timing,
            **({"candidate_zoom_timing": zoom_timing} if a.sample_x11_zoom else {}),
            "candidate_only_pan_and_close": True,
            "reference_still_responds": True,
            "scope": "native X11, independent PPM/BMP windows; not linked zoom, TIFF or budget saturation",
        }

    def tiff_navigation(children):
        import struct

        # A sparse but valid >64M-pixel classic RGB8 TIFF; ordinary full-image
        # decode cannot fit the existing pixel budget. Paint independently
        # known 48x48 source patches before the Viewer is launched.
        w, h, tile = 16000, 4500, 128 if a.tiff_dense_directory else 256
        across, down = (w + tile - 1)//tile, (h + tile - 1)//tile
        n, block = across*down, tile*tile*3
        assert (n >= 4096) == a.tiff_dense_directory
        marker_edge = 256
        marker_tiles = marker_edge // tile
        bits = 8 + 2 + 12*12 + 4
        offsets, counts = bits + 6, bits + 6 + n*4
        data = counts + n*4
        fields = [
            (256,4,1,w),(257,4,1,h),(258,3,3,bits),(259,3,1,1),
            (262,3,1,2),(274,3,1,1),(277,3,1,3),(284,3,1,1),
            (322,4,1,tile),(323,4,1,tile),(324,4,n,offsets),(325,4,n,counts),
        ]
        path = root / "owned-large.tiff"
        with path.open("wb") as stream:
            stream.write(b"II" + struct.pack("<HIH",42,8,12))
            for field in fields:
                stream.write(struct.pack("<HHII", *field))
            stream.write(struct.pack("<IHHH",0,8,8,8))
            stream.write(struct.pack("<"+"I"*n, *(data+i*block for i in range(n))))
            stream.write(struct.pack("<"+"I"*n, *([block]*n)))
            assert stream.tell() == data
            stream.truncate(data+n*block)
            # Widely separated source tiles, safely away from the exact
            # center/pan patches. Their interior colors survive fit filtering.
            fit_tiles = [(8, 3, (217, 41, 103)), (53, 13, (29, 201, 151))]
            for tx, ty, rgb in fit_tiles:
                for dy in range(marker_tiles):
                    for dx in range(marker_tiles):
                        i = (ty*marker_tiles+dy)*across+tx*marker_tiles+dx
                        stream.seek(data+i*block)
                        stream.write(bytes(rgb)*(tile*tile))
            # Exercise the last partial tile with distinguishable valid
            # samples and horizontal padding. The dense fixture has no
            # partial right tile and retains its previous gates.
            tail = w % tile
            edge_marker = None
            if tail:
                edge_row = 5
                edge_rgb = (83, 193, 47)
                padding_rgb = (238, 23, 211)
                edge_marker = (w - tail / 2, (edge_row + .5) * tile, edge_rgb)
                i = edge_row * across + across - 1
                stream.seek(data + i * block)
                stream.write((bytes(edge_rgb) * tail + bytes(padding_rgb) * (tile-tail)) * tile)
            for cx in (8000, 8600):
                for y in range(2250-24,2250+24):
                    for x in range(cx-24,cx+24):
                        i = (y//tile)*across+x//tile
                        stream.seek(data+i*block+((y%tile)*tile+x%tile)*3)
                        stream.write(bytes(color(x,y)))
        before = path.stat()
        with path.open("rb") as stream:
            source_hash = hashlib.file_digest(stream, "sha256").hexdigest()
        report["source_dimensions"] = [w,h]
        report["source_pixels"] = w*h
        report["fixture_storage"] = "owned sparse uncompressed tiled TIFF on tmpfs"
        proc = subprocess.Popen([a.binary,"--",path],env=env,stdout=log,stderr=log)
        children.append(proc)
        wid = wait(lambda: cmd("xdotool","search","--onlyvisible","--pid",proc.pid).splitlines()[0],
                   "TIFF window")
        cmd("xdotool","windowfocus","--sync",wid)
        wait(lambda: exact(wid,8000,2250), "TIFF 1:1 center (no full overview)")
        shot(wid,"tiff-center")
        # Full sampled fit must show both distinct distant source tiles in
        # their correct relative positions; a retained 1:1/pan or blank
        # miniature cannot satisfy these exact color checks.
        keys("f")
        def fit_exact():
            frame = shot(wid)
            fw, fh = frame.size
            # Same isolated viewer viewport geometry as the 1:1 oracle.
            top, bottom = 108, fh - 32
            scale = min(fw / w, (bottom - top) / h)
            left = (fw - w * scale) / 2
            origin_y = (top + bottom - h * scale) / 2
            for tx, ty, rgb in fit_tiles:
                x = round(left + (tx + .5)*marker_edge*scale)
                y = round(origin_y + (ty + .5)*marker_edge*scale)
                if any(frame.getpixel((x+dx,y+dy))[:3] != rgb
                       for dx in range(-2,3) for dy in range(-2,3)):
                    return False
            if edge_marker is not None:
                gx, gy, rgb = edge_marker
                x = round(left + gx * scale)
                y = round(origin_y + gy * scale)
                if any(frame.getpixel((x+dx, y+dy))[:3] != rgb
                       for dx in range(-1, 2) for dy in range(-1, 2)):
                    return False
            return True
        wait(fit_exact, "TIFF full sampled fit distant exact tile interiors and partial edge")
        shot(wid,"tiff-fit")
        keys("1")
        wait(lambda: exact(wid,8000,2250), "TIFF exact 1:1 return after fit")
        cmd("xdotool","mousemove","--window",wid,800,378,"mousedown",1,
            "mousemove","--window",wid,200,378,"mouseup",1)
        wait(lambda: exact(wid,8600,2250), "TIFF same-window exact pan")
        shot(wid,"tiff-pan")
        after = path.stat()
        assert (before.st_dev,before.st_ino,before.st_size,before.st_mtime_ns,before.st_ctime_ns) == (
            after.st_dev,after.st_ino,after.st_size,after.st_mtime_ns,after.st_ctime_ns)
        replacement = root/"replacement"
        with replacement.open("wb") as stream:
            stream.write(b"not original TIFF")
            stream.truncate(before.st_size)
        with Image.open(a.replacement_reference) as image:
            reference = image.convert("RGB")
        inspect_refusal = refusal_oracle(reference, (8600, 2250))
        reference.save(a.evidence / "tiff-refusal-reference.png")
        changed = time.monotonic()
        replacement.replace(path)
        new_stat = path.stat()
        assert new_stat.st_ino != before.st_ino and new_stat.st_size == before.st_size
        last = None
        last_old = None

        def cleared():
            nonlocal last, last_old
            last = shot(wid)
            matches, last_old = inspect_refusal(last)
            return matches

        try:
            wait(cleared, "TIFF same-name same-size replacement shows exact refusal viewport")
        except (AssertionError, ValueError):
            if last is not None:
                last.save(a.evidence / "tiff-replacement-timeout.png")
            (a.evidence / "tiff-replacement-timeout.json").write_text(json.dumps({
                "elapsed_ms": (time.monotonic() - changed) * 1000,
                "old_patch_matching_pixels": last_old,
                "replacement_inode_changed": path.stat().st_ino != before.st_ino,
            }, indent=2) + "\n")
            raise
        last.save(a.evidence / "tiff-replacement-refused.png")
        report["tiff_replacement"] = {
            "elapsed_ms": (time.monotonic() - changed) * 1000,
            "old_patch_matching_pixels": last_old,
            "exact_viewport_pixels": last.width * (last.height - 108 - 32),
            "reference_sha256": hashlib.sha256(a.replacement_reference.read_bytes()).hexdigest(),
        }
        keys("ctrl+w")
        wait(lambda: proc.poll()==0,"TIFF close")
        report["tiff"]={"source_dimensions":[w,h],"source_bytes":before.st_size,"source_sha256":source_hash,
            "exact_pixels_per_patch":48*48,"same_window_pan":True,"fit_exact_distant_tiles":True,"actual_size_return_exact":True,
            "source_version_unchanged_before_replacement":True,"replacement_refused":True,
            "tile_dimensions":[tile,tile],"directory_entries":n,
            "fit_partial_right_tile_exact": True if edge_marker is not None else None,
            "scope":"native X11 synthetic input; sparse TIFF fit tile interiors and exact center/pan patches, not all-fit-pixel or physical acceptance"}

    children = []
    try:
        w, h = 16000, 12000
        if a.two_windows:
            dual_windows(children, w, h)
        if a.tiff_only:
            tiff_navigation(children)
        for fmt in ([] if a.two_windows or a.tiff_only else ["ppm", "bmp"]):
            path = root / ("owned-large." + fmt)
            write_fixture(path, fmt, w, h)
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
