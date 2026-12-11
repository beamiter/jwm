#!/usr/bin/env python3
"""Read actual wlr-screencopy on the private VKMS JWM output after normal IPC."""
import json
import os
from pathlib import Path
import re
import socket
import subprocess
import sys
import time
from PIL import Image

def scene():
    import gi
    gi.require_version("Gtk", "4.0")
    from gi.repository import Gtk

    app = Gtk.Application(application_id="org.jwm.PrivateGlassScene")

    def activate(app):
        window = Gtk.ApplicationWindow(application=app)
        window.set_title("Private VKMS Glass Fixture")
        window.set_default_size(740, 480)
        area = Gtk.DrawingArea()

        def paint(_area, ctx, width, height):
            for row, tint in enumerate(((.14, .26, .55), (.68, .22, .44),
                                        (.21, .58, .49), (.87, .60, .28))):
                ctx.set_source_rgb(*tint)
                ctx.rectangle(0, height * row / 4, width, height / 4)
                ctx.fill()

        area.set_draw_func(paint)
        window.set_child(area)
        window.present()

    app.connect("activate", activate)
    return app.run([sys.argv[0]])


if sys.argv[1:] == ["--scene"]:
    raise SystemExit(scene())

sock, output, info = map(Path, sys.argv[1:])
# Stable reference from real 1024×768 captures after the opening spring settles.
# Off-knob center (886,294); the track occupies x=878..911, y=286..302.
TRACK = (878, 286, 912, 303)
LEFT_KNOB = (882, 291, 892, 298)
RIGHT_KNOB = (898, 291, 908, 298)
ADJACENT = (878, 307, 912, 324)
STATUS_TEXT = (295, 285, 370, 303)


def ipc(kind, name, args=None):
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as client:
        client.settimeout(3)
        client.connect(str(sock))
        client.sendall(json.dumps({kind: name, "args": args or {}}).encode() + b"\n")
        with client.makefile("rb") as stream:
            frame = json.loads(stream.readline(1048576))
    assert frame.get("success"), (kind, name, frame)
    return frame.get("data")


def wait(label, observe):
    end = time.monotonic() + 12
    while time.monotonic() < end:
        if value := observe():
            return value
        time.sleep(.04)
    raise RuntimeError("No verified " + label)


def dark_ink(scene, bounds):
    return sum(max(rgb) <= 125 for rgb in scene.crop(bounds).getdata())


def text_mask(scene):
    return tuple(max(rgb) <= 110 for rgb in scene.crop(STATUS_TEXT).getdata())


def strongly_changed(before, after, bounds):
    return sum(sum(abs(a - b) for a, b in zip(left, right, strict=True)) >= 50
               for left, right in zip(before.crop(bounds).getdata(),
                                      after.crop(bounds).getdata(), strict=True))


def exercise():
    display_info = info.read_text()
    heads = re.findall(r"^\s+name: (Virtual-\d+)$", display_info, re.MULTILINE)
    assert len(set(heads)) == 1, heads
    head = heads[0]
    # Prove the real Wayland client is mapped and painted rather than
    # assume that compositor startup means it has produced a scene.
    def sample_scene():
        baseline = output / "wayland-scene.png"
        result = subprocess.run(["grim", "-o", head, str(baseline)], timeout=5,
                                capture_output=True, text=True)
        if result.returncode:
            (output / "screencopy-error.txt").write_text(result.stderr)
            return None
        with Image.open(baseline) as png:
            values = png.convert("RGB").resize((64, 48)).getcolors(64 * 48)
            assert values is not None
            reference_bands = [(36, 66, 140), (173, 56, 112), (54, 148, 125)]
            found = [sum(count for count, rgb in values
                         if all(abs(a - b) <= 10 for a, b in zip(rgb, ref, strict=True)))
                     for ref in reference_bands]
        return found if all(count >= 8 for count in found) else None

    print("private client rendered reference bands:", wait("mapped Wayland GTK scene", sample_scene), flush=True)
    state = ipc("query", "get_dnd")["enabled"]
    assert not state, "fixture must begin with DND off"
    ipc("command", "set_config", {"key": "appearance.ui_theme", "value": "glass"})
    wait("Glass theme", lambda: ipc("query", "get_ui_theme")["theme"] == "glass")
    ipc("command", "control_center")
    wait("native Control Center state", lambda: ipc("query", "get_system_ui")["kind"] == "control_center")

    def capture(name):
        path = output / name
        subprocess.run(["grim", "-o", head, str(path)], timeout=8, check=True)
        with Image.open(path) as png:
            assert png.size == (1024, 768), png.size
            return png.convert("RGB")

    capture("wayland-panel-initial.png")
    time.sleep(1.0)
    off = capture("wayland-dnd-off.png")
    try:
        ipc("command", "toggle_dnd")
        wait("authoritative DND state", lambda: ipc("query", "get_dnd")["enabled"])
        time.sleep(1.0)
        on = capture("wayland-dnd-on.png")
    finally:
        if ipc("query", "get_dnd")["enabled"]:
            ipc("command", "toggle_dnd")
        assert not ipc("query", "get_dnd")["enabled"]

    time.sleep(1.0)
    restored = capture("wayland-dnd-restored.png")
    off_label, on_label, restored_label = map(text_mask, (off, on, restored))
    label_changed = sum(a != b for a, b in zip(off_label, on_label, strict=True))
    label_restored = sum(a != b for a, b in zip(off_label, restored_label, strict=True))
    off_left, off_right = dark_ink(off, LEFT_KNOB), dark_ink(off, RIGHT_KNOB)
    on_left, on_right = dark_ink(on, LEFT_KNOB), dark_ink(on, RIGHT_KNOB)
    changed = strongly_changed(off, on, TRACK)
    control_changed = strongly_changed(off, on, ADJACENT)
    report = {"scope": "actual_wayland_udev_vkms_wlr_screencopy",
              "interaction": "ipc", "physical_display": False,
              "drm_metadata_access": "seatd_only",
              "output": head, "switch_rect": TRACK, "changed_pixels": changed,
              "off_knob_ink_left_right": [off_left, off_right],
              "on_knob_ink_left_right": [on_left, on_right],
              "adjacent_changed": control_changed,
              "label_ink_changed": label_changed, "label_ink_reset_diff": label_restored}
    ok = (off_left >= 30 and off_right <= 6 and on_right >= 30 and on_left <= 6
          and changed >= 100 and control_changed <= 12
          and label_changed >= 18 and label_restored <= 6
          and dark_ink(restored, LEFT_KNOB) >= 30 and dark_ink(restored, RIGHT_KNOB) <= 6)
    report["status"] = "native_vkms_glass_dnd_pixels_verified" if ok else "pixel_invariant_failed"

    (output / "result.json").write_text(json.dumps(report, indent=2) + "\n")
    assert ok, report
    print(json.dumps(report))

    # Reopen the same native hub without the optional Clipboard row in
    # this generated private profile. This fits Sound & Display on the
    # initial page without sending synthetic WM keyboard shortcuts.
    ipc("command", "control_center")
    wait("control center closed", lambda: not ipc("query", "get_system_ui")["active"])
    ipc("command", "set_config", {"key": "behavior.clipboard_history", "value": False})
    ipc("command", "control_center")
    wait("control center visible again", lambda: ipc("query", "get_system_ui")["kind"] == "control_center")
    time.sleep(1.0)
    bright = capture("wayland-brightness-80.png")
    marker = None
    for y in range(335, 402):
        start = None
        for x in range(205, 610):
            r, g, b = bright.getpixel((x, y))
            blue = b > r + 78 and g > r + 32 and b > g + 44
            if blue:
                if start is None:
                    start = x
            else:
                if start is not None and (marker is None or x - start > marker[2]):
                    marker = [start, y, x - start]
                start = None
    raw = Path(os.environ["JWM_BRIGHTNESS_FIXTURE_ROOT"]) / "state.json"
    state = json.loads(raw.read_text())
    assert state == {"raw": 12, "writes": []}, state
    rounded = {"viewport": list(bright.size), "level": 80, "row_blue_run": marker,
               "physical_backlight": False, "interaction": "none", "status": "pending"}
    ghost_ink = None
    if marker is not None:
        x, y, length = marker
        # In the previous actual snapshot, 160+ adjacent pixels at y-9
        # were darker than both neighboring rows: the old text rail's edge.
        ghost_ink = sum(
            sum(bright.getpixel((column, y - 9))) + 35
            < min(sum(bright.getpixel((column, y - 10))),
                  sum(bright.getpixel((column, y - 8))))
            for column in range(x + 5, x + length - 9)
        )
    rounded["isolated_ghost_ink_pixels"] = ghost_ink
    ok = marker is not None and marker[2] >= 110 and ghost_ink is not None and ghost_ink <= 12
    rounded["status"] = "native_vkms_brightness_pixels_verified" if ok else "brightness_pixel_invariant_failed"
    (output / "brightness.json").write_text(json.dumps(rounded, indent=2) + "\n")
    assert ok, rounded
    print(json.dumps(rounded))

    # Capture the same live panel over the real Wayland client's bands with
    # each theme. IPC proves route and theme, not physical key or mouse input.
    themes = ("glass", "glass-dark", "paper")
    frames = {}
    for theme in themes:
        if ipc("query", "get_system_ui")["active"]:
            ipc("command", "control_center")
            wait("closed before theme switch", lambda: not ipc("query", "get_system_ui")["active"])
        ipc("command", "set_config", {"key": "appearance.ui_theme", "value": theme})
        wait("verified persisted theme: " + theme, lambda: ipc("query", "get_ui_theme")["theme"] == theme)
        ipc("command", "control_center")
        wait("live panel for: " + theme,
             lambda: ipc("query", "get_system_ui")["kind"] == "control_center")
        time.sleep(1.0)
        frames[theme] = capture("wayland-shell-" + theme + ".png")
    panel = (100, 24, 924, 392)
    compared = {
        label: strongly_changed(frames[left], frames[right], panel)
        for label, left, right in [("glass_dark", "glass", "glass-dark"),
                                   ("glass_paper", "glass", "paper")]
    }
    assert min(compared.values()) > 1000, compared
    (output / "theme-scenes.json").write_text(json.dumps({
        "status": "actual_vkms_three_themes_captured",
        "interaction": "private IPC, no keyboard or pointer",
        "viewport": [1024, 768],
        "themes": themes,
        "panel_comparison_changed_pixels": compared,
        "visual_glyph_review": "requires inspection of the raw frames",
    }, indent=2) + "\n")


if __name__ == "__main__":
    with (output / "gtk-scene.log").open("wb") as log:
        proc = subprocess.Popen([sys.executable, __file__, "--scene"],
                                env=dict(os.environ, GDK_BACKEND="wayland", GTK_A11Y="none"),
                                stdout=log, stderr=subprocess.STDOUT)
        try:
            exercise()
        finally:
            proc.terminate()
            proc.wait(timeout=5)
