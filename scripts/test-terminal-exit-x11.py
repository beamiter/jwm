#!/usr/bin/env python3
"""Term dropdown exit overlap regression on owned Xvfb -> Xephyr software GL.

Only the supplied binary is exercised. No user display/config, terminal app,
password, screen locker or project command is used. Raw sampled PNGs and JSON
are retained on failure. This verifies compositor pixels, not physical GPU output.
"""
import argparse
from collections import deque
import ctypes as C
import ctypes.util
import importlib.util
import hashlib
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time

try:
    import tomllib
except ModuleNotFoundError:  # Python 3.10
    import tomli as tomllib

ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location("private_fixture", ROOT / "eva/tests/desktop-ipc.py")
FIXTURE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(FIXTURE)
REQUIRED = ("Xvfb", "Xephyr", "dbus-run-session", "xdotool")


class XImage(C.Structure):
    _fields_ = [("width", C.c_int), ("height", C.c_int), ("xoffset", C.c_int),
                ("format", C.c_int), ("data", C.c_void_p), ("byte_order", C.c_int),
                ("bitmap_unit", C.c_int), ("bitmap_bit_order", C.c_int), ("bitmap_pad", C.c_int),
                ("depth", C.c_int), ("bytes_per_line", C.c_int), ("bits_per_pixel", C.c_int),
                ("red_mask", C.c_ulong), ("green_mask", C.c_ulong), ("blue_mask", C.c_ulong),
                ("obdata", C.c_void_p), ("functions", C.c_void_p * 6)]


def ximage_format(metadata):
    """Accept explicit byte-aligned truecolor formats; reject unknown layouts."""
    width, height = metadata["width"], metadata["height"]
    bpp, stride = metadata["bits_per_pixel"], metadata["bytes_per_line"]
    order, pad = metadata["byte_order"], metadata["bitmap_pad"]
    if not (0 < width <= 8192 and 0 < height <= 8192):
        raise ValueError("invalid XImage dimensions")
    if metadata["format"] != 2 or metadata["xoffset"] != 0:
        raise ValueError("XImage must be unshifted ZPixmap")
    if bpp not in (24, 32) or metadata["depth"] not in (24, 32) or metadata["depth"] > bpp:
        raise ValueError("unsupported XImage depth/bits_per_pixel")
    if order not in (0, 1) or metadata["bitmap_bit_order"] not in (0, 1):
        raise ValueError("unknown XImage byte/bitmap order")
    if pad not in (8, 16, 32) or metadata["bitmap_unit"] not in (8, 16, 32):
        raise ValueError("unsupported XImage bitmap unit/pad")
    minimum = width * (bpp // 8)
    expected_stride = (minimum + pad // 8 - 1) // (pad // 8) * (pad // 8)
    if stride != expected_stride or stride * height > 64 * 1024 * 1024:
        raise ValueError("invalid XImage row stride/buffer size")
    layout = ["X"] * (bpp // 8)
    for channel, mask in (("R", metadata["red_mask"]), ("G", metadata["green_mask"]), ("B", metadata["blue_mask"])):
        shifts = [shift for shift in range(0, bpp, 8) if mask == 0xff << shift]
        if len(shifts) != 1:
            raise ValueError("unsupported XImage channel mask")
        position = shifts[0] // 8 if order == 0 else bpp // 8 - 1 - shifts[0] // 8
        if layout[position] != "X":
            raise ValueError("overlapping XImage channel masks")
        layout[position] = channel
    rawmode = "".join(layout)
    if rawmode not in ("RGB", "BGR", "RGBX", "BGRX", "XRGB", "XBGR"):
        raise ValueError("unsupported Pillow raw XImage channel ordering: " + rawmode)
    return rawmode, stride * height


def decode_ximage(data, metadata):
    from PIL import Image
    rawmode, size = ximage_format(metadata)
    if len(data) != size:
        raise ValueError("XImage buffer length does not match stride * height")
    return Image.frombytes("RGB", (metadata["width"], metadata["height"]), data,
                           "raw", rawmode, metadata["bytes_per_line"], 1)


class RootCapture:
    """One persistent X connection, XGetImage and Pillow's C raw decoder."""
    def __init__(self, display_name):
        self.lib = C.CDLL(C.util.find_library("X11"))
        ptr, win = C.c_void_p, C.c_ulong
        signatures = {
            "XOpenDisplay": ([C.c_char_p], ptr),
            "XDefaultRootWindow": ([ptr], win),
            "XGetGeometry": ([ptr, win, C.POINTER(win), C.POINTER(C.c_int), C.POINTER(C.c_int),
                              C.POINTER(C.c_uint), C.POINTER(C.c_uint), C.POINTER(C.c_uint), C.POINTER(C.c_uint)], C.c_int),
            "XGetImage": ([ptr, win, C.c_int, C.c_int, C.c_uint, C.c_uint, win, C.c_int], C.POINTER(XImage)),
            "XDestroyImage": ([C.POINTER(XImage)], C.c_int),
            "XCloseDisplay": ([ptr], C.c_int),
        }
        for name, (args, result) in signatures.items():
            function = getattr(self.lib, name)
            function.argtypes, function.restype = args, result
        self.display = self.lib.XOpenDisplay(display_name.encode())
        if not self.display:
            raise RuntimeError("cannot open owned X display for root capture")
        self.root = self.lib.XDefaultRootWindow(self.display)
        self.metadata = None

    def grab(self):
        root, x, y = C.c_ulong(), C.c_int(), C.c_int()
        width, height, border, depth = (C.c_uint() for _ in range(4))
        if not self.lib.XGetGeometry(self.display, self.root, C.byref(root), C.byref(x), C.byref(y),
                                    C.byref(width), C.byref(height), C.byref(border), C.byref(depth)):
            raise RuntimeError("cannot query owned root geometry")
        image = self.lib.XGetImage(self.display, self.root, 0, 0, width.value, height.value, C.c_ulong(-1), 2)
        if not image:
            raise RuntimeError("XGetImage failed for owned root")
        try:
            metadata = {name: getattr(image.contents, name) for name, _type in XImage._fields_
                        if name not in ("data", "obdata", "functions")}
            _, size = ximage_format(metadata)
            if (metadata["width"], metadata["height"]) != (width.value, height.value) or not image.contents.data:
                raise ValueError("XImage geometry/data mismatch")
            result = decode_ximage(C.string_at(image.contents.data, size), metadata)
            self.metadata = metadata
            return result
        finally:
            self.lib.XDestroyImage(image)

    def close(self):
        if self.display:
            self.lib.XCloseDisplay(self.display)
            self.display = None


class XKeyEvent(C.Structure):
    # Xlib.h ABI; this is a client-side event, not the 32-byte wire layout.
    _fields_ = [("type", C.c_int), ("serial", C.c_ulong), ("send_event", C.c_int),
                ("display", C.c_void_p), ("window", C.c_ulong), ("root", C.c_ulong),
                ("subwindow", C.c_ulong), ("time", C.c_ulong), ("x", C.c_int), ("y", C.c_int),
                ("x_root", C.c_int), ("y_root", C.c_int), ("state", C.c_uint),
                ("keycode", C.c_uint), ("same_screen", C.c_int)]


class XEvent(C.Union):
    _fields_ = [("type", C.c_int), ("key", XKeyEvent), ("pad", C.c_long * 24)]


class XkbState(C.Structure):
    # Public X11/extensions/XKBstr.h, not xserver's internal XkbStateRec.
    _fields_ = [("group", C.c_ubyte), ("locked_group", C.c_ubyte),
                ("base_group", C.c_ushort), ("latched_group", C.c_ushort),
                ("mods", C.c_ubyte), ("base_mods", C.c_ubyte), ("latched_mods", C.c_ubyte),
                ("locked_mods", C.c_ubyte), ("compat_state", C.c_ubyte),
                ("grab_mods", C.c_ubyte), ("compat_grab_mods", C.c_ubyte),
                ("lookup_mods", C.c_ubyte), ("compat_lookup_mods", C.c_ubyte),
                ("ptr_buttons", C.c_ushort)]


class XModifierKeymap(C.Structure):
    _fields_ = [("max_keypermod", C.c_int), ("modifiermap", C.POINTER(C.c_ubyte))]


def input_event_record(event):
    if event.type not in (2, 3):
        return None
    key = event.key
    return {"event": "key-press" if event.type == 2 else "key-release",
            "received_monotonic_ns": time.monotonic_ns(), "server_time_ms": key.time,
            "window": key.window, "keycode": key.keycode, "state": key.state,
            "send_event": bool(key.send_event)}


class NativeInputAudit:
    """Explicit controlled-arm observer; never changes focus, maps or grabs.

    These X round trips intentionally belong to a separate audit arm. The
    original direct-xdotool arm performs no inspection or synchronization.
    """
    def __init__(self, display_name):
        self.lib = C.CDLL(C.util.find_library("X11"))
        ptr, win = C.c_void_p, C.c_ulong
        signatures = {
            "XOpenDisplay": ([C.c_char_p], ptr),
            "XCloseDisplay": ([ptr], C.c_int),
            "XDisplayKeycodes": ([ptr, C.POINTER(C.c_int), C.POINTER(C.c_int)], C.c_int),
            "XGetKeyboardMapping": ([ptr, C.c_ubyte, C.c_int, C.POINTER(C.c_int)], C.POINTER(win)),
            "XGetModifierMapping": ([ptr], C.POINTER(XModifierKeymap)),
            "XFreeModifiermap": ([C.POINTER(XModifierKeymap)], C.c_int),
            "XFree": ([ptr], C.c_int),
            "XQueryKeymap": ([ptr, C.c_void_p], C.c_int),
            "XkbGetState": ([ptr, C.c_uint, C.POINTER(XkbState)], C.c_int),
            "XGetInputFocus": ([ptr, C.POINTER(win), C.POINTER(C.c_int)], C.c_int),
        }
        for name, (args, result) in signatures.items():
            function = getattr(self.lib, name)
            function.argtypes, function.restype = args, result
        self.display = self.lib.XOpenDisplay(display_name.encode())
        if not self.display:
            raise RuntimeError("cannot open owned display for input audit")
        self.report = {"display": display_name, "snapshots": [], "errors": []}

    def observe(self, label):
        observed = {"label": label, "monotonic_start_ns": time.monotonic_ns()}
        self.report["snapshots"].append(observed)
        first, last, width = C.c_int(), C.c_int(), C.c_int()
        self.lib.XDisplayKeycodes(self.display, C.byref(first), C.byref(last))
        if not 0 < first.value <= last.value <= 255:
            raise RuntimeError("invalid server keycode bounds")
        mapping = self.lib.XGetKeyboardMapping(self.display, first.value, last.value - first.value + 1, C.byref(width))
        if not mapping:
            raise RuntimeError("cannot read owned server keyboard map")
        try:
            if not 0 < width.value <= 256:
                raise RuntimeError("invalid server keysyms-per-keycode")
            keys = []
            for code in range(first.value, last.value + 1):
                syms = [mapping[(code - first.value) * width.value + slot] for slot in range(width.value)]
                if any(sym in (0xffe1, 0xffe9, ord("n"), ord("N")) for sym in syms):
                    keys.append({"keycode": code, "keysyms": syms})
            observed["terminal_chord_keymap"] = keys
        finally:
            self.lib.XFree(C.cast(mapping, C.c_void_p))
        modifiers = self.lib.XGetModifierMapping(self.display)
        if not modifiers:
            raise RuntimeError("cannot read owned server modifier map")
        try:
            count = modifiers.contents.max_keypermod
            if not 0 < count <= 256:
                raise RuntimeError("invalid server modifier map width")
            observed["modifier_keycodes"] = [[modifiers.contents.modifiermap[index * count + column]
                                               for column in range(count)] for index in range(8)]
        finally:
            self.lib.XFreeModifiermap(modifiers)
        down = (C.c_ubyte * 32)()
        self.lib.XQueryKeymap(self.display, down)
        observed["down_keycodes"] = [code for code in range(256) if down[code // 8] & (1 << (code % 8))]
        state = XkbState()
        status = self.lib.XkbGetState(self.display, 0x100, C.byref(state))  # XkbUseCoreKbd
        observed["xkb_status"] = status
        if status != 0:
            raise RuntimeError("cannot query owned core XKB state: " + str(status))
        observed["xkb_state"] = {name: getattr(state, name) for name, _ in XkbState._fields_}
        focused, revert = C.c_ulong(), C.c_int()
        self.lib.XGetInputFocus(self.display, C.byref(focused), C.byref(revert))
        observed["native_focus"] = focused.value
        observed["monotonic_finish_ns"] = time.monotonic_ns()

    def close(self):
        if self.display:
            self.lib.XCloseDisplay(self.display)
            self.display = None


def audited_input(inject, audit, label):
    """Observe one unchanged dispatch; never replay it or replace its error."""
    audit.observe(label + ":before")
    try:
        result = inject()
    except BaseException:
        try:
            audit.observe(label + ":after-error")
        except Exception as error:
            audit.report["errors"].append(type(error).__name__ + ": " + str(error))
        raise
    audit.observe(label + ":after")
    return result


def captured_input_command(argv, env, records, label):
    """Retain warnings even when xdotool reports success; submit exactly once."""
    record = {"label": label, "argv": list(argv), "display": env.get("DISPLAY"),
              "monotonic_start_ns": time.monotonic_ns()}
    records.append(record)
    def retain(name, value):
        value = value or b""
        record[name + "_bytes"] = len(value)
        record[name] = value[:4096].decode("utf-8", errors="replace")
        record[name + "_omitted_bytes"] = max(0, len(value) - 4096)
    try:
        result = subprocess.run(argv, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=15)
    except subprocess.SubprocessError as error:
        record["error"] = type(error).__name__ + ": " + str(error)
        retain("stdout", getattr(error, "stdout", b""))
        retain("stderr", getattr(error, "stderr", b""))
        raise
    else:
        record["returncode"] = result.returncode
        retain("stdout", result.stdout)
        retain("stderr", result.stderr)
        result.check_returncode()
        return result.stdout
    finally:
        record["monotonic_finish_ns"] = time.monotonic_ns()


def drain_input_events(lib, display, records):
    """Drain a bounded slice of the local Xlib queue without requesting input."""
    count = 0
    for _ in range(256):
        if lib.XEventsQueued(display, 0) == 0:  # QueuedAlready: no server query.
            break
        event = XEvent()
        lib.XNextEvent(display, C.byref(event))
        item = input_event_record(event)
        if item is not None:
            count += 1
            records.append(item)
    return count


def finish_input_receiver(lib, display, destination, pid, window, records, count):
    # Cleanup only: collect input arriving during the final 30ms sleep before
    # exporting. The parent keeps the private X server alive until this file.
    lib.XSync(display, 0)
    count += drain_input_events(lib, display, records)
    temporary = destination.with_suffix(".tmp")
    temporary.write_text(json.dumps({"pid": pid, "xid": window, "total_events": count,
                                    "capacity": 256, "overwritten": max(0, count - 256),
                                    "events": list(records)}) + "\n")
    temporary.replace(destination)


def producer(kind, record, alive):
    """Own the actual mapped X window and publish this exact process's PID."""
    lib = C.CDLL(C.util.find_library("X11"))
    ptr, win = C.c_void_p, C.c_ulong
    signatures = {
        "XOpenDisplay": ([C.c_char_p], ptr),
        "XDefaultRootWindow": ([ptr], win),
        "XCreateSimpleWindow": ([ptr, win, C.c_int, C.c_int, C.c_uint, C.c_uint, C.c_uint, win, win], win),
        "XInternAtom": ([ptr, C.c_char_p, C.c_int], win),
        "XChangeProperty": ([ptr, win, win, win, C.c_int, C.c_int, ptr, C.c_int], C.c_int),
        "XStoreName": ([ptr, win, C.c_char_p], C.c_int),
        "XMapWindow": ([ptr, win], C.c_int),
        "XClearWindow": ([ptr, win], C.c_int),
        "XSync": ([ptr, C.c_int], C.c_int),
        "XCloseDisplay": ([ptr], C.c_int),
    }
    for name, (args, result) in signatures.items():
        function = getattr(lib, name)
        function.argtypes, function.restype = args, result
    display = lib.XOpenDisplay(os.environ["DISPLAY"].encode())
    if not display:
        raise RuntimeError("producer cannot open owned display")
    input_audit = os.environ.get("JWM_TERMINAL_FOCUS_INPUT_AUDIT") == "1"
    input_events = deque(maxlen=256)
    input_count = 0
    running = True
    if input_audit:
        lib.XSelectInput.argtypes = [ptr, win, C.c_long]
        lib.XEventsQueued.argtypes, lib.XEventsQueued.restype = [ptr, C.c_int], C.c_int
        lib.XNextEvent.argtypes = [ptr, C.POINTER(XEvent)]
        def stop(_signum, _frame):
            nonlocal running
            running = False
        signal.signal(signal.SIGTERM, stop)
    color = 0xE02020 if kind == "term" else 0x20D040 if kind == "or" else 0x2040E0
    window = lib.XCreateSimpleWindow(display, lib.XDefaultRootWindow(display), 0, 0, 1280, 800, 0, color, color)
    if input_audit:
        # Selection only on this owned producer, with no keyboard/pointer grab.
        # Use the separate audit arm: selecting key events changes propagation
        # of ungrabbed keys, so it must not be enabled in the original arm.
        lib.XSelectInput(display, window, (1 << 0) | (1 << 1))
    atom = lambda value: lib.XInternAtom(display, value.encode(), 0)
    def prop(name, type_name, values):
        data = (C.c_ulong * len(values))(*values)
        lib.XChangeProperty(display, window, atom(name), atom(type_name), 32, 0, C.cast(data, ptr), len(values))
    prop("_NET_WM_PID", "CARDINAL", [os.getpid()])
    if kind in ("above", "fullscreen"):
        prop("_NET_WM_STATE", "ATOM", [atom("_NET_WM_STATE_" + kind.upper())])
    if kind == "or":
        class Attributes(C.Structure):
            _fields_ = [("background_pixmap", win), ("background_pixel", win), ("border_pixmap", win),
                        ("border_pixel", win), ("bit_gravity", C.c_int), ("win_gravity", C.c_int),
                        ("backing_store", C.c_int), ("backing_planes", win), ("backing_pixel", win),
                        ("save_under", C.c_int), ("event_mask", C.c_long), ("do_not_propagate_mask", C.c_long),
                        ("override_redirect", C.c_int), ("colormap", win), ("cursor", win)]
        attributes = Attributes()
        attributes.override_redirect = 1
        lib.XChangeWindowAttributes.argtypes = [ptr, win, win, C.POINTER(Attributes)]
        lib.XChangeWindowAttributes(display, window, 1 << 9, C.byref(attributes))
    lib.XStoreName(display, window, ("JwmExitFixture-" + kind).encode())
    lib.XMapWindow(display, window)
    lib.XSync(display, 0)
    Path(record).write_text(json.dumps({"pid": os.getpid(), "xid": window}))
    try:
        while running and Path(alive).exists():
            lib.XClearWindow(display, window)
            lib.XSync(display, 0)
            if input_audit:
                # XSync above already consumed server traffic. QueuedAlready
                # reads only Xlib's local queue: no extra per-event round trip.
                input_count += drain_input_events(lib, display, input_events)
            time.sleep(0.03)
    finally:
        if input_audit:
            destination = Path(record).with_name(Path(record).stem + "-input.json")
            finish_input_receiver(lib, display, destination, os.getpid(), window, input_events, input_count)
        lib.XCloseDisplay(display)


def color_pixels(image, kind, rect=None):
    from PIL import ImageChops
    image = image.crop(rect) if rect else image
    red, green, blue = image.convert("RGB").split()
    if kind == "term":
        channels = ((red, lambda v: v > 140), (green, lambda v: v < 100), (blue, lambda v: v < 110))
    elif kind == "or":
        channels = ((green, lambda v: v > 140), (red, lambda v: v < 100), (blue, lambda v: v < 120))
    else:
        channels = ((blue, lambda v: v > 140), (red, lambda v: v < 100), (green, lambda v: v < 120))
    masks = [channel.point([255 if predicate(value) else 0 for value in range(256)]) for channel, predicate in channels]
    return ImageChops.multiply(ImageChops.multiply(masks[0], masks[1]), masks[2]).histogram()[255]


def overlap_during_capture(terminal, background, start, end, dispatch_seconds=0.):
    """Conservative interior shared throughout a sampled ease-in-out exit.

    Hide onset lies anywhere in the measured key-command dispatch interval.
    Capture spans additionally allow an 80ms presentation margin. Frames that
    naturally leave a small PiP ROI are not mistaken for occlusion.
    """
    def y_at(seconds):
        t = min(1., max(0., seconds))
        eased = 4 * t * t * t if t < .5 else 1 - (-2 * t + 2) ** 3 / 2
        hidden = -terminal["h"] - 2 * terminal["border_w"] - 1
        return terminal["y"] + (hidden - terminal["y"]) * eased
    rect = (max(0, background["x"], terminal["x"]) + 12,
            max(0, background["y"], int(y_at(max(0, start - dispatch_seconds - .08)))) + 12,
            min(1280, background["x"] + background["w"], terminal["x"] + terminal["w"]) - 12,
            min(800, background["y"] + background["h"], int(y_at(end + .08)) + terminal["h"]) - 12)
    return rect if rect[2] > rect[0] and rect[3] > rect[1] else None


def overlap_horizon(terminal, background, dispatch_seconds=0.):
    """Last conservatively visible ROI with enough interior to classify color."""
    horizon = 0.
    for index in range(501):
        seconds = index / 500
        rect = overlap_during_capture(terminal, background, seconds, seconds, dispatch_seconds)
        if rect and (rect[2] - rect[0]) * (rect[3] - rect[1]) >= 400:
            horizon = seconds
    return horizon


def assert_full_coverage(samples, horizon, label):
    checked = [sample for sample in samples if sample.get("checked")]
    assert horizon > .15, f"{label}: overlap lasts too briefly for meaningful coverage"
    assert len(checked) >= 3, f"{label}: fewer than 3 overlapping frames; sampling inadequate"
    times = [sample["seconds"] for sample in checked]
    assert min(times) <= horizon / 3, f"{label}: missing early overlap evidence"
    assert any(horizon / 3 < value < horizon * 2 / 3 for value in times), f"{label}: missing middle overlap evidence"
    assert max(times) >= horizon - .075, f"{label}: missing final visible overlap evidence"
    assert samples[-1]["seconds"] >= 1.05, f"{label}: capture ended before animation completion"


def producer_row(windows, producer):
    """Resolve one owned producer by PID; native XID is not JWM's WindowId."""
    matches = [item for item in windows if item.get("pid") == producer["pid"]]
    assert len(matches) <= 1, "fixture producer unexpectedly owns multiple managed windows"
    if not matches:
        return None
    item = matches[0]
    if "id" in producer:
        assert item["id"] == producer["id"], "producer changed its managed window identity"
    return item


class FocusJournal:
    """Optional bounded memory only; no IPC, X round trips, output or retries."""
    def __init__(self, enabled=False, capacity=2048, clock=time.monotonic_ns):
        if capacity <= 0:
            raise ValueError("focus journal capacity must be positive")
        self.enabled, self.capacity, self.clock = enabled, capacity, clock
        self.records = deque(maxlen=capacity)
        self.count = 0
        self.case, self.phase = "setup", "start"

    def record(self, event, **values):
        if not self.enabled:
            return
        self.count += 1
        self.records.append({"seq": self.count, "monotonic_ns": self.clock(),
                             "case": self.case, "phase": self.phase, "event": event, **values})

    def enter(self, case, phase):
        self.case, self.phase = case, phase
        self.record("phase")

    def snapshot(self):
        return {"schema_version": 1, "clock": "CLOCK_MONOTONIC nanoseconds",
                "capacity": self.capacity, "total_records": self.count,
                "overwritten_records": max(0, self.count - self.capacity),
                "case": self.case, "phase": self.phase, "records": list(self.records)}


def compact_window(item):
    if item is None:
        return None
    # Owned fixture state only; never retain arbitrary window titles or content.
    fields = ("id", "pid", "x", "y", "w", "h", "border_w", "tags", "scratchpad",
              "is_focused", "is_floating", "is_above", "is_pip", "is_fullscreen",
              "is_scratchpad", "is_hidden")
    return {key: item[key] for key in fields if key in item}


def collect_failure(report, error, probes):
    """Run bounded post-failure probes; diagnostic errors never replace failure."""
    report["failure"] = {"type": type(error).__name__, "message": str(error)}
    report["failure_probes"] = results = {}
    for name, probe in probes:
        try:
            results[name] = {"value": probe()}
        except Exception as diagnostic_error:
            results[name] = {"error": type(diagnostic_error).__name__ + ": " + str(diagnostic_error)}


def validate_wm_trace(trace):
    """A passing traced arm must actually export a usable event record."""
    if not isinstance(trace, dict) or type(trace.get("schema")) is not int or trace["schema"] != 1:
        raise ValueError("missing or unsupported WM focus trace schema")
    if trace.get("enabled") is not True or trace.get("clock") != "CLOCK_MONOTONIC":
        raise ValueError("WM focus trace is disabled or has an unknown clock")
    records = trace.get("records")
    if not isinstance(records, list) or not records:
        raise ValueError("WM focus trace exported no records")
    for name in ("capacity", "total_events", "overwritten", "export_omitted"):
        count = trace.get(name)
        if type(count) is not int or count < 0:
            raise ValueError("invalid WM focus trace count: " + name)
    if not (0 < len(records) <= trace["capacity"] and
            len(records) + trace["overwritten"] + trace["export_omitted"] == trace["total_events"]):
        raise ValueError("WM focus trace retention counts disagree")
    previous = trace["overwritten"] + trace["export_omitted"]
    for record in records:
        if (not isinstance(record, dict) or type(record.get("sequence")) is not int
                or record["sequence"] != previous + 1 or not isinstance(record.get("event"), str)):
            raise ValueError("WM focus trace records are malformed or out of order")
        previous = record["sequence"]
    if previous != trace["total_events"]:
        raise ValueError("WM focus trace does not retain its final event")


def collect_wm_trace(report, query):
    """Keep diagnostic failure separate so cleanup preserves any primary error."""
    try:
        trace = query()
        report["wm_focus_trace"] = trace
        validate_wm_trace(trace)
    except Exception as error:
        message = type(error).__name__ + ": " + str(error)
        report["wm_focus_trace_error"] = message
        report["status"] = "failed"
        report.setdefault("failure", {"type": "FocusTraceError", "message": message})
        return message
    return None


def prepare_overlap_reveal(term, row, hotkey, sleep=time.sleep):
    """Historical cadence: do not insert delivery acknowledgements or retries.

    A successfully submitted XTEST chord is not proof that Xephyr delivered it.
    Losing the first chord leaves the second one hiding a still-visible term.
    The opt-in journals distinguish that from a reveal losing native focus.
    """
    if row(term)["tags"] != 0:
        hotkey()
        sleep(1.2)
    hotkey()


def assert_terminal_focus(term, observed, native, visible, focused):
    assert observed is not None, "terminal disappeared"
    assert observed["pid"] == term["pid"] and observed["id"] == term["id"], "terminal identity changed"
    assert bool(observed["tags"]) == visible, ("terminal visibility", observed)
    assert observed["is_focused"] == focused, ("terminal managed focus", observed)
    assert (native == term["xid"]) == focused, ("terminal native focus disagrees with managed focus", native, observed)


def exercise_focus_transitions(term, background, row, command, toggle, wait, native_focus, journal,
                               settle=time.sleep, observations=None):
    """Controlled starting states, separate from the unsynchronised pixel gate.

    Rust tests own exact animation-clock interleavings. This native sequence
    verifies the production IPC/XTEST input and X focus, without retrying an
    input or forcibly focusing an X window after an assertion fails.
    """
    if observations is None:
        observations = []
    def expect(label, visible, focused):
        journal.enter(background["kind"], label)
        def expected_state():
            item = row(term)
            return item if item and bool(item["tags"]) == visible and item["is_focused"] == focused else None
        observed = wait(expected_state, label)
        native = native_focus()
        assert_terminal_focus(term, observed, native, visible, focused)
        observations.append({"phase": label, "terminal": compact_window(observed), "native_focus": native})
        return observed

    journal.enter(background["kind"], "prepare-visible-focused")
    command("focus_window", {"id": term["id"]})
    expect("visible-focused", True, True)
    settle(1.2)
    toggle()
    expect("focused-hide", False, False)
    settle(1.2)
    toggle()
    expect("hidden-reveal", True, True)
    settle(1.2)

    command("focus_window", {"id": background["id"]})
    wait(lambda: row(background)["is_focused"], "background native-case focus")
    expect("visible-unfocused", True, False)
    assert native_focus() == background["xid"], "background did not acquire native focus"
    toggle()
    expect("unfocused-hide", False, False)
    settle(1.2)
    toggle()
    expect("unfocused-hidden-reveal", True, True)
    settle(1.2)

    toggle()
    expect("reverse-hide", False, False)
    # No artificial sleep or midpoint claim: the Rust trace says whether this
    # native attempt reached the active Hide or its completion under load.
    toggle()
    expect("reverse-reveal", True, True)
    settle(1.2)
    expect("reverse-settled", True, True)
    return observations


def console_report(report):
    """Keep large trace arrays in the artifact without mutating full evidence."""
    summary = dict(report)
    for field, sequence_key in (("focus_journal", "seq"), ("wm_focus_trace", "sequence")):
        trace = report.get(field)
        if isinstance(trace, dict) and isinstance(trace.get("records"), list):
            records = trace["records"]
            summary[field] = {key: value for key, value in trace.items() if key != "records"}
            summary[field]["record_summary"] = {
                "retained": len(records),
                "first_sequence": records[0].get(sequence_key) if records else None,
                "last_sequence": records[-1].get(sequence_key) if records else None,
                "artifact": "report.json#/" + field + "/records",
            }
    if isinstance(report.get("input_audit"), dict):
        audit = report["input_audit"]
        summary["input_audit"] = {
            "snapshot_count": len(audit.get("snapshots", [])),
            "receiver_count": len(audit.get("receivers", [])),
            "errors": audit.get("errors", []), "artifact": "report.json#/input_audit",
        }
    return summary


def binary_digest(executable):
    # Keep memory bounded for debug builds, including on Python 3.10.
    digest = hashlib.sha256()
    while chunk := executable.read(256 * 1024):
        digest.update(chunk)
    return digest.hexdigest()


def run_case(binary, backend, output, stacked=False, focus_trace=False, focus_repro=None, focus_input_audit=False):
    with binary.open("rb") as executable:
        binary_sha = binary_digest(executable)
    output.mkdir(parents=True, exist_ok=True)
    work = Path(tempfile.mkdtemp(prefix="jwm-terminal-exit-"))
    children = FIXTURE.Children()
    capture = None
    input_audit = None
    producer_records = []
    env = host_env = None
    socket = host_window = term = None
    primary_error = None
    focus_trace = focus_trace or focus_repro is not None
    journal = FocusJournal(focus_trace)
    pending_images = {}
    def flush_images():
        for label, image in list(pending_images.items()):
            image.save(output / (label + ".png"))
            del pending_images[label]
    marker = work / "producer-alive"
    marker.touch()
    report = {"status": "failed", "backend": backend, "work": str(work), "samples": [],
              "binary": str(binary), "binary_sha256": binary_sha,
              "fixture_sha256": hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
              "limits": ["private software-GL X11 only", "OR included in fixture; consult executed case records; password/session-lock not exercised"],
              "mode": "focus-repro" if focus_repro else "exit-pixels",
              "focus_trace_enabled": focus_trace, "focus_input_audit_enabled": focus_input_audit}
    if focus_repro:
        report["focus_repro_transport"] = focus_repro
        report["limits"] = ["private software-GL X11 focus state sequence only; no pixel coverage claim",
                            "native reversal phase is observed, not forced; exact clock coverage lives in Rust tests"]
    try:
        env = FIXTURE.isolated_environment()
        for key, leaf in (("HOME", "home"), ("XDG_CONFIG_HOME", "config"), ("XDG_DATA_HOME", "data"),
                          ("XDG_CACHE_HOME", "cache"), ("XDG_STATE_HOME", "state"), ("XDG_RUNTIME_DIR", "runtime")):
            (work / leaf).mkdir(mode=0o700)
            env[key] = str(work / leaf)
        env.update(LIBGL_ALWAYS_SOFTWARE="1", JWM_COMPOSITOR_API="glx", RUST_LOG="info",
                   DBUS_SYSTEM_BUS_ADDRESS="unix:path=" + str(work / "no-system-bus"))
        if focus_trace:
            env["JWM_TERMINAL_FOCUS_TRACE"] = "1"
        if focus_repro == "x11":
            # Explicit private-fixture diagnostics, never ordinary typing.
            env["JWM_TERMINAL_FOCUS_TRACE_RAW_KEYS"] = "1"
        if focus_input_audit:
            env["JWM_TERMINAL_FOCUS_INPUT_AUDIT"] = "1"
        (work / "config/jwm").mkdir()
        def run(*args, run_env=None):
            return subprocess.check_output(list(map(str, args)), env=run_env or env, stderr=subprocess.PIPE, timeout=15)
        run(binary, "--backend", backend, "--gen-config")
        for config in (work / "config/jwm").glob("config_*.toml"):
            text = config.read_text()
            for section, key, literal, required in (
                ("status_bar", "show_bar", "false", True), ("status_bar", "name", '"/bin/true"', True),
                ("behavior", "compositor", "true", True),
                ("behavior", "wallpaper_effect", '"off"', False),
                ("animation", "enabled", "true", True), ("animation", "duration_ms", "1000", True),
                ("animation", "speed", '"normal"', True), ("animation", "easing", '"ease-out"', True)):
                text = FIXTURE.edit_setting(text, section, key, literal, required)
            text = FIXTURE.disable_desktop_shell(text)
            config.write_text(text)
            generated = tomllib.loads(text)
            report.setdefault("fixture_config", {})[config.name] = {
                "animation": generated.get("animation"),
                "compositor": generated.get("behavior", {}).get("compositor"),
                "status_bar_enabled": generated.get("status_bar", {}).get("show_bar"),
            }
        run(binary, "--backend", backend, "--check-config")
        env["DISPLAY"] = children.display("Xvfb", env, work)
        host_env = env.copy()
        if stacked:
            connectors = [line.split()[0] for line in run("xrandr", "--query").decode().splitlines()
                          if len(line.split()) >= 2 and line.split()[1] == "connected"]
            assert len(connectors) == 1, connectors
            run("xrandr", "--setmonitor", "JWM-upper", "1280/340x400/106+0+0", connectors[0])
            run("xrandr", "--setmonitor", "JWM-lower", "1280/340x400/106+0+400", "none")
            report["randr_monitors"] = run("xrandr", "--listmonitors").decode()
        else:
            env["DISPLAY"] = children.display("Xephyr", env, work)
            host_window = run("xdotool", "search", "--class", "Xephyr", run_env=host_env).splitlines()[0]
            run("xdotool", "windowfocus", "--sync", host_window.decode(), run_env=host_env)
        wm = children.spawn(["dbus-run-session", "--", str(binary), "--backend", backend], env, work / "jwm.log")
        socket = work / "runtime/jwm-ipc.sock"
        def wait(predicate, label, timeout=8):
            journal.record("wait-start", label=label, timeout=timeout)
            deadline, last = time.monotonic() + timeout, None
            while time.monotonic() < deadline:
                if wm.poll() is not None:
                    raise RuntimeError("JWM exited; see " + str(work / "jwm.log"))
                try:
                    value = predicate()
                    if value:
                        journal.record("wait-ready", label=label)
                        return value
                except (OSError, RuntimeError, ValueError, subprocess.SubprocessError) as error:
                    last = str(error)
                time.sleep(0.02)
            journal.record("wait-timeout", label=label, last_error=last)
            raise RuntimeError(f"{label}: timed out ({last})")
        def query(name):
            journal.record("query-start", name=name)
            value = FIXTURE.query(socket, name)
            journal.record("query-finish", name=name)
            return value
        def command(name, args=None):
            journal.record("command-start", name=name)
            value = FIXTURE.command(socket, name, {} if args is None else args)
            journal.record("command-finish", name=name)
            return value
        wait(lambda: socket.exists() and query("get_execution_context"), "private compositor IPC")
        shell = query("get_desktop_shell")
        assert shell["host"].get("pid") is None, "unexpected Shell in private compositor"
        def row(producer):
            item = producer_row(query("get_windows"), producer)
            if item:
                required = {"id", "pid", "x", "y", "w", "h", "border_w", "tags", "is_focused",
                            "is_floating", "is_above", "is_pip", "is_fullscreen", "is_scratchpad"}
                assert required <= item.keys(), f"get_windows schema missing {required - item.keys()}"
            if focus_trace:
                journal.record("window-observation", window=compact_window(item), producer_pid=producer["pid"])
            return item
        capture = RootCapture(env["DISPLAY"])
        if focus_input_audit:
            input_audit = NativeInputAudit(env["DISPLAY"])
            report["input_audit"] = input_audit.report
        def shot(label, defer=False):
            image = capture.grab()
            report["capture_format"] = capture.metadata
            report["capture_backend"] = "persistent Xlib XGetImage / Pillow raw decoder"
            if defer:
                pending_images[label] = image
            else:
                image.save(output / (label + ".png"))
            return image
        def hotkey():
            # Historical route and cadence are deliberately retained for the
            # baseline/trace comparison. Never re-grab host focus here.
            journal.record("hotkey-submit", transport="host-x11")
            start = time.monotonic()
            run("xdotool", "key", "--clearmodifiers", "alt+shift+n", run_env=host_env)
            finish = time.monotonic()
            journal.record("hotkey-return", transport="host-x11", start=start, finish=finish)
            return start, finish
        def repro_toggle():
            journal.record("repro-toggle", transport=focus_repro)
            def dispatch():
                if focus_repro == "ipc":
                    command("togglescratchpad", {"cmd": ["term"]})
                else:
                    # The original direct command stays unchanged in both
                    # arms. Audit observations surround it; no replay/focus fix.
                    captured_input_command(
                        ["xdotool", "key", "--clearmodifiers", "alt+shift+n"], env,
                        report.setdefault("input_commands", []), journal.case + "/" + journal.phase)
            if input_audit:
                audited_input(dispatch, input_audit, journal.case + "/" + journal.phase)
            else:
                dispatch()
        if stacked:
            monitors = query("get_monitors")
            report["monitors"] = monitors
            assert sorted((m["x"], m["y"], m["w"], m["h"]) for m in monitors) == [
                (0, 0, 1280, 400), (0, 400, 1280, 400)
            ], monitors
            assert query("get_status")["compositor_active"], "software GL compositor not active"
            run("xdotool", "mousemove", "640", "560")
            if not any(m["y"] == 400 and m["focused"] for m in query("get_monitors")):
                command("focusmon", {"value": 1})
            wait(lambda: any(m["y"] == 400 and m["focused"] for m in query("get_monitors")),
                 "selected lower output")
        journal.enter("setup", "spawn-terminal")
        term_record = work / "term.json"
        command("togglescratchpad", {"cmd": ["term", sys.executable, str(Path(__file__).resolve()),
                                             "--producer", "term", "--record", str(term_record), "--alive", str(marker)]})
        term = wait(lambda: json.loads(term_record.read_text()) if term_record.exists() else None, "spawned terminal PID")
        report["producer"] = term
        producer_records.append(term_record)
        term["id"] = wait(lambda: row(term), "mapped terminal")["id"]
        assert row(term)["pid"] == term["pid"], "scratchpad did not match actual producer PID"
        assert row(term)["is_scratchpad"], "producer not registered as scratchpad"
        assert row(term).get("scratchpad") == "term", "wrong named scratchpad binding"
        assert query("get_scratchpads").get("term") == term["id"], "scratchpad registry identity mismatch"
        command("reload_config")  # Reinstall hotkeys after Xephyr XKB initialization.
        time.sleep(1.2)
        if stacked:
            ready = row(term)
            report["lower_terminal_before"] = ready
            assert ready["is_focused"] and ready["tags"] != 0 and ready["y"] >= 400, ready
            before = shot("stacked-before-key")
            upper, lower = (0, 0, 1280, 400), (0, 400, 1280, 800)
            assert color_pixels(before, "term", upper) == 0
            assert color_pixels(before, "term", lower) > 5000
            # The existing single-output cases exercise the physical hotkey
            # under Xephyr. The direct Xvfb key path did not show a dismissal in
            # this topology; drive the same production toggle via private IPC
            # to isolate the compositor behavior instead of input transport.
            started = time.monotonic()
            command("togglescratchpad", {"cmd": ["term"]})
            finished = time.monotonic()
            after_dispatch = row(term)
            report["stacked_terminal_after_ipc"] = after_dispatch
            samples = []
            report["samples"].append({"case": "stacked", "frames": samples,
                                      "trigger": "private-ipc", "toggle_monotonic_start": started,
                                      "toggle_monotonic_finish": finished})
            while time.monotonic() - started < 1.25 and len(samples) < 60:
                image = shot(f"stacked-hide-{len(samples)}", defer=True)
                samples.append({"seconds": time.monotonic() - started,
                                "upper": color_pixels(image, "term", upper),
                                "lower": color_pixels(image, "term", lower)})
                time.sleep(0.020)
            assert after_dispatch and not after_dispatch["is_focused"] and after_dispatch["tags"] == 0, (
                "terminal did not release managed focus and tags on dismissal"
            )
            assert samples and samples[-1]["seconds"] > 1.05, "capture missed the exit deadline"
            assert any(0.10 <= f["seconds"] <= 0.65 and f["lower"] > 1000 for f in samples), (
                "did not observe animation on the owning output"
            )
            final = shot("stacked-after-animation")
            assert color_pixels(final, "term", upper) == color_pixels(final, "term", lower) == 0
            assert all(frame["upper"] == 0 for frame in samples), "exit crossed onto the upper output"
            assert len({frame["lower"] for frame in samples}) > 2, "exit did not move on its own output"

            entered = time.monotonic()
            command("togglescratchpad", {"cmd": ["term"]})
            reveal = []
            report["samples"].append({"case": "stacked-reveal", "trigger": "private-ipc",
                                      "toggle_monotonic_start": entered, "frames": reveal})
            while time.monotonic() - entered < 1.25 and len(reveal) < 60:
                image = shot(f"stacked-reveal-{len(reveal)}", defer=True)
                reveal.append({"seconds": time.monotonic() - entered,
                               "upper": color_pixels(image, "term", upper),
                               "lower": color_pixels(image, "term", lower)})
                time.sleep(0.020)
            assert reveal and reveal[-1]["seconds"] > 1.05, "capture missed reveal completion"
            assert all(frame["upper"] == 0 for frame in reveal), "reveal crossed onto the upper output"
            assert len({frame["lower"] for frame in reveal}) > 2, "reveal did not move on its own output"
            restored = row(term)
            assert restored["pid"] == term["pid"] and restored["is_focused"] and restored["tags"] != 0
            restored_image = shot("stacked-after-reveal")
            assert color_pixels(restored_image, "term", upper) == 0
            assert color_pixels(restored_image, "term", lower) > 5000
            report["stacked_outcome"] = "clipped-exit-and-reveal"
            report["status"] = "passed"
            return report
        for kind in ("above", "pip", "fullscreen"):
            report["case"], report["phase"] = kind, "prepare-background"
            journal.enter(kind, "prepare-background")
            record = work / (kind + ".json")
            background = children.spawn([sys.executable, str(Path(__file__).resolve()), "--producer", kind,
                                         "--record", str(record), "--alive", str(marker)], env, work / (kind + ".log"))
            data = wait(lambda: json.loads(record.read_text()) if record.exists() else None, "background producer")
            producer_records.append(record)
            data["id"] = wait(lambda: row(data), "managed background")["id"]
            command("focus_window", {"id": data["id"]})
            if kind == "pip":
                command("togglepip")
            elif kind == "above" and not row(data)["is_floating"]:
                command("togglefloating")
            if kind != "fullscreen":
                run("xdotool", "windowsize", data["xid"], 1280, 800)
                run("xdotool", "windowmove", data["xid"], 0, 0)
            wait(lambda: row(data)["is_" + kind], "requested " + kind + " layer")
            if focus_repro:
                data["kind"] = kind
                observations = []
                report.setdefault("focus_cases", []).append({"case": kind, "observations": observations})
                exercise_focus_transitions(
                    term, data, row, command, repro_toggle, wait,
                    lambda: int(run("xdotool", "getwindowfocus")), journal, observations=observations)
                background.terminate(); background.wait(timeout=3)
                continue
            # Record context before the historical failure point, not only
            # once the first pixel sample is available.
            report["phase"] = "prepare-reveal"
            journal.enter(kind, "prepare-reveal")
            prepare_overlap_reveal(term, row, hotkey)
            report["phase"] = "wait-reveal-focus"
            journal.enter(kind, "wait-reveal-focus")
            wait(lambda: row(term)["is_focused"], "terminal reveal focus")
            time.sleep(1.2)
            bg = row(data)
            terminal = row(term)
            rect = (max(0, bg["x"], terminal["x"]), max(0, bg["y"], terminal["y"]),
                    min(1280, bg["x"] + bg["w"], terminal["x"] + terminal["w"]),
                    min(800, bg["y"] + bg["h"], terminal["y"] + terminal["h"]))
            assert rect[2] - rect[0] > 80 and rect[3] - rect[1] > 80, f"{kind}: fixture lacks overlap: {rect}"
            report["phase"] = "exit-pixels"
            journal.enter(kind, "exit-pixels")
            before_start = time.monotonic()
            shot(kind + "-before-key")
            before_end = time.monotonic()
            started, key_finished = hotkey()
            dispatch_seconds = key_finished - started
            samples = []
            case_report = {"case": kind, "rect": rect, "frames": samples,
                           "key_monotonic_start": started, "key_monotonic_finish": key_finished,
                           "dispatch_seconds": dispatch_seconds,
                           "pre_key_capture_relative": [before_start - started, before_end - started]}
            report["samples"].append(case_report)
            wait(lambda: not row(term)["is_focused"], "focus released at hide start", timeout=0.2)
            focus_released = time.monotonic()
            case_report["focus_released_seconds"] = focus_released - started
            assert focus_released - started <= .2, "focus-release observation exceeded 200ms from key-command start"
            assert int(run("xdotool", "getwindowfocus")) != term["xid"], "native focus remained on hiding terminal"
            onset_latest = max(key_finished, focus_released) - started
            case_report["onset_latest_seconds"] = onset_latest
            horizon = overlap_horizon(terminal, bg, onset_latest)
            report["samples"][-1]["conservative_overlap_horizon_seconds"] = horizon
            index = 0
            # Sample the whole 1000ms exit, including natural disappearance.
            # The frame cap and elapsed budget prevent an unbounded recorder.
            while time.monotonic() - started < 1.15 and index < 60:
                capture_start = time.monotonic() - started
                image = shot(f"{kind}-hide-{index}", defer=True)
                elapsed = time.monotonic() - started
                visible = overlap_during_capture(terminal, bg, capture_start, elapsed, onset_latest)
                sample = {"start_seconds": capture_start, "seconds": elapsed, "conservative_overlap": visible,
                          "checked": False, "total_term_pixels": color_pixels(image, "term")}
                samples.append(sample)
                if visible:
                    area = (visible[2] - visible[0]) * (visible[3] - visible[1])
                    if area >= 400:
                        pixels = color_pixels(image, "term", visible)
                        sample.update(term_pixels_in_overlap=pixels, checked=True)
                        assert pixels > area * .9, f"{kind}: hiding terminal covered at {elapsed:.3f}s ({pixels}/{area})"
                index += 1
                time.sleep(0.025)
            assert_full_coverage(samples, horizon, kind)
            flush_images()
            time.sleep(max(0, 1.25 - (time.monotonic() - started)))
            end = shot(kind + "-complete")
            assert color_pixels(end, "term", rect) == 0, "terminal remained after hide completion"
            assert color_pixels(end, "background", rect) > 1000, "background not revealed after hide"
            report["phase"] = "reversal"
            journal.enter(kind, "reversal")
            # Reverse while still exiting; identity must be retained and input restored.
            hotkey(); time.sleep(1.2)
            hotkey(); time.sleep(0.12); hotkey()
            wait(lambda: row(term)["is_focused"], "reversal restores focus")
            time.sleep(1.2)
            assert row(term)["pid"] == term["pid"], "reversal respawned producer"
            assert row(term)["tags"] != 0, "reversal left terminal parked"
            shot(kind + "-reversed")  # Resting term returns to normal layer policy.
            background.terminate(); background.wait(timeout=3)
        if focus_repro:
            report["status"] = "passed"
            return report
        report["case"], report["phase"] = "or", "exit-pixels"
        journal.enter("or", "exit-pixels")
        # Override-redirect safety surfaces must stay above the transient term layer.
        record = work / "or.json"
        overlay = children.spawn([sys.executable, str(Path(__file__).resolve()), "--producer", "or",
                                  "--record", str(record), "--alive", str(marker)], env, work / "or.log")
        wait(record.exists, "OR surface")
        wait(lambda: color_pixels(shot("or-ready"), "or") > 900000, "OR covers private display")
        shot("or-before-key")
        started, key_finished = hotkey()
        index = 0
        or_samples = []
        report["samples"].append({"case": "or", "frames": or_samples,
                                  "key_monotonic_start": started, "key_monotonic_finish": key_finished})
        while time.monotonic() - started < 1.15 and index < 60:
            image = shot(f"or-hide-{index}", defer=True)
            red, green = color_pixels(image, "term"), color_pixels(image, "or")
            or_samples.append({"seconds": time.monotonic() - started, "term_pixels": red, "or_pixels": green})
            assert red == 0, "hiding term escaped above OR safety surface"
            assert green > 900000
            index += 1
            time.sleep(0.025)
        assert len(or_samples) >= 3 and or_samples[-1]["seconds"] >= 1.05, "OR capture missed hide completion"
        flush_images()
        overlay.terminate(); overlay.wait(timeout=3)
        report["status"] = "passed"
    except BaseException as error:
        primary_error = error
        if focus_repro:
            report["case"], report["phase"] = journal.case, journal.phase
        probes = []
        # All extra IPC/X round trips happen after the original assertion
        # has failed. Each subprocess/IPC request has its own short bound.
        if socket is not None:
            probes.extend((
                ("managed_windows", lambda: [compact_window(item) for item in FIXTURE.query(socket, "get_windows")]),
                ("monitors", lambda: FIXTURE.query(socket, "get_monitors")),
                ("scratchpads", lambda: FIXTURE.query(socket, "get_scratchpads")),
            ))
        def diagnostic_command(display_env, *args):
            return subprocess.check_output(["xdotool", *map(str, args)], env=display_env,
                                           stderr=subprocess.PIPE, timeout=2).decode().strip()
        if env is not None and "DISPLAY" in env:
            probes.extend((
                ("native_focus", lambda: diagnostic_command(env, "getwindowfocus")),
                ("native_active_window", lambda: diagnostic_command(env, "getactivewindow")),
            ))
            if term is not None:
                probes.append(("terminal_native_geometry", lambda: diagnostic_command(
                    env, "getwindowgeometry", "--shell", term["xid"])))
        if host_env is not None and "DISPLAY" in host_env:
            probes.append(("host_native_focus", lambda: diagnostic_command(host_env, "getwindowfocus")))
            if host_window is not None:
                report["expected_host_window"] = int(host_window)
                probes.append(("host_window_geometry", lambda: diagnostic_command(
                    host_env, "getwindowgeometry", "--shell", host_window.decode())))
        collect_failure(report, error, probes)
        raise
    finally:
        cleanup_errors = []
        def cleanup(label, action):
            try:
                action()
            except Exception as error:
                cleanup_errors.append({"step": label, "error": type(error).__name__ + ": " + str(error)})
                report["status"] = "failed"
                report["cleanup_errors"] = cleanup_errors
        trace_error = None
        if focus_repro:
            report["case"], report["phase"] = journal.case, journal.phase
        if focus_trace:
            report["focus_journal"] = journal.snapshot()
            # Snapshot the WM ring only after the case has ended, while the
            # private WM still exists. No file I/O occurs on its event path.
            def read_wm_trace():
                if socket is None:
                    raise RuntimeError("private compositor IPC was not initialized")
                return FIXTURE.query(socket, "get_terminal_focus_trace")
            trace_error = collect_wm_trace(report, read_wm_trace)
        if input_audit:
            cleanup("final-input-audit", lambda: input_audit.observe("final"))
            cleanup("close-input-audit", input_audit.close)
        if capture:
            cleanup("close-capture", capture.close)
        cleanup("stop-producers", lambda: marker.unlink(missing_ok=True))
        time.sleep(0.08)
        if input_audit:
            paths = [record.with_name(record.stem + "-input.json") for record in producer_records]
            deadline = time.monotonic() + 2
            # The term producer belongs to JWM, not Children. Keep its X
            # server alive until the audit export, with a bounded cleanup wait.
            while any(not path.exists() for path in paths) and time.monotonic() < deadline:
                time.sleep(0.02)
        cleanup("close-children", children.close)
        if input_audit:
            receivers = input_audit.report["receivers"] = []
            for path in paths:
                def retain_receiver(path=path):
                    receivers.append({"file": path.name, **json.loads(path.read_text())})
                    shutil.copyfile(path, output / path.name)
                cleanup("retain-" + path.name, retain_receiver)
        cleanup("flush-images", flush_images)
        for log in work.glob("*.log"):
            cleanup("copy-" + log.name, lambda log=log: shutil.copyfile(log, output / log.name))
        for config in (work / "config/jwm").glob("config_*.toml"):
            cleanup("copy-" + config.name, lambda config=config: shutil.copyfile(config, output / config.name))
        if report["status"] == "passed":
            cleanup("remove-work", lambda: shutil.rmtree(work))
        cleanup("write-report", lambda: (output / "report.json").write_text(json.dumps(report, indent=2) + "\n"))
        cleanup("print-report", lambda: print(json.dumps(console_report(report), indent=2), flush=True))
        if primary_error is None:
            if trace_error:
                raise RuntimeError("terminal focus trace validation failed: " + trace_error)
            if cleanup_errors:
                raise RuntimeError("terminal exit fixture cleanup failed: " + str(cleanup_errors))
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--jwm", type=Path)
    parser.add_argument("--backend", choices=("x11rb", "xcb"), default="x11rb")
    parser.add_argument("--output", type=Path)
    parser.add_argument("--preflight", action="store_true")
    parser.add_argument("--stacked", action="store_true")
    parser.add_argument("--focus-trace", action="store_true", help="record bounded in-memory focus diagnostics; no additional input synchronization")
    parser.add_argument("--focus-repro", action="store_true", help="run controlled focus transitions instead of the exit pixel gate; implies --focus-trace")
    parser.add_argument("--focus-input-audit", action="store_true",
                        help="separate controlled arm: inspect native maps/state and record owned receiver key events")
    parser.add_argument("--focus-repro-transport", choices=("ipc", "x11"), default="ipc",
                        help="production input boundary for --focus-repro (x11 injects directly into the private nested display)")
    parser.add_argument("--producer", choices=("term", "above", "pip", "fullscreen", "or"), help=argparse.SUPPRESS)
    parser.add_argument("--record", help=argparse.SUPPRESS)
    parser.add_argument("--alive", help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.producer:
        producer(args.producer, args.record, args.alive)
        return
    if args.focus_input_audit and not args.focus_repro:
        parser.error("--focus-input-audit requires --focus-repro; baseline input is not inspected")
    if args.stacked and args.focus_repro:
        parser.error("--focus-repro uses the single-output fixture; run --stacked separately")
    required = ("Xvfb", "xrandr", "dbus-run-session", "xdotool") if args.stacked else REQUIRED
    missing = [tool for tool in required if not shutil.which(tool)]
    if not C.util.find_library("X11"):
        missing.append("libX11")
    try:
        import PIL.Image  # noqa: F401
    except ImportError:
        missing.append("Pillow")
    if missing:
        parser.error("required tools unavailable: " + ", ".join(missing))
    if not args.jwm or not args.jwm.is_file() or not args.output:
        parser.error("--jwm existing binary and --output are required")
    if args.preflight:
        print("terminal exit fixture dependencies: PASS")
        return
    def interrupted(signum, _frame):
        raise SystemExit(128 + signum)
    for signum in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(signum, interrupted)
    run_case(args.jwm.resolve(), args.backend, args.output.resolve(), args.stacked,
             args.focus_trace, args.focus_repro_transport if args.focus_repro else None, args.focus_input_audit)


if __name__ == "__main__":
    main()
