#!/usr/bin/env python3
"""Check rendered DND text and authority without reopening the X11 panel."""
import csv
import hashlib
import io
import importlib.util
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time

from PIL import Image, ImageOps

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("private_desktop", ROOT / "eva/tests/desktop-ipc.py")
desktop = importlib.util.module_from_spec(spec)
spec.loader.exec_module(desktop)


def wait(call, label, timeout=15):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            value = call()
            if value:
                return value
        except (OSError, ValueError, RuntimeError):
            pass
        time.sleep(.05)
    raise RuntimeError(label + " timed out")


def run(binary, out, private):
    env = {k: v for k, v in os.environ.items()
           if not k.startswith(("JWM_", "EVA_", "OPENAI_", "ANTHROPIC_", "PULSE_", "PIPEWIRE_"))
           and k not in ("DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "XAUTHORITY", "DBUS_SESSION_BUS_ADDRESS")}
    for key, leaf in (("HOME", "home"), ("XDG_CONFIG_HOME", "config"), ("XDG_STATE_HOME", "state"),
                      ("XDG_DATA_HOME", "data"), ("XDG_CACHE_HOME", "cache"), ("XDG_RUNTIME_DIR", "runtime")):
        folder = private / leaf
        folder.mkdir(mode=0o700)
        env[key] = str(folder)
    env.update(LIBGL_ALWAYS_SOFTWARE="1", WINIT_UNIX_BACKEND="x11", JWM_COMPOSITOR_API="glx",
               RUST_LOG="warn", GTK_A11Y="none", GTK_USE_PORTAL="0")
    (private / "config/jwm").mkdir(mode=0o700)
    subprocess.run([str(binary), "--backend", "x11rb", "--gen-config"], env=env, check=True,
                   capture_output=True, timeout=30)
    config = next((private / "config/jwm").glob("config_*.toml"))
    text = desktop.edit_setting(config.read_text(), "status_bar", "show_bar", "false")
    text = desktop.edit_setting(text, "desktop_shell", "enabled", "false", required=False)
    config.write_text(desktop.edit_setting(text, "behavior", "compositor", "true"))
    socket = private / "runtime/jwm-ipc.sock"
    def query(name):
        return desktop.query(socket, name)
    def cmd(name, args=None):
        return desktop.command(socket, name, args or {})
    def key(name):
        subprocess.run(["xdotool", "key", "--clearmodifiers", name], env=env, check=True, timeout=5)
    def observe(label, expected):
        time.sleep(.7)
        png = out / (label + ".png")
        subprocess.run(["import", "-window", "root", str(png)], env=env, check=True, timeout=5)
        with Image.open(png) as image:
            prepared = ImageOps.autocontrast(image.convert("L").resize((image.width*2, image.height*2)))
        prepared_file = out / (label + "-ocr.png")
        prepared.save(prepared_file)
        results = []
        for mode in ("6", "11"):
            txt = subprocess.check_output(["tesseract", str(prepared_file), "stdout", "--psm", mode],
                                          env=env, stderr=subprocess.DEVNULL, text=True, timeout=10)
            results.append(txt)
        (out / (label + "-ocr.txt")).write_text("\n\n=== sparse ===\n".join(results))
        rows = [line for line in results[0].splitlines() if re.search(r"\bDo\s+Not\s+Disturb\b", line, re.I)]
        wanted = r"\bon\b" if expected else r"\boff\b"
        assert len(rows) == 1 and re.search(wanted, rows[0], re.I), (label, rows)
        assert query("get_dnd")["enabled"] is expected
        assert query("get_system_ui")["kind"] == "control_center"
        tsv = subprocess.check_output(["tesseract", str(prepared_file), "stdout", "--psm", "6", "tsv"],
                                      env=env, stderr=subprocess.DEVNULL, text=True, timeout=10)
        labels = [word for word in csv.DictReader(io.StringIO(tsv), delimiter="\t")
                  if word["text"].casefold() == "disturb"]
        assert len(labels) == 1, (label, labels)
        word = labels[0]
        x, y, width, height = (int(word[k]) for k in ("left", "top", "width", "height"))
        area = ((x+width)//2+24, y//2-3, (x+width)//2+155, (y+height)//2+4)
        return {"image": png, "area": area, "state": "on" if expected else "off", "ocr": rows[0].strip()}
    children = desktop.Children()
    result = {"physical_display": False, "input": "IPC", "binary_sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
              "themes": {}, "status": "failed"}
    try:
        bus = private / "bus.conf"
        bus.write_text('<busconfig><type>session</type><listen>unix:tmpdir=' + env["XDG_RUNTIME_DIR"]
                       + '</listen><policy context="default"><allow own="*"/><allow send_destination="*"/></policy></busconfig>')
        bus_log = out / "bus.log"
        children.spawn(["dbus-daemon", "--nofork", "--print-address=1", "--config-file=" + str(bus)], env, bus_log)
        env["DBUS_SESSION_BUS_ADDRESS"] = wait(lambda: bus_log.read_text().splitlines()[0]
                                               if bus_log.exists() and bus_log.read_text().strip() else None, "private bus")
        env["DISPLAY"] = children.display("Xvfb", env, out)
        env["DISPLAY"] = children.display("Xephyr", env, out)
        env["JWM_SOCKET"] = str(socket)
        children.spawn([str(binary), "--backend", "x11rb"], env, out / "jwm.log")
        wait(lambda: query("get_execution_context").get("monitors"), "private JWM")
        children.spawn(["xmessage", "-title", "DND fixture", "-buttons", "OK:0", "Private DND repaint test"],
                       env, out / "xmessage.log")
        wait(lambda: query("get_execution_context").get("focus_token"), "private client focus")
        assert not query("get_dnd")["enabled"]
        for theme in ("glass", "paper"):
            cmd("set_config", {"key": "appearance.ui_theme", "value": theme})
            wait(lambda: query("get_ui_theme")["theme"] == theme, theme)
            cmd("control_center")
            wait(lambda: query("get_system_ui")["kind"] == "control_center", "open panel")
            rows = [observe(theme + "-off", False)]
            cmd("toggle_dnd")
            wait(lambda: query("get_dnd")["enabled"], "IPC DND on")
            rows.append(observe(theme + "-on", True))
            cmd("toggle_dnd")
            wait(lambda: not query("get_dnd")["enabled"], "IPC DND off")
            rows.append(observe(theme + "-restored", False))
            box = rows[0]["area"]
            assert all(all(abs(a-b) <= 2 for a,b in zip(row["area"], box)) for row in rows), rows
            def pixels(row):
                with Image.open(row["image"]) as picture:
                    return list(picture.convert("RGB").crop(box).getdata())
            off, on, restored = map(pixels, rows)
            def changed(lhs, rhs):
                return sum(max(abs(a-b) for a,b in zip(p,q)) >= 25 for p,q in zip(lhs,rhs))
            counts = [changed(off, on), changed(off, restored)]
            result["themes"][theme] = {"states": [row["state"] for row in rows],
                                       "ocr": [row["ocr"] for row in rows], "pixel_bounds": box,
                                       "on_changed": counts[0], "off_restored_changed": counts[1]}
            assert counts[0] >= 32 and counts[1] <= 4, result["themes"][theme]
            key("Escape")
            wait(lambda: not query("get_system_ui")["active"], "close panel")
        result["status"] = "repaint_verified"
    finally:
        children.close()
        (out / "result.json").write_text(json.dumps(result, indent=2) + "\n")
    print(json.dumps(result))


if __name__ == "__main__":
    out = Path(sys.argv[2]).resolve()
    out.mkdir(parents=True, exist_ok=False)
    with tempfile.TemporaryDirectory(prefix="jwm-dnd-") as private:
        run(Path(sys.argv[1]).resolve(strict=True), out, Path(private))
