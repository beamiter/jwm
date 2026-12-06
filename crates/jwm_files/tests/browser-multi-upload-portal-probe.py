"""Chrome file input through the real GTK portal on its own X11/session bus."""
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import sys
import threading
from urllib.request import ProxyHandler, build_opener

import pyatspi
from gi.repository import Gio, GLib

from browser_download_filemanager1 import Browser, stop, wait_for

PAGE = b"""<!doctype html><meta charset=utf-8><title>Private Chromium file portal test</title>
<style>input {display:block;margin:8px 30px 30px} label {display:inline-block;padding:12px;background:#dedede}</style>
<label for=choose>Open fixture</label><input type=file id=choose>
<label for=cancel>Cancel fixture</label><input type=file id=cancel>
<label for=multi>Open both fixtures</label><input type=file id=multi multiple>
<label for=multi_cancel>Cancel both fixtures</label><input type=file id=multi_cancel multiple>
<script>
window.events=[];
for (const field of document.querySelectorAll('input')) {
  field.addEventListener('change', async () => {
    const file=field.files[0];
    const selected = field.multiple ? [...field.files] : null;
    const event={id:field.id,type:'change',count:field.files.length};
    if (selected) {
      event.files=await Promise.all(selected.map(async file => {
        const bytes=await file.arrayBuffer();
        const digest=new Uint8Array(await crypto.subtle.digest('SHA-256',bytes));
        return {name:file.name,size:bytes.byteLength,sha256:
          Array.from(digest,x=>x.toString(16).padStart(2,'0')).join('')};
      }));
      event.files.sort((a,b)=>a.name < b.name ? -1 : a.name > b.name ? 1 : 0);
    } else if (file) {
      const bytes=await file.arrayBuffer();
      const digest=new Uint8Array(await crypto.subtle.digest('SHA-256',bytes));
      Object.assign(event,{name:file.name,size:bytes.byteLength,sha256:
        Array.from(digest,x=>x.toString(16).padStart(2,'0')).join('')});
    }
    events.push(event);
  });
  field.addEventListener('cancel', () => events.push({id:field.id,type:'cancel',count:field.files.length}));
}
</script>"""


class Page(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path != "/":
            self.send_error(404)
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Content-Length", str(len(PAGE)))
        self.end_headers()
        self.wfile.write(PAGE)

    def log_message(self, *_):
        pass


def xdo(*args, **kwargs):
    return subprocess.run(("xdotool", *args), check=True, timeout=4, **kwargs)


def owner_pid(bus, name):
    return bus.call_sync("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus",
                         "GetConnectionUnixProcessID", GLib.Variant("(s)", (name,)),
                         GLib.VariantType.new("(u)"), Gio.DBusCallFlags.NONE, 4000, None).unpack()[0]


def visible(pid):
    found = subprocess.run(("xdotool", "search", "--onlyvisible", "--pid", str(pid)),
                           capture_output=True, text=True, timeout=4, check=False)
    return set(found.stdout.splitlines())


def select_when_ready(pid, window, label="Select"):
    title = xdo("getwindowname", window, capture_output=True, text=True).stdout.strip()
    assert title

    def ready_point():
        stack = [(app, False) for app in pyatspi.Registry.getDesktop(0)
                 if app.get_process_id() == pid]
        result = []
        for _ in range(2000):
            if not stack:
                break
            node, in_dialog = stack.pop()
            if node is None:
                continue
            in_dialog = in_dialog or node.name == title
            if in_dialog and node.name == label and node.getRole() == pyatspi.ROLE_PUSH_BUTTON:
                states = node.getState()
                if all(states.contains(state) for state in
                       (pyatspi.STATE_SHOWING, pyatspi.STATE_ENABLED, pyatspi.STATE_SENSITIVE)):
                    x, y, w, h = node.queryComponent().getExtents(pyatspi.DESKTOP_COORDS)
                    if w > 0 and h > 0:
                        result.append((x + w // 2, y + h // 2))
            stack.extend((child, in_dialog) for child in node)
        assert not stack, "chooser tree exceeded bound"
        assert len(result) <= 1, result
        return result[0] if result else None

    x, y = wait_for(ready_point, "GTK Select never became enabled after entering the fixture path")
    rect = dict(line.split("=", 1) for line in xdo(
        "getwindowgeometry", "--shell", window, capture_output=True, text=True).stdout.splitlines()
        if "=" in line)
    left, top, width, height = (int(rect[key]) for key in ("X", "Y", "WIDTH", "HEIGHT"))
    assert left <= x < left + width and top <= y < top + height
    assert xdo("getwindowfocus", capture_output=True, text=True).stdout.strip() == window
    print("enabled native Select hit", x, y, flush=True)
    xdo("mousemove", str(x), str(y), "click", "1")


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
        return wait_for(find, "visible exact file cell " + name)

    x, y, width, height = bounds
    for index, path in enumerate(files):
        _, (cx, cy) = hit(path.name)
        assert x <= cx < x + width and y <= cy < y + height
        assert xdo("getwindowfocus", capture_output=True, text=True).stdout.strip() == window
        if index:
            xdo("keydown", "Control_L")
        try:
            xdo("mousemove", str(cx), str(cy), "click", "1")
        finally:
            if index:
                xdo("keyup", "Control_L")
    def selected(path):
        node, _ = hit(path.name)
        return True if any(item is not None and item.getState().contains(pyatspi.STATE_SELECTED)
                           for item in (node, node.parent)) else None
    for path in files:
        wait_for(lambda: selected(path), "exact selected file " + path.name)
    print("XTEST exact multi-selection " + json.dumps([p.name for p in files], ensure_ascii=False), flush=True)



def main():
    root, out, pid, chrome = sys.argv[1:]
    root, out, pid = Path(root).resolve(), Path(out).resolve(), int(pid)
    assert os.environ["DISPLAY"] == os.environ["JWM_CHOOSER_PRIVATE_DISPLAY"]
    assert os.environ["DBUS_SESSION_BUS_ADDRESS"]
    assert Path(os.environ["HOME"]).resolve().is_relative_to(root)
    assert Path(os.environ["XDG_RUNTIME_DIR"]).resolve().is_relative_to(root)
    assert not os.environ.get("NO_CHROME_XDG_PORTAL_FILE_DIALOG")
    bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
    assert owner_pid(bus, "org.freedesktop.portal.Desktop") == pid
    gtk_pid = owner_pid(bus, "org.freedesktop.impl.portal.desktop.gtk")
    fixture = root / "browser fixture"
    fixture.mkdir()
    desired = fixture / "交接 % 浏览器.txt"
    payload = b"selected native browser fixture\n"
    desired.write_bytes(payload)
    second = fixture / "另一个 β % 文档.txt"
    second_payload = "distinct browser file contents β\n".encode()
    second.write_bytes(second_payload)
    (fixture / "交接 % 浏览器副本.txt").write_bytes(b"do not read the sibling\n")
    profile = root / "chrome-profile"
    profile.mkdir(mode=0o700)
    server = ThreadingHTTPServer(("127.0.0.1", 0), Page)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    url = f"http://127.0.0.1:{server.server_port}/"
    port_path = profile / "DevToolsActivePort"
    trace = out / "browser-bus.log"
    browser = process = monitor = None
    try:
        with (out / "browser.log").open("wb") as err, trace.open("wb") as messages:
            monitor = subprocess.Popen(["stdbuf", "-oL", "dbus-monitor", "--session",
                                        "type='method_call',interface='org.freedesktop.portal.FileChooser',member='OpenFile'",
                                        "type='signal',interface='org.freedesktop.portal.Request',member='Response'"],
                                       stdout=messages, stderr=messages)
            wait_for(lambda: trace.stat().st_size, "private bus monitor did not start")
            process = subprocess.Popen([chrome, "--no-first-run", "--no-default-browser-check", "--disable-sync",
                                        "--disable-background-networking", "--ozone-platform=x11",
                                        "--remote-debugging-address=127.0.0.1", "--remote-debugging-port=0",
                                        f"--user-data-dir={profile}", url], stdout=err, stderr=err,
                                       start_new_session=True)
            opener = build_opener(ProxyHandler({}))

            def target():
                assert process.poll() is None, "Chrome stopped; sandbox was not disabled"
                if not port_path.exists():
                    return None
                port = port_path.read_text().splitlines()
                if not port:
                    return None
                try:
                    with opener.open(f"http://127.0.0.1:{int(port[0])}/json/list", timeout=2) as response:
                        tabs = json.load(response)
                except OSError:
                    return None
                return next((t["webSocketDebuggerUrl"] for t in tabs if t.get("url") == url), None)

            browser = Browser(wait_for(target, "private browser tab unavailable", seconds=18))
            # Bind provenance to the live browser instead of starting a second
            # launcher from a freshly redirected HOME just to query its version.
            version = browser.call("Browser.getVersion")["product"]
            assert version.startswith(("Chrome/", "Chromium/")), version
            print("native browser:", version, "pid", process.pid, flush=True)

            def evaluate(expression):
                return browser.call("Runtime.evaluate", expression=expression,
                                    returnByValue=True).get("result", {}).get("value")

            for field in ("choose", "cancel", "multi", "multi_cancel"):
                before = visible(gtk_pid)
                offset = trace.stat().st_size
                browser.click(f'document.querySelector("label[for={field}]")', "native file input")

                def sender():
                    msg = trace.read_bytes()[offset:].decode(errors="replace")
                    return re.search(r"sender=(:[\d.]+).*interface=org\.freedesktop\.portal\.FileChooser; member=OpenFile", msg)

                match = wait_for(sender, "Chrome did not send public FileChooser.OpenFile")
                caller = owner_pid(bus, match.group(1))
                assert os.getpgid(caller) == process.pid, (caller, process.pid)
                if field.startswith("multi"):
                    def multi_requested():
                        log = trace.read_bytes()[offset:].decode(errors="replace")
                        return re.search(r'string "multiple"\s+variant\s+boolean true', log)
                    wait_for(multi_requested, "native Chrome did not request portal multiple=true")

                def dialog():
                    windows = visible(gtk_pid) - before
                    named = [x for x in windows
                             if xdo("getwindowname", x, capture_output=True, text=True).stdout.strip()]
                    assert len(named) <= 1, named
                    return named[0] if named else None

                window = wait_for(dialog, "GTK provider did not show the browser chooser")
                xdo("windowsize", window, "950", "680")
                xdo("windowmove", window, "56", "64")
                # With no window manager, focusing the native window alone
                # does not unstack it from behind the browser's X11 surface.
                xdo("windowraise", window)
                xdo("windowfocus", "--sync", window)
                assert xdo("getwindowfocus", capture_output=True, text=True).stdout.strip() == window
                subprocess.run(("import", "-window", window, str(out / f"browser-{field}.png")),
                               check=True, timeout=5)
                if field == "choose":
                    xdo("key", "--clearmodifiers", "ctrl+l")
                    subprocess.run(("xclip", "-selection", "clipboard", "-in"), input=os.fsencode(desired),
                                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True, timeout=4)
                    xdo("key", "--clearmodifiers", "ctrl+v")
                    subprocess.run(("import", "-window", window, str(out / "browser-choose-entry.png")),
                                   check=True, timeout=5)
                    # The GTK location entry validates asynchronously. An
                    # early Return can be ignored while Select is disabled.
                    select_when_ready(gtk_pid, window)
                    expected = {"id": field, "type": "change", "count": 1, "name": desired.name,
                                "size": len(payload), "sha256": hashlib.sha256(payload).hexdigest()}
                elif field.startswith("multi"):
                    # Chrome's accepted single-file control left this actual
                    # portal in the intended temporary folder. The two exact
                    # filename rows prove readiness before entering selection
                    # and avoid changing to the alternate typed-location UI.
                    rect = dict(line.split("=",1) for line in xdo(
                        "getwindowgeometry", "--shell",window,capture_output=True,text=True).stdout.splitlines()
                                if "=" in line)
                    dims=tuple(int(rect[key]) for key in ("X","Y","WIDTH","HEIGHT"))
                    title=xdo("getwindowname",window,capture_output=True,text=True).stdout.strip()
                    try:
                        click_exact_files(title,window,gtk_pid,(desired,second),dims)
                    except Exception:
                        subprocess.run(("import","-window",window,str(out/f"browser-{field}-selection-failed.png")),
                                       check=False,timeout=5)
                        raise
                    subprocess.run(("import","-window",window,str(out/f"browser-{field}-selected.png")),
                                   check=True,timeout=5)
                    if field == "multi":
                        select_when_ready(gtk_pid,window,label="Open")
                        contents = [(desired,payload),(second,second_payload)]
                        expected = {"id":field,"type":"change","count":2,"files":
                            sorted([{"name":p.name,"size":len(data),"sha256":hashlib.sha256(data).hexdigest()}
                                    for p,data in contents],key=lambda row: row["name"])}
                    else:
                        xdo("key", "--clearmodifiers", "Escape")
                        expected = {"id":field,"type":"cancel","count":0}
                else:
                    xdo("key", "--clearmodifiers", "Escape")
                    expected = {"id": field, "type": "cancel", "count": 0}
                try:
                    event = wait_for(lambda: evaluate(f'events.findLast(e => e.id === "{field}")'),
                                     field + ": browser did not publish the expected file input event")
                except AssertionError:
                    print("browser inputs at timeout:", evaluate(
                        "Array.from(document.querySelectorAll('input'), el => [el.id,el.files.length])"),
                        flush=True)
                    if window in visible(gtk_pid):
                        subprocess.run(("import", "-window", window, str(out / f"browser-{field}-timeout.png")),
                                       check=False, timeout=5)
                    raise
                assert event == expected, (event, expected)
                assert owner_pid(bus, "org.freedesktop.portal.Desktop") == pid
                receipt = {"browser": version, "browser_main_pid": process.pid, "portal_sender_pid": caller,
                           "gtk_pid": gtk_pid, "window": window, "event": event}
                with (out / "browser-upload.jsonl").open("a", encoding="utf-8") as saved:
                    saved.write(json.dumps(receipt, ensure_ascii=False) + "\n")
                print(json.dumps(receipt, ensure_ascii=False), flush=True)
            assert evaluate("events.length") == 4
    finally:
        if browser is not None:
            browser.socket.close()
        if process is not None:
            try:
                os.killpg(process.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            stop(process)
        stop(monitor)
        server.shutdown()
        server.server_close()


if __name__ == "__main__":
    main()
