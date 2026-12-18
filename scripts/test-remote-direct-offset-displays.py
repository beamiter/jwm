#!/usr/bin/env python3
"""Direct TCP with unequal, vertically offset RandR displays and dummy input."""
import os
import re
import runpy
import subprocess
import sys
import tempfile
from contextlib import ExitStack
from pathlib import Path
from Xlib import X, XK, display

helper = runpy.run_path(str(Path(__file__).with_name("test-remote-relay.py")))
launch, stop, wait_for = (helper[k] for k in ("launch", "stop", "wait_for"))
binary = str(Path(sys.argv[1]).resolve(strict=True))

with tempfile.TemporaryDirectory(prefix="direct-offset-") as temp, ExitStack() as stack:
    work = Path(temp)
    env = {"PATH": "/usr/bin:/bin", "HOME": temp, "TMPDIR": temp, "LANG": "C.UTF-8"}
    for k in ("CONFIG", "DATA", "STATE", "CACHE", "RUNTIME"):
        d = work / k.lower()
        d.mkdir(mode=0o700)
        env[f"XDG_{k}_HOME" if k != "RUNTIME" else "XDG_RUNTIME_DIR"] = str(d)
    source_x, source = launch()
    stack.callback(stop, source_x)
    viewer_x, viewer = launch()
    stack.callback(stop, viewer_x)
    origin, screen = display.Display(source), display.Display(viewer)
    stack.callback(origin.close)
    stack.callback(screen.close)
    root = origin.screen().root
    def call(on, *args):
        return subprocess.run(args, env=env | {"DISPLAY": on}, check=True,
                              capture_output=True, text=True, timeout=15).stdout.strip()
    def send(*args):
        return call(viewer, "xdotool", *args)
    def start(name, on, *args):
        log = work / f"{name}.log"
        stream = stack.enter_context(log.open("wb"))
        p = subprocess.Popen([binary, *args], env=env | {"DISPLAY": on},
                             stdin=subprocess.DEVNULL, stdout=stream, stderr=stream)
        stack.callback(stop, p)
        return p, log
    specs = {
        "LEFT": (0, 0, 600, 800, 0x185899, "600/160x800/210+0+0", "screen"),
        "RIGHT": (640, 140, 640, 500, 0x9e3529, "640/170x500/130+640+140", "none"),
    }
    windows = {}
    for label, (x, y, w, h, color, geometry, output) in specs.items():
        call(source, "xrandr", "--setmonitor", label, geometry, output)
        dummy = root.create_window(x, y, w, h, 0, origin.screen().root_depth,
                                   X.InputOutput, X.CopyFromParent, background_pixel=color,
                                   event_mask=X.ButtonPressMask | X.KeyPressMask)
        dummy.set_wm_name(f"Private {label} target")
        dummy.map()
        windows[label] = dummy
    listing = call(source, "xrandr", "--listactivemonitors")
    for label, (_, _, _, _, _, geometry, _) in specs.items():
        assert any(label in line and geometry in line for line in listing.splitlines()), listing
    origin.sync()
    key = str(work / "desk.key")
    call(source, binary, "keygen", "--output", key)
    host, host_log = start("host", source, "host", "--listen", "127.0.0.1:0",
                           "--key-file", key, "--capture-source", "root", "--share-all-monitors",
                           "--allow-input")
    endpoint = wait_for("direct private TCP endpoint", lambda: re.search(
        r"listening on (127\.0\.0\.1:\d+)", host_log.read_text(errors="replace")), host)[1]
    client, client_log = start("client", viewer, "connect", endpoint, "--grab-input",
                               "--seamless-input=click", "--window-size", "640x480", "--jpeg",
                               "--key-file", key)
    wait_for("direct connection", lambda: "connected;" in client_log.read_text(errors="replace"), host, client)
    def viewer_id():
        found = subprocess.run(["xdotool", "search", "--onlyvisible", "--name", "JWM Remote"],
                               env=env | {"DISPLAY": viewer}, capture_output=True, text=True, timeout=3)
        return found.stdout.strip() if found.returncode == 0 else None
    wid = wait_for("viewer window", viewer_id, host, client)
    assert wid.isdigit(), wid
    surface = screen.create_resource_object("window", int(wid))
    send("windowfocus", "--sync", wid)
    def expect(label):
        wait_for(f"presented title {label}", lambda: f" | source {label}" in send("getwindowname", wid), host, client)
        if label in specs:
            def pixels():
                geo = surface.get_geometry()
                b, g, r = surface.get_image(geo.width // 2, geo.height // 2, 1, 1, X.ZPixmap, 0xffffff).data[:3]
                return b > r + 50 if label == "LEFT" else r > b + 50
            wait_for(f"frame pixels {label}", pixels, host, client)

    input_events = []
    def queued_input():
        while origin.pending_events():
            event = origin.next_event()
            if event.type == X.MappingNotify:
                # XTEST/keysym setup may update the keymap. It is not input.
                origin.refresh_keyboard_mapping(event)
            else:
                input_events.append(event)
        return input_events

    def receipt(label):
        geo = surface.get_geometry()
        local = (geo.width // 2, geo.height // 2)
        send("mousemove", "--window", wid, *map(str, local), "click", "1")
        wait_for(f"one click on {label}", queued_input, host, client)
        press = input_events.pop(0)
        x, y, w, h, *_ = specs[label]
        expected = (x + w // 2, y + h // 2)
        point = (press.root_x, press.root_y)
        assert press.type == X.ButtonPress and press.window.id == windows[label].id, (label, press)
        assert max(abs(a - b) for a, b in zip(point, expected)) <= 3, (label, point, expected)
        windows[label].set_input_focus(X.RevertToParent, X.CurrentTime)
        origin.sync()
        send("key", "a")
        wait_for(f"one key on {label}", queued_input, host, client)
        k = input_events.pop(0)
        assert k.type == X.KeyPress and k.window.id == windows[label].id, (label, k)
        assert k.detail == origin.keysym_to_keycode(XK.string_to_keysym("a")), (label, k)
        assert k.state & (X.ShiftMask | X.Mod4Mask) == 0, (label, "stale modifiers", k)
        origin.sync()
        assert not queued_input(), f"{label}: unexpected second event"
        print(f"Direct offset display {label}: correct pixels, one target click {point} near {expected}, one exact a key.", flush=True)

    expect("LEFT")
    receipt("LEFT")
    send("mousemove", "--window", wid, str(surface.get_geometry().width // 2), "2", "sleep", "0.1", "click", "1")
    wait_for("local display menu", lambda: any(c.get_attributes().map_state == X.IsViewable
             and c.get_geometry().height > 100 for c in surface.query_tree().children), host, client)
    send("mousemove", "--window", wid, "300", "96", "click", "1")
    expect("RIGHT")
    origin.sync()
    assert not queued_input(), "menu click leaked a dummy host event"
    receipt("RIGHT")
    # Modifiers typed while forwarding is active precede recognition of the R
    # press. Switch handling must keep the action local and release all state.
    allowed_mods = {origin.keysym_to_keycode(XK.string_to_keysym(name)): name
                    for name in ("Super_L", "Shift_L")}
    assert len(allowed_mods) == 2 and 0 not in allowed_mods
    action_key = origin.keysym_to_keycode(XK.string_to_keysym("r"))
    assert action_key and action_key not in allowed_mods

    def neutral():
        keys = origin.query_keymap()
        return all((keys[k // 8] & (1 << (k % 8))) == 0 for k in (*allowed_mods, action_key))

    def observe_shortcut(label):
        send("key", "super+shift+r")
        expect(label)
        wait_for(f"host key state neutral after {label}", neutral, host, client)
        origin.sync()
        actual = list(queued_input())
        input_events.clear()
        keys = [(e.type, e.detail, allowed_mods.get(e.detail, "unexpected"))
                if e.type == X.KeyPress else str(e) for e in actual]
        print(f"Switch shortcut into {label}: dummy host events {keys}; host key state neutral.", flush=True)
        assert all(e.type == X.KeyPress and e.detail in allowed_mods for e in actual), actual

    observe_shortcut("Whole desktop")
    observe_shortcut("LEFT")
    receipt("LEFT")
    print("Direct private X11 offset display switching, local menu isolation and bidirectional input passed.")
