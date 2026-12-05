"""Exercise the public chooser against a private X11/D-Bus JWM profile."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import time
from urllib.parse import unquote, urlsplit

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

    def one(case, method, expected=None, name=None, cancel=False):
        print("request", case, flush=True)
        title = "JWM test chooser " + case
        options = {
            "handle_token": GLib.Variant("s", "proof_" + case.replace("-", "_")),
            "current_folder": GLib.Variant("ay", os.fsencode(corpus) + b"\0"),
        }
        if name is not None:
            options["current_name"] = GLib.Variant("s", name)
        handle, = call(DEST, PATH, CHOOSER, method, GLib.Variant("(ssa{sv})", ("", title, options)), "(o)")
        window = wait(lambda: x11_title(title), case + " dialog")
        gtk_pid = bus_lookup("GetConnectionUnixProcessID", GTK, "(u)")
        assert run("xdotool", "getwindowpid", window, capture_output=True, text=True).stdout.strip() == str(gtk_pid)
        run("xdotool", "windowfocus", "--sync", window)
        run("import", "-window", window, str(out / (case + ".png")), stdout=subprocess.DEVNULL)
        if cancel:
            xkey(window, "Escape")
        elif method == "OpenFile":
            xkey(window, "ctrl+l")
            run("xclip", "-selection", "clipboard", "-in", input=os.fsencode(expected),
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            xkey(window, "ctrl+v")
            xkey(window, "Return")
        else:
            xkey(window, "Return")
        code, result = wait(lambda: responses.get(handle, [None])[0], case + " response")
        wait(lambda: True if x11_title(title) is None else None, case + " dialog closed")
        [actual] = responses[handle]
        assert actual == (code, result)
        uris = result.get("uris", [])
        receipt = {"case": case, "method": method, "status": code, "uris": uris, "gtk_pid": gtk_pid,
                   "window": window, "broker_pid": broker_pid}
        if cancel:
            assert code == 1 and not uris, receipt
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
        one("open-cancel", "OpenFile", cancel=True)
        one("save", "SaveFile", saved, saved.name)
        one("save-cancel", "SaveFile", name=cancelled.name, cancel=True)
        assert not cancelled.exists() and decoy.read_bytes() == b"do not select this file\n"
    finally:
        connection.signal_unsubscribe(subscription)


if __name__ == "__main__":
    main()
