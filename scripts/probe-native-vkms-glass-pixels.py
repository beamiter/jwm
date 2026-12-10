#!/usr/bin/env python3
"""Read actual wlr-screencopy on the private VKMS JWM output after normal IPC."""
import json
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

sock, trace, output, info = map(Path, sys.argv[1:])
pattern = re.compile(r"dnd_switch on=(true|false) x=([0-9.]+) y=([0-9.]+) w=([0-9.]+) h=([0-9.]+) progress=([0-9.]+)")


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


def latest(enabled, offset):
    with trace.open() as log:
        log.seek(offset)
        hits = pattern.findall(log.read())
    return next((rect for state, *rect in reversed(hits)
                 if (state == "true") == enabled and float(rect[-1]) == float(enabled)), None)


def settled_rect(enabled, offset):
    # Do not sample early panel-spring coordinates from the trace. The
    # renderer publishes repeated bounds while the opening animation runs.
    wait("painted DND switch", lambda: latest(enabled, offset))
    time.sleep(.7)
    return wait("settled DND paint bounds", lambda: latest(enabled, offset))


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
    offset = trace.stat().st_size
    ipc("command", "control_center")
    wait("native Control Center state", lambda: ipc("query", "get_system_ui")["kind"] == "control_center")
    # Keep a diagnostically useful frame even if the renderer never
    # publishes actual Glass-switch bounds.
    subprocess.run(["grim", "-o", head, str(output / "wayland-panel-initial.png")],
                   timeout=8, check=True)
    time.sleep(1.0)
    subprocess.run(["grim", "-o", head, str(output / "wayland-panel-settled.png")],
                   timeout=8, check=True)
    before = settled_rect(False, offset)
    off = output / "wayland-dnd-off.png"
    subprocess.run(["grim", "-o", head, str(off)], timeout=8, check=True)
    offset = trace.stat().st_size
    ipc("command", "toggle_dnd")
    wait("authoritative DND state", lambda: ipc("query", "get_dnd")["enabled"])
    after = settled_rect(True, offset)
    on = output / "wayland-dnd-on.png"
    subprocess.run(["grim", "-o", head, str(on)], timeout=8, check=True)
    first = tuple(round(float(v)) for v in before[:4])
    second = tuple(round(float(v)) for v in after[:4])
    assert first == second, (first, second)
    x, y, w, h = first
    assert w == 34 and h == 17, first
    with Image.open(off) as off_png, Image.open(on) as on_png:
        assert off_png.size == on_png.size and x + w < off_png.width and y + h < off_png.height
        rect = (x, y, x + w, y + h)
        off_pixels = list(off_png.convert("RGB").crop(rect).getdata())
        on_pixels = list(on_png.convert("RGB").crop(rect).getdata())
        changed = sum(sum(abs(a - b) for a, b in zip(l, r, strict=True)) >= 30
                      for l, r in zip(off_pixels, on_pixels, strict=True))
    ipc("command", "toggle_dnd")
    assert not ipc("query", "get_dnd")["enabled"]
    report = {"status": "native_vkms_glass_dnd_pixels_verified",
              "scope": "actual_wayland_udev_vkms_wlr_screencopy",
              "interaction": "ipc", "physical_display": False,
              "drm_metadata_access": "seatd_only",
              "output": head, "switch_rect": first, "changed_pixels": changed}
    (output / "result.json").write_text(json.dumps(report, indent=2) + "\n")
    assert changed >= 100, report
    print(json.dumps(report))


if __name__ == "__main__":
    import os
    with (output / "gtk-scene.log").open("wb") as log:
        proc = subprocess.Popen([sys.executable, __file__, "--scene"],
                                env=dict(os.environ, GDK_BACKEND="wayland", GTK_A11Y="none"),
                                stdout=log, stderr=subprocess.STDOUT)
        try:
            exercise()
        finally:
            proc.terminate()
            proc.wait(timeout=5)
