"""Read-only FreeCAD chooser routing diagnostic on private nested JWM."""
import importlib.util
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import time

import pyatspi
from gi.repository import Gio, GLib

spec = importlib.util.spec_from_file_location(
    "chooser_support", Path(__file__).with_name("portal-chooser-native-wayland.py"))
support = importlib.util.module_from_spec(spec)
spec.loader.exec_module(support)
fixture, nodes = support.fixture, support.nodes


def bounded(check, why, seconds=25):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        value = check()
        if value:
            return value
        time.sleep(0.05)
    raise AssertionError(why)


def focused_native_surface(trace, title):
    surfaces, toplevels = {}, {}
    title_surface = None
    keyboard_surface = None
    for line in trace.splitlines():
        if match := re.search(r"\bget_xdg_surface\(new id xdg_surface#(\d+), wl_surface#(\d+)\)", line):
            surfaces[match[1]] = match[2]
        elif match := re.search(r"\bxdg_surface#(\d+)\.get_toplevel\(new id xdg_toplevel#(\d+)\)", line):
            toplevels[match[2]] = surfaces.get(match[1])
        elif match := re.search(r'\bxdg_toplevel#(\d+)\.set_title\("([^"]+)"\)', line):
            if match[2] == title:
                title_surface = toplevels.get(match[1])
        elif match := re.search(r"\bwl_keyboard#\d+\.enter\(\d+, wl_surface#(\d+),", line):
            keyboard_surface = match[1]
        elif re.search(r"\bwl_keyboard#\d+\.leave\(", line):
            keyboard_surface = None
    return title_surface if title_surface and title_surface == keyboard_surface else None


def stop_group(proc):
    try:
        os.killpg(proc.pid, signal.SIGTERM)
    except ProcessLookupError:
        pass
    try:
        proc.wait(timeout=3)
    except subprocess.TimeoutExpired:
        os.killpg(proc.pid, signal.SIGKILL)
        proc.wait(timeout=3)


def main(root, out, broker, appimage, *, seat_context):
    assert os.geteuid() != 0
    assert all(Path(os.environ[k]).resolve().is_relative_to(root)
               for k in ("HOME", "XDG_CONFIG_HOME", "XDG_RUNTIME_DIR"))
    assert not any(os.environ.get(k) for k in
                   ("DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "SWAYSOCK"))
    appimage = Path(appimage).resolve(strict=True)
    with seat_context(root, "wayland") as seat:
        fixture.verify_owned_socket(seat.wayland, seat.owner)
        fixture.run("dbus-update-activation-environment", "WAYLAND_DISPLAY", "GDK_BACKEND",
                    "XDG_CURRENT_DESKTOP", "XDG_CONFIG_HOME", "XDG_DATA_HOME",
                    "XDG_RUNTIME_DIR", "XDG_DESKTOP_PORTAL_DIR", "NO_AT_BRIDGE")
        # The official AppImage launcher selects its own Qt platform.
        env = {**os.environ, "FREECAD_QT_QPA_PLATFORM": "wayland", "WAYLAND_DEBUG": "client",
               "APPIMAGE_EXTRACT_AND_RUN": "1", "LC_ALL": "C.UTF-8",
               "QT_LINUX_ACCESSIBILITY_ALWAYS_ON": "1"}
        env.pop("QT_QPA_PLATFORM", None)
        env.pop("QT_QPA_PLATFORMTHEME", None)
        env.pop("QT_PLUGIN_PATH", None)
        wire_path = out / "freecad-wire.log"
        with (out / "broker.log").open("wb") as blog, wire_path.open("wb") as wlog, (
                out / "freecad-client.log").open("wb") as clog:
            service = subprocess.Popen([str(broker), "--verbose"], stdout=blog, stderr=blog)
            monitor = subprocess.Popen(("stdbuf", "-oL", "dbus-monitor", "--session",
                "type='method_call',interface='org.freedesktop.portal.FileChooser'",
                "type='signal',interface='org.freedesktop.portal.Request',member='Response'"),
                stdout=wlog, stderr=wlog)
            proc = None
            try:
                bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)

                def lookup(name, method, result):
                    try:
                        return bus.call_sync(support.DBUS, "/org/freedesktop/DBus", support.DBUS, method,
                            GLib.Variant("(s)", (name,)), GLib.VariantType.new(result),
                            Gio.DBusCallFlags.NONE, 1500, None).unpack()[0]
                    except GLib.Error:
                        return None

                method = "GetConnectionUnixProcessID"
                bounded(lambda: lookup(support.DEST, method, "(u)") == service.pid, "private portal broker PID")
                owner = lookup(support.DEST, "GetNameOwner", "(s)")
                assert owner
                bounded(lambda: wire_path.stat().st_size > 0 and monitor.poll() is None, "private bus monitor")
                proc = subprocess.Popen([str(appimage)], cwd=root, env=env, start_new_session=True,
                                        stdout=clog, stderr=clog)

                def owned(pid):
                    try:
                        return os.getpgid(pid) == proc.pid
                    except (ProcessLookupError, TypeError):
                        return False

                def current():
                    assert proc.poll() is None, f"FreeCAD exited: {proc.returncode}"
                    # The IPC tree includes an ID-less container root, not a window.
                    return [n for n in nodes(seat.message("-t", "get_tree"))
                            if n.get("id") is not None and n.get("pid")]

                main_title = "FreeCAD 26.3.0"

                def client_trace():
                    return (out / "freecad-client.log").read_text(errors="replace")

                def original():
                    return next((n for n in current() if n.get("pid") and owned(n["pid"])
                                 and n.get("focused") and n.get("app_id")
                                 and n.get("name") == main_title), None)

                parent = bounded(original, "FreeCAD main window on native Wayland", 120)
                original_surface = bounded(lambda: focused_native_surface(client_trace(), main_title),
                                           "main FreeCAD surface has not received native keyboard focus")
                assert original()["id"] == parent["id"]
                seat.screenshot(str(out / "freecad-main.png"))
                for dismissal in ("escape", "cancel-button"):
                    prior = {n["id"] for n in current() if n.get("id") is not None}
                    before = wire_path.stat().st_size
                    seat.key_after_browser_focus("ctrl+o")

                    def events():
                        return wire_path.read_bytes()[before:].decode(errors="replace")

                    def portal_call():
                        for sender in re.findall(r"sender=(:[0-9.]+) -> destination=[^ ]+ .*?"
                                                 r"interface=org.freedesktop.portal.FileChooser; member=OpenFile",
                                                 events()):
                            pid = lookup(sender, method, "(u)")
                            if pid and owned(pid):
                                return sender
                        return None

                    # An in-process dialog must be focused and mapped under the
                    # same AppImage child, not a splash or unrelated window.
                    def detected():
                        sender = portal_call()
                        if sender:
                            pid = lookup(support.GTK, method, "(u)")
                            if pid:
                                dialog = next((n for n in current() if n.get("pid") == pid
                                               and n.get("focused") and n["id"] not in prior), None)
                                if dialog:
                                    assert pid != service.pid and not owned(pid)
                                    return "portal", sender, dialog
                            return None
                        for n in current():
                            if (n.get("pid") == parent["pid"] and n.get("focused")
                                    and n["id"] not in prior and "open" in n.get("name", "").lower()):
                                return "app-picker", None, n
                        return None

                    route, sender, dialog = bounded(detected, "Ctrl+O did not yield a classified chooser", 35)
                    seat.screenshot(str(out / f"freecad-open-{dismissal}.png"))
                    if dismissal == "escape":
                        seat.key_after_browser_focus("Escape")
                    else:
                        def visible_cancel():
                            desktop = pyatspi.Registry.getDesktop(0)
                            entry = support.one(n for n in desktop if n.get_process_id() == dialog["pid"])
                            window = support.one(n for n in support.accessible(entry) if n.name == dialog["name"]
                                and n.getRole() in (pyatspi.ROLE_DIALOG, pyatspi.ROLE_FRAME, pyatspi.ROLE_WINDOW,
                                                    getattr(pyatspi, "ROLE_FILE_CHOOSER", -1)))
                            return support.one(n for n in support.accessible(window) if n.name == "Cancel"
                                and n.getRole() == pyatspi.ROLE_PUSH_BUTTON
                                and n.getState().contains(pyatspi.STATE_SHOWING)
                                and n.getState().contains(pyatspi.STATE_SENSITIVE))

                        button = bounded(visible_cancel, "visible enabled Cancel control in exact chooser")
                        actions = button.queryAction()
                        index, = (i for i in range(actions.nActions) if actions.getName(i) in ("click", "press"))
                        assert actions.doAction(index)
                    bounded(lambda: (n := original()) and n["id"] == parent["id"],
                            "original FreeCAD Wayland window did not regain focus", 20)
                    assert bounded(lambda: focused_native_surface(client_trace(), main_title) == original_surface,
                                   "native keyboard has not returned to the same FreeCAD surface")
                    assert all(n["id"] != dialog["id"] for n in current()), "chooser is still mapped"
                    code = None
                    if route == "portal":
                        token, = re.findall(r'string "handle_token"\s+variant\s+string "([A-Za-z0-9_]+)"', events())
                        path = "/org/freedesktop/portal/desktop/request/" + sender[1:].replace(".", "_") + "/" + token

                        def response():
                            return re.search(rf"^signal [^\n]*sender={re.escape(owner)} -> destination={re.escape(sender)} "
                                             rf"[^\n]*path={re.escape(path)}; interface=org\.freedesktop\.portal\.Request; member=Response\n"
                                             r"\s+uint32 ([0-9]+)\n((?:(?!^signal |^method call ).*\n)*)",
                                             events(), re.MULTILINE)

                        expected = 2 if dismissal == "escape" else 1
                        # GTK portal 1.15.1 maps dialog delete to 2 and explicit Cancel to 1.
                        def completed_response():
                            match = response()
                            if match and re.search(r'^\s*]\s*$', match[2], re.MULTILINE):
                                return match
                            return None

                        match = bounded(completed_response, "directed FreeCAD dismissal response")
                        assert int(match[1]) == expected, match[0]
                        assert re.search(r'string "uris"\s+variant\s+array \[\s*]', match[2]), match[0]
                        code = expected
                    else:
                        assert portal_call() is None
                    trace = (out / "freecad-client.log").read_text(errors="replace")
                    assert "xdg_wm_base" in trace and "wl_keyboard" in trace, "no native Wayland client trace"
                    result = {"open_route": route, "dismissal": dismissal, "portal_code": code,
                              "no_uri": route == "portal",
                              "natural_focus_return": True, "app_pid": parent["pid"],
                              "dialog_pid": dialog["pid"], "broker_pid": service.pid,
                              "parent_window": parent["id"], "chooser_window": dialog["id"],
                              "native_parent_surface": original_surface,
                              "parent_title": parent["name"], "chooser_title": dialog["name"]}
                    with (out / "freecad-results.jsonl").open("a") as results:
                        print(json.dumps(result, ensure_ascii=False), file=results)
                    print(json.dumps(result, ensure_ascii=False), flush=True)
            finally:
                if proc is not None:
                    stop_group(proc)
                fixture.stop_process(monitor)
                fixture.stop_process(service)
