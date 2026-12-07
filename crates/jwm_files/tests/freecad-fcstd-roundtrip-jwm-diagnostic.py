"""Open, Save As, and reopen synthetic FCStd using real FreeCAD and GTK dialogs."""
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import time
from urllib.parse import unquote, urlsplit
from zipfile import ZipFile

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
    source = root / "工位 β % proof.FCStd"
    decoy = root / "工位 β % proof decoy.FCStd"
    destination = root / "另存 β % proof.FCStd"
    closed = root / "model-closed-after-save.json"
    saved = root / "model-saved.json"
    reopened = root / "model-reopened.json"
    macro = root / "jwm-fixture-roundtrip.FCMacro"
    ready = root / "model-ready.json"
    opened = root / "model-opened.json"
    macro.write_text(
        "import json\nfrom pathlib import Path\nimport FreeCAD as App\nimport FreeCADGui as Gui\n"
        "try:\n    from PySide import QtCore\nexcept ImportError:\n    from PySide6 import QtCore\n"
        "def fixture(path, dimensions):\n"
        "    doc = App.newDocument('JwmSeed')\n"
        "    box = doc.addObject('Part::Box', 'FixtureBox')\n"
        "    box.Length, box.Width, box.Height = dimensions\n"
        "    doc.recompute()\n    doc.saveAs(path)\n    App.closeDocument(doc.Name)\n"
        f"fixture({str(source)!r}, (17, 23, 31))\n"
        f"fixture({str(decoy)!r}, (41, 43, 47))\n"
        f"Path({str(ready)!r}).write_text(json.dumps({{'ready': True}}))\n"
        "opened_source = False\nsaved_copy = False\nclosed_after_save = False\n"
        "def observe_open():\n"
        "    global opened_source, saved_copy, closed_after_save\n"
        "    docs = list(App.listDocuments().values())\n"
        "    if not docs and saved_copy and not closed_after_save:\n"
        f"        mark = Path({str(closed)!r})\n"
        "        staging = mark.with_suffix('.new')\n"
        "        staging.write_text(json.dumps({'closed': True})); staging.replace(mark)\n"
        "        closed_after_save = True\n"
        "    if len(docs) != 1 or not docs[0].FileName:\n        return\n"
        "    doc = docs[0]\n    obj = doc.getObject('FixtureBox')\n"
        "    if obj is None or obj.Shape.isNull():\n        return\n"
        "    b = obj.Shape.BoundBox\n"
        "    receipt = dict(filename=doc.FileName, object_type=obj.TypeId, object_count=len(doc.Objects), "
        "bounds=[b.XLength, b.YLength, b.ZLength], volume=obj.Shape.Volume, shape_valid=obj.Shape.isValid())\n"
        f"    if Path(doc.FileName) == Path({str(source)!r}) and not opened_source:\n"
        f"        output = Path({str(opened)!r}); opened_source = True\n"
        f"    elif Path(doc.FileName) == Path({str(destination)!r}) and not saved_copy:\n"
        f"        output = Path({str(saved)!r}); saved_copy = True\n"
        f"    elif Path(doc.FileName) == Path({str(destination)!r}) and closed_after_save:\n"
        f"        output = Path({str(reopened)!r}); timer.stop()\n"
        "    else:\n        return\n"
        "    staging = output.with_suffix('.new')\n"
        "    staging.write_text(json.dumps(receipt))\n    staging.replace(output)\n"
        "timer = QtCore.QTimer(Gui.getMainWindow())\n"
        "timer.timeout.connect(observe_open)\ntimer.start(50)\n", encoding="utf-8")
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
                proc = subprocess.Popen([str(appimage), str(macro)], cwd=root, env=env, start_new_session=True,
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
                bounded(lambda: ready.is_file() and source.is_file() and decoy.is_file(),
                        "FreeCAD generated both independent synthetic FCStd files", 20)
                assert json.loads(ready.read_text()) == {"ready": True}
                assert not opened.exists()

                def digest(path):
                    return hashlib.sha256(path.read_bytes()).hexdigest()

                source_sha, decoy_sha = digest(source), digest(decoy)
                assert source_sha != decoy_sha
                for path in (source, decoy):
                    with ZipFile(path) as archive:
                        assert "Document.xml" in archive.namelist() and archive.testzip() is None

                prior = {n["id"] for n in current()}
                before = wire_path.stat().st_size
                seat.key_after_browser_focus("ctrl+o")

                def events():
                    return wire_path.read_bytes()[before:].decode(errors="replace")

                def request():
                    pairs = []
                    for sender in re.findall(r"sender=(:[0-9.]+) -> destination=[^ ]+ .*?"
                                             r"interface=org\.freedesktop\.portal\.FileChooser; member=OpenFile",
                                             events()):
                        if lookup(sender, method, "(u)") == parent["pid"]:
                            pairs.append(sender)
                    assert len(pairs) <= 1
                    return pairs[0] if pairs else None

                sender = bounded(request, "one OpenFile from the exact FreeCAD client")
                gtk_pid = bounded(lambda: lookup(support.GTK, method, "(u)"), "private GTK chooser PID")
                assert len({gtk_pid, parent["pid"], service.pid}) == 3
                dialog = bounded(lambda: support.one(n for n in current() if n["pid"] == gtk_pid
                    and n["id"] not in prior and n.get("focused") and n.get("name") == "Open Document"),
                    "focused GTK Open Document chooser")
                seat.screenshot(str(out / "freecad-open-before-path.png"))
                assert not opened.exists(), "application opened a file before user action"
                seat.key_after_browser_focus("ctrl+l")

                def path_entry():
                    app_root = support.one(n for n in pyatspi.Registry.getDesktop(0)
                                           if n.get_process_id() == gtk_pid)
                    window = support.one(n for n in support.accessible(app_root)
                        if n.name == dialog["name"] and n.getRole() in (
                            pyatspi.ROLE_DIALOG, pyatspi.ROLE_FRAME, pyatspi.ROLE_WINDOW,
                            getattr(pyatspi, "ROLE_FILE_CHOOSER", -1)))
                    return support.one(n for n in support.accessible(window)
                        if n.getRole() in (pyatspi.ROLE_ENTRY, pyatspi.ROLE_TEXT)
                        and all(n.getState().contains(state) for state in (
                            pyatspi.STATE_SHOWING, pyatspi.STATE_FOCUSED, pyatspi.STATE_EDITABLE)))

                entry = bounded(path_entry, "exact focused editable location field in GTK chooser")
                assert entry.queryEditableText().setTextContents(str(source))
                bounded(lambda: (n := path_entry()) and n.queryText().getText(0, -1) == str(source),
                        "exact Unicode path in the location field")
                assert not opened.exists(), "typing the path must not open the file"
                seat.screenshot(str(out / "freecad-open-exact-path.png"))
                seat.key_after_browser_focus("Return")
                token, = re.findall(r'string "handle_token"\s+variant\s+string "([A-Za-z0-9_]+)"', events())
                request_path = "/org/freedesktop/portal/desktop/request/" + sender[1:].replace(".", "_") + "/" + token

                def response():
                    r = re.search(rf"^signal [^\n]*sender={re.escape(owner)} -> destination={re.escape(sender)} "
                                  rf"[^\n]*path={re.escape(request_path)}; interface=org\.freedesktop\.portal\.Request; member=Response\n"
                                  r"\s+uint32 ([0-9]+)\n((?:(?!^signal |^method call ).*\n)*)",
                                  events(), re.MULTILINE)
                    return r if r and re.search(r"^\s*]\s*$", r[2], re.MULTILINE) else None

                wire_response = bounded(response, "exact directed OpenFile response")
                assert wire_response[1] == "0", wire_response[0]
                uris = re.search(r'string "uris"\s+variant\s+array \[(.*?)\]', wire_response[2], re.DOTALL)
                assert uris, wire_response[0]
                selected, = re.findall(r'^\s*string "([^"]+)"', uris[1], re.MULTILINE)
                uri = urlsplit(selected)
                assert uri.scheme == "file" and not (uri.netloc or uri.query or uri.fragment)
                assert Path(unquote(uri.path, errors="strict")) == source
                geometry = json.loads(bounded(lambda: opened.read_text() if opened.is_file() else None,
                                              "actual FreeCAD opened and decoded the exact CAD model", 25))
                assert Path(geometry["filename"]) == source
                assert geometry["object_type"] == "Part::Box" and geometry["object_count"] == 1
                assert geometry["shape_valid"] and geometry["bounds"] == [17, 23, 31]
                assert abs(geometry["volume"] - 17 * 23 * 31) < 1e-6
                assert digest(source) == source_sha and digest(decoy) == decoy_sha

                def returned():
                    return support.one(n for n in current() if n["id"] == parent["id"]
                                       and n["pid"] == parent["pid"] and n.get("focused")
                                       and focused_native_surface(client_trace(), n["name"]) == original_surface)

                result_window = bounded(returned, "same main application regained native keyboard focus")
                assert all(n["id"] != dialog["id"] for n in current())
                seat.screenshot(str(out / "freecad-open-result.png"))
                receipt = {**geometry, "portal_code": 0, "exact_uri": selected,
                           "source_sha256": source_sha, "decoy_sha256": decoy_sha,
                           "source_and_decoy_unchanged": True, "natural_focus_return": True,
                           "app_pid": parent["pid"], "broker_pid": service.pid, "gtk_pid": gtk_pid,
                           "main_window": result_window["id"], "main_surface": original_surface}
                (out / "freecad-fcstd-open.json").write_text(json.dumps(receipt, ensure_ascii=False) + "\n")
                print(json.dumps(receipt, ensure_ascii=False), flush=True)

                def response_for(before, member, expected_path):
                    def wire():
                        return wire_path.read_bytes()[before:].decode(errors="replace")

                    def client_request():
                        matches = []
                        for s in re.findall(r"sender=(:[0-9.]+) -> destination=[^ ]+ .*?"
                                            rf"interface=org\.freedesktop\.portal\.FileChooser; member={member}\b",
                                            wire()):
                            if lookup(s, method, "(u)") == parent["pid"]:
                                matches.append(s)
                        assert len(matches) <= 1
                        return matches[0] if matches else None

                    caller = bounded(client_request, f"one exact FreeCAD {member} request")
                    token, = re.findall(r'string "handle_token"\s+variant\s+string "([A-Za-z0-9_]+)"', wire())
                    req = "/org/freedesktop/portal/desktop/request/" + caller[1:].replace(".", "_") + "/" + token

                    def finished_response():
                        r = re.search(rf"^signal [^\n]*sender={re.escape(owner)} -> destination={re.escape(caller)} "
                                      rf"[^\n]*path={re.escape(req)}; interface=org\.freedesktop\.portal\.Request; member=Response\n"
                                      r"\s+uint32 ([0-9]+)\n((?:(?!^signal |^method call ).*\n)*)",
                                      wire(), re.MULTILINE)
                        return r if r and re.search(r"^\s*]\s*$", r[2], re.MULTILINE) else None

                    reply = bounded(finished_response, f"directed {member} response")
                    assert reply[1] == "0", reply[0]
                    arr = re.search(r'string "uris"\s+variant\s+array \[(.*?)\]', reply[2], re.DOTALL)
                    assert arr, reply[0]
                    value, = re.findall(r'^\s*string "([^"]+)"', arr[1], re.MULTILINE)
                    url = urlsplit(value)
                    assert url.scheme == "file" and not (url.netloc or url.query or url.fragment)
                    assert Path(unquote(url.path, errors="strict")) == expected_path
                    return value

                def chooser_window(previous, title):
                    return bounded(lambda: support.one(n for n in current() if n["pid"] == gtk_pid
                        and n["id"] not in previous and n.get("focused") and title(n.get("name", ""))),
                        "exact focused native GTK chooser")

                def within_dialog(node):
                    root_node = support.one(n for n in pyatspi.Registry.getDesktop(0)
                                            if n.get_process_id() == gtk_pid)
                    window = support.one(n for n in support.accessible(root_node)
                        if n.name == node["name"] and n.getRole() in (
                            pyatspi.ROLE_DIALOG, pyatspi.ROLE_FRAME, pyatspi.ROLE_WINDOW,
                            getattr(pyatspi, "ROLE_FILE_CHOOSER", -1)))
                    return support.accessible(window)

                def fill(field, value):
                    entry = bounded(field, "real editable filename field")
                    assert entry.queryEditableText().setTextContents(value)
                    bounded(lambda: (node := field()) and node.queryText().getText(0, -1) == value,
                            "exact Unicode filename accepted in the GTK field")

                def assert_geometry(path, filename):
                    g = json.loads(bounded(lambda: path.read_text() if path.is_file() else None,
                                           f"FreeCAD model readback for {filename.name}", 25))
                    assert Path(g["filename"]) == filename
                    assert g["object_type"] == "Part::Box" and g["object_count"] == 1 and g["shape_valid"]
                    assert g["bounds"] == geometry["bounds"] and abs(g["volume"] - geometry["volume"]) < 1e-6
                    return g

                assert not destination.exists()
                before_save = wire_path.stat().st_size
                previous = {n["id"] for n in current()}
                seat.key_after_browser_focus("ctrl+shift+s")
                save_dialog = chooser_window(previous, lambda n: n.startswith("Save ") and n.endswith(" Document"))

                def save_name():
                    return support.one(n for n in within_dialog(save_dialog)
                        if n.getRole() in (pyatspi.ROLE_ENTRY, pyatspi.ROLE_TEXT)
                        and all(n.getState().contains(x) for x in (
                            pyatspi.STATE_SHOWING, pyatspi.STATE_EDITABLE)))

                fill(save_name, destination.name)
                assert not destination.exists() and not saved.exists(), "file appeared before confirming Save As"
                seat.screenshot(str(out / "freecad-save-as-exact-name.png"))
                save = bounded(lambda: support.one(n for n in within_dialog(save_dialog)
                    if n.name == "Save" and n.getRole() == pyatspi.ROLE_PUSH_BUTTON
                    and all(n.getState().contains(x) for x in (pyatspi.STATE_SENSITIVE, pyatspi.STATE_SHOWING))),
                    "visible enabled Save button")
                actions = save.queryAction()
                index, = (i for i in range(actions.nActions) if actions.getName(i) in ("click", "press"))
                assert actions.doAction(index)
                save_uri = response_for(before_save, "SaveFile", destination)
                assert_geometry(saved, destination)
                with ZipFile(destination) as archive:
                    assert "Document.xml" in archive.namelist() and archive.testzip() is None
                destination_sha = digest(destination)
                bounded(returned, "native focus returned after FreeCAD Save As")
                assert all(n["id"] != save_dialog["id"] for n in current())

                seat.key_after_browser_focus("ctrl+w")
                bounded(lambda: closed.is_file() and not reopened.exists() and (n := original())
                        and n["id"] == parent["id"] and (focused_native_surface(client_trace(), main_title)
                                                         == original_surface),
                        "FreeCAD closed the saved document without opening another document")
                assert json.loads(closed.read_text()) == {"closed": True}
                before_reopen = wire_path.stat().st_size
                previous = {n["id"] for n in current()}
                seat.key_after_browser_focus("ctrl+o")
                reopen_dialog = chooser_window(previous, lambda n: n == "Open Document")
                seat.key_after_browser_focus("ctrl+l")

                def reopen_entry():
                    return support.one(n for n in within_dialog(reopen_dialog)
                        if n.getRole() in (pyatspi.ROLE_ENTRY, pyatspi.ROLE_TEXT)
                        and all(n.getState().contains(x) for x in (
                            pyatspi.STATE_SHOWING, pyatspi.STATE_EDITABLE, pyatspi.STATE_FOCUSED)))

                fill(reopen_entry, str(destination))
                assert not reopened.exists(), "the document was reopened before confirmation"
                seat.key_after_browser_focus("Return")
                reopen_uri = response_for(before_reopen, "OpenFile", destination)
                final_geometry = assert_geometry(reopened, destination)
                bounded(returned, "native keyboard focus returned to same FreeCAD after reopening")
                assert digest(destination) == destination_sha
                assert digest(source) == source_sha and digest(decoy) == decoy_sha
                assert all(n["id"] != reopen_dialog["id"] for n in current())
                seat.screenshot(str(out / "freecad-reopened-result.png"))
                full = {**receipt, "save_uri": save_uri, "reopen_uri": reopen_uri,
                        "saved_sha256": destination_sha, "closed_before_reopen": True,
                        "reopened_geometry": final_geometry}
                (out / "freecad-fcstd-roundtrip.json").write_text(json.dumps(full, ensure_ascii=False) + "\n")
                print(json.dumps(full, ensure_ascii=False), flush=True)
            finally:
                if proc is not None:
                    stop_group(proc)
                fixture.stop_process(monitor)
                fixture.stop_process(service)
