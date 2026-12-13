"""Exercise the public chooser against a private X11/D-Bus JWM profile."""
import hashlib
import json
import os
import re
from pathlib import Path
import subprocess
import sys
import time
from urllib.parse import unquote, urlsplit

import pyatspi
from gi.repository import Gio, GLib

DEST = "org.freedesktop.portal.Desktop"
PATH = "/org/freedesktop/portal/desktop"
CHOOSER = "org.freedesktop.portal.FileChooser"
REQUEST = "org.freedesktop.portal.Request"
GTK = "org.freedesktop.impl.portal.desktop.gtk"
DBUS = "org.freedesktop.DBus"


def wait(probe, label, seconds=9):
    limit = time.monotonic() + seconds
    context = GLib.MainContext.default()
    while time.monotonic() < limit:
        while context.pending():
            context.iteration(False)
        value = probe()
        if value is not None:
            return value
        time.sleep(0.03)
    raise RuntimeError("timed out waiting for " + label)


def run(*args, **kwargs):
    return subprocess.run(args, timeout=4, check=True, **kwargs)


def main():
    root, out, broker_str = sys.argv[1:]
    root, out, broker_pid = Path(root).resolve(), Path(out).resolve(), int(broker_str)
    assert os.environ["DISPLAY"] == os.environ["JWM_CHOOSER_PRIVATE_DISPLAY"]
    assert os.environ.get("DBUS_SESSION_BUS_ADDRESS")
    for var in ("HOME", "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME", "XDG_DESKTOP_PORTAL_DIR"):
        assert Path(os.environ[var]).resolve().is_relative_to(root)
    corpus = root / "chooser fixture"
    corpus.mkdir()
    chosen = corpus / "交接 % proof.txt"
    payload = "selected portal contents\n".encode()
    chosen.write_bytes(payload)
    decoy = corpus / "交接 % proof copy.txt"
    decoy.write_bytes(b"do not select this file\n")
    second = corpus / "资料 β % final.txt"
    second_payload = "second selected portal payload β\\n".encode()
    second.write_bytes(second_payload)
    saved = corpus / "另存为 % proof.txt"
    cancelled = corpus / "取消另存为.txt"
    multi_root = root / "multiple fixture"
    multi_root.mkdir()
    multi_files = (multi_root / chosen.name, multi_root / second.name)
    multi_files[0].write_bytes(payload)
    multi_files[1].write_bytes(second_payload)
    (multi_root / "000 unrelated.txt").write_bytes(b"unselected decoy\n")
    connection = Gio.bus_get_sync(Gio.BusType.SESSION, None)

    def call(dest, obj, interface, name, params, result):
        return connection.call_sync(dest, obj, interface, name, params, GLib.VariantType.new(result),
                                    Gio.DBusCallFlags.NONE, 4000, None).unpack()

    def bus_lookup(method, name, kind):
        return call(DBUS, "/org/freedesktop/DBus", DBUS, method, GLib.Variant("(s)", (name,)), kind)[0]

    assert bus_lookup("GetConnectionUnixProcessID", DEST, "(u)") == broker_pid
    owner = bus_lookup("GetNameOwner", DEST, "(s)")
    client = Path(os.environ["JWM_QT_CHOOSER_PROBE"]).resolve(strict=True)
    assert os.environ["QT_QPA_PLATFORMTHEME"] == "xdgdesktopportal"
    monitor_path = out / "qt-chooser-dbus.log"
    monitor_file = monitor_path.open("wb")
    monitor = subprocess.Popen(("stdbuf", "-oL", "dbus-monitor", "--session",
        "type='method_call',interface='org.freedesktop.portal.FileChooser'",
        "type='signal',interface='org.freedesktop.portal.Request',member='Response'"),
        stdout=monitor_file, stderr=monitor_file)
    active = None
    wait(lambda: monitor_path.stat().st_size > 0 and monitor.poll() is None,
         "private D-Bus monitor ready")

    def x11_title(title):
        p = subprocess.run(("xdotool", "search", "--onlyvisible", "--name", "^" + title + "$"),
                           timeout=3, check=False, capture_output=True, text=True)
        windows = p.stdout.splitlines()
        assert len(windows) <= 1
        return windows[0] if windows else None

    def xkey(window, *keys):
        assert run("xdotool", "getwindowfocus", capture_output=True, text=True).stdout.strip() == window
        run("xdotool", "key", "--clearmodifiers", *keys)

    screen_w, screen_h = map(int, run("xdotool", "getdisplaygeometry",
                                      capture_output=True, text=True).stdout.split())

    def window_rect(window):
        rect = run("xdotool", "getwindowgeometry", "--shell", window,
                   capture_output=True, text=True).stdout.splitlines()
        dims = dict(line.split("=", 1) for line in rect if "=" in line)
        return tuple(int(dims[key]) for key in ("X", "Y", "WIDTH", "HEIGHT"))

    def fully_visible(window):
        x, y, w, h = window_rect(window)
        return (x, y, w, h) if 0 <= x < x + w <= screen_w and 0 <= y < y + h <= screen_h else None

    def click_button(title, label, window, gtk_pid):
        def shown_button():
            frontier = [(node, False) for node in pyatspi.Registry.getDesktop(0)
                        if node.get_process_id() == gtk_pid]
            matches = []
            for _ in range(2000):
                if not frontier:
                    break
                node, in_dialog = frontier.pop()
                if node is None:
                    continue
                in_dialog = in_dialog or node.name == title
                if in_dialog and node.getRole() == pyatspi.ROLE_PUSH_BUTTON and node.name == label:
                    states = node.getState()
                    if states.contains(pyatspi.STATE_SHOWING) and states.contains(pyatspi.STATE_SENSITIVE):
                        x, y, width, height = node.queryComponent().getExtents(pyatspi.DESKTOP_COORDS)
                        if width > 0 and height > 0:
                            matches.append((x + width // 2, y + height // 2))
                frontier.extend((child, in_dialog) for child in node)
            assert not frontier, "dialog accessibility tree exceeds fixture bound"
            assert len(matches) <= 1
            return matches[0] if matches else None

        cx, cy = wait(shown_button, title + " " + label + " button")
        x, y, width, height = wait(lambda: fully_visible(window), title + " visible bounds")
        assert x <= cx < x + width and y <= cy < y + height
        assert 0 <= cx < screen_w and 0 <= cy < screen_h
        print(f"XTEST {label!r} at {(cx, cy)} in {(x, y, width, height)}", flush=True)
        assert run("xdotool", "getwindowfocus", capture_output=True, text=True).stdout.strip() == window
        run("xdotool", "mousemove", str(cx), str(cy), "click", "1")

    def click_exact_files(title, window, gtk_pid, files, bounds):
        def hit(name):
            def find():
                root = pyatspi.Registry.getDesktop(0)
                frontier = [(node, False) for node in root if node.get_process_id() == gtk_pid]
                matches = []
                for _ in range(2500):
                    if not frontier:
                        break
                    node, in_dialog = frontier.pop()
                    if node is None:
                        continue
                    in_dialog = in_dialog or node.name == title
                    if in_dialog and node.name == name and node.getRole() in (
                            pyatspi.ROLE_TABLE_CELL, pyatspi.ROLE_LIST_ITEM):
                        state = node.getState()
                        if state.contains(pyatspi.STATE_SHOWING):
                            x, y, w, h = node.queryComponent().getExtents(pyatspi.DESKTOP_COORDS)
                            if w > 0 and h > 0:
                                matches.append((node, (x + w // 2, y + h // 2)))
                    frontier.extend((child, in_dialog) for child in node)
                assert not frontier, "multi-select accessibility tree exceeds fixture bound"
                assert len(matches) <= 1, f"duplicate visible exact file cells: {name}"
                return matches[0] if matches else None
            return wait(find, "visible exact file cell " + name)

        x, y, width, height = bounds
        def selected(path):
            node, _ = hit(path.name)
            return True if any(item is not None and item.getState().contains(pyatspi.STATE_SELECTED)
                               for item in (node, node.parent)) else None

        def snapshot(stage):
            run("import", "-window", window, str(out / (title.replace(" ", "-") + "-" + stage + ".png")),
                stdout=subprocess.DEVNULL)
        initial = files[0] if len(files) == 1 else files[0].parent / "000 unrelated.txt"
        if len(files) == 2:
            # Directory navigation selects the first row asynchronously.
            # Wait for that exact native selection instead of racing it.
            wait(lambda: selected(initial), "new directory's default decoy selected")
        node, (_, cy) = hit(initial.name)
        cell_x, _, cell_w, cell_h = node.queryComponent().getExtents(pyatspi.DESKTOP_COORDS)
        cx = cell_x + min(24, cell_w // 2)
        assert x <= cx < x + width and y <= cy < y + height
        assert run("xdotool", "getwindowfocus", capture_output=True, text=True).stdout.strip() == window
        run("xdotool", "mousemove", str(cx), str(cy), "sleep", "0.12", "click", "1")
        snapshot("after-single-click")
        wait(lambda: selected(initial), "exact selected file " + initial.name)
        if len(files) == 2:
            _, (_, first_y) = hit(files[0].name)
            _, (_, other_y) = hit(files[1].name)
            assert 0 < first_y - cy <= cell_h + 6
            assert 0 < other_y - first_y <= cell_h + 6
            xkey(window, "Down")
            snapshot("after-native-down")
            wait(lambda: selected(files[0]) and not selected(initial), "first exact row, decoy cleared")
            xkey(window, "shift+Down")
            snapshot("after-native-range")
        else:
            assert len(files) == 1
        for path in files:
            wait(lambda: selected(path), "all previously selected files remain selected " + path.name)
        print("XTEST exact selection " + json.dumps([p.name for p in files], ensure_ascii=False), flush=True)

    def one(case, method, expected=None, name=None, dismiss=None, multiple=False):
        print("request", case, flush=True)
        title = "JWM test chooser " + case
        nonlocal active
        assert active is None
        mode = "save" if method == "SaveFile" else ("multiple" if multiple else "open")
        location = multi_root if multiple else corpus
        label = "JWM test save" if method == "SaveFile" else ("JWM test open both" if multiple else "JWM test open")
        before = monitor_path.stat().st_size
        active = subprocess.Popen((str(client), mode, title, str(location), name or "", label),
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        window = wait(lambda: x11_title(title), case + " GTK portal dialog")
        actual_pid = run("xdotool", "getwindowpid", window, capture_output=True, text=True).stdout.strip()
        run("import", "-window", window, str(out / (case + "-initial.png")), stdout=subprocess.DEVNULL)
        (out / (case + "-ownership.json")).write_text(json.dumps({
            "qt_pid": active.pid, "chooser_pid": actual_pid,
        }))
        def qt_call():
            data = monitor_path.read_bytes()[before:].decode(errors="strict")
            calls = re.findall(r"sender=(:[0-9.]+) -> destination=[^ ]+ .*?"
                               r"interface=org\.freedesktop\.portal\.FileChooser; member=(OpenFile|SaveFile)", data)
            if not calls:
                return None
            assert len(calls) == 1 and calls[0][1] == method, calls
            return calls[0][0]
        sender = wait(qt_call, case + " observed Qt D-Bus method")
        assert bus_lookup("GetConnectionUnixProcessID", sender, "(u)") == active.pid
        caller_pid = active.pid
        gtk_pid = bus_lookup("GetConnectionUnixProcessID", GTK, "(u)")
        assert run("xdotool", "getwindowpid", window, capture_output=True, text=True).stdout.strip() == str(gtk_pid)
        # The portal creates a real modal dialog, but this isolated X server
        # has no WM. GTK can initially place its decorated frame off screen.
        run("xdotool", "windowsize", window, "960", "680")
        run("xdotool", "windowmove", window, "56", "64")
        bounds = wait(lambda: fully_visible(window), case + " unclipped window")
        run("xdotool", "windowfocus", "--sync", window)
        run("import", "-window", window, str(out / (case + ".png")), stdout=subprocess.DEVNULL)
        if method == "OpenFile" and (dismiss is None or multiple):
            # Qt 6.4 sends initial folder only for SaveFile. Navigate via
            # GTK, prove exact visible row identities, then click accept.
            xkey(window, "ctrl+l")
            time.sleep(.15)
            run("xclip", "-selection", "clipboard", "-in", input=os.fsencode(str(location) + "/"),
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            xkey(window, "ctrl+v")
            time.sleep(.15)
            xkey(window, "Return")
            click_exact_files(title, window, gtk_pid, expected if multiple else (expected,), bounds)
            run("import", "-window", window, str(out / (case + "-selected.png")), stdout=subprocess.DEVNULL)
        if dismiss == "button":
            click_button(title, "Cancel", window, gtk_pid)
        elif dismiss == "escape":
            xkey(window, "Escape")
        else:
            click_button(title, label, window, gtk_pid)
        try:
            stdout, stderr = active.communicate(timeout=9)
        except subprocess.TimeoutExpired:
            if x11_title(title) == window:
                run("import", "-window", window, str(out / (case + "-timed-out.png")), stdout=subprocess.DEVNULL)
            raise
        assert active.returncode == 0, (active.returncode, stderr)
        active = None
        actual = json.loads(stdout)
        assert type(actual["accepted"]) is bool
        code = 0 if actual["accepted"] else 1
        uris = actual["urls"]

        def receipt_code():
            data = monitor_path.read_bytes()[before:].decode(errors="strict")
            tokens = re.findall(r'string "handle_token"\s+variant\s+string "([A-Za-z0-9_]+)"', data)
            assert len(tokens) == 1, tokens
            response_path = "/org/freedesktop/portal/desktop/request/" + sender[1:].replace(".", "_") + "/" + tokens[0]
            responses = re.findall(
                rf"^signal [^\n]*sender={re.escape(owner)} -> destination={re.escape(sender)} "
                rf"[^\n]*path={re.escape(response_path)}; interface=org\.freedesktop\.portal\.Request; member=Response\n"
                r"\s+uint32 ([0-9]+)", data, re.MULTILINE)
            assert len(responses) <= 1, responses
            return (int(responses[0]),) if responses else None

        portal_code, = wait(receipt_code, case + " matched broker response")
        expected_codes = ((1, 2) if dismiss == "escape" else (1,)) if dismiss is not None else (0,)
        assert portal_code in expected_codes and actual["accepted"] == (portal_code == 0)
        wait(lambda: True if x11_title(title) is None else None, case + " dialog closed")
        receipt = {"case": case, "method": method, "status": code, "uris": uris, "gtk_pid": gtk_pid,
                   "window": window, "broker_pid": broker_pid, "multiple": multiple,
                   "qt_pid": caller_pid, "qt_sender": sender, "qt_version": actual["qt_version"],
                   "portal_response_code": portal_code}
        if dismiss is not None:
            receipt["dismissal"] = dismiss
            # The Cancel button denotes cancellation. GTK may deliver Esc as
            # either a cancellation or a window close; neither can grant a URI.
            expected_codes = (1,) if dismiss == "button" else (1, 2)
            assert code in expected_codes and not uris, receipt
        elif multiple:
            assert code == 0 and len(uris) == len(expected), receipt
            mapped = {}
            for raw in uris:
                uri = urlsplit(raw)
                assert uri.scheme == "file" and uri.netloc in ("", "localhost") and not uri.query and not uri.fragment
                path = Path(unquote(uri.path, errors="strict"))
                assert path.parent == location and path in expected and path not in mapped, receipt
                data = path.read_bytes()
                assert data == (payload if path == multi_files[0] else second_payload)
                mapped[path] = hashlib.sha256(data).hexdigest()
            assert set(mapped) == set(expected)
            receipt["selected_sha256"] = {p.name: digest for p, digest in mapped.items()}
        else:
            assert code == 0 and len(uris) == 1, receipt
            uri = urlsplit(uris[0])
            assert uri.scheme == "file" and uri.netloc in ("", "localhost") and not uri.query and not uri.fragment
            path = Path(unquote(uri.path, errors="strict"))
            assert path == expected and path.parent == corpus, receipt
            if method == "OpenFile":
                assert path.read_bytes() == payload
                receipt["sha256"] = hashlib.sha256(path.read_bytes()).hexdigest()
            else:
                assert not path.exists(), "chooser should return the destination, not write the document"
                with path.open("xb") as f:
                    f.write(payload)
                assert path.read_bytes() == payload
                receipt["caller_write_sha256"] = hashlib.sha256(path.read_bytes()).hexdigest()
        with (out / "qt-native-chooser.jsonl").open("a", encoding="utf-8") as f:
            f.write(json.dumps(receipt, ensure_ascii=False) + "\n")
        print(json.dumps(receipt, ensure_ascii=False), flush=True)

    try:
        one("open", "OpenFile", chosen)
        one("open-cancel", "OpenFile", dismiss="button")
        one("open-dismiss", "OpenFile", dismiss="escape")
        one("save", "SaveFile", saved, saved.name)
        one("save-cancel", "SaveFile", name=cancelled.name, dismiss="button")
        one("open-multiple", "OpenFile", multi_files, multiple=True)
        one("open-multiple-cancel", "OpenFile", multi_files, dismiss="button", multiple=True)
        assert not cancelled.exists() and decoy.read_bytes() == b"do not select this file\n"
    finally:
        if active is not None and active.poll() is None:
            active.kill()
            active.wait(timeout=3)
        monitor.terminate()
        monitor.wait(timeout=3)
        monitor_file.close()


if __name__ == "__main__":
    main()
