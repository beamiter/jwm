"""Drive a real browser download row against the private FileManager1 service."""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import subprocess
import threading
import time
from urllib.request import urlopen

from websocket import create_connection

PAYLOAD = b"JWM Files isolated browser download fixture\n"
NAME = "jwm-browser-download.txt"


class FixtureHandler(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path == "/":
            content = b'<html><a id="download" href="/payload">Download fixture</a></html>'
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
        elif self.path == "/payload":
            content = PAYLOAD
            self.send_response(200)
            self.send_header("Content-Type", "text/plain")
            self.send_header("Content-Disposition", f'attachment; filename="{NAME}"')
        else:
            self.send_error(404)
            return
        self.send_header("Content-Length", str(len(content)))
        self.end_headers()
        self.wfile.write(content)

    def log_message(self, *_):
        pass


def wait_for(predicate, reason, seconds=10):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(0.06)
    raise AssertionError(reason)


class Browser:
    def __init__(self, socket):
        # DevTools binds to loopback. Do not accept an address supplied by a page.
        assert socket.startswith("ws://127.0.0.1:")
        self.socket = create_connection(socket, timeout=3, suppress_origin=True)
        self.request = 0

    def call(self, method, **params):
        self.request += 1
        self.socket.send(json.dumps({"id": self.request, "method": method, "params": params}))
        deadline = time.monotonic() + 3
        while time.monotonic() < deadline:
            msg = json.loads(self.socket.recv())
            if msg.get("id") == self.request:
                if "error" in msg:
                    raise AssertionError(f"{method}: {msg['error']}")
                return msg["result"]
        raise TimeoutError(method)

    def click(self, expression, label):
        # JS only locates a visible hit target. CDP then sends actual input.
        query = f"""(() => {{
          const el = ({expression});
          if (!el) return null;
          const r = el.getBoundingClientRect();
          if (!r.width || !r.height || el.hidden) return null;
          return {{x: r.x + r.width/2, y: r.y + r.height/2}};
        }})()"""
        def position():
            reply = self.call("Runtime.evaluate", expression=query, returnByValue=True)
            return reply.get("result", {}).get("value")
        point = wait_for(position, "browser button not visible: " + label)
        self.call("Input.dispatchMouseEvent", type="mousePressed", button="left", clickCount=1, **point)
        self.call("Input.dispatchMouseEvent", type="mouseReleased", button="left", clickCount=1, **point)


def stop(process):
    if process is not None and process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=4)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=3)


def reveal_download(binary, fixture, item):
    assert item.name == NAME and not item.exists()
    version = subprocess.check_output([binary, "--version"], text=True, timeout=5).strip()
    profile = fixture / "chrome"
    (profile / "Default").mkdir(mode=0o700, parents=True)
    (profile / "Default/Preferences").write_text(json.dumps({
        "download": {"default_directory": str(item.parent), "prompt_for_download": False},
    }))
    server = ThreadingHTTPServer(("127.0.0.1", 0), FixtureHandler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    monitor = process = browser = None
    log = fixture / "chrome.log"
    trace = fixture / "chrome-bus.log"
    try:
        with log.open("wb") as output, trace.open("wb") as bus_log:
            monitor = subprocess.Popen([
                "dbus-monitor", "--session",
                "type='method_call',interface='org.freedesktop.FileManager1',member='ShowItems'",
            ], stdout=bus_log, stderr=bus_log)
            wait_for(lambda: trace.stat().st_size, "private D-Bus monitor did not start")
            url = f"http://127.0.0.1:{server.server_port}/"
            process = subprocess.Popen([
                binary, "--no-first-run", "--no-default-browser-check", "--disable-sync",
                "--disable-background-networking", "--ozone-platform=x11",
                "--remote-debugging-address=127.0.0.1", "--remote-debugging-port=0",
                f"--user-data-dir={profile}", url,
            ], stdout=output, stderr=output)
            port_path = profile / "DevToolsActivePort"
            def ready():
                assert process.poll() is None, "isolated Chrome exited; sandbox remains enabled"
                return port_path.is_file() and port_path.read_text().splitlines()
            port = int(wait_for(ready, "Chrome DevTools did not start")[0])
            def target():
                with urlopen(f"http://127.0.0.1:{port}/json/list", timeout=2) as response:
                    tabs = json.load(response)
                return next((tab["webSocketDebuggerUrl"] for tab in tabs if tab.get("url") == url), None)
            browser = Browser(wait_for(target, "fixture tab did not load"))
            browser.click("document.querySelector('#download')", "download fixture")
            wait_for(lambda: item.is_file() and item.read_bytes() == PAYLOAD,
                     "the browser did not save the requested fixture bytes")
            browser.call("Page.navigate", url="chrome://downloads/")
            row = """(() => {
              const manager = document.querySelector('downloads-manager')?.shadowRoot;
              if (!manager) return null;
              const list = manager.querySelector('#downloadsList');
              const items = [...manager.querySelectorAll('downloads-item'),
                  ...(list?.shadowRoot?.querySelectorAll('downloads-item') ?? [])];
              return items.find(el => el.data?.fileName === 'jwm-browser-download.txt')?.shadowRoot;
            })()"""
            def selector():
                expr = f"""(() => {{
                  const root = {row};
                  if (root?.querySelector('#quick-show-in-folder:not([hidden]), #show:not([hidden])'))
                    return 'quick';
                  if (root?.querySelector('#more-actions:not([hidden])')) return 'menu';
                  return null;
                }})()"""
                return browser.call("Runtime.evaluate", expression=expr, returnByValue=True)["result"].get("value")
            if wait_for(selector, "browser download row controls not found") == "menu":
                browser.click(f"({row})?.querySelector('#more-actions:not([hidden])')", "download menu")
                browser.click(f"({row})?.querySelector('#show-in-folder:not([hidden])')", "Show in folder")
            else:
                browser.click(f"({row})?.querySelector('#quick-show-in-folder:not([hidden]), #show:not([hidden])')",
                              "Show in folder")
            wait_for(lambda: "member=ShowItems" in trace.read_text()
                     and item.as_uri() in trace.read_text(),
                     "the browser did not send FileManager1 ShowItems for the exact download URI")
            return version
    except Exception:
        for path in (log, trace):
            if path.is_file():
                print(path.read_text(errors="replace")[-5000:])
        raise
    finally:
        if browser is not None:
            browser.socket.close()
        stop(process)
        stop(monitor)
        server.shutdown()
        server.server_close()
        thread.join(timeout=2)
