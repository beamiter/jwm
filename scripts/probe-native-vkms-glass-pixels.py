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
        if theme == "glass-dark":
            # Keep entry state, scene, theme, frame dimensions and software
            # renderer fixed. Do not mistake capture noise for legacy ink.
            x, y, width = themes[name]["blue_run"]
            assert width >= 110
            right = x + round(width * 4.0 / 3.0)
            offsets = [(u, v) for v in range(y + 5, y + 13) for u in range(x + 4, right - 4)]
            hits, snapshots = [], []
            for n in range(6):
                time.sleep(.16)
                shot = output / f"compact-dark-repeat-{n}.png"
                subprocess.run(["grim", "-o", head, str(shot)], check=True, timeout=8)
                with Image.open(shot) as latest:
                    assert latest.size == (1024, 768)
                    bitmap = latest.convert("RGB")
                hits.append({(u, v) for u, v in offsets
                             if sum(bitmap.getpixel((u, v))) + 28 <
                             min(sum(bitmap.getpixel((u, v - 1))), sum(bitmap.getpixel((u, v + 1))))})
                snapshots.append([bitmap.getpixel(point) for point in offsets])
            stable = set.intersection(*hits)
            any_hit = set.union(*hits)
            pixels = len(offsets)
            drift = [sum(sum(abs(a - b) for a, b in zip(old, new)) > 15
                         for old, new in zip(snapshots[0], shot, strict=True))
                     for shot in snapshots[1:]]
            themes[name]["repeat_noise"] = {
                "samples": len(hits), "roi_pixels": pixels, "dark_ink_counts": list(map(len, hits)),
                "persistent_dark_ink": sorted(stable), "ever_dark_ink": len(any_hit),
                "pixel_drift_vs_first": drift,
            }
    thumb_discriminator = None
    if os.environ["JWM_COMPACT_RAIL_ARM"] == "candidate":
        ipc("command", "control_center")
        wait("closed before dark thumb test", lambda: not ipc("query", "get_system_ui")["active"])
        ipc("command", "set_config", {"key": "appearance.ui_theme", "value": "glass-dark"})
        wait("dark thumb theme", lambda: ipc("query", "get_ui_theme")["theme"] == "glass-dark")
        # The private fixture itself refuses all device destinations except
        # its own JSON bound in the isolated mount namespace. Never invoke a
        # real mixer; use the explicitly pinned fake executable.
        mock_root = Path(os.environ["JWM_VOLUME_FIXTURE_ROOT"]).resolve(strict=True)
        assert mock_root.name == "volume-fixture" and mock_root.parent.name.startswith("jwm-appearance-")
        assert audio.resolve() == mock_root / "state.json"
        original_audio_text = audio.read_text()
        subprocess.run([str(mock_root / "wpctl"), "set-volume", "@DEFAULT_AUDIO_SINK@", "60%"],
                       check=True, timeout=4)
        shifted = json.loads(audio.read_text())
        assert shifted["level"] == 60 and shifted["writes"] == [["volume", 60]]
        try:
            ipc("command", "control_center")
            wait("panel after isolated mock volume change",
                 lambda: ipc("query", "get_system_ui")["kind"] == "control_center")
            dark = themes["compact-glass-dark"]
            label_right, label_top, label_height = dark["label_px"]
            label_geometry = {"left": label_right, "width": 0, "top": label_top, "height": label_height}
            label_crop = (label_right - 65, label_top - 3, label_right, label_top + label_height + 3)
            with Image.open(output / "volume-compact-glass-dark.png") as settled:
                reference_label = list(settled.convert("RGB").crop(label_crop).getdata())
            def shifted_rail():
                path = output / "volume-compact-dark-level-60.png"
                subprocess.run(["grim", "-o", head, str(path)], timeout=8, check=True)
                with Image.open(path) as acquisition:
                    assert acquisition.size == (1024, 768)
                    image = acquisition.convert("RGB")
                # The previously OCR-confirmed Volume label is stable across
                # this write. Compare that same label region against settled
                # pixels instead of requiring fresh full-screen OCR while
                # the panel is still animating into view.
                observed_label = list(image.crop(label_crop).getdata())
                drift = sum(sum(abs(x-y) for x, y in zip(a, b, strict=True)) > 15
                            for a, b in zip(reference_label, observed_label, strict=True))
                extent = inspect(image, label_geometry)["blue_run"]
                base_extent = dark["blue_run"]
                if drift > 30 or extent[0] != base_extent[0] or not 20 <= base_extent[2] - extent[2] <= 42:
                    return None
                return image, extent
            shifted_image, shifted_blue = wait("mock volume 60 drawn at a different thumb position", shifted_rail)
            bx, by, bw = themes["compact-glass-dark"]["blue_run"]
            sx, sy, sw = shifted_blue
            original = themes["compact-glass-dark"]["repeat_noise"]["persistent_dark_ink"]
            def strong_dark(x, y):
                return sum(shifted_image.getpixel((x,y))) + 28 < min(
                    sum(shifted_image.getpixel((x,y-1))), sum(shifted_image.getpixel((x,y+1))))
            still_fixed = [point for point in original if strong_dark(*point)]
            moved = [(x,y) for x in range(sx + sw - 12, sx + sw + 15)
                     for y in range(sy + 5, sy + 13) if strong_dark(x,y)]
            thumb_discriminator = {
                "level_75_blue": [bx,by,bw], "level_60_blue": shifted_blue,
                "level_75_persistent_dark": original, "still_at_old_coordinates": still_fixed,
                "dark_near_level_60_thumb": moved,
                "fixture_write": shifted["writes"],
            }
        finally:
            pending = audio.with_name("state-restore.json")
            pending.write_text(original_audio_text)
            pending.replace(audio)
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
        "thumb_discriminator": thumb_discriminator,
    }
    light, dark, paper = (themes[t] for t in ("glass", "glass-dark", "paper"))
    ok = (end_state == state and audio_unchanged and light["blue_run"][2] >= 110
          and light["isolated_ghost_ink_pixels"] is not None
          and light["isolated_ghost_ink_pixels"] <= 12
          and dark["blue_run"][2] >= 70 and paper["blue_run"][2] <= 40)
    compact = themes["compact-glass"]
    dark_compact = themes["compact-glass-dark"]
    compact_paper = themes["compact-paper"]
    compact_geometry = all(t["blue_run"][2] >= 110 and t["isolated_ghost_ink_pixels"] <= 12
                           for t in (compact, dark_compact))
    compact_paper_ok = compact_paper["blue_run"][2] <= 40
    neighbor_ok = all(len(t["nearby_labels"]) >= 3 for t in (compact, dark_compact, compact_paper))
    if report["arm"] == "baseline":
        compact_ink_ok = compact["isolated_bottom_ink_pixels"] >= 40
    else:
        compact_ink_ok = all(t["isolated_bottom_ink_pixels"] <= 12 for t in (compact, dark_compact))
    ok = ok and compact_geometry and compact_paper_ok and neighbor_ok and compact_ink_ok
    report["status"] = "native_vkms_compact_rail_comparison_verified" if ok else "pixel_invariant_failed"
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
