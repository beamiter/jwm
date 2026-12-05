"""Exercise the public chooser against a private X11/D-Bus JWM profile."""
import hashlib
import json
import os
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
    saved = corpus / "另存为 % proof.txt"
    cancelled = corpus / "取消另存为.txt"
    connection = Gio.bus_get_sync(Gio.BusType.SESSION, None)

    def call(dest, obj, interface, name, params, result):
        return connection.call_sync(dest, obj, interface, name, params, GLib.VariantType.new(result),
                                    Gio.DBusCallFlags.NONE, 4000, None).unpack()

    def bus_lookup(method, name, kind):
        return call(DBUS, "/org/freedesktop/DBus", DBUS, method, GLib.Variant("(s)", (name,)), kind)[0]

    assert bus_lookup("GetConnectionUnixProcessID", DEST, "(u)") == broker_pid
    owner = bus_lookup("GetNameOwner", DEST, "(s)")
    responses = {}

    def response(_conn, _sender, path, _interface, _signal, value, _data):
        responses.setdefault(path, []).append(value.unpack())

    subscription = connection.signal_subscribe(owner, REQUEST, "Response", None, None,
                                               Gio.DBusSignalFlags.NONE, response, None)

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

    def one(case, method, expected=None, name=None, dismiss=None):
        print("request", case, flush=True)
        title = "JWM test chooser " + case
        options = {
            "handle_token": GLib.Variant("s", "proof_" + case.replace("-", "_")),
            "current_folder": GLib.Variant("ay", os.fsencode(corpus) + b"\0"),
        }
        if method == "SaveFile":
            options["accept_label"] = GLib.Variant("s", "JWM test save")
        if name is not None:
            options["current_name"] = GLib.Variant("s", name)
        handle, = call(DEST, PATH, CHOOSER, method, GLib.Variant("(ssa{sv})", ("", title, options)), "(o)")
        window = wait(lambda: x11_title(title), case + " dialog")
        gtk_pid = bus_lookup("GetConnectionUnixProcessID", GTK, "(u)")
        assert run("xdotool", "getwindowpid", window, capture_output=True, text=True).stdout.strip() == str(gtk_pid)
        # The portal creates a real modal dialog, but this isolated X server
        # has no WM. GTK can initially place its decorated frame off screen.
        run("xdotool", "windowsize", window, "960", "680")
        run("xdotool", "windowmove", window, "56", "64")
        assert wait(lambda: fully_visible(window), case + " unclipped window")
        run("xdotool", "windowfocus", "--sync", window)
        run("import", "-window", window, str(out / (case + ".png")), stdout=subprocess.DEVNULL)
        if dismiss == "button":
            click_button(title, "Cancel", window, gtk_pid)
        elif dismiss == "escape":
            xkey(window, "Escape")
        elif method == "OpenFile":
            xkey(window, "ctrl+l")
            run("xclip", "-selection", "clipboard", "-in", input=os.fsencode(expected),
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            xkey(window, "ctrl+v")
            xkey(window, "Return")
        else:
            click_button(title, "JWM test save", window, gtk_pid)
        code, result = wait(lambda: responses.get(handle, [None])[0], case + " response")
        wait(lambda: True if x11_title(title) is None else None, case + " dialog closed")
        [actual] = responses[handle]
        assert actual == (code, result)
        uris = result.get("uris", [])
        receipt = {"case": case, "method": method, "status": code, "uris": uris, "gtk_pid": gtk_pid,
                   "window": window, "broker_pid": broker_pid}
        if dismiss is not None:
            receipt["dismissal"] = dismiss
            # The Cancel button denotes cancellation. GTK may deliver Esc as
            # either a cancellation or a window close; neither can grant a URI.
            expected_codes = (1,) if dismiss == "button" else (1, 2)
            assert code in expected_codes and not uris, receipt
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
        with (out / "native-chooser.jsonl").open("a", encoding="utf-8") as f:
            f.write(json.dumps(receipt, ensure_ascii=False) + "\n")
        print(json.dumps(receipt, ensure_ascii=False), flush=True)

    try:
        one("open", "OpenFile", chosen)
        one("open-cancel", "OpenFile", dismiss="button")
        one("open-dismiss", "OpenFile", dismiss="escape")
        one("save", "SaveFile", saved, saved.name)
        one("save-cancel", "SaveFile", name=cancelled.name, dismiss="button")
        assert not cancelled.exists() and decoy.read_bytes() == b"do not select this file\n"
    finally:
        connection.signal_unsubscribe(subscription)


if __name__ == "__main__":
    main()
