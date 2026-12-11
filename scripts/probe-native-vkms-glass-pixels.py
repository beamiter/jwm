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

sock, output, info, trace = map(Path, sys.argv[1:])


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
    # Sound & Display is on the first page in this private profile.
    ipc("command", "set_config", {"key": "behavior.clipboard_history", "value": False})
    fixture = Path(os.environ["JWM_BRIGHTNESS_FIXTURE_ROOT"]) / "state.json"
    audio = Path(os.environ["JWM_VOLUME_FIXTURE_ROOT"]) / "state.json"
    original_audio = json.loads(audio.read_text())
    assert original_audio == {"level": 75, "muted": False, "writes": []}, original_audio
    state = json.loads(fixture.read_text())
    assert state == {"raw": 12, "writes": []}, state

    def capture(theme):
        path = output / ("volume-" + theme + ".png")
        subprocess.run(["grim", "-o", head, str(path)], timeout=8, check=True)
        with Image.open(path) as png:
            assert png.size == (1024, 768), png.size
            image = png.convert("RGB")
        label = None
        for segmentation in ("11", "6"):
            tokens = subprocess.check_output(
                ["tesseract", str(path), "stdout", "--psm", segmentation, "tsv"],
                stderr=subprocess.DEVNULL, text=True, timeout=12)
            label = next((r for r in csv.DictReader(io.StringIO(tokens), delimiter="\t")
                          if r["text"].casefold() == "volume"), None)
            if label is not None:
                break
        if not label:
            raise AssertionError("Readable Volume label missing in " + theme)
        return image, label

    def inspect(image, label):
        label_right = int(label["left"]) + int(label["width"])
        top, height = int(label["top"]), int(label["height"])
        best = [0, 0, 0]
        rows = range(max(0, top - 5), min(image.height, top + height + 5))
        columns = range(label_right + 4, min(image.width, label_right + 278))
        for y in rows:
            start = None
            for x in (*columns, columns.stop):
                is_end = x == columns.stop
                r, g, b = image.getpixel((x, y)) if not is_end else (0, 0, 0)
                blue = b - r >= 60 and g - r >= 20 and b - g >= 30
                if blue and start is None:
                    start = x
                elif not blue and start is not None:
                    if x - start > best[2]:
                        best = [start, y, x - start]
                    start = None
        x, y, width = best
        ghost_ink = None
        if width >= 110:
            # Look for the superseded text rail's continuous old top edge.
            ghost_ink = max(
                sum(sum(image.getpixel((column, line))) + 35 <
                    min(sum(image.getpixel((column, line - 1))),
                        sum(image.getpixel((column, line + 1))))
                    for column in range(x + 5, x + width - 9))
                for line in range(y - 11, y - 6))
        return {"label_px": [label_right, top, height], "blue_run": best,
                "isolated_ghost_ink_pixels": ghost_ink}

    themes = {}
    for theme in ("glass", "glass-dark", "paper"):
        if ipc("query", "get_system_ui")["active"]:
            ipc("command", "control_center")
            wait("closed before theme switch", lambda: not ipc("query", "get_system_ui")["active"])
        ipc("command", "set_config", {"key": "appearance.ui_theme", "value": theme})
        wait("verified persisted theme: " + theme, lambda: ipc("query", "get_ui_theme")["theme"] == theme)
        ipc("command", "control_center")
        wait("live panel for " + theme,
             lambda: ipc("query", "get_system_ui")["kind"] == "control_center")
        time.sleep(1.0)
        themes[theme] = inspect(*capture(theme))

    # Preserve the original default-layout rail proofs above. Configure
    # a separate dense layout so both lower device rows fit the VKMS page.
    audio_glyphs = {}
    if ipc("query", "get_system_ui")["active"]:
        ipc("command", "control_center")
        wait("closed before compact layout", lambda: not ipc("query", "get_system_ui")["active"])
    ipc("command", "set_config", {"key": "appearance.system_ui_font", "value": "DejaVu Sans 10"})
    ipc("command", "set_config", {"key": "appearance.ui_density", "value": 0.8})
    config = ipc("query", "get_config")
    assert config["system_ui_font"] == "DejaVu Sans 10"
    expected_glyphs = {"Volume": "+", "Output": ">", "Input": "M"}
    for theme in ("glass", "glass-dark", "paper"):
        if ipc("query", "get_system_ui")["active"]:
            ipc("command", "control_center")
            wait("closed previous audio panel", lambda: not ipc("query", "get_system_ui")["active"])
        trace_offset = trace.stat().st_size
        ipc("command", "set_config", {"key": "appearance.ui_theme", "value": theme})
        wait("compact font theme " + theme, lambda: ipc("query", "get_ui_theme")["theme"] == theme)
        ipc("command", "control_center")
        wait("compact panel " + theme, lambda: ipc("query", "get_system_ui")["kind"] == "control_center")
        time.sleep(.8)
        path = output / ("audio-device-rows-" + theme + ".png")
        subprocess.run(["grim", "-o", head, str(path)], timeout=8, check=True)
        with Image.open(path) as png:
            assert png.size == (1024, 768)
        ocr_labels = set()
        for segmentation in ("11", "6"):
            words = subprocess.check_output(["tesseract", str(path), "stdout", "--psm", segmentation],
                                            stderr=subprocess.DEVNULL, text=True, timeout=15)
            ocr_labels.update(word.casefold() for word in re.findall(r"\b[A-Za-z]+\b", words))
        with trace.open("rb") as current:
            current.seek(trace_offset)
            raw = current.read().decode(errors="replace")
        observed = dict(re.findall(r'isolated_audio_ink kind=(Volume|Output|Input) glyph="([^"]+)"', raw))
        audio_glyphs[theme] = {"paint_values": observed,
                              "visible_audio_labels": sorted(ocr_labels & {"volume", "output", "input"})}
    end_state = json.loads(fixture.read_text())
    audio_unchanged = json.loads(audio.read_text()) == original_audio
    report = {
        "scope": "native_wayland_udev_software_vkms",
        "output": head, "viewport": [1024, 768], "level": 75,
        "interaction": "private IPC; no physical keyboard, display, audio or backlight",
        "drm_metadata_access": "seatd_only_fixed_geometry",
        "fixture_state_unchanged": end_state == state and audio_unchanged,
        "themes": themes,
        "compact_companion_audio_glyphs": audio_glyphs,
    }
    light, dark, paper = (themes[t] for t in ("glass", "glass-dark", "paper"))
    ok = (end_state == state and audio_unchanged and light["blue_run"][2] >= 110
          and light["isolated_ghost_ink_pixels"] is not None
          and light["isolated_ghost_ink_pixels"] <= 12
          and dark["blue_run"][2] >= 70 and paper["blue_run"][2] <= 40)
    ok = ok and all(row["paint_values"] == expected_glyphs and
                    row["visible_audio_labels"] == ["input", "output", "volume"]
                    for row in audio_glyphs.values())
    report["status"] = "native_vkms_volume_and_audio_glyphs_verified" if ok else "pixel_invariant_failed"
    (output / "volume.json").write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps(report), flush=True)
    assert ok, report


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
