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

    def peer():
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as client:
            client.connect(str(sock))
            return struct.unpack("3i", client.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))[0]

    pid = peer()
    dirs = [Path(root) / f"jwm-logs-{os.geteuid()}" for root in ("/tmp", "/var/tmp")]
    def trace_log():
        hits = [x for where in dirs for x in where.glob(f"jwm_jwm_bar_global_*_p{pid}*.log")
                if x.is_file() and not x.is_symlink() and re.search(rf"_p{pid}(?:[_.]|$)", x.name)]
        return max(hits, key=lambda x:x.stat().st_mtime_ns) if hits else None

    log = wait("process-owned JWM trace", trace_log)
    pattern = re.compile(r"dnd_switch on=(true|false) x=([0-9.]+) y=([0-9.]+) w=([0-9.]+) h=([0-9.]+) progress=([0-9.]+)")
    def frames(start):
        with log.open("rb") as f:
            f.seek(start)
            return [(s == "true", *(float(x) for x in xywhp)) for s, *xywhp in pattern.findall(f.read().decode(errors="replace"))]
    def capture(theme, suffix):
        png = output / f"dnd-{theme}-{suffix}.png"
        subprocess.run(["grim", "-o", head, str(png)], timeout=8, check=True)
        with Image.open(png) as image:
            assert image.size == (1024, 768), image.size
            return image.convert("RGB")
    def visual_rail_span(image, geom):
        # Inspect the captured pixels; an older trace can retain pre-settle
        # panel x even though its cached surface has since finished moving.
        _, x, y, width, height, _ = geom
        left, right = round(x), round(x + width)
        mid = round(y + height * .5)
        outskirts = (left-6, left-5, left-4, right+3, right+4, right+5)
        background = sum(sum(image.getpixel((u, mid))) for u in outskirts) / len(outskirts)
        rail = [u for u in range(left-3, right+3)
                if sum(image.getpixel((u, mid))) - background >= 68]
        assert len(rail) >= 18, (geom, background, rail)
        assert 30 <= rail[-1] - rail[0] + 1 <= 36, (geom, rail)
        return rail[0], rail[-1]

    def label_gap(image, geom, name):
        _, x, y, _, h, _ = geom
        left = max(0, round(x) - 400)
        crop = image.crop((left, int(y)-3, round(x)-4, int(y+h)+3))
        image_path = output / f"{name}-label-ocr.png"
        crop.resize((crop.width*3, crop.height*3)).save(image_path)
        tsv = subprocess.check_output(["tesseract", str(image_path), "stdout", "--psm", "7", "tsv"],
                                      stderr=subprocess.DEVNULL, text=True, timeout=8)
        words = [r for r in csv.DictReader(io.StringIO(tsv), delimiter="\t") if r["text"]]
        line = " ".join(r["text"] for r in words)
        assert re.search(r"\bDo\s+Not\s+Disturb\b", line, re.I), (name, line)
        right = left + max(int(r["left"]) + int(r["width"]) for r in words) / 3
        gap = x - right
        assert 6 <= gap <= 32, (name, gap, line)
        return gap

    def diff(a, b, box):
        return sum(max(abs(x-y) for x,y in zip(p,q)) >= 30
                   for p,q in zip(a.crop(box).getdata(), b.crop(box).getdata()))
    def state():
        return ipc("query", "get_dnd")["enabled"]
    def set_flag(key, value):
        ipc("command", "set_config", {"key": key, "value": value})

    assert not state()
    set_flag("behavior.clipboard_history", False)
    report = {"status": "failed", "physical_display": False, "input": "IPC",
              "output": head, "themes": {}}
    def verify(theme, motion):
        label = theme if motion else theme + "-reduced"
        start = log.stat().st_size
        set_flag("appearance.ui_theme", theme)
        set_flag("animation.enabled", motion)
        wait("requested theme", lambda: ipc("query", "get_ui_theme")["theme"] == theme)
        wait("requested motion", lambda: ipc("query", "get_config")["animation_enabled"] is motion)
        if not ipc("query", "get_system_ui")["active"]:
            ipc("command", "control_center")
        wait("open Control Center", lambda: ipc("query", "get_system_ui")["kind"] == "control_center")
        paper = theme == "paper"
        time.sleep(.65)
        if not paper:
            initial = wait("switch start", lambda: next((f for f in reversed(frames(start)) if f[0] is False and f[-1] == 0), None))
        off = capture(label, "off")
        off_repeat = capture(label, "off-repeat")
        offset = log.stat().st_size
        ipc("command", "toggle_dnd")
        wait("DND on", state)
        if not paper:
            enabled = wait("endpoint", lambda: next((f for f in reversed(frames(offset)) if f[0] and f[-1] == 1), None))
        time.sleep(.65)
        on = capture(label, "on")
        observed = [f[-1] for f in frames(offset) if f[0]]
        ipc("command", "toggle_dnd")
        wait("DND off", lambda: not state())
        time.sleep(.65)
        restored = capture(label, "restored")
        if paper:
            assert not frames(start), frames(start)
            return {"no_glass_switch": True}
        assert bool(any(0 < x < 1 for x in observed)) is motion, observed
        # The settled panel can retain fractional CSS-like coordinates;
        # require identical pixel placement and identical track dimensions.
        spans = [visual_rail_span(pic, enabled) for pic in (off, off_repeat, on, restored)]
        assert all(span == spans[0] for span in spans), (initial, enabled, spans)
        assert initial[3:5] == enabled[3:5], (initial, enabled)
        _, x, y, width, height, _ = enabled
        box = (int(x), int(y), int(x+width+1), int(y+height+1))
        assert 0 < box[0] < box[2] < off.width and 20 < box[1] < box[3] < off.height, box
        repeated = diff(off, off_repeat, box)
        activated = diff(off, on, box)
        reset = diff(off, restored, box)
        assert activated >= 48 and activated > repeated * 4 and reset <= max(8, repeated * 2), (box, activated, repeated, reset)
        adjacent = (box[0], box[1] - 18, box[2], box[3] - 18)
        neighbor_changed = diff(off, on, adjacent)
        neighbor_repeat = diff(off, off_repeat, adjacent)
        assert neighbor_changed <= max(8, neighbor_repeat * 2), (adjacent, neighbor_changed, neighbor_repeat)
        report["themes"][label] = {"track": box, "on_changed": activated, "repeat": repeated,
                                   "restored": reset, "adjacent_changed": neighbor_changed, "progress": observed}
        report["themes"][label]["label_gaps"] = [
            label_gap(off, initial, label+"-off"),
            label_gap(on, enabled, label+"-on"),
        ]
        report["themes"][label]["native_visual_x_span"] = spans[0]
        return report["themes"][label]
    try:
        for motion in (True, False):
            name = "glass-dark"
            label = name if motion else name + "-reduced"
            row = verify(name, motion)
            box = tuple(row["track"])
            adjacent = (box[0], box[1] - 18, box[2], box[3] - 18)
            def load_file(kind):
                with Image.open(output / f"dnd-{label}-{kind}.png") as im:
                    return im.convert("RGB")
            refs = {False: load_file("off"), True: load_file("on")}
            row["rapid_bursts"] = []
            for count in (6, 7, 5, 8):
                assert not state()
                offset = log.stat().st_size
                start = time.monotonic()
                sent = []
                expected = False
                for n in range(count):
                    pause = start + n * .067 - time.monotonic()
                    if pause > 0:
                        time.sleep(pause)
                    sent.append(time.monotonic() - start)
                    ipc("command", "toggle_dnd")
                    expected = not expected
                    assert state() is expected, (label, count, n)
                intervals = [b - a for a, b in zip(sent, sent[1:])]
                assert sum(.025 <= v <= .135 for v in intervals) >= len(intervals) - 1, (label, sent)
                time.sleep(.7)
                assert state() is expected and expected == bool(count % 2)
                settled = capture(label, f"burst-{count}-settled")
                track = diff(refs[expected], settled, box)
                neighbor = diff(refs[expected], settled, adjacent)
                observed = frames(offset)
                endpoints = [[s, v] for s, _, _, _, _, v in observed]
                assert endpoints and endpoints[-1] == [expected, 1.0 if expected else 0.0], (label, count, endpoints)
                assert bool(any(0 < v < 1 for _, v in endpoints)) is motion, (label, count, endpoints)
                assert track <= 4 and neighbor <= 4, (label, count, track, neighbor)
                if expected:
                    ipc("command", "toggle_dnd")
                    time.sleep(.7)
                    assert not state()
                    reset = capture(label, f"burst-{count}-reset")
                    assert diff(refs[False], reset, box) <= 4
                row["rapid_bursts"].append({"presses": count, "expected": expected, "offsets_s": sent,
                                            "stable_track_delta": track, "adjacent_delta": neighbor,
                                            "state_progress": endpoints})
            report["themes"][label] = row
        report["status"] = "verified"
    finally:
        if state():
            ipc("command", "toggle_dnd")
        (output / "dnd-wayland.json").write_text(json.dumps(report, indent=2) + "\n")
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
