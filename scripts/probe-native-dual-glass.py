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

def private_move(x, y=0):
    assert abs(x) <= 180 and abs(y) <= 180
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as client:
        client.settimeout(3)
        client.connect(os.environ["JWM_POINTER_FIXTURE_SOCKET"])
        client.sendall(f"move {x} {y}\n".encode())
        with client.makefile("rb") as stream:
            assert stream.readline() == b"ok\n"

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

move_to(a, -160)
private_move(100, 110)
left = capture_phase("left-focused", a)
move_to(b, 180)
right = capture_phase("right-focused", b)
for word, height in left["title_row_heights"].items():
    ratio = right["title_row_heights"][word] / height
    assert 1.20 <= ratio <= 1.80, (word, left, right, ratio)
move_to(a, -180)
report = {"status": "passed", "scope": "isolated dual-output VKMS with software GL; real relative pointer focus and panel paints, no click or hardware",
          "layout": layout, "left": left, "right": right, "focus_restored": a}
(out / "dual-glass.json").write_text(json.dumps(report, indent=2) + "\n")
print(json.dumps(report))
