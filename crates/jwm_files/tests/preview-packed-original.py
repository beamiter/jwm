#!/usr/bin/env python3
"""Exact native Fit -> Original -> Fit pixel and trace witnesses on private X11."""
import argparse
import ctypes as c
from collections import deque
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import subprocess as sp
import time

from PIL import Image, ImageDraw

spec = importlib.util.spec_from_file_location("preview_pixels", Path(__file__).with_name("preview-x11-pixel-pilot.py"))
pixels = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pixels)
SIZE = (3840, 2160)
# A broad opaque left band is visible at the initial 100% scroll position,
# but not at the center of a fitted image. Use asymmetric marker values.
LAYOUTS = {
    "gray": ("L", 76, 183, (76,)*3, (183,)*3),
    "gray-alpha": ("LA", (76, 255), (183, 255), (76,)*3, (183,)*3),
    "rgb": ("RGB", (31, 167, 83), (196, 52, 141), (31, 167, 83), (196, 52, 141)),
}
NEXT = (27, 103, 231)
TRACE = re.compile(r"JWM preview trace id=(\d+) phase=(\w+) elapsed_us=(\d+)\s*(.*)")
NEEDED = ("queued", "worker_start", "read_end", "decode_end", "worker_end", "main_received", "bound", "before_paint", "after_paint")


def sha(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def fixture(root, layout):
    root.mkdir(mode=0o700)
    mode, original, fit, _, _ = LAYOUTS[layout]
    im = Image.new(mode, SIZE, fit)
    draw = ImageDraw.Draw(im)
    draw.rectangle((0, 0, 1399, SIZE[1]-1), fill=original)
    if mode == "LA":
        # Preserve nonzero hidden luminance and partial alpha away from
        # the two opaque marker bands used by the X11 pixel witness.
        draw.rectangle((3000, 0, 3199, 799), fill=(231, 0))
        draw.rectangle((3200, 0, 3399, 799), fill=(129, 127))
    path = root / "01-source.png"
    im.save(path, compress_level=6)
    im.close()
    with Image.open(path) as im:
        im.load()
        if im.mode != mode or im.size != SIZE or im.getpixel((360, 240)) != original or im.getpixel((1920, 1080)) != fit:
            raise ValueError("fixture packed mode or distinct marker mismatch")
        if mode == "LA" and (im.getpixel((3100, 500)), im.getpixel((3300, 500))) != ((231, 0), (129, 127)):
            raise ValueError("alpha fixture mismatch")
    if not 0 < path.stat().st_size <= 8 * 1024 * 1024:
        raise ValueError("fixture outside encoded byte limit")
    Image.new("RGB", (160, 120), NEXT).save(root / "02-next.png")
    return {p.name: sha(p) for p in sorted(root.iterdir())}


def events(raw):
    return [(m[1], m[2], int(m[3]), m[4]) for line in raw.splitlines() if (m := TRACE.fullmatch(line))]


def original_receipt(raw):
    all_events = events(raw)
    requests = [r for r, phase, _, details in all_events if phase == "queued" and details == "mode=original"]
    if len(requests) != 1:
        raise ValueError("expected one new Original request")
    rid = requests[0]
    scoped = [(phase, us, details) for r, phase, us, details in all_events if r == rid]
    phases = [p for p, _, _ in scoped]
    if any(phases.count(p) != 1 for p in NEEDED):
        raise ValueError("missing or ambiguous Original phase")
    if any(p in phases for p in ("disk_cache_hit", "cache_hit", "prefetch_hit", "error", "stale", "cancel_previous")):
        raise ValueError("original path did not independently decode")
    positions = [phases.index(p) for p in NEEDED]
    times = [scoped[i][1] for i in positions]
    if positions != sorted(positions) or times != sorted(times):
        raise ValueError("out-of-order Original receipt")
    details = dict(re.findall(r"(\w+)=([^\s]+)", scoped[phases.index("decode_end")][2]))
    if any(details.get(k) != v for k, v in {
        "backend": "png", "source": "3840x2160", "output": "3840x2160", "streamed": "false"
    }.items()):
        raise ValueError("Original must decode all full-resolution pixels via the PNG backend")
    return {"request_id": rid, "source": list(SIZE), "output": list(SIZE),
            "decode_us": int(details["decode_us"]), "queued_to_after_paint_us": times[-1]-times[0]}


def center_patch(exposure, window):
    lib, display = exposure
    w, h = pixels.window_size(exposure, window)
    image = lib.XGetImage(display, window, w//2-4, h//2-4, 9, 9, 0xFFFFFF, 2)
    if not image:
        raise RuntimeError("cannot capture preview backing patch")
    try:
        return [lib.XGetPixel(image, x, y) & 0xFFFFFF for y in range(9) for x in range(9)]
    finally:
        lib.XDestroyImage(image)


def match_patch(patch, rgb):
    color = (rgb[0] << 16) | (rgb[1] << 8) | rgb[2]
    return len(patch) == 81 and all(value == color for value in patch)


def wait_patch(exposure, window, rgb):
    def sample():
        patch = center_patch(exposure, window)
        return patch if match_patch(patch, rgb) else None
    return pixels.poll(sample, f"81 exact center pixels {rgb}")


def button_center(atspi, pid, width, height, diagnostic=None):
    """Identify an actionable Original control in the sole visible Preview frame.

    A GTK button can expose an identically named descendant label. Its
    geometry is not a second button and must not be used as an input target.
    Keep a bounded description of the actually observed matches for failures.
    """
    desktop = atspi.get_desktop(0)
    if desktop is None:
        return None
    candidates = []
    matches = []
    frame_count = 0
    remaining = 500
    desktop_count = desktop.get_child_count()
    incomplete = desktop_count > 500
    for i in range(min(desktop_count, 500)):
        app = desktop.get_child_at_index(i)
        if app is None or app.get_process_id() != pid:
            continue
        queue = deque([(app, False)])
        while queue and remaining:
            item, inside = queue.popleft()
            remaining -= 1
            state = item.get_state_set()
            role = item.get_role()
            name = item.get_name()
            showing = state.contains(atspi.StateType.SHOWING)
            sensitive = state.contains(atspi.StateType.SENSITIVE)
            # Do not accept a same-named control in the main Files listing
            # or another accessible top-level window.
            if role in (atspi.Role.FRAME, atspi.Role.WINDOW):
                inside = showing and name == "JWM Files · Preview"
                frame_count += int(inside)
            if name == "原始尺寸（100%）":
                bounds = None
                component = item.get_component_iface()
                if component:
                    b = component.get_extents(atspi.CoordType.WINDOW)
                    bounds = [b.x, b.y, b.width, b.height]
                valid = (
                    inside and showing and sensitive
                    and role in (atspi.Role.TOGGLE_BUTTON, atspi.Role.PUSH_BUTTON)
                    and bounds is not None
                    and b.width > 0 and b.height > 0
                    and b.x >= 0 and b.y >= 0
                    and b.x + b.width <= width and b.y + b.height <= height
                )
                if len(matches) < 64:
                    matches.append({"role": str(role), "preview_frame": inside,
                                    "showing": showing, "sensitive": sensitive,
                                    "bounds": bounds, "eligible": valid})
                if valid:
                    candidates.append([b.x+b.width//2, b.y+b.height//2])
            # Bound the total queued work, not only the number visited.
            count = item.get_child_count()
            admitted = min(count, max(0, remaining-len(queue)))
            incomplete |= admitted != count
            for k in range(admitted):
                child = item.get_child_at_index(k)
                if child is not None:
                    queue.append((child, inside))
            # If the scan reaches its cap, report incomplete discovery rather
            # than claiming uniqueness from the partial result.
        if remaining == 0:
            break
    if diagnostic is not None:
        diagnostic.write_text(json.dumps({"preview_frames": frame_count,
                                          "matches": matches,
                                          "budget_exhausted": incomplete or remaining == 0},
                                         indent=2) + "\n")
    if incomplete or remaining == 0:
        raise RuntimeError("Original discovery budget exhausted")
    if frame_count > 1 or len(candidates) > 1:
        raise RuntimeError("ambiguous Original toggle or Preview frame")
    return candidates[0] if frame_count == 1 and candidates else None


def hwm(pid):
    record = (Path("/proc")/str(pid)/"status").read_text()
    matched = re.search(r"^VmHWM:\s+(\d+) kB$", record, re.M)
    if not matched:
        raise ValueError("missing kernel peak RSS")
    return int(matched[1])


def owned(window, pid):
    if int(pixels.xdo("getwindowpid", str(window))) != pid:
        raise RuntimeError("wrong preview owner")


def run(binary, output, layout):
    import gi
    gi.require_version("Atspi", "2.0")
    from gi.repository import Atspi, GLib
    pixels.private_display()
    if Atspi.init() != 0:
        raise RuntimeError("AT-SPI could not initialize")
    Atspi.set_timeout(750, 1000)
    output.mkdir(mode=0o700)
    root = output / "images"
    manifest = fixture(root, layout)
    _, _, _, original, fit = LAYOUTS[layout]
    trace = output / "trace.log"
    receipt = {"layout": layout, "binary_sha256": sha(binary), "source_sha256": manifest}
    with trace.open("wb") as stderr, pixels.capture() as exposure, pixels.running(
            str(binary), str(root), stderr, {"GTK_A11Y": "atspi", "NO_AT_BRIDGE": "0",
            "GDK_SCALE": "1", "GDK_DPI_SCALE": "1", "JWM_FILE_PREVIEW_TRACE": "1",
            "JWM_FILE_PREVIEW_PREFETCH": "0", "JWM_IMAGE_DISK_CACHE": "0"}) as app:
        pid=app.pid
        listing = pixels.poll(lambda: pixels.find_window(r"^JWM Files · .*/images$"), "Files listing")
        owned(listing, pid)
        pixels.xdo("windowfocus", "--sync", str(listing))
        time.sleep(0.25)
        pixels.xdo("mousemove", "--window", str(listing), "350", "72", "click", "1")
        pixels.key("space")
        preview = pixels.poll(lambda: pixels.find_window(r"^JWM Files · Preview$"), "Preview")
        owned(preview, pid)
        receipt["fit_patch"] = wait_patch(exposure, preview, fit)
        pixels.xdo("windowfocus", "--sync", str(preview))
        def toggle():
            try:
                return button_center(Atspi, pid, *pixels.window_size(exposure, preview),
                                     diagnostic=output / "toggle-discovery.json")
            except GLib.Error:
                return None
        center = pixels.poll(toggle, "visible, owned Original toggle")
        receipt["original_toggle"] = center
        receipt["fit_hwm_kib"] = hwm(pid)
        offset = trace.stat().st_size
        start = time.monotonic_ns()
        pixels.xdo("mousemove", "--window", str(preview), *map(str, center), "click", "1")
        def original_ready():
            raw = trace.read_bytes()[offset:].decode("utf-8", errors="replace")
            try:
                witness = original_receipt(raw)
            except ValueError:
                return None
            patch = center_patch(exposure, preview)
            if not match_patch(patch, original):
                return None
            return witness, patch
        witness, patch = pixels.poll(original_ready, "original decoded, painted and distinct exact backing pixels", 12)
        receipt.update(witness, original_patch=patch, original_ms=(time.monotonic_ns()-start)/1e6,
                       original_hwm_kib=hwm(pid))
        owned(preview, pid)
        center = pixels.poll(toggle, "Original toggle after decode")
        pixels.xdo("mousemove", "--window", str(preview), *map(str, center), "click", "1")
        receipt["returned_fit_patch"] = wait_patch(exposure, preview, fit)
        pixels.xdo("windowfocus", "--sync", str(preview))
        pixels.key("ctrl+Page_Down")
        receipt["next_patch"] = wait_patch(exposure, preview, NEXT)
        pixels.key("Escape")
        pixels.poll(lambda: True if pixels.find_window(r"^JWM Files · Preview$") is None else None, "preview closed")
        owned(listing, pid)
        if app.poll() is not None:
            raise RuntimeError("Files exited during Original acceptance")
    if manifest != {p.name:sha(p) for p in sorted(root.iterdir())}:
        raise RuntimeError("preview modified a source file")
    receipt["source_unchanged"] = True
    receipt["scope"] = "native X11 Cairo backing patch, original paint trace; whole Files process VmHWM, not decoder-only or physical scanout"
    (output / "receipt.json").write_text(json.dumps(receipt, indent=2) + "\n")
    print(json.dumps({k:v for k,v in receipt.items() if not k.endswith("_patch")}, ensure_ascii=False), flush=True)


if __name__ == "__main__":
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("layout", choices=LAYOUTS)
    args=parser.parse_args()
    run(args.binary.resolve(),args.output.resolve(),args.layout)
