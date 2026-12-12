#!/usr/bin/env python3
"""Check Notification Center hint pixels and input on a private X11 display."""
import importlib.util
import json
import os
from pathlib import Path
import re
import shutil
import csv
import io
import socket
import subprocess
import sys
import tempfile
import time

root = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("native_private", root / "scripts/.notification-private-800x600.py")
fixture = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fixture)
binary, out = map(Path, sys.argv[1:])
binary = binary.resolve(strict=True)
out.mkdir(parents=True, exist_ok=False)
out = out.resolve()
private = Path(tempfile.mkdtemp(prefix="jwm-test-notification-"))
env = {k: v for k, v in os.environ.items()
       if not k.startswith(("JWM_", "EVA_", "OPENAI_", "ANTHROPIC_", "JTERM_", "PULSE_", "PIPEWIRE_"))
       and k not in ("DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "XAUTHORITY", "DBUS_SESSION_BUS_ADDRESS")}
children = fixture.Children()
report = {"status": "failed", "checks": []}


def wait(fn, label):
    end = time.monotonic() + 15
    while time.monotonic() < end:
        try:
            if value := fn():
                return value
        except (OSError, ValueError, RuntimeError):
            pass
        time.sleep(.05)
    raise RuntimeError(label + " timed out")


def run(cmd):
    return subprocess.run(cmd, env=env, check=True, timeout=10, capture_output=True, text=True).stdout


def key(*keys):
    run(["xdotool", "key", "--clearmodifiers", *keys])


def shot(label):
    time.sleep(.6)
    png = out / (label + ".png")
    run(["import", "-window", "root", str(png)])
    # The tiled test window is much larger than the compact panel, so
    # full-screen sparse OCR may miss visible foreground text entirely.
    panel = out / (label + "-panel.png")
    run(["convert", str(png), "-crop", "740x240+30+10", "+repage", str(panel)])
    text = run(["tesseract", str(panel), "stdout", "--psm", "6"])
    (out / (label + ".txt")).write_text(text)
    upper_title = next((t for t in text.splitlines() if re.search(r"\bNOTIFICATIONS\b", t)), "")
    assert upper_title and "?" not in upper_title, (label, text)
    assert re.search(r"\bEsc\s+close\b", text, re.I), (label, text)
    return text


try:
    for variable, leaf in (("HOME", "home"), ("XDG_CONFIG_HOME", "config"), ("XDG_CACHE_HOME", "cache"),
                           ("XDG_STATE_HOME", "state"), ("XDG_DATA_HOME", "data"), ("XDG_RUNTIME_DIR", "runtime")):
        directory = private / leaf
        directory.mkdir(mode=0o700)
        env[variable] = str(directory)
    env.update(LIBGL_ALWAYS_SOFTWARE="1", WINIT_UNIX_BACKEND="x11", JWM_COMPOSITOR_API="glx",
               RUST_LOG="warn", GTK_A11Y="none", GTK_USE_PORTAL="0")
    (private / "config/jwm").mkdir(mode=0o700)
    run([str(binary), "--backend", "x11rb", "--gen-config"])
    config = next((private / "config/jwm").glob("config_*.toml"))
    conf = fixture.edit_setting(config.read_text(), "status_bar", "show_bar", "false")
    conf = fixture.edit_setting(conf, "desktop_shell", "enabled", "false", required=False)
    config.write_text(fixture.edit_setting(conf, "behavior", "compositor", "true"))
    config.chmod(0o600)
    bus = private / "bus.conf"
    bus.write_text('<busconfig><type>session</type><listen>unix:tmpdir=' + env["XDG_RUNTIME_DIR"]
                   + '</listen><policy context="default"><allow own="*"/><allow send_destination="*"/>'
                   + '<allow receive_sender="*"/></policy></busconfig>')
    bus_log = out / "bus.log"
    children.spawn(["dbus-daemon", "--nofork", "--print-address=1", "--config-file=" + str(bus)], env, bus_log)
    env["DBUS_SESSION_BUS_ADDRESS"] = wait(
        lambda: bus_log.read_text().splitlines()[0] if bus_log.exists() and bus_log.read_text().strip() else None,
        "private bus")
    env["DISPLAY"] = children.display("Xvfb", env, out)
    env["DISPLAY"] = children.display("Xephyr", env, out)
    sock = private / "runtime/jwm-ipc.sock"
    env["JWM_SOCKET"] = str(sock)
    children.spawn([str(binary), "--backend", "x11rb"], env, out / "jwm.log")

    def query(name):
        return fixture.query(sock, name)

    def command(name, args=None):
        return fixture.command(sock, name, args or {})

    def open_panel():
        key("alt+F10")
        wait(lambda: query("get_system_ui")["kind"] == "control_center", "Shell Hub")
        key("n")
        wait(lambda: query("get_system_ui")["kind"] == "notification_center", "Notification Center")

    def leave_panel(label):
        key("Escape")
        # Hub-owned subpanels return to the Hub on first Esc. Status bar
        # entry uses another route; this test uses Alt+F10 followed by n.
        state = wait(lambda: (ui if (ui := query("get_system_ui"))["kind"] != "notification_center" else None),
                     "notification panel closes on Escape")
        assert state["active"] and state["kind"] == "control_center", state
        (out / (label + "-escape-state.json")).write_text(json.dumps(state) + "\n")
        key("Escape")
        wait(lambda: not query("get_system_ui")["active"], "Escape closes the Hub")

    wait(lambda: query("get_execution_context").get("monitors"), "private compositor")
    children.spawn(["xmessage", "-title", "Notice fixture", "-buttons", "OK:0", "Private test"],
                   env, out / "client.log")
    wait(lambda: query("get_execution_context")["focus_token"], "isolated window focus")
    command("set_config", {"key": "animation.enabled", "value": False})
    command("set_config", {"key": "appearance.system_ui_font", "value": "Sans 18"})
    for theme in ("glass-dark", "paper"):
        command("set_config", {"key": "appearance.ui_theme", "value": theme})
        wait(lambda: query("get_ui_theme")["theme"] == theme, "expected theme")
        assert not query("get_notifications")["notifications"]
        open_panel()
        empty = shot(theme + "-empty")
        assert re.search(r"\bNo notifications\b", empty, re.I) and "Left/Right" not in empty, empty
        leave_panel(theme + "-empty")
        notice = command("notify", {"title": "Preview beacon", "body": "Synthetic notice", "urgency": 1,
                                    "timeout_ms": 1500})["data"]["id"]
        wait(lambda: any(n["id"] == notice for n in query("get_notifications")["notifications"]), "posted notice")
        time.sleep(1.6)  # Let only the short toast expire; the history record stays.
        assert any(n["id"] == notice for n in query("get_notifications")["notifications"])
        open_panel()
        full = shot(theme + "-populated")
        row = next((line for line in full.splitlines() if "Preview beacon" in line), "")
        assert row and "?" not in row, full
        assert re.search(r"d\s*/\s*Enter\s+dismiss", full, re.I) and re.search(r"c\s+clear", full, re.I), full
        assert "Left/Right" not in full, full
        key("d")
        wait(lambda: all(n["id"] != notice for n in query("get_notifications")["notifications"]),
             "native dismiss only the synthetic notice")
        leave_panel(theme + "-dismissed")
        # Post the same flat action array the freedesktop bridge would
        # forward, without running the separate bridge service.
        action_id = command("notify", {"title": "Action beacon", "body": "Synthetic notice",
                                        "urgency": 1, "timeout_ms": 1000,
                                        "actions": ["default", "Open", "later", "Later"]})["data"]["id"]
        retained = wait(lambda: next(
            (n for n in query("get_notifications")["notifications"] if n["id"] == action_id), None),
            "posted notice with actions")
        (out / (theme + "-retained-action-notice.json")).write_text(json.dumps(retained, indent=2) + "\n")
        assert len(retained["actions"]) == 2, retained
        time.sleep(1.1)
        open_panel()
        with_actions = shot(theme + "-actions")
        row = next((line for line in with_actions.splitlines() if "Action beacon" in line), "")
        assert row and "?" not in row, with_actions
        assert re.search(r"Left\s*/\s*Right", with_actions, re.I), with_actions
        assert re.search(r"c\s+clear", with_actions, re.I) and re.search(r"\b1[-–]6\b", with_actions), with_actions
        chip_line = next((line for line in with_actions.splitlines() if "Later" in line), "")
        assert chip_line and "?" not in chip_line and "Open" in chip_line, with_actions
        panel = out / (theme + "-actions-panel.png")
        tsv = run(["tesseract", str(panel), "stdout", "--psm", "6", "tsv"])
        later = [line for line in csv.DictReader(io.StringIO(tsv), delimiter="\t")
                 if line["text"].strip("[]:").casefold() == "later"]
        assert len(later) == 1, tsv
        token = later[0]
        xy = [int(token["left"]) + int(token["width"]) // 2 + 30,
              int(token["top"]) + int(token["height"]) // 2 + 10]
        # A motion and click in a single xdotool invocation did not prove
        # when the nested server delivered the pointer to the product.
        run(["xdotool", "mousemove", "780", "240"])
        run(["xdotool", "mousemove", "--sync", str(xy[0]), str(xy[1])])
        needle = re.compile(r"[*]\s*2\s+Later\b", re.I)
        for attempt in range(3):
            probed = shot(f"{theme}-hover-{attempt}")
            if needle.search(probed):
                break
        else:
            raise AssertionError(("Later hover did not visibly settle", xy, probed))
        pointer = dict(line.split("=",1) for line in run(["xdotool","getmouselocation","--shell"]).splitlines() if "=" in line)
        assert [int(pointer[k]) for k in ("X","Y")] == xy, (pointer, xy)
        assert query("get_system_ui") == {"active": True, "kind": "notification_center"}
        (out / (theme + "-hover-receipt.json")).write_text(json.dumps({
            "pointer": xy, "target_token": token, "selected_action": "later", "attempt": attempt
        },indent=2) + "\n")
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as events:
            events.settimeout(5)
            events.connect(str(sock))
            events.sendall(b'{"subscribe":["notification/action"]}\n')
            with events.makefile("rb") as stream:
                ack = json.loads(stream.readline(8192))
                assert ack["success"], ack
                run(["xdotool","mousedown","1"])
                try:
                    time.sleep(.09)
                finally:
                    run(["xdotool","mouseup","1"])
                try:
                    observed = json.loads(stream.readline(8192))
                except TimeoutError:
                    (out / (theme+"-action-timeout-state.json")).write_text(json.dumps({
                        "ui":query("get_system_ui"), "notifications":query("get_notifications"),
                        "pointer":run(["xdotool","getmouselocation","--shell"])
                    },indent=2)+"\n")
                    raise
        (out / (theme + "-action-receipt.json")).write_text(json.dumps({
            "pointer": xy, "expected_id": action_id, "observed": observed
        }, indent=2) + "\n")
        assert observed["event"] == "notification/action", observed
        assert observed["payload"] == {"id": action_id, "action": "later"}, observed
        wait(lambda: all(n["id"] != action_id for n in query("get_notifications")["notifications"]),
             "action closes only the selected synthetic notice")
        leave_panel(theme + "-actions")
        report["checks"].append({"theme": theme, "empty": True, "populated": True, "actions": True,
                                 "dismiss": True, "escape": True})
    report["status"] = "verified"
finally:
    children.close()
    (out / "result.json").write_text(json.dumps(report, indent=2) + "\n")
    shutil.rmtree(private)
