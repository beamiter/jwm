"""Observe real Chrome FileList on a private Wayland seat and public file portal."""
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
from http.server import ThreadingHTTPServer
from urllib.request import ProxyHandler, build_opener

from browser_download_filemanager1 import Browser, stop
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

def main(root, out, broker, chrome, *, seat_context=fixture.display_session):
    assert os.geteuid() != 0 and os.environ["GDK_BACKEND"] == "wayland"
    assert os.environ["DBUS_SESSION_BUS_ADDRESS"]
    assert not any(os.environ.get(k) for k in ("DISPLAY","WAYLAND_DISPLAY","WAYLAND_SOCKET","SWAYSOCK",
                                               "NO_CHROME_XDG_PORTAL_FILE_DIALOG"))
    assert all(Path(os.environ[k]).resolve().is_relative_to(root)
               for k in ("HOME","XDG_RUNTIME_DIR","XDG_CONFIG_HOME","XDG_DESKTOP_PORTAL_DIR"))
    corpus = root / "browser fixture"
    corpus.mkdir()
    payloads = {"交接 % 甲.txt": b"native Wayland browser alpha\n",
                "资料 β % 乙.txt": b"native Wayland browser beta\n"}
    decoy = "交接 % 甲 copy.txt"
    for name, body in {**payloads, decoy: b"not selected\n"}.items():
        (corpus / name).write_bytes(body)
    profile = root / "chrome-profile"
    (profile / "Default").mkdir(parents=True, mode=0o700)
    (profile / "Default/Preferences").write_text(json.dumps({"selectfile":{"last_directory":str(corpus)}}))
    with seat_context(root,"wayland") as seat, \
         ThreadingHTTPServer(("127.0.0.1",0), upload.Page) as server:
        fixture.verify_owned_socket(seat.wayland,seat.owner)
        fixture.run("dbus-update-activation-environment","WAYLAND_DISPLAY","GDK_BACKEND",
                    "XDG_CURRENT_DESKTOP","XDG_CONFIG_HOME","XDG_DATA_HOME",
                    "XDG_RUNTIME_DIR","XDG_DESKTOP_PORTAL_DIR","NO_AT_BRIDGE")
        assert pyatspi.Registry.getDesktop(0) is not None
        threading.Thread(target=server.serve_forever,daemon=True).start()
        url = f"http://127.0.0.1:{server.server_port}/"
        proc = mon = portal = browser = None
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
            with (out/"browser.log").open("wb") as log:
                proc = subprocess.Popen([str(chrome),"--no-first-run","--no-default-browser-check","--disable-sync",
                        "--disable-background-networking","--ozone-platform=wayland",
                        "--proxy-server=http://127.0.0.1:9",
                        "--remote-debugging-address=127.0.0.1","--remote-debugging-port=0",
                        f"--user-data-dir={profile}",url],stdout=log,stderr=log,start_new_session=True)
            opener = build_opener(ProxyHandler({}))
            port_file = profile / "DevToolsActivePort"
            def target():
                assert proc.poll() is None, "Chrome exited; its sandbox was not disabled"
                if not port_file.exists():
                    return None
                lines = port_file.read_text().splitlines()
                if not lines:
                    return None
                try:
                    with opener.open(f"http://127.0.0.1:{int(lines[0])}/json/list",timeout=2) as reply:
                        tabs = json.load(reply)
                except OSError:
                    return None
                return next((tab["webSocketDebuggerUrl"] for tab in tabs if tab.get("url")==url),None)
            browser = Browser(desk.wait(target,"private Chrome fixture tab",seconds=20))
            version = browser.call("Browser.getVersion")["product"]
            assert version.startswith(("Chrome/","Chromium/"))
            def native(match):
                return desk.one(n for n in desk.nodes(seat.message("-t","get_tree"))
                                if n.get("app_id") and match(n))
            browser_view = desk.wait(lambda:native(lambda n:n.get("pid")==proc.pid and
                                     "Private Chromium file portal test" in (n.get("name") or "")),
                                     "exact Chrome native Wayland toplevel")
            print(json.dumps({"chrome":version,"chrome_pid":proc.pid,"app_id":browser_view["app_id"],
                              "browser_view":browser_view["id"]}),flush=True)
            def evaluate(expression):
                return browser.call("Runtime.evaluate",expression=expression,
                                    returnByValue=True)["result"].get("value")
            capture = getattr(seat,"screenshot",lambda output:fixture.run("grim",str(output)))
            for field in ("multi","multi_cancel"):
                offset = trace.stat().st_size
                browser.call("Page.bringToFront")
                browser.click(f'document.querySelector("label[for={field}]")',"trusted browser file input")
                def request():
                    tail = trace.read_bytes()[offset:].decode(errors="replace")
                    match = re.search(r"sender=(:[\d.]+).*interface=org\.freedesktop\.portal\.FileChooser; member=OpenFile",tail)
                    return match if match and re.search(r'string "multiple"\s+variant\s+boolean true',tail) else None
                caller = pid(desk.wait(request,"Chrome must request public OpenFile with multiple=true")[1])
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
                    table, rows = desk.wait(table_and_rows,"exact two targets and decoy visible in Chrome-selected folder")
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
                    event = desk.wait(lambda:evaluate(f'events.findLast(e => e.id === "{field}")'),
                                      "actual Chrome file input event")
                    expected = {"id":field,"type":"cancel","count":0}
                    if field=="multi":
                        expected = {"id":field,"type":"change","count":2,"files":sorted(
                            [{"name":name,"size":len(body),"sha256":hashlib.sha256(body).hexdigest()}
                             for name,body in payloads.items()],key=lambda row:row["name"])}
                    assert event==expected,(event,expected)
                    assert evaluate(f'document.getElementById("{field}").files.length')==expected["count"]
                    assert pid(desk.DEST)==portal.pid
                    focus_restored = None
                    if hasattr(seat,"key_after_browser_focus"):
                        desk.wait(lambda: (row:=native(lambda n:n.get("id")==browser_view["id"]))
                                  and row.get("focused"),"JWM returned focus to the exact Chrome window")
                        assert evaluate("(() => { window.portalFocusKey=null; "
                                        "window.addEventListener('keydown', e => "
                                        "{ window.portalFocusKey=[e.key,e.isTrusted]; }, "
                                        "{capture:true,once:true}); return true; })()")
                        seat.key_after_browser_focus("k")
                        observed = desk.wait(lambda:evaluate("window.portalFocusKey"),"key reached Chrome after chooser")
                        assert observed==["k",True], observed
                        focus_restored = True
                    receipt = {"event":event,"chrome":version,"chrome_pid":proc.pid,"portal_sender_pid":caller,
                               "provider_pid":gtk_pid,"chooser_view":view["id"],"rows":rows,
                               "wayland":True,"xwayland":False,"input":"trusted-cdp-and-atspi",
                               "focus_restored_with_key":focus_restored,
                               "focus_return_browser_view":browser_view["id"] if focus_restored else None}
                    with (out/"chrome-native-wayland.jsonl").open("a",encoding="utf-8") as result:
                        print(json.dumps(receipt,ensure_ascii=False),file=result)
                    print(json.dumps(receipt,ensure_ascii=False),flush=True)
                except Exception:
                    capture(out/f"{field}-failed.png")
                    raise
            assert evaluate("events.length")==2
        finally:
            if browser is not None:
                browser.socket.close()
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
