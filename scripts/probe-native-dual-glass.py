#!/usr/bin/env python3
"""Read two independent Wayland outputs; never reads or changes the host seat."""
import csv
import io
import json
import os
import re
import socket
import subprocess
import sys
import time
from pathlib import Path
from PIL import Image

def pointer_witness(connector, state_path):
    import gi
    gi.require_version("Gtk", "4.0")
    gi.require_version("Gdk", "4.0")
    gi.require_foreign("cairo")
    from gi.repository import Gdk, Gtk
    app = Gtk.Application(application_id="org.jwm.PrivateDualPointerWitness")

    def start(app):
        monitors = Gdk.Display.get_default().get_monitors()
        matches = [monitors.get_item(i) for i in range(monitors.get_n_items())
                   if monitors.get_item(i).get_connector() == connector]
        assert len(matches) == 1, connector
        win = Gtk.ApplicationWindow(application=app)
        win.set_title("Private mixed-DPI pointer witness")
        area = Gtk.DrawingArea()
        pointer = [None, None]

        def paint(_area, canvas, width, height):
            canvas.set_source_rgb(.06, .29, .37)
            canvas.paint()
            canvas.set_source_rgb(.8, .37, .12)
            canvas.rectangle(20, 20, width / 4, height / 5)
            canvas.fill()
            markers = [(width / 4, height / 4, (0, 1, 1)),
                       (width * 3 / 4, height * 3 / 4, (1, 1, 0))]
            if pointer[0] is not None:
                markers.append((pointer[0], pointer[1], (1, 0, 1)))
            for x, y, color in markers:
                canvas.set_source_rgb(*color)
                canvas.rectangle(int(x) - 4, int(y) - 4, 9, 9)
                canvas.fill()

        area.set_draw_func(paint)
        sensor = Gtk.EventControllerMotion.new()

        def motion(_sensor, x, y):
            pointer[:] = [x, y]
            area.queue_draw()
            sample = [connector, x, y, area.get_width(), area.get_height(), time.monotonic()]
            temp = state_path.with_suffix(".tmp")
            temp.write_text(json.dumps(sample))
            temp.replace(state_path)

        sensor.connect("motion", motion)
        sensor.connect("enter", motion)
        area.add_controller(sensor)
        win.set_child(area)
        win.fullscreen_on_monitor(matches[0])
        win.present()

    app.connect("activate", start)
    return app.run([sys.argv[0]])


if len(sys.argv) == 4 and sys.argv[1] == "--pointer-witness":
    raise SystemExit(pointer_witness(sys.argv[2], Path(sys.argv[3])))

sock, out, info = map(Path, sys.argv[1:])
heads = os.environ["JWM_EXPECTED_VKMS_HEADS"].split()
assert len(set(heads)) == 2 and all(re.fullmatch(r"Virtual-\d+", h) for h in heads)

def command(*argv):
    return subprocess.check_output(argv, text=True, timeout=12)

def ipc(kind, name):
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as client:
        client.settimeout(3)
        client.connect(str(sock))
        client.sendall(json.dumps({kind: name, "args": {}}).encode() + b"\n")
        with client.makefile("rb") as stream:
            frame = json.loads(stream.readline(1048576))
    assert frame["success"], frame
    return frame.get("data")

def snapshot(label, expected):
    txt = command("wlr-randr")
    (out / f"{label}-wlr-randr.txt").write_text(txt)
    blocks = dict(re.findall(r"(?ms)^(Virtual-\d+)[^\n]*\n(.*?)(?=^Virtual-\d+|\Z)", txt))
    assert set(blocks) == set(heads), txt
    observed = {}
    for head in heads:
        body = blocks[head]
        match = re.search(r"(?m)^\s*Scale:\s*([0-9.]+)\s*$", body)
        pos = re.search(r"(?m)^\s*Position:\s*(-?\d+),\s*(-?\d+)\s*$", body)
        assert match and pos, (head, body)
        observed[head] = [float(match[1]), int(pos[1]), int(pos[2])]
    assert observed == expected, (observed, expected)
    raw = command("wayland-info")
    (out / f"{label}-wayland-info.txt").write_text(raw)
    assert len(re.findall(r"interface: 'wl_output'", raw)) == 2
    return observed

before = info.read_text()
assert set(re.findall(r"(?m)^\s+name: (Virtual-\d+)$", before)) == set(heads)
a, b = heads
(out / "before-layout-wlr-randr.txt").write_text(command("wlr-randr"))
tool = Path(__file__).with_name(".probe-vkms-dual-layout")
(out / "position-and-scale-receipt.txt").write_text(command(str(tool), a, b))
time.sleep(.6)
layout = snapshot("mixed", {a: [1.0, 0, 0], b: [1.5, 1024, 0]})

def private_input(request):
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as client:
        client.settimeout(3)
        client.connect(os.environ["JWM_POINTER_FIXTURE_SOCKET"])
        client.sendall((request + "\n").encode())
        with client.makefile("rb") as stream:
            assert stream.readline() == b"ok\n"

def private_move(x, y=0):
    assert abs(x) <= 180 and abs(y) <= 180
    private_input(f"move {x} {y}")

context = ipc("query", "get_execution_context")
(out / "execution-context.json").write_text(json.dumps(context, indent=2))
by_connector = {m["connector"]: m for m in context["monitors"]}
assert set(by_connector) == set(heads), context
assert by_connector[a]["geometry"] == [0, 0, 1024, 768]
assert by_connector[b]["geometry"] == [1024, 0, 1024, 768]
tokens = {head: by_connector[head]["monitor_token"] for head in heads}

def move_to(expected, x):
    records = []
    for _ in range(20):
        fresh = ipc("query", "get_execution_context")
        token = fresh["selected_monitor_token"]
        assert token in tokens.values(), token
        records.append(token)
        if token == tokens[expected]:
            (out / f"{expected}-focus-receipt.json").write_text(json.dumps(records, indent=2))
            return
        private_move(x)
        time.sleep(.12)
    (out / f"{expected}-focus-receipt.json").write_text(json.dumps(records, indent=2))
    raise RuntimeError(f"native pointer never switched focus to {expected}")

def capture_phase(label, expected):
    focus_before = ipc("query", "get_execution_context")["selected_monitor_token"]
    assert focus_before == tokens[expected]
    ipc("command", "control_center")
    assert ipc("query", "get_system_ui") == {"active": True, "kind": "control_center"}
    time.sleep(.8)
    captures, active, glyphs = {}, [], {}
    for head, scale in ((a, 1.0), (b, 1.5)):
        path = out / f"{label}-{head}-hub.png"
        command("grim", "-s", str(scale), "-o", head, str(path))
        with Image.open(path) as png:
            dims = list(png.size)
            assert all(abs(n-e) <= 2 for n, e in zip(dims, (1024, 768), strict=True)), (head, dims)
        tsv = command("tesseract", str(path), "stdout", "--psm", "11", "tsv")
        (out / f"{label}-{head}-ocr.tsv").write_text(tsv)
        words = dict((row["text"], row) for row in csv.DictReader(io.StringIO(tsv), delimiter="\t") if row["text"])
        if "JWM" in words and "Notifications" in words:
            active.append(head)
            glyphs = {word: int(words[word]["height"]) for word in ("JWM", "Notifications")}
        captures[head] = dims
    assert active == [expected] and all(h > 0 for h in glyphs.values()), (active, captures, expected)
    ipc("command", "control_center")
    assert not ipc("query", "get_system_ui")["active"]
    return {"captures": captures, "panel_output": expected, "title_row_heights": glyphs}


def named_box(tsv, label):
    matches = [row for row in csv.DictReader(io.StringIO(tsv), delimiter="\t")
               if row["text"] == label]
    assert len(matches) == 1, (label, matches)
    return {key: int(matches[0][key]) for key in ("left", "top", "width", "height")}

def wait_value(callback, label):
    end = time.monotonic() + 12
    while time.monotonic() < end:
        if value := callback():
            return value
        time.sleep(.08)
    raise RuntimeError(f"No verified {label}")

def click_right_output(head):
    pointer_file = out / "pointer-witness.json"
    box = named_box((out / f"right-focused-{head}-ocr.tsv").read_text(), "Notifications")
    midpoint = (box["left"] + box["width"]/2, box["top"] + box["height"]/2)
    log = out / "pointer-witness.log"
    with log.open("w") as stream:
        witness = subprocess.Popen([sys.executable, __file__, "--pointer-witness", head, str(pointer_file)],
                                   env={**os.environ, "GDK_BACKEND":"wayland", "GTK_A11Y":"none"},
                                   stdout=stream, stderr=stream)
        try:
            def sample(newer=0):
                assert witness.poll() is None, log.read_text()
                if not pointer_file.exists():
                    return None
                name, x, y, width, height, epoch = json.loads(pointer_file.read_text())
                assert name == head and 650 <= width <= 1030 and 490 <= height <= 775, (name, width, height)
                assert 0 <= x < width and 0 <= y < height, (x, y, width, height)
                return (x, y, width, height, epoch) if epoch > newer else None

            for _ in range(30):
                if sample():
                    break
                private_move(12, 12)
                time.sleep(.15)
            position = wait_value(sample, "monitor-local GTK pointer coordinates")

            def colored_center(path, color):
                with Image.open(path) as img:
                    assert img.size == (1024, 768), img.size
                    hits = [(index % 1024, index // 1024)
                            for index, rgb in enumerate(img.convert("RGB").getdata())
                            if all(abs(a-b) <= 16 for a, b in zip(rgb, color, strict=True))]
                assert 20 <= len(hits) <= 300, (color, len(hits), path)
                return [sum(x for x, _ in hits) / len(hits), sum(y for _, y in hits) / len(hits)]

            image = out / f"{head}-static-pointer-calibration.png"
            time.sleep(.2)
            command("grim", "-s", "1.5", "-o", head, str(image))
            lo = colored_center(image, (0, 255, 255))
            hi = colored_center(image, (255, 255, 0))
            width, height = position[2:4]
            axes = [(hi[i]-lo[i]) / (n/2) for i, n in enumerate((width, height))]
            offsets = [lo[i]-axes[i]*n/4 for i,n in enumerate((width,height))]
            assert all(v > 0 for v in axes) and all(abs(o) <= 6 for o in offsets), (axes, offsets)
            assert all(abs(offsets[i]+axes[i]*n-extent) <= 6
                       for i,(n,extent) in enumerate(((width,1024),(height,768)))), (axes, offsets)
            for _ in range(42):
                x, y, width, height, epoch = position
                ex, ey = [(midpoint[i]-offsets[i])/axes[i]-pointer for i,pointer in enumerate((x,y))]
                if max(abs(ex), abs(ey)) <= 3.5:
                    break
                step = lambda e: max(-60, min(60, round(e*.45))) if abs(e) > 3 else 0
                private_move(step(ex), step(ey))
                position = wait_value(lambda: sample(epoch), "fresh GTK pointer event")
            else:
                raise RuntimeError(f"Pointer did not reach screenshot target: {position}, {midpoint}")

            x, y, width, height, _ = position
            time.sleep(.2)
            rendered_cursor = out / f"{head}-measured-pointer.png"
            command("grim", "-s", "1.5", "-o", head, str(rendered_cursor))
            pixels = colored_center(rendered_cursor, (255, 0, 255))
            projected = [offsets[i]+axes[i]*v for i,v in enumerate((x,y))]
            assert all(abs(a-b) <= 3 for a,b in zip(pixels,projected,strict=True)), (pixels, projected)
            (out / "pointer-calibration.json").write_text(json.dumps(
                {"widget_size": [width,height], "axes": axes, "offsets": offsets,
                 "actual_pointer_pixels": pixels, "projected_pointer_pixels": projected}, indent=2))
            assert ipc("query", "get_execution_context")["selected_monitor_token"] == tokens[head]
            ipc("command", "control_center")
            assert ipc("query", "get_system_ui")["kind"] == "control_center"
            time.sleep(.65)
            shot = out / f"{head}-before-native-click.png"
            command("grim", "-s", "1.5", "-o", head, str(shot))
            fresh = named_box(command("tesseract", str(shot), "stdout", "--psm", "11", "tsv"), "Notifications")
            assert fresh["left"] <= pixels[0] < fresh["left"] + fresh["width"]
            assert fresh["top"] <= pixels[1] < fresh["top"] + fresh["height"]
            private_input("click")
            reply = wait_value(lambda: (ui if (ui := ipc("query", "get_system_ui")) == {"active": True, "kind": "notification_center"} else None),
                               "Notifications after one native click")
            (out / "native-click-receipt.json").write_text(json.dumps(
                {"expected_head": head, "pointer_physical_in_output": pixels, "ocr_box": fresh, "target": reply}, indent=2))
            command("grim", "-s", "1.5", "-o", head, str(out / f"{head}-notifications.png"))
            ipc("command", "control_center")
            assert not ipc("query", "get_system_ui")["active"]
        finally:
            witness.terminate()
            witness.wait(timeout=5)

move_to(a, -160)
private_move(100, 110)
left = capture_phase("left-focused", a)
move_to(b, 180)
right = capture_phase("right-focused", b)
for word, height in left["title_row_heights"].items():
    ratio = right["title_row_heights"][word] / height
    assert 1.20 <= ratio <= 1.80, (word, left, right, ratio)
click_right_output(b)
move_to(a, -180)
report = {"status": "passed", "scope": "isolated dual-output VKMS with software GL; real relative pointer focus, panel paints and one private evdev click, no hardware",
          "layout": layout, "left": left, "right": right, "focus_restored": a, "native_click": json.loads((out / "native-click-receipt.json").read_text())}
(out / "dual-glass.json").write_text(json.dumps(report, indent=2) + "\n")
print(json.dumps(report))
