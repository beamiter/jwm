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
            assert all(abs(actual - pixels) <= 2 for actual, pixels in zip(image.size, (1024, 768))), image.size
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

    def measure(label, scale):
        listing = subprocess.check_output(["wlr-randr"], text=True, timeout=8)
        assert len(re.findall(r"^Virtual-\d+", listing, re.M)) == 1, listing
        observed = re.findall(r"(?m)^\s*Scale:\s*([0-9.]+)\s*$", listing)
        assert len(observed) == 1 and float(observed[0]) == scale, listing
        (output / f"scale-{label}-wlr-randr.txt").write_text(listing)
        info = subprocess.check_output(["wayland-info"], text=True, timeout=8)
        dims = re.findall(r"logical_width: (\d+), logical_height: (\d+)", info)
        assert dims and all(abs(int(x) * scale - 1024) <= scale and
                            abs(int(y) * scale - 768) <= scale for x, y in dims), dims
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
        if scale > 1:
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
        with Image.open(png) as image:
            size = image.size
        return {"title": title, "notifications": body, "output_scale": scale, "footer": footer,
                "physical_capture": size, "advertised_logical": [tuple(map(int, v)) for v in dims]}

    scaler = str(Path(__file__).resolve().with_name(".probe-vkms-output-scale"))
    def apply_scale(value):
        command = subprocess.run([scaler, head, str(value)], capture_output=True, text=True, timeout=12)
        (output / f"scale-{value}-request.log").write_text(command.stdout + command.stderr)
        command.check_returncode()

    report = {"status": "failed", "scope": "native Wayland virtual output, physical raster pixels; no physical input",
              "output": head, "observations": {}}
    assert not ipc("query", "get_system_ui")["active"]
    ipc("command", "set_config", {"key": "animation.enabled", "value": False})
    ipc("command", "set_config", {"key": "appearance.ui_theme", "value": "glass-dark"})
    wait("dark theme", lambda: ipc("query", "get_ui_theme")["theme"] == "glass-dark")
    try:
        report["observations"]["baseline"] = measure("baseline", 1)
        a = report["observations"]["baseline"]
        for scale in (1.25, 1.5):
            label = f"fractional-{scale}"
            apply_scale(scale)
            b = report["observations"][label] = measure(label, scale)
            for key in ("title", "notifications"):
                for dim in ("height", "width"):
                    ratio = b[key][dim] / a[key][dim]
                    assert abs(ratio - scale) <= .18 and ratio > 1.06, (key, dim, a, b)
        # Compare alternate surfaces without changing geometry or input.
        def sample(label):
            with Image.open(output / f"hub-{label}.png") as image:
                pixels = list(image.convert("RGB").crop((475, 60, 550, 83)).getdata())
            channels = [round(sum(rgb[i] for rgb in pixels) / len(pixels), 3) for i in range(3)]
            return {"rgb": channels, "luma": round(sum(c * w for c, w in zip(channels, (.2126, .7152, .0722))), 3)}

        surfaces = {"glass-dark": sample("fractional-1.5")}
        for theme in ("glass", "paper", "glass-dark"):
            ipc("command", "set_config", {"key": "appearance.ui_theme", "value": theme})
            wait("requested surface theme", lambda: ipc("query", "get_ui_theme")["theme"] == theme)
            label = f"surface-{theme}"
            evidence = report["observations"][label] = measure(label, 1.5)
            assert evidence["title"] and evidence["notifications"] and evidence["footer"]["Esc"]
            surfaces[theme + "-rechecked" if theme == "glass-dark" else theme] = sample(label)
        for theme in ("glass", "paper"):
            assert surfaces[theme]["luma"] >= surfaces["glass-dark"]["luma"] + 25, surfaces
        assert all(abs(a - b) <= 2 for a, b in zip(surfaces["glass-dark"]["rgb"], surfaces["glass-dark-rechecked"]["rgb"])), surfaces
        report["surfaces_1_5"] = surfaces
        default_font = ipc("query", "get_config")["system_ui_font"]
        report["font_testing"] = {"default": default_font, "theme": "glass-dark", "scale": 1.5}
        try:
            for font in ("Sans 16", "Sans 20", "Sans 24", "Sans 32"):
                ipc("command", "set_config", {"key": "appearance.system_ui_font", "value": font})
                wait("requested screen font", lambda: ipc("query", "get_config")["system_ui_font"] == font)
                label = "font-" + font.rsplit(" ", 1)[1]
                report["observations"][label] = measure(label, 1.5)
            before = report["observations"]["fractional-1.5"]["notifications"]
            medium = report["observations"]["font-16"]["notifications"]
            cap = report["observations"]["font-20"]["notifications"]
            assert before["height"] + 3 <= medium["height"] and medium["height"] + 3 <= cap["height"], (before, medium, cap)
            # ui_font_pixel_size uses point multiplier 1.6 with 32px cap.
            # Settings 20, 24 and 32pt must therefore render identical
            # geometry here, while independently remaining readable.
            for label in ("font-24", "font-32"):
                observed = report["observations"][label]
                at_cap = report["observations"]["font-20"]
                assert all(observed[key] == at_cap[key]
                           for key in ("title", "notifications", "footer")), (label, observed, at_cap)
        finally:
            ipc("command", "set_config", {"key": "appearance.system_ui_font", "value": default_font})
            wait("restored font", lambda: ipc("query", "get_config")["system_ui_font"] == default_font)
        apply_scale(1)
        c = report["observations"]["restored"] = measure("restored", 1)
        for key in ("title", "notifications"):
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
