"""Validate Gecko FileList using only native UI and a private loopback page."""
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from browser_download_filemanager1 import stop
from gi.repository import Gio, GLib
import pyatspi

HERE = Path(__file__).resolve().parent
def sibling(name, filename):
    spec = importlib.util.spec_from_file_location(name, HERE / filename)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module

desk = sibling("private_desk", "portal-chooser-native-wayland.py")
upload = sibling("private_upload", "browser-upload-portal.py")
fixture = desk.fixture

PAGE = b"""<!doctype html><meta charset=utf-8><title>Private Firefox file portal test</title>
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; script-src 'unsafe-inline'; connect-src 'self'; base-uri 'none'; form-action 'none'">
<p>Open exact two fixtures</p><input id=multi type=file multiple autofocus>
<p>Cancel without upload</p><input id=multi_cancel type=file multiple>
<script>
const fields = [...document.querySelectorAll('input')];
const send = row => fetch('/receipt', {method:'POST', headers:{'Content-Type':'application/json'},
    body:JSON.stringify(row), cache:'no-store'});
let after = null;
for (const type of ['keydown','keyup','click']) {
  document.addEventListener(type, event => {
    const id = event.target?.id;
    if (!fields.some(field => field.id === id)) return;
    if (type !== 'click' && event.code !== 'Space') return;
    send({kind:'activation',id,type,trusted:event.isTrusted,
      code:event.code ?? null,focused:document.hasFocus(),
      active:document.activeElement?.id ?? null});
  }, true);
}
for (const field of fields) {
  field.addEventListener('focus', () => send({kind:'focus',id:field.id}));
  field.addEventListener('keyup', event => {
    if (event.code !== 'KeyA' || event.ctrlKey || event.altKey ||
        event.metaKey || event.shiftKey || !event.isTrusted ||
        !document.hasFocus() || document.activeElement !== field) return;
    send({kind:'native-ready', id:field.id, trusted:true, active:field.id});
  });
  field.addEventListener('change', async e => {
    const row = {kind:'selection',id:field.id,type:'change',count:field.files.length,trusted:e.isTrusted};
    row.files = await Promise.all([...field.files].map(async file => {
      const bytes = await file.arrayBuffer();
      const digest = new Uint8Array(await crypto.subtle.digest('SHA-256', bytes));
      return {name:file.name,size:bytes.byteLength,sha256:
          Array.from(digest,v=>v.toString(16).padStart(2,'0')).join('')};
    }));
    row.files.sort((a,b)=>a.name < b.name ? -1 : a.name > b.name ? 1 : 0);
    after=field;
    await send(row);
  });
  field.addEventListener('cancel', e => {
    after=field;
    send({kind:'selection',id:field.id,type:'cancel',count:field.files.length,trusted:e.isTrusted});
  });
}
window.addEventListener('keydown', e => {
  if (e.key !== 'k' || !after) return;
  const field = after;
  after = null;
  send({kind:'key',id:field.id,value:e.key,trusted:e.isTrusted,count:field.files.length});
  if (field.id === 'multi') fields[1].focus();
}, true);
fields[0].focus();
</script>"""


class Page(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path == "/":
            self.server.page_requests.append(time.monotonic())
        if self.path != "/":
            self.send_error(404)
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Cache-Control", "no-store")
        self.send_header("Content-Length", str(len(PAGE)))
        self.end_headers()
        self.wfile.write(PAGE)

    def do_POST(self):
        if self.path != "/receipt":
            self.send_error(404)
            return
        try:
            size = int(self.headers.get("Content-Length", "0"))
            if not 0 < size < 8192:
                raise ValueError("invalid receipt size")
            row = json.loads(self.rfile.read(size))
            if row.get("kind") not in ("selection", "focus", "key", "activation", "native-ready") or row.get("id") not in (
                "multi", "multi_cancel"
            ):
                raise ValueError("wrong receipt")
        except (ValueError, AttributeError, json.JSONDecodeError):
            self.send_error(400)
            return
        self.server.events.append(row)
        self.send_response(204)
        self.end_headers()

    def log_message(self, *_):
        pass


def main(root, out, broker, firefox, *, seat_context=fixture.display_session):
    assert os.geteuid() != 0 and os.environ["GDK_BACKEND"] == "wayland"
    assert os.environ["DBUS_SESSION_BUS_ADDRESS"]
    assert not any(os.environ.get(k) for k in ("DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "SWAYSOCK",
                                               "MOZ_REMOTE_ALLOW_SYSTEM_ACCESS"))
    assert all(Path(os.environ[k]).resolve().is_relative_to(root)
               for k in ("HOME","XDG_RUNTIME_DIR","XDG_CONFIG_HOME","XDG_DESKTOP_PORTAL_DIR"))
    corpus = root / "browser fixture"
    corpus.mkdir()
    payloads = {"交接 % 甲.txt": b"native Wayland browser alpha\n",
                "资料 β % 乙.txt": b"native Wayland browser beta\n"}
    decoy = "交接 % 甲 copy.txt"
    for name, body in {**payloads, decoy: b"not selected\n"}.items():
        (corpus / name).write_bytes(body)
    profile = root / "firefox-profile"
    profile.mkdir(mode=0o700)
    prefs = {
        "widget.use-xdg-desktop-portal.file-picker": 1,
        "browser.upload.lastDir": str(corpus),
        "browser.startup.homepage_override.mstone": "ignore",
        "browser.startup.page": 0,
        "browser.aboutwelcome.enabled": False,
        "browser.shell.checkDefaultBrowser": False,
        "browser.newtabpage.enabled": False,
        "termsofuse.bypassNotification": True,
        "network.proxy.type": 1,
        "network.proxy.http": "127.0.0.1",
        "network.proxy.http_port": 9,
        "network.proxy.ssl": "127.0.0.1",
        "network.proxy.ssl_port": 9,
        "network.proxy.no_proxies_on": "localhost, 127.0.0.1",
        "datareporting.policy.dataSubmissionEnabled": False,
    }
    (profile / "user.js").write_text("".join(
        f"user_pref({json.dumps(name)}, {json.dumps(value)});\n" for name, value in prefs.items()
    ), encoding="utf-8")
    with seat_context(root, "wayland") as seat, ThreadingHTTPServer(("127.0.0.1", 0), Page) as server:
        assert hasattr(seat, "key_after_browser_focus"), "owned native JWM seat required"
        server.events = []
        server.page_requests = []
        fixture.verify_owned_socket(seat.wayland,seat.owner)
        fixture.run("dbus-update-activation-environment","WAYLAND_DISPLAY","GDK_BACKEND",
                    "XDG_CURRENT_DESKTOP","XDG_CONFIG_HOME","XDG_DATA_HOME",
                    "XDG_RUNTIME_DIR","XDG_DESKTOP_PORTAL_DIR","NO_AT_BRIDGE")
        assert pyatspi.Registry.getDesktop(0) is not None
        threading.Thread(target=server.serve_forever,daemon=True).start()
        url = f"http://127.0.0.1:{server.server_port}/"
        proc = mon = portal = None
        trace = out / "browser-bus.log"
        try:
            with (out/"broker.log").open("w") as log:
                portal = subprocess.Popen([str(broker),"--verbose"],stdout=log,stderr=log)
            bus = Gio.bus_get_sync(Gio.BusType.SESSION,None)
            def pid(name):
                try:
                    return upload.owner_pid(bus,name)
                except GLib.Error:
                    return None
            desk.wait(lambda:pid(desk.DEST)==portal.pid,"owned portal broker")
            with trace.open("w") as log:
                mon = subprocess.Popen(["stdbuf","-oL","dbus-monitor","--session",
                        "type='method_call',interface='org.freedesktop.portal.FileChooser',member='OpenFile'"],
                        stdout=log,stderr=log)
            desk.wait(lambda:trace.stat().st_size,"private D-Bus monitor")
            with (out / "browser.log").open("wb") as log:
                env = dict(os.environ, MOZ_ENABLE_WAYLAND="1", XDG_SESSION_TYPE="wayland",
                           WAYLAND_DEBUG="client")
                version = subprocess.check_output([str(firefox), "--version"], text=True,
                                                  timeout=10, env=env).strip()
                assert re.search(r"^Mozilla Firefox \d+", version)
                proc = subprocess.Popen([str(firefox), "--no-remote", "--profile", str(profile), url],
                                        stdout=log, stderr=log, env=env, start_new_session=True)

            def native(match):
                return desk.one(n for n in desk.nodes(seat.message("-t", "get_tree"))
                                if n.get("app_id") and match(n))

            def browser_focused():
                assert proc.poll() is None, "Firefox exited"
                return native(lambda n: n.get("pid") == proc.pid and n.get("focused")
                              and "Private Firefox file portal test" in (n.get("name") or ""))

            def observed(kind, field):
                rows = [row for row in list(server.events)
                        if row.get("kind") == kind and row.get("id") == field]
                return (rows[0] if rows else None) if kind == "focus" else desk.one(rows)

            browser_view = desk.wait(browser_focused, "exact Firefox native Wayland toplevel", seconds=25)
            print(json.dumps({"firefox": version, "firefox_pid": proc.pid, "app_id": browser_view["app_id"],
                              "browser_view": browser_view["id"]}), flush=True)
            capture = seat.screenshot
            for field in ("multi", "multi_cancel"):
                desk.wait(lambda: observed("focus", field), "local page focused exact file input")
                assert browser_focused()["id"] == browser_view["id"]
                offset = trace.stat().st_size
                event_offset = len(server.events)
                for ready_attempt in range(1, 4):
                    assert browser_focused()["id"] == browser_view["id"]
                    # Harmless on an HTML file input; this proves the native key
                    # route before the one activation key is sent.
                    seat.key_after_browser_focus("a")
                    def native_ready():
                        return next((event for event in list(server.events)[event_offset:]
                                     if event == {"kind": "native-ready", "id": field,
                                                  "trusted": True, "active": field}), None)
                    try:
                        desk.wait(native_ready, "trusted keyup on exact native file input", seconds=1.5)
                    except AssertionError:
                        if ready_attempt == 3:
                            raise
                    else:
                        break
                assert b"member=OpenFile" not in trace.read_bytes()[offset:], "readiness key opened chooser"
                print(json.dumps({"firefox_native_input_ready": field, "attempt": ready_attempt}),
                      flush=True)
                assert browser_focused()["id"] == browser_view["id"]
                offset = trace.stat().st_size
                # Native Space opens the focused HTML file input.
                seat.key_after_browser_focus("space")
                def request():
                    tail = trace.read_bytes()[offset:].decode(errors="replace")
                    match = re.search(r"sender=(:[\d.]+).*interface=org\.freedesktop\.portal\.FileChooser; member=OpenFile",tail)
                    return match if match and re.search(r'string "multiple"\s+variant\s+boolean true',tail) else None
                try:
                    opening = desk.wait(request, "Firefox must request public OpenFile with multiple=true")
                finally:
                    print(json.dumps({"firefox_activation_diagnostic": field,
                                      "events": [e for e in list(server.events)
                                                 if e.get("kind") in ("focus", "activation")],
                                      "openfile_trace_added_bytes": trace.stat().st_size - offset}),
                          flush=True)
                caller = pid(opening[1])
                assert caller and os.getpgid(caller)==proc.pid
                gtk_pid = desk.wait(lambda:pid(desk.GTK),"GTK backend activated")
                def dialog():
                    return native(lambda n:n.get("pid")==gtk_pid and bool(n.get("name")))
                view = desk.wait(dialog,"real GTK native Wayland chooser")
                if not hasattr(seat,"key_after_browser_focus"):
                    flags = seat.message(f'[con_id={view["id"]}] focus')
                    assert flags and all(flag.get("success") for flag in flags)
                desk.wait(lambda:(n:=dialog()) and n["id"]==view["id"] and n["focused"],"exact chooser focused")
                def atspi_app():
                    return desk.one(n for n in pyatspi.Registry.getDesktop(0) if n.get_process_id()==gtk_pid)
                def control(name, role):
                    app = atspi_app()
                    roles = (pyatspi.ROLE_FRAME,pyatspi.ROLE_DIALOG,pyatspi.ROLE_WINDOW,
                             getattr(pyatspi,"ROLE_FILE_CHOOSER",-1))
                    window = desk.one(n for n in desk.accessible(app)
                                      if n.name==view["name"] and n.getRole() in roles)
                    return desk.one(n for n in desk.accessible(window) if n.name==name and n.getRole()==role
                                    and n.getState().contains(pyatspi.STATE_SHOWING))
                def table_and_rows():
                    node = control("Files",pyatspi.ROLE_TABLE)
                    if node is None:
                        return None
                    table = node.queryTable()
                    if not 0 < table.nRows <= 12 or not 0 < table.nColumns <= 16:
                        return None
                    found = {}
                    for i in range(table.nRows):
                        for j in range(table.nColumns):
                            for cell in desk.accessible(table.getAccessibleAt(i,j)):
                                if cell.name in (*payloads,decoy) and cell.getState().contains(pyatspi.STATE_SHOWING):
                                    assert cell.name not in found or found[cell.name]==i
                                    found[cell.name]=i
                    return (table,found) if len(found)==3 else None
                try:
                    if table_and_rows() is None:
                        # Enter a folder only. Never pass any actual chosen file path to Gecko.
                        seat.key_after_browser_focus("ctrl+l")
                        def location_entry():
                            app = atspi_app()
                            return desk.one(n for n in desk.accessible(app)
                                            if n.getRole() in (pyatspi.ROLE_TEXT, pyatspi.ROLE_ENTRY)
                                            and n.getState().contains(pyatspi.STATE_FOCUSED)
                                            and n.getState().contains(pyatspi.STATE_EDITABLE))
                        entry = desk.wait(location_entry, "GTK chooser folder location entry")
                        assert entry.queryEditableText().setTextContents(str(corpus) + "/")
                        seat.key_after_browser_focus("Return")
                    table, rows = desk.wait(table_and_rows, "exact two targets and decoy visible in chooser")
                    assert len(set(rows.values()))==3
                    assert min(rows[name] for name in payloads)<rows[decoy]<max(rows[name] for name in payloads)
                    for name in payloads:
                        row = rows[name]
                        if not table.isRowSelected(row):
                            assert table.addRowSelection(row), (name,row)
                    assert all(table.isRowSelected(rows[name]) for name in payloads)
                    assert not table.isRowSelected(rows[decoy])
                    # AT-SPI can observe selection before a compositor frame
                    # reflects it. The screenshot is diagnostic, not the oracle.
                    time.sleep(0.2)
                    capture(out/f"{field}-selected.png")
                    button = desk.wait(lambda:control("Open" if field=="multi" else "Cancel",pyatspi.ROLE_PUSH_BUTTON),
                                       "exact GTK action")
                    assert button.getState().contains(pyatspi.STATE_SENSITIVE) and dialog()["focused"]
                    action = button.queryAction()
                    index, = [i for i in range(action.nActions) if action.getName(i) in ("click","press")]
                    assert action.doAction(index)
                    desk.wait(lambda:dialog() is None,"GTK dialog closed")
                    event = desk.wait(lambda: observed("selection", field), "actual Gecko FileList event")
                    expected = {"kind": "selection", "id": field, "type": "cancel",
                                "count": 0, "trusted": True}
                    if field == "multi":
                        expected.update(type="change", count=2, files=sorted(
                            [{"name": name, "size": len(body), "sha256": hashlib.sha256(body).hexdigest()}
                             for name, body in payloads.items()], key=lambda row: row["name"]))
                    assert event == expected, (event, expected)
                    assert pid(desk.DEST) == portal.pid
                    desk.wait(lambda: (row := browser_focused()) and row["id"] == browser_view["id"],
                              "JWM returned focus to exact Firefox window")
                    seat.key_after_browser_focus("k")
                    key = desk.wait(lambda: observed("key", field), "trusted key reached Firefox after chooser")
                    assert key == {"kind":"key", "id":field, "value":"k", "trusted":True,
                                   "count":expected["count"]}, key
                    receipt = {"event": event, "firefox": version, "firefox_pid": proc.pid,
                               "portal_sender_pid": caller, "provider_pid": gtk_pid,
                               "chooser_view": view["id"], "rows": rows, "wayland": True,
                               "xwayland": False, "input": "native-key-and-atspi",
                               "focus_restored_with_key": True, "focus_return_browser_view": browser_view["id"]}
                    with (out / "firefox-native-wayland.jsonl").open("a", encoding="utf-8") as result:
                        print(json.dumps(receipt, ensure_ascii=False), file=result)
                    print(json.dumps(receipt, ensure_ascii=False), flush=True)
                except Exception:
                    capture(out/f"{field}-failed.png")
                    raise
            assert len([row for row in server.events if row.get("kind") == "selection"]) == 2
        except Exception:
            browser_log = out / "browser.log"
            keyboard = []
            if browser_log.exists():
                for line in browser_log.read_text(errors="replace").splitlines():
                    if re.search(r"wl_keyboard@\d+\.(enter|leave|key|modifiers)\(", line):
                        keyboard.append(line.strip())
            print(json.dumps({"firefox_failure_diagnostic": {
                              "fixture_requests": len(server.page_requests),
                              "page_events": list(server.events),
                              "browser_status": proc.poll() if proc is not None else None,
                              "wayland_keyboard_event_count": len(keyboard),
                              "last_wayland_keyboard_events": keyboard[-24:]}}), flush=True)
            try:
                seat.screenshot(out / "firefox-stage-failed.png")
            except (OSError, subprocess.SubprocessError) as screenshot_error:
                print(f"Firefox stage screenshot unavailable: {screenshot_error}", flush=True)
            raise
        finally:
            if proc is not None and proc.poll() is None:
                try:
                    os.killpg(proc.pid,signal.SIGTERM)
                except ProcessLookupError:
                    pass
            stop(proc)
            stop(mon)
            stop(portal)
            server.shutdown()

if __name__=="__main__":
    main(*(Path(arg).resolve(strict=True) for arg in sys.argv[1:]))
