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

    def inspect(image, label, *, compact=False):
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
        bottom_ink = None
        if width >= 110:
            # Look for the superseded text rail's continuous old top edge.
            ghost_ink = max(
                sum(sum(image.getpixel((column, line))) + 35 <
                    min(sum(image.getpixel((column, line - 1))),
                        sum(image.getpixel((column, line + 1))))
                    for column in range(x + 5, x + width - 9))
                # Compact rows put the previous label inside the default
                # band; probe back toward just the rail's own pixel row.
                for line in (range(y - 8, y - 4) if compact else range(y - 11, y - 6)))
            rail_right = min(image.width - 1, x + round(width * 4.0 / 3.0))
            bottom_ink = max(
                sum(sum(image.getpixel((column, line))) + 28 <
                    min(sum(image.getpixel((column, line - 1))),
                        sum(image.getpixel((column, line + 1))))
                    for column in range(x + 4, rail_right - 4))
                for line in range(y + 5, y + 13))
        return {"label_px": [label_right, top, height], "blue_run": best,
                "isolated_ghost_ink_pixels": ghost_ink, "isolated_bottom_ink_pixels": bottom_ink}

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

    ipc("command", "control_center")
    wait("closed before compact configuration", lambda: not ipc("query", "get_system_ui")["active"])
    ipc("command", "set_config", {"key": "appearance.system_ui_font", "value": "DejaVu Sans 10"})
    ipc("command", "set_config", {"key": "appearance.ui_density", "value": 0.8})
    assert ipc("query", "get_config")["system_ui_font"] == "DejaVu Sans 10"
    def phase_frame(name, phase, sample):
        phase_path = output / "scene-phase"
        next_phase = output / "scene-phase-next"
        next_phase.write_text(str(phase))
        next_phase.replace(phase_path)
        path = output / f"motion-{name}-phase-{phase}-sample-{sample}.png"

        def visible():
            subprocess.run(["grim", "-o", head, str(path)], check=True, timeout=8)
            with Image.open(path) as img:
                assert img.size == (1024, 768)
                # VKMS receipts placed the interior of the marker here.
                # The open control center dims the exposed client scene, so
                # use the marker's red/cyan channel ordering, not raw RGB.
                mark = img.convert("RGB").crop((23, 84, 58, 100))
                colors = mark.getcolors(mark.width * mark.height)
                counts = [
                    sum(n for n, (r, g, b) in colors if r >= g + 65 and r >= b + 50),
                    sum(n for n, (r, g, b) in colors if g >= r + 55 and b >= r + 50),
                ]
                return counts if counts[phase] >= 400 and counts[1 - phase] < 20 else None
        wait(f"same-frame phase marker {phase}", visible)
        time.sleep(.18)
        observed = wait(f"settled phase marker {phase}", visible)
        print(name, phase, sample, "phase marker pixels", observed, flush=True)

    motion = {}
    for theme in ("glass", "glass-dark", "paper"):
        if ipc("query", "get_system_ui")["active"]:
            ipc("command", "control_center")
            wait("closed compact panel", lambda: not ipc("query", "get_system_ui")["active"])
        ipc("command", "set_config", {"key": "appearance.ui_theme", "value": theme})
        wait("compact theme " + theme, lambda: ipc("query", "get_ui_theme")["theme"] == theme)
        ipc("command", "control_center")
        wait("live compact panel", lambda: ipc("query", "get_system_ui")["kind"] == "control_center")
        time.sleep(.8)
        name = "compact-" + theme
        themes[name] = inspect(*capture(name), compact=True)
        text = subprocess.check_output(
            ["tesseract", str(output / ("volume-" + name + ".png")), "stdout", "--psm", "6"],
            stderr=subprocess.DEVNULL, text=True, timeout=12).casefold()
        words = re.findall(r"\b[a-z]+\b", text)
        themes[name]["nearby_labels"] = sorted(set(words) & {"volume", "margin", "display", "esc"})
        for phase, sample in ((0, 0), (1, 0), (0, 1), (1, 1)):
            phase_frame(theme, phase, sample)
        motion[theme] = themes[name]["blue_run"]
        if theme == "glass-dark":
            assert ipc("query", "get_config")["animation_enabled"] is True
            assert ipc("query", "get_system_ui")["kind"] == "control_center"
            benchmark_started = ipc("command", "benchmark", {"action": "start", "frames": 120, "warmup": 30})
            assert benchmark_started["frames"] == 120 and benchmark_started["warmup"] == 30
            begun = time.monotonic()
            flips = 0
            next_phase = output / "scene-phase-next"
            phase_path = output / "scene-phase"
            stats = None
            while time.monotonic() - begun < 65:
                flips += 1
                next_phase.write_text(str(flips % 2))
                next_phase.replace(phase_path)
                if flips % 12 == 0:
                    try:
                        stats = ipc("query", "benchmark_report")
                    except AssertionError:
                        pass  # Native benchmark reports only after completion.
                    if stats:
                        break
                time.sleep(.073)
            assert stats and stats["frame_time"]["count"] == 120, (flips, stats)
            assert stats["system"]["resolution"] == "1024x768", stats["system"]
            assert not stats["config"]["hdr_enabled"], stats["config"]
            assert ipc("query", "get_system_ui")["kind"] == "control_center"
            (output / "dark-software-benchmark.json").write_text(json.dumps({
                "timing": "software compositor frame body, not display or GPU fence",
                "flips": flips, "cadence_seconds": .073, "report": stats,
            }, indent=2) + "\n")
    ipc("command", "control_center")
    wait("closed before reduced-motion control", lambda: not ipc("query", "get_system_ui")["active"])
    ipc("command", "set_config", {"key": "animation.enabled", "value": False})
    # set_config updates the active session without necessarily saving it.
    # Require live readback; do not infer reduced motion from still pixels.
    wait("live animation disabled",
         lambda: ipc("query", "get_config")["animation_enabled"] is False)
    ipc("command", "set_config", {"key": "appearance.ui_theme", "value": "glass-dark"})
    wait("reduced-motion dark Glass", lambda: ipc("query", "get_ui_theme")["theme"] == "glass-dark")
    ipc("command", "control_center")
    wait("reduced-motion panel", lambda: ipc("query", "get_system_ui")["kind"] == "control_center")
    time.sleep(.5)
    motion["reduced-glass-dark"] = inspect(*capture("reduced-glass-dark"), compact=True)["blue_run"]
    for phase, sample in ((0, 0), (1, 0), (0, 1), (1, 1)):
        phase_frame("reduced-glass-dark", phase, sample)
    end_state = json.loads(fixture.read_text())
    audio_unchanged = json.loads(audio.read_text()) == original_audio
    report = {
        "scope": "native_wayland_udev_software_vkms",
        "arm": os.environ["JWM_COMPACT_RAIL_ARM"],
        "output": head, "viewport": [1024, 768], "level": 75,
        "interaction": "private IPC; no physical keyboard, display, audio or backlight",
        "drm_metadata_access": "seatd_only_fixed_geometry",
        "fixture_state_unchanged": end_state == state and audio_unchanged,
        "themes": themes,
        "motion_volume_blue": motion,
    }
    light, dark, paper = (themes[t] for t in ("glass", "glass-dark", "paper"))
    ok = (end_state == state and audio_unchanged and light["blue_run"][2] >= 110
          and dark["blue_run"][2] >= 70 and paper["blue_run"][2] <= 40)
    compact = themes["compact-glass"]
    dark_compact = themes["compact-glass-dark"]
    compact_paper = themes["compact-paper"]
    compact_geometry = all(t["blue_run"][2] >= 110
                           for t in (compact, dark_compact))
    compact_paper_ok = compact_paper["blue_run"][2] <= 40
    neighbor_ok = all(len(t["nearby_labels"]) >= 3 for t in (compact, dark_compact, compact_paper))
    ok = ok and compact_geometry and compact_paper_ok and neighbor_ok
    report["status"] = "native_vkms_compact_rail_comparison_verified" if ok else "pixel_invariant_failed"
    (output / "volume.json").write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps(report), flush=True)
    assert ok, report


if __name__ == "__main__":
    phase_path = output / "scene-phase"
    phase_path.write_text("0")
    os.environ["JWM_DIAGNOSTIC_PHASE"] = str(phase_path)
    with (output / "gtk-scene.log").open("wb") as log:
        proc = subprocess.Popen([sys.executable, __file__, "--scene"],
                                env=dict(os.environ, GDK_BACKEND="wayland", GTK_A11Y="none"),
                                stdout=log, stderr=subprocess.STDOUT)
        try:
            exercise()
        finally:
            proc.terminate()
            proc.wait(timeout=5)
