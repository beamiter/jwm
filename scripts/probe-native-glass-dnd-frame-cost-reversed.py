#!/usr/bin/env python3
"""Compare normal/reduced DND transition frame costs on one private software compositor."""
import csv
import io
import json
import os
from pathlib import Path
import re
import socket
import struct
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
    # The animated background workload is identical in every arm; only
    # motion is changed. No capture/OCR subprocess runs in the timed blocks.
    ipc("command", "set_config", {"key": "behavior.clipboard_history", "value": False})
    ipc("command", "set_config", {"key": "appearance.ui_theme", "value": "glass-dark"})
    wait("dark Glass", lambda: ipc("query", "get_ui_theme")["theme"] == "glass-dark")
    ipc("command", "control_center")
    wait("live control center", lambda: ipc("query", "get_system_ui")["kind"] == "control_center")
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
    pattern = re.compile(r"dnd_switch.*?progress=([0-9.eE+-]+)")
    state = lambda: ipc("query", "get_dnd")["enabled"]
    phase_path = output / "scene-phase"
    next_phase = output / "scene-phase-next"
    frames_n, warmup, flips_n, switches_n = 120, 30, 192, 48
    phase_cadence, switch_every = .073, 4
    report_path = output / "dnd-software-frame-cost.json"
    report = {"scope": "software VKMS/llvmpipe compositor frame timing, not input or display presentation",
              "fixture": "same binary and dark theme, same phase and DND schedule, balanced reduced/normal/normal/reduced",
              "phase_cadence_seconds": phase_cadence, "samples": [], "status": "running"}
    for idx, motion in enumerate((False, True, True, False)):
        ipc("command", "set_config", {"key": "animation.enabled", "value": motion})
        assert ipc("query", "get_config")["animation_enabled"] is motion
        assert not state()
        next_phase.write_text("0")
        next_phase.replace(phase_path)
        time.sleep(.55)
        off = log.stat().st_size
        begin = ipc("command", "benchmark", {"action": "start", "frames": frames_n, "warmup": warmup})
        assert begin["frames"] == frames_n and begin["warmup"] == warmup, begin
        start = time.monotonic()
        toggles, flips = [], []
        for flip in range(1, flips_n + 1):
            delay = start + ((flip - 1) * phase_cadence) - time.monotonic()
            if delay > 0:
                time.sleep(delay)
            next_phase.write_text(str(flip % 2))
            next_phase.replace(phase_path)
            flips.append(time.monotonic() - start)
            if flip % switch_every == 1:
                ipc("command", "toggle_dnd")
                expected = len(toggles) % 2 == 0
                observed = state()
                assert observed is expected, (idx, flip, observed, expected)
                toggles.append({"offset_s": time.monotonic() - start, "state": observed})
        assert len(toggles) == switches_n and not state()
        def complete():
            try:
                return ipc("query", "benchmark_report")
            except AssertionError:
                return None
        stats = wait("120 frame samples", complete)
        assert stats["frame_time"]["count"] == frames_n
        assert stats["system"]["resolution"] == "1024x768" and not stats["config"]["hdr_enabled"]
        assert ipc("query", "get_system_ui")["kind"] == "control_center"
        with log.open('rb') as stream:
            stream.seek(off)
            trace = stream.read().decode(errors='replace')
        progress = [float(v) for v in pattern.findall(trace)]
        assert progress and any(.01 < p < .99 for p in progress) is motion, (motion, progress, trace[-2400:])
        row = {"sample": idx, "motion": motion, "phase_offsets_s": flips, "toggles": toggles,
               "progress_samples": progress, "benchmark": stats}
        report["samples"].append(row)
        report_path.write_text(json.dumps(report, indent=2) + "\n")
        print("sample", idx, "motion", motion, "frame_time", stats["frame_time"], flush=True)
    report["status"] = "verified"
    report_path.write_text(json.dumps(report, indent=2) + "\n")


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
