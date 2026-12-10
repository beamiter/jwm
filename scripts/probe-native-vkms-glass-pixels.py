#!/usr/bin/env python3
"""Read actual wlr-screencopy on the private VKMS JWM output after normal IPC."""
import json
from pathlib import Path
import re
import socket
import subprocess
import sys
import time
from PIL import Image

sock, trace, output, info = map(Path, sys.argv[1:])
pattern = re.compile(r"dnd_switch on=(true|false) x=([0-9.]+) y=([0-9.]+) w=([0-9.]+) h=([0-9.]+) progress=([0-9.]+)")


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


def latest(enabled, offset):
    with trace.open() as log:
        log.seek(offset)
        hits = pattern.findall(log.read())
    return next((rect for state, *rect in reversed(hits)
                 if (state == "true") == enabled and float(rect[-1]) == float(enabled)), None)


def settled_rect(enabled, offset):
    # Do not sample early panel-spring coordinates from the trace. The
    # renderer publishes repeated bounds while the opening animation runs.
    wait("painted DND switch", lambda: latest(enabled, offset))
    time.sleep(.7)
    return wait("settled DND paint bounds", lambda: latest(enabled, offset))


def main():
    display_info = info.read_text()
    heads = re.findall(r"^\s+name: (Virtual-\d+)$", display_info, re.MULTILINE)
    assert len(set(heads)) == 1, heads
    head = heads[0]
    state = ipc("query", "get_dnd")["enabled"]
    assert not state, "fixture must begin with DND off"
    ipc("command", "set_config", {"key": "appearance.ui_theme", "value": "glass"})
    wait("Glass theme", lambda: ipc("query", "get_ui_theme")["theme"] == "glass")
    offset = trace.stat().st_size
    ipc("command", "control_center")
    wait("native Control Center state", lambda: ipc("query", "get_system_ui")["kind"] == "control_center")
    before = settled_rect(False, offset)
    off = output / "wayland-dnd-off.png"
    subprocess.run(["grim", "-o", head, str(off)], timeout=8, check=True)
    offset = trace.stat().st_size
    ipc("command", "toggle_dnd")
    wait("authoritative DND state", lambda: ipc("query", "get_dnd")["enabled"])
    after = settled_rect(True, offset)
    on = output / "wayland-dnd-on.png"
    subprocess.run(["grim", "-o", head, str(on)], timeout=8, check=True)
    first = tuple(round(float(v)) for v in before[:4])
    second = tuple(round(float(v)) for v in after[:4])
    assert first == second, (first, second)
    x, y, w, h = first
    assert w == 34 and h == 17, first
    with Image.open(off) as off_png, Image.open(on) as on_png:
        assert off_png.size == on_png.size and x + w < off_png.width and y + h < off_png.height
        rect = (x, y, x + w, y + h)
        off_pixels = list(off_png.convert("RGB").crop(rect).getdata())
        on_pixels = list(on_png.convert("RGB").crop(rect).getdata())
        changed = sum(sum(abs(a - b) for a, b in zip(l, r, strict=True)) >= 30
                      for l, r in zip(off_pixels, on_pixels, strict=True))
    ipc("command", "toggle_dnd")
    assert not ipc("query", "get_dnd")["enabled"]
    report = {"status": "native_vkms_glass_dnd_pixels_verified",
              "scope": "actual_wayland_udev_vkms_wlr_screencopy",
              "interaction": "ipc", "physical_display": False,
              "output": head, "switch_rect": first, "changed_pixels": changed}
    (output / "result.json").write_text(json.dumps(report, indent=2) + "\n")
    assert changed >= 100, report
    print(json.dumps(report))


if __name__ == "__main__":
    main()
