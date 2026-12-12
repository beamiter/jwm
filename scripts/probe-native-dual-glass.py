#!/usr/bin/env python3
"""Read two independent Wayland outputs; never reads or changes the host seat."""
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
context = ipc("query", "get_execution_context")
(out / "execution-context.json").write_text(json.dumps(context, indent=2))
assert isinstance(context.get("monitors"), list) and len(context["monitors"]) == 2, context
ipc("command", "control_center")
assert ipc("query", "get_system_ui") == {"active": True, "kind": "control_center"}
time.sleep(.8)
captures = {}
active = []
for head, scale in ((a, 1.0), (b, 1.5)):
    path = out / f"{head}-hub.png"
    command("grim", "-s", str(scale), "-o", head, str(path))
    with Image.open(path) as png:
        dims = list(png.size)
        assert all(abs(n-e) <= 2 for n, e in zip(dims, (1024, 768), strict=True)), (head, dims)
    text = command("tesseract", str(path), "stdout", "--psm", "11")
    (out / f"{head}-ocr.txt").write_text(text)
    if re.search(r"\bJWM\b", text) and re.search(r"\bNotifications\b", text):
        active.append(head)
    captures[head] = dims
assert len(active) == 1, (active, captures)
ipc("command", "control_center")
assert not ipc("query", "get_system_ui")["active"]
report = {"status": "passed", "scope": "isolated dual-output VKMS with software GL; IPC open and screencopy, no pointer hit or hardware",
          "layout": layout, "captures": captures, "panel_output": active[0]}
(out / "dual-glass.json").write_text(json.dumps(report, indent=2) + "\n")
print(json.dumps(report))
