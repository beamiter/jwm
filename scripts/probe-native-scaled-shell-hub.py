#!/usr/bin/env python3
"""Read actual wlr-screencopy on the private VKMS JWM output after normal IPC."""
import csv
import io
import json
import os
from pathlib import Path
import re
import socket
import subprocess
import sys
import struct
import time
from PIL import Image

PHASE_MARKS = ((249, 12, 112), (7, 229, 210))

def scene():
    import gi
    gi.require_version("Gtk", "4.0")
    from gi.repository import GLib, Gtk

    app = Gtk.Application(application_id="org.jwm.PrivateGlassScene")

    phase_path = Path(os.environ["JWM_DIAGNOSTIC_PHASE"])
    phase = 0

    def activate(app):
        nonlocal phase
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

            for column in range(-1, width // 44 + 2):
                dark = column % 2 != 0
                ctx.set_source_rgba(.03 if dark else .96, .02 if dark else .96,
                                    .05 if dark else .91, .72)
                ctx.rectangle(column * 44 - phase * 22, height * .24, 26, height * .63)
                ctx.fill()
            ctx.set_source_rgb(*(value / 255 for value in PHASE_MARKS[phase]))
            ctx.rectangle(12, 20, 46, 29)
            ctx.fill()

        def poll_phase():
            nonlocal phase
            requested = int(phase_path.read_text())
            assert requested in (0, 1)
            if requested != phase:
                phase = requested
                area.queue_draw()
            return GLib.SOURCE_CONTINUE

        GLib.timeout_add(25, poll_phase)
        area.set_draw_func(paint)
        if os.environ.get("JWM_POINTER_FIXTURE_SOCKET"):
            cursor = Gtk.EventControllerMotion.new()
            pointer = Path(os.environ["JWM_DIAGNOSTIC_PHASE"]).with_name("pointer-position.json")
            def motion(_controller, x, y):
                tmp = pointer.with_suffix(".tmp")
                tmp.write_text(json.dumps([x, y, area.get_width(), area.get_height(), time.monotonic()]))
                tmp.replace(pointer)
            cursor.connect("enter", motion)
            cursor.connect("motion", motion)
            area.add_controller(cursor)
            window.fullscreen()
        window.set_child(area)
        window.present()

    app.connect("activate", activate)
    return app.run([sys.argv[0]])


if sys.argv[1:] == ["--scene"]:
    raise SystemExit(scene())

sock, output, info = map(Path, sys.argv[1:])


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

    def capture(label, scale):
        path = output / f"hub-{label}.png"
        subprocess.run(["grim", "-s", str(scale), "-o", head, str(path)], timeout=8, check=True)
        with Image.open(path) as image:
            assert image.size == (1024, 768), image.size
        return path

    def bounds_for(path, word):
        tsv = subprocess.check_output(
            ["tesseract", str(path), "stdout", "--psm", "11", "tsv"],
            stderr=subprocess.DEVNULL, text=True, timeout=10,
        )
        tokens = [t for t in csv.DictReader(io.StringIO(tsv), delimiter="\t")
                  if t["text"].casefold().strip("[]:") == word.casefold()]
        if not tokens:
            return None
        item = min(tokens, key=lambda r: int(r["top"]))
        return {key: int(item[key]) for key in ("left", "top", "width", "height")}

    def pointer_request(request):
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as client:
            client.settimeout(3)
            client.connect(os.environ["JWM_POINTER_FIXTURE_SOCKET"])
            client.sendall((request + "\n").encode("ascii"))
            assert client.recv(16) == b"ok\n", request

    def position_pointer(target_x, target_y, scale):
        point_file = output / "pointer-position.json"
        initial = time.monotonic()
        def fullscreen_geometry():
            windows = [w for w in ipc("query", "get_windows") if w["name"] == "Private VKMS Glass Fixture"]
            if len(windows) != 1:
                return None
            window = windows[0]
            actual = [window[k] for k in ("x", "y", "w", "h")]
            return actual if window["is_fullscreen"] and actual == [0, 0, 1024, 768] else None

        output_rect = wait("owned GTK fullscreen geometry", fullscreen_geometry)
        (output / "pointer-fullscreen-geometry.json").write_text(json.dumps(output_rect) + "\n")

        def current():
            if point_file.is_file():
                x, y, width, height, stamp = json.loads(point_file.read_text())
                # Advertised output logical dimensions and the client
                # configure dimensions are separate. The first native run
                # recorded a 1024×768 fullscreen GTK area on the 2× head.
                # Normalize to physical pixels using the verified client
                # bounds, not the independently checked output scale.
                valid = ((1024, 768), (1024 // scale, 768 // scale))
                if (stamp > initial and (width, height) in valid
                        and 0 <= x < width and 0 <= y < height):
                    return x * 1024 / width, y * 768 / height
            return None
        # The full-output GTK fixture records input independently of JWM.
        # No button or wheel is sent until the position is measured.
        for _ in range(3):
            if current() is not None:
                break
            pointer_request("move 110 100")
            time.sleep(.25)
        current_position = wait("native pointer feedback from fullscreen GTK client", current)
        for _ in range(42):
            ex, ey = target_x - current_position[0], target_y - current_position[1]
            if max(abs(ex), abs(ey)) <= 6:
                return current_position
            def step(error):
                if abs(error) <= 3:
                    return 0
                return max(-60, min(60, round(error * .45)))
            pointer_request(f"move {step(ex)} {step(ey)}")
            time.sleep(.12)
            current_position = current() or current_position
        raise RuntimeError(f"pointer did not reach measured target {(target_x, target_y)}: {current_position}")

    def painted_thumb(path):
        # Narrow 2× scrollbar column from the validated 1024×768 fixture.
        # The thumb is visibly brighter than the surrounding groove.
        with Image.open(path) as png:
            rgb = png.convert("RGB")
            rows = [y for y in range(128, 510)
                    if all(rgb.getpixel((x, y))[0] >= 125 for x in (931, 932))]
        assert 60 <= len(rows) <= 200 and rows == list(range(rows[0], rows[-1] + 1)), rows
        return rows[0], rows[-1]

    def verify_actions(baseline, scale):
        target = baseline["notifications"]
        # Aim at the same clickable row, away from its text so the cursor
        # cannot break OCR segmentation of the word.
        aim = (520, target["top"] + target["height"] // 2)
        position = position_pointer(*aim, scale)
        ipc("command", "control_center")
        wait("active Shell Hub for actual wheel", lambda: ipc("query", "get_system_ui")["kind"] == "control_center")
        time.sleep(.5)
        start_thumb = painted_thumb(capture("wheel-before", scale))
        assert 128 <= start_thumb[0] <= 145, start_thumb
        for _ in range(7):
            pointer_request("wheel -1")
            time.sleep(.12)
        time.sleep(.4)
        assert ipc("query", "get_system_ui")["kind"] == "control_center"
        scrolled = capture("wheel-after", scale)
        moved_thumb = painted_thumb(scrolled)
        assert moved_thumb[0] >= start_thumb[0] + 8, (start_thumb, moved_thumb)
        for _ in range(7):
            pointer_request("wheel 1")
            time.sleep(.12)
        time.sleep(.4)
        restored = capture("wheel-restored", scale)
        button = bounds_for(restored, "Notifications")
        restored_thumb = painted_thumb(restored)
        assert all(abs(a - b) <= 2 for a, b in zip(restored_thumb, start_thumb)), (start_thumb, restored_thumb)
        assert button and all(abs(button[key] - target[key]) <= 4 for key in ("left", "top")), (button, target)
        (output / "pointer-wheel-evidence.json").write_text(json.dumps({
            "pointer_target": aim, "gtk_position": position,
            "thumb_before": start_thumb, "thumb_scrolled": moved_thumb, "thumb_restored": restored_thumb
        }, indent=2) + "\n")
        pointer_request("click")
        def actual_notification_panel():
            state = ipc("query", "get_system_ui")
            return state if state["active"] and state["kind"] == "notification_center" else None
        panel = wait("notification center opened by native click", actual_notification_panel)
        after_click = capture("after-notification-click", scale)
        assert bounds_for(after_click, "Notifications"), "notification panel did not paint"
        evidence = {"target": aim, "observed": position, "wheel_down": 7, "wheel_up": 7, "notification_center": panel}
        (output / "pointer-click-evidence.json").write_text(json.dumps(evidence, indent=2) + "\n")

        # The command dismisses an active system panel; it does not promise
        # to replace it with a Hub. Observe the actual state before cleanup.
        ipc("command", "control_center")
        def left_notifications():
            state = ipc("query", "get_system_ui")
            return state if state["kind"] != "notification_center" else None
        after_command = wait("notification panel dismissed or replaced", left_notifications)
        (output / "after-close-command.json").write_text(json.dumps(after_command) + "\n")
        if after_command["active"]:
            assert after_command["kind"] == "control_center", after_command
            ipc("command", "control_center")
        wait("system UI inactive before scale restore", lambda: not ipc("query", "get_system_ui")["active"])
        return evidence

    def measure(label, scale):
        listing = subprocess.check_output(["wlr-randr"], text=True, timeout=8)
        assert len(re.findall(r"^Virtual-\d+", listing, re.M)) == 1, listing
        assert re.search(r"(?m)^\s*Scale:\s*" + re.escape(f"{scale:.1f}") + r"0*\s*$", listing), listing
        (output / f"scale-{label}-wlr-randr.txt").write_text(listing)
        info = subprocess.check_output(["wayland-info"], text=True, timeout=8)
        dims = re.findall(r"logical_width: (\d+), logical_height: (\d+)", info)
        assert dims and all(tuple(map(int, v)) == (1024 // scale, 768 // scale) for v in dims), dims
        (output / f"scale-{label}-wayland-info.txt").write_text(info)
        ipc("command", "control_center")
        wait("active Shell Hub", lambda: ipc("query", "get_system_ui")["kind"] == "control_center")
        time.sleep(.7)
        png = capture(label, scale)
        title = bounds_for(png, "JWM")
        body = bounds_for(png, "Notifications")
        assert title and body, (label, title, body)
        assert title["top"] < body["top"], (label, title, body)
        for bbox in (title, body):
            assert 0 <= bbox["left"] < bbox["left"] + bbox["width"] <= 1024
            assert 0 <= bbox["top"] < bbox["top"] + bbox["height"] <= 768
        footer = {}
        if scale == 2:
            for key in ("Enter", "select", "Esc", "close"):
                footer[key] = bounds_for(png, key)
                assert footer[key], (label, key, footer)
            centers = [box["top"] + box["height"] / 2 for box in footer.values()]
            assert max(centers) - min(centers) <= 12, footer
            assert min(centers) > body["top"] + body["height"], (footer, body)
            xs = [box["left"] for box in footer.values()]
            assert xs == sorted(set(xs)) and max(xs) < 1024, footer
        ipc("command", "control_center")
        wait("closed Shell Hub", lambda: not ipc("query", "get_system_ui")["active"])
        return {"title": title, "notifications": body, "output_scale": scale, "footer": footer}

    scaler = str(Path(__file__).resolve().with_name(".probe-vkms-output-scale"))
    def apply_scale(value):
        command = subprocess.run([scaler, head, str(value)], capture_output=True, text=True, timeout=12)
        (output / f"scale-{value}-request.log").write_text(command.stdout + command.stderr)
        command.check_returncode()

    report = {"status": "failed", "scope": "native private Wayland, software framebuffer and one self-created evdev mouse; no physical hardware",
              "output": head, "observations": {}}
    assert not ipc("query", "get_system_ui")["active"]
    ipc("command", "set_config", {"key": "animation.enabled", "value": False})
    ipc("command", "set_config", {"key": "appearance.ui_theme", "value": "glass-dark"})
    wait("dark theme", lambda: ipc("query", "get_ui_theme")["theme"] == "glass-dark")
    try:
        report["observations"]["baseline"] = measure("baseline", 1)
        apply_scale(2)
        report["observations"]["hidpi"] = measure("hidpi", 2)
        report["actions"] = verify_actions(report["observations"]["hidpi"], 2)
        apply_scale(1)
        report["observations"]["restored"] = measure("restored", 1)
        a, b, c = (report["observations"][x] for x in ("baseline", "hidpi", "restored"))
        for key in ("title", "notifications"):
            # Fonts are rerasterized at 2x; compare native regions rather
            # than stretching a 1x reference image.
            assert 1.65 <= b[key]["height"] / a[key]["height"] <= 2.3, (key, a, b)
            assert 1.65 <= b[key]["width"] / a[key]["width"] <= 2.3, (key, a, b)
            assert all(abs(a[key][f] - c[key][f]) <= 2 for f in a[key]), (key, a, c)
        report["status"] = "verified"
    finally:
        listing = subprocess.check_output(["wlr-randr"], text=True, timeout=8)
        if not re.search(r"(?m)^\s*Scale:\s*1\.0+\s*$", listing):
            apply_scale(1)
        (output / "shell-hub-scale.json").write_text(json.dumps(report, indent=2) + "\n")
        print(json.dumps(report), flush=True)

phase = output / "scene-phase"
phase.write_text("0\n")
env = dict(os.environ, JWM_DIAGNOSTIC_PHASE=str(phase), GDK_BACKEND="wayland")
with (output / "client.log").open("w") as client_log:
    client = subprocess.Popen([sys.executable, __file__, "--scene"], env=env,
                              stdout=client_log, stderr=client_log)
    try:
        exercise()
    finally:
        client.terminate()
        try:
            client.wait(timeout=5)
        except subprocess.TimeoutExpired:
            client.kill()
            client.wait(timeout=5)
