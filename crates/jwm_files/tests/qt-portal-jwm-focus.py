"""Owned Wayland-only Qt caller, real portal and native focus return."""
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import select
import subprocess
import sys
from urllib.parse import unquote, urlsplit

import pyatspi
from gi.repository import Gio, GLib

here = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("chooser_support", here / "portal-chooser-native-wayland.py")
support = importlib.util.module_from_spec(spec)
spec.loader.exec_module(support)
fixture, wait, one, nodes, accessible = support.fixture, support.wait, support.one, support.nodes, support.accessible


def next_receipt(process, phase):
    assert select.select([process.stdout], [], [], 9)[0], f"Qt receipt missing: {phase}"
    raw = process.stdout.readline()
    record = json.loads(raw)
    assert record["phase"] == phase and record["platform"].startswith("wayland"), record
    return record


def main(root, out, broker, probe, *, seat_context):
    assert os.geteuid() != 0
    assert not any(os.environ.get(k) for k in ("DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "SWAYSOCK"))
    assert all(Path(os.environ[k]).resolve().is_relative_to(root)
               for k in ("HOME", "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME", "XDG_DESKTOP_PORTAL_DIR"))
    corpus = root / "Qt Wayland fixture"
    corpus.mkdir()
    payload = "Qt Wayland exact save β\n".encode()
    probe = Path(probe).resolve(strict=True)
    with seat_context(root, "wayland") as seat:
        fixture.verify_owned_socket(seat.wayland, seat.owner)
        assert hasattr(seat, "key_after_browser_focus"), "nested JWM seat must provide real outer-window input"
        client_env = {**os.environ, "QT_QPA_PLATFORM": "wayland", "QT_QPA_PLATFORMTHEME": "xdgdesktopportal", "WAYLAND_DEBUG": "client"}
        fixture.run("dbus-update-activation-environment", "WAYLAND_DISPLAY", "GDK_BACKEND",
                    "XDG_CURRENT_DESKTOP", "XDG_CONFIG_HOME", "XDG_DATA_HOME",
                    "XDG_RUNTIME_DIR", "XDG_DESKTOP_PORTAL_DIR", "NO_AT_BRIDGE")
        assert pyatspi.Registry.getDesktop(0) is not None
        wire_path = out / "qt-wayland-wire.log"
        with (out / "broker.log").open("wb") as log, wire_path.open("wb") as wire:
            service = subprocess.Popen([str(broker), "--verbose"], stdout=log, stderr=log)
            monitor = subprocess.Popen(("stdbuf", "-oL", "dbus-monitor", "--session",
                "type='method_call',interface='org.freedesktop.portal.FileChooser'",
                "type='signal',interface='org.freedesktop.portal.Request',member='Response'"),
                stdout=wire, stderr=wire)
            try:
                bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)

                def lookup(name, method, result):
                    try:
                        return bus.call_sync(support.DBUS, "/org/freedesktop/DBus", support.DBUS, method,
                            GLib.Variant("(s)", (name,)), GLib.VariantType.new(result),
                            Gio.DBusCallFlags.NONE, 4000, None).unpack()[0]
                    except GLib.Error:
                        return None

                key = "GetConnectionUnixProcessID"
                assert wait(lambda: lookup(support.DEST, key, "(u)") == service.pid, "private broker PID")
                owner = lookup(support.DEST, "GetNameOwner", "(s)")
                assert owner and service.poll() is None
                wait(lambda: wire_path.stat().st_size > 0 and monitor.poll() is None, "monitor ownership")

                def native_window(pid, title):
                    return one(n for n in nodes(seat.message("-t", "get_tree"))
                               if n.get("pid") == pid and n.get("name") == title and n.get("app_id") is not None)

                for action, leaf in (("save", "另存为 β % proof.txt"), ("cancel", "取消 β proof.txt")):
                    title = f"JWM Qt native Wayland caller {action}"
                    chooser_title = f"JWM Qt native Wayland save {action}"
                    result_path = corpus / leaf
                    before = wire_path.stat().st_size
                    with (out / f"{action}.qt.stderr").open("wb") as err:
                        client = subprocess.Popen((str(probe), "save", title, chooser_title,
                                                  str(corpus), leaf), stdout=subprocess.PIPE,
                                                  stderr=err, bufsize=0, env=client_env)
                        try:
                            original = wait(lambda: (n := native_window(client.pid, title)) and n["focused"] and n,
                                            "real Qt parent initially focused")
                            fixture.verify_owned_socket(seat.wayland, seat.owner)
                            seat.screenshot(str(out / f"{action}-caller-initial.png"))
                            next_receipt(client, "caller-ready")
                            seat.key_after_browser_focus("k")
                            next_receipt(client, "open-key")

                            def qt_call():
                                wire_data = wire_path.read_bytes()[before:].decode()
                                calls = re.findall(r"sender=(:[0-9.]+) -> destination=[^ ]+ .*?"
                                                   r"interface=org\.freedesktop\.portal\.FileChooser; member=SaveFile",
                                                   wire_data)
                                sender = one(calls)
                                return sender if sender and lookup(sender, key, "(u)") == client.pid else None

                            sender = wait(qt_call, "one actual Qt SaveFile portal call")
                            pid = wait(lambda: lookup(support.GTK, key, "(u)"), "real GTK backend PID")
                            assert len({pid, client.pid, service.pid}) == 3
                            dialog = wait(lambda: native_window(pid, chooser_title), "native GTK portal surface")

                            def button():
                                root_node = one(n for n in pyatspi.Registry.getDesktop(0) if n.get_process_id()==pid)
                                window = one(n for n in accessible(root_node) if n.name==chooser_title and n.getRole() in
                                             (pyatspi.ROLE_DIALOG, pyatspi.ROLE_FRAME, pyatspi.ROLE_WINDOW,
                                              getattr(pyatspi, "ROLE_FILE_CHOOSER", -1)))
                                label = "JWM verify chosen file" if action == "save" else "Cancel"
                                return one(n for n in accessible(window) if n.name == label
                                           and n.getRole() == pyatspi.ROLE_PUSH_BUTTON
                                           and n.getState().contains(pyatspi.STATE_SHOWING)
                                           and n.getState().contains(pyatspi.STATE_SENSITIVE))

                            control = wait(button, "exact visible GTK confirm or cancel control")
                            focused = bool(wait(lambda: (n:=native_window(pid, chooser_title)) and n["focused"],
                                                "native modal chooser focused"))
                            seat.screenshot(str(out / f"{action}-dialog.png"))
                            acts = control.queryAction()
                            index, = [i for i in range(acts.nActions) if acts.getName(i) in ("click","press")]
                            assert acts.doAction(index)
                            closed = next_receipt(client, "closed")
                            assert closed["accepted"] == (action == "save")
                            bus_fragment = wire_path.read_bytes()[before:].decode()
                            token, = re.findall(r'string "handle_token"\s+variant\s+string "([A-Za-z0-9_]+)"', bus_fragment)
                            path = "/org/freedesktop/portal/desktop/request/" + sender[1:].replace(".", "_") + "/" + token

                            def monitor_response():
                                codes = re.findall(rf"^signal [^\n]*sender={re.escape(owner)} -> destination={re.escape(sender)} "
                                                  rf"[^\n]*path={re.escape(path)}; interface=org\.freedesktop\.portal\.Request; member=Response\n"
                                                  r"\s+uint32 ([0-9]+)", wire_path.read_bytes()[before:].decode(), re.MULTILINE)
                                assert len(codes) <= 1, codes
                                return codes or None

                            # The Qt client and the monitor receive events on different
                            # bus connections. The client can finish before the monitor
                            # has flushed the matching response to its artifact.
                            [portal_code] = wait(monitor_response, "exact monitored Qt portal response", seconds=4)
                            assert portal_code == ("0" if action == "save" else "1"), portal_code
                            assert not result_path.exists(), "chooser already wrote a file"
                            if action == "save":
                                raw, = closed["urls"]
                                uri = urlsplit(raw)
                                assert uri.scheme == "file" and not (uri.netloc or uri.query or uri.fragment)
                                assert Path(unquote(uri.path, errors="strict")) == result_path
                                with result_path.open("xb") as f:
                                    f.write(payload)
                                assert result_path.read_bytes() == payload
                            else:
                                assert not closed["urls"]
                            receipt = {"case": action,"qt_pid":client.pid,"gtk_pid":pid,"broker_pid":service.pid,
                                       "original_window":original["id"],"dialog_window":dialog["id"],
                                       "focused_dialog":focused,"exact_path_or_cancel":True,
                                       "portal_response_code":int(portal_code),
                                       "caller_sha256":hashlib.sha256(payload).hexdigest() if action=="save" else None}
                            with (out/"qt-wayland-results.jsonl").open("a") as f:
                                print(json.dumps({**receipt,"phase":"portal"},ensure_ascii=False),file=f)
                            # Never force focus after the portal closes: prove
                            # ordinary compositor return before issuing the key.
                            wait(lambda: (n := native_window(client.pid, title)) and n["id"] == original["id"]
                                 and n["focused"], "focus naturally returned to same Qt Wayland window", seconds=5)
                            fixture.verify_owned_socket(seat.wayland, seat.owner)
                            # Seat focus alone can precede Qt leaving its modal state.
                            # The probe must observe that state without requesting focus.
                            next_receipt(client, "caller-return-ready")
                            seat.key_after_browser_focus("u")
                            next_receipt(client, "returned-key")
                            assert client.wait(timeout=4) == 0
                            receipt.update(phase="native-final",natural_focus_return=True,real_key=True)
                            with (out/"qt-wayland-results.jsonl").open("a") as f:
                                print(json.dumps(receipt,ensure_ascii=False),file=f)
                            print(json.dumps(receipt,ensure_ascii=False),flush=True)
                        finally:
                            if client.poll() is None:
                                client.kill()
                                client.wait(timeout=4)
            finally:
                fixture.stop_process(monitor)
                fixture.stop_process(service)


if __name__ == "__main__":
    raise SystemExit("run through the private nested JWM harness")
