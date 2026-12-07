"""Validate Firefox SaveFile via private JWM Wayland and a loopback fixture."""
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import signal
import stat
import subprocess
import sys
import threading
import time
from urllib.parse import quote, unquote, urlsplit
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

DOWNLOADS = {
    "plain": ("合同 β 保留.txt", b"jwm firefox save portal plain Unicode fixture\n"),
    "percent": ("合同 % 保存.txt", b"jwm firefox save portal synthetic content\n"),
    "cancel": ("取消 β %.txt", b"this cancellation must not publish a target file\n"),
}
PAGE = b"""<!doctype html><meta charset=utf-8><title>Private Firefox save portal test</title>
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; script-src 'unsafe-inline'; connect-src 'self'; base-uri 'none'; form-action 'none'">
<p><a id=cancel href=/download/cancel download autofocus>Cancel synthetic fixture</a></p>
<p><a id=plain href=/download/plain download>Save ordinary Unicode fixture</a></p>
<p><a id=percent href=/download/percent download>Save fixture with literal percent</a></p>
<script>
const links = ['cancel','plain','percent'].map(id=>document.getElementById(id));
let active = null;
const send = row => fetch('/receipt', {method:'POST', headers:{'Content-Type':'application/json'},
    body:JSON.stringify(row), cache:'no-store', keepalive:true});
for (const item of links) {
  item.addEventListener('focus', () => send({kind:'focus',id:item.id}));
  item.addEventListener('click', e => {
    active = item;
    send({kind:'click',id:item.id,trusted:e.isTrusted});
  });
}
window.addEventListener('keyup', e => {
  if (e.code === 'KeyJ' && e.isTrusted && document.hasFocus() &&
      !e.ctrlKey && !e.altKey && !e.metaKey && !e.shiftKey &&
      links.includes(document.activeElement)) {
    send({kind:'ready-key',id:document.activeElement.id,value:e.key,trusted:true});
  }
}, true);
window.addEventListener('keydown', e => {
  if (e.key !== 'k' || !active) return;
  const item = active;
  active = null;
  send({kind:'key',id:item.id,value:e.key,trusted:e.isTrusted});
  const next = links[links.indexOf(item) + 1];
  if (next) next.focus();
}, true);
links[0].focus();
</script>"""


class Page(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path == "/":
            self.server.events.append({"kind": "page-get"})
            body, content_type, disposition = PAGE, "text/html; charset=utf-8", None
        elif self.path.startswith("/download/") and self.path.rsplit("/", 1)[1] in DOWNLOADS:
            field = self.path.rsplit("/", 1)[1]
            self.server.events.append({"kind": "download-get", "id": field})
            name, body = DOWNLOADS[field]
            content_type = "application/octet-stream"
            disposition = "attachment; filename*=UTF-8''" + quote(name, safe="")
        else:
            self.send_error(404)
            return
        self.send_response(200)
        self.send_header("Content-Type", content_type)
        self.send_header("Cache-Control", "no-store")
        self.send_header("Content-Length", str(len(body)))
        if disposition is not None:
            self.send_header("Content-Disposition", disposition)
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        if self.path != "/receipt":
            self.send_error(404)
            return
        try:
            size = int(self.headers.get("Content-Length", "0"))
            if not 0 < size < 2048:
                raise ValueError("invalid receipt size")
            row = json.loads(self.rfile.read(size))
            if row.get("kind") not in ("focus", "key", "click", "ready-key") or row.get("id") not in DOWNLOADS:
                raise ValueError("wrong receipt")
        except (ValueError, AttributeError):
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
    corpus.mkdir(mode=0o700)
    sentinel = corpus / "existing.txt"
    sentinel.write_bytes(b"leave me alone\n")

    def destination_inventory():
        entries = []
        for item in sorted(corpus.iterdir()):
            st = item.lstat()
            row = {"name": item.name, "bytes": st.st_size,
                   "regular": stat.S_ISREG(st.st_mode), "links": st.st_nlink}
            if row["regular"] and st.st_size <= 4096:
                row["sha256"] = hashlib.sha256(item.read_bytes()).hexdigest()
            entries.append(row)
        return entries

    profile = root / "firefox-profile"
    profile.mkdir(mode=0o700)
    prefs = {
        "widget.use-xdg-desktop-portal.file-picker": 1,
        "browser.download.useDownloadDir": False,
        "browser.download.folderList": 2,
        "browser.download.dir": str(corpus),
        "browser.download.lastDir": str(corpus),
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
                        "type='method_call',interface='org.freedesktop.portal.FileChooser',member='SaveFile'",
                        "type='signal',interface='org.freedesktop.portal.Request',member='Response'"],
                        stdout=log,stderr=log)
            desk.wait(lambda:trace.stat().st_size,"private D-Bus monitor")
            with (out / "browser.log").open("wb") as log:
                env = dict(os.environ, MOZ_ENABLE_WAYLAND="1", XDG_SESSION_TYPE="wayland")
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
                              and "Private Firefox save portal test" in (n.get("name") or ""))

            def observed(kind, field):
                rows = [row for row in list(server.events)
                        if row.get("kind") == kind and row.get("id") == field]
                return (rows[0] if rows else None) if kind == "focus" else desk.one(rows)

            browser_view = desk.wait(browser_focused, "exact Firefox native Wayland toplevel", seconds=25)
            print(json.dumps({"firefox": version, "firefox_pid": proc.pid, "app_id": browser_view["app_id"],
                              "browser_view": browser_view["id"]}), flush=True)
            capture = seat.screenshot
            expected_names = {sentinel.name}
            for field in ("cancel", "plain", "percent"):
                filename, body = DOWNLOADS[field]
                target = corpus / filename
                assert {p.name for p in corpus.iterdir()} == expected_names
                desk.wait(lambda: observed("focus", field), "local page focused exact file input")
                assert browser_focused()["id"] == browser_view["id"]
                event_offset = len(server.events)
                request_offset = trace.stat().st_size
                for attempt in range(1, 4):
                    assert browser_focused()["id"] == browser_view["id"]
                    seat.key_after_browser_focus("j")
                    def ready():
                        return next((r for r in list(server.events)[event_offset:]
                                     if r == {"kind": "ready-key", "id": field, "value": "j",
                                              "trusted": True}), None)
                    try:
                        desk.wait(ready, "trusted native keyup on exact download link", seconds=1.5)
                    except AssertionError:
                        if attempt == 3:
                            raise
                    else:
                        break
                assert b"member=SaveFile" not in trace.read_bytes()[request_offset:]
                assert not any(row == {"kind": "download-get", "id": field}
                               for row in list(server.events)[event_offset:]), "early download"
                print(json.dumps({"firefox_save_native_ready": field, "attempt": attempt}), flush=True)
                assert browser_focused()["id"] == browser_view["id"]
                offset = trace.stat().st_size
                seat.key_after_browser_focus("Return")
                click = desk.wait(lambda: observed("click", field), "trusted download link")
                assert click == {"kind":"click", "id":field, "trusted":True}
                def request():
                    tail = trace.read_bytes()[offset:].decode(errors="replace")
                    match = re.search(r"sender=(:[\d.]+).*interface=org\.freedesktop\.portal\.FileChooser; member=SaveFile",tail)
                    return match
                sender = desk.wait(request, "Firefox must request public SaveFile")[1]
                # This Firefox build normalizes percent in the server-proposed
                # name before the portal sees it. Verify that boundary separately.
                suggested = filename.replace("%", "_")
                def requested_name():
                    tail = trace.read_bytes()[offset:].decode(errors="replace")
                    return re.search(r'string "current_name"\s+variant\s+string "([^"]+)"', tail)
                proposal = desk.wait(requested_name, "Firefox SaveFile current_name")[1]
                assert proposal == suggested, (proposal, suggested)

                def handle_token():
                    tail = trace.read_bytes()[offset:].decode(errors="replace")
                    return re.search(r'string "handle_token"\s+variant\s+string "([A-Za-z0-9_]+)"', tail)

                token = desk.wait(handle_token, "Firefox SaveFile request token")[1]

                caller = pid(sender)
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
                def name_field(expected):
                    app = atspi_app()
                    return desk.one(n for n in desk.accessible(app) if n.getRole() in (
                        pyatspi.ROLE_TEXT, pyatspi.ROLE_ENTRY
                    ) and n.getState().contains(pyatspi.STATE_EDITABLE)
                      and n.getState().contains(pyatspi.STATE_SHOWING)
                      and n.queryText().getText(0, -1) == expected)

                try:
                    entry = desk.wait(lambda: name_field(suggested),
                                      "GTK picker shows the exact name proposed by Firefox")
                    assert entry.queryEditableText().setTextContents(filename)
                    desk.wait(lambda: name_field(filename),
                              "GTK SaveFile keeps the explicit Unicode and percent filename")
                    # Measure staging separately from a user-visible published file.
                    staged = [p for p in corpus.iterdir() if p.name not in expected_names]
                    print(json.dumps({"before_approval": field,
                                      "destination_entries": sorted(p.name for p in corpus.iterdir())},
                                     ensure_ascii=False), flush=True)
                    assert not target.exists() and not (corpus / suggested).exists()
                    assert len(staged) <= 1, [p.name for p in staged]
                    for part in staged:
                        st = part.lstat()
                        assert part.suffix == ".part" and stat.S_ISREG(st.st_mode) and st.st_nlink == 1
                        assert st.st_size <= len(body) and body.startswith(part.read_bytes()), part.name
                    capture(out / f"{field}-before.png")
                    verb = "Cancel" if field == "cancel" else "Save"
                    button = desk.wait(lambda: control(verb, pyatspi.ROLE_PUSH_BUTTON), "exact GTK action")
                    assert button.getState().contains(pyatspi.STATE_SENSITIVE) and dialog()["focused"]
                    action = button.queryAction()
                    index, = [i for i in range(action.nActions) if action.getName(i) in ("click", "press")]
                    assert action.doAction(index)
                    request_path = ("/org/freedesktop/portal/desktop/request/"
                                    + sender[1:].replace(".", "_") + "/" + token)
                    def response():
                        tail = trace.read_bytes()[offset:].decode(errors="replace")
                        chunks = re.split(r"(?m)^(?=signal |method call )", tail)
                        for chunk in chunks:
                            if not chunk.startswith("signal ") or "path=" + request_path + ";" not in chunk:
                                continue
                            if "; interface=org.freedesktop.portal.Request; member=Response" not in chunk:
                                continue
                            code = re.search(r"(?m)^\s+uint32 ([0-9]+)$", chunk)
                            if code is None:
                                continue
                            uris = re.findall(r'(?m)^\s+string "(file://[^"]+)"$', chunk)
                            if int(code[1]) == 0 and not uris:
                                continue
                            return int(code[1]), uris
                        return None
                    code, uris = desk.wait(response, "matching broker SaveFile response")
                    print(json.dumps({"portal_response": field, "code": code, "uris": uris},
                                     ensure_ascii=False), flush=True)
                    desk.wait(lambda: dialog() is None, "GTK SaveFile dialog closed")
                    published_name = None
                    if field != "cancel":
                        assert code == 0 and len(uris) == 1, (code, uris)
                        uri = urlsplit(uris[0])
                        assert uri.scheme == "file" and not any((uri.netloc, uri.query, uri.fragment))
                        assert Path(unquote(uri.path, errors="strict")) == target

                        def published_result():
                            names = {p.name for p in corpus.iterdir()}
                            if len(names - expected_names) != 1:
                                return None
                            name, = names - expected_names
                            allowed = {filename, suggested} if field == "percent" else {filename}
                            file = corpus / name
                            return name if name in allowed and file.is_file() and file.read_bytes() == body else None

                        published_name = desk.wait(published_result, "one verified download with no leftover staging")
                        expected_names.add(published_name)
                    else:
                        assert code == 1 and not uris, (code, uris)

                        def cancelled_cleanly():
                            names = {p.name for p in corpus.iterdir()}
                            assert not (names - expected_names - {p.name for p in staged}), names
                            assert not target.exists() and not (corpus / suggested).exists()
                            return names == expected_names

                        desk.wait(cancelled_cleanly, "cancel cleaned up Firefox staging")
                        until = time.monotonic() + 1.2
                        while time.monotonic() < until:
                            assert cancelled_cleanly()
                            time.sleep(0.08)
                    assert pid(desk.DEST) == portal.pid
                    desk.wait(lambda: (row := browser_focused()) and row["id"] == browser_view["id"],
                              "JWM returned focus to exact Firefox window")
                    # Successful Firefox downloads can open the browser's
                    # own Downloads panel. Dismiss it with a native Escape;
                    # cancellation must still return directly to the page.
                    if code == 0:
                        capture(out / f"{field}-before-browser-escape.png")
                        seat.key_after_browser_focus("Escape")
                        assert browser_focused()["id"] == browser_view["id"]
                    seat.key_after_browser_focus("k")
                    key = desk.wait(lambda: observed("key", field), "trusted key reached Firefox after SaveFile")
                    assert key == {"kind":"key", "id":field, "value":"k", "trusted":True}, key
                    assert {p.name for p in corpus.iterdir()} == expected_names
                    assert sentinel.read_bytes() == b"leave me alone\n"
                    receipt = {"case": field, "version": version, "code": code, "filename": filename,
                               "suggested_filename": suggested,
                               "sha256": hashlib.sha256(body).hexdigest() if code == 0 else None,
                               "published": published_name is not None, "published_name": published_name,
                               "exact_filename_preserved": published_name == filename if code == 0 else None,
                               "focus_restored": True, "sent_escape_before_page_key": code == 0,
                               "pre_approval_part_count": len(staged),
                               "firefox_pid": proc.pid, "portal_sender_pid": caller, "gtk_pid": gtk_pid,
                               "native_view": browser_view["id"]}
                    with (out / "firefox-save-native.jsonl").open("a", encoding="utf-8") as result:
                        print(json.dumps(receipt, ensure_ascii=False), file=result)
                    print(json.dumps(receipt, ensure_ascii=False), flush=True)
                except Exception:
                    print(json.dumps({"failure_case": field, "entries": destination_inventory()},
                                     ensure_ascii=False), flush=True)
                    capture(out / f"{field}-failed.png")
                    raise
            assert len([row for row in server.events if row.get("kind") == "click"]) == 3
            assert [row["id"] for row in server.events if row.get("kind") == "download-get"] == [
                "cancel", "plain", "percent"]
        finally:
            (out / "firefox-save-page-events.json").write_text(
                json.dumps(list(server.events), ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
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
