"""Drive a real browser download row against private desktop interfaces."""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import errno
import json
import os
import re
import signal
import subprocess
import threading
import time
from urllib.error import URLError
from urllib.request import ProxyHandler, build_opener

from websocket import create_connection

PAYLOAD = b"JWM Files isolated browser download fixture\n"
NAME = "jwm-browser-download.txt"


class FixtureHandler(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path == "/":
            content = b"<html><title>Private download fixture</title></html>"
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
        if self.path == "/payload":
            self.server.payload_sent.set()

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
        # Resolve a live, hittable control after WebUI layout/hover changes.
        # JS only observes: the actual interaction still comes from CDP input.
        query = f"""(() => {{
          const el = ({expression});
          if (!el?.isConnected || el.hidden || el.disabled) return null;
          const r = el.getBoundingClientRect();
          if (!r.width || !r.height) return null;
          const x = r.x + r.width / 2, y = r.y + r.height / 2;
          const hit = el.getRootNode().elementFromPoint(x, y);
          return hit && (hit === el || el.contains(hit)) ? {{x, y}} : null;
        }})()"""

        def evaluate(expr):
            reply = self.call("Runtime.evaluate", expression=expr, returnByValue=True)
            return reply.get("result", {}).get("value")

        previous = None

        def stable_position():
            nonlocal previous
            current = evaluate(query)
            stable = current and current == previous
            previous = current
            return current if stable else None

        point = wait_for(stable_position, "browser button was not stably hittable: " + label)
        self.call("Input.dispatchMouseEvent", type="mouseMoved", **point)
        previous = None
        point = wait_for(stable_position, "browser button moved away on hover: " + label)
        armed = evaluate(f"""(() => {{
          const el = ({expression});
          if (!el?.isConnected) return false;
          globalThis.jwmFixtureTrustedClick = false;
          el.addEventListener('click', event => {{
            globalThis.jwmFixtureTrustedClick = event.isTrusted;
          }}, {{capture: true, once: true}});
          return true;
        }})()""")
        assert armed, "browser button disappeared before click: " + label
        self.call("Input.dispatchMouseEvent", type="mousePressed", button="left", clickCount=1, **point)
        self.call("Input.dispatchMouseEvent", type="mouseReleased", button="left", clickCount=1, **point)
        wait_for(lambda: evaluate("globalThis.jwmFixtureTrustedClick === true"),
                 "trusted native click did not reach the browser button: " + label, seconds=3)


def stop(process):
    if process is not None and process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=4)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=3)


def reveal_route(trace, item, portal_owner):
    # Attribute the exact ShowItems payload to the broker rather than merely
    # accepting that both interfaces appeared somewhere on the private bus.
    calls = re.split(r"(?=^method call )", trace, flags=re.MULTILINE)
    portal = None
    for call in calls:
        header, _, body = call.partition("\n")
        sender = re.search(r"\bsender=([^ ]+)", header)
        if sender is None:
            continue
        sender = sender[1]
        if "interface=org.freedesktop.portal.OpenURI; member=OpenDirectory" in header:
            portal = sender
        if ("interface=org.freedesktop.FileManager1; member=ShowItems" not in header
                or f'string "{item.as_uri()}"' not in body):
            continue
        if portal_owner is None:
            return True
        assert sender == portal_owner, "the exact ShowItems bypassed the portal broker"
        assert portal and portal != portal_owner, "missing client OpenDirectory before broker forwarding"
        return True
    return False


def reveal_download(binary, fixture, item, *, portal_owner=None):
    assert item.name == NAME and not item.exists()
    version = subprocess.check_output([binary, "--version"], text=True, timeout=5).strip()
    profile = fixture / "chrome"
    (profile / "Default").mkdir(mode=0o700, parents=True)
    (profile / "Default/Preferences").write_text(json.dumps({
        "download": {"default_directory": str(item.parent), "prompt_for_download": False},
    }))
    server = ThreadingHTTPServer(("127.0.0.1", 0), FixtureHandler)
    server.payload_sent = threading.Event()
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
                "type='method_call',interface='org.freedesktop.portal.OpenURI',member='OpenDirectory'",
            ], stdout=bus_log, stderr=bus_log)
            wait_for(lambda: trace.stat().st_size, "private D-Bus monitor did not start")
            url = f"http://127.0.0.1:{server.server_port}/"
            process = subprocess.Popen([
                binary, "--no-first-run", "--no-default-browser-check", "--disable-sync",
                "--disable-background-networking", "--ozone-platform=x11",
                "--remote-debugging-address=127.0.0.1", "--remote-debugging-port=0",
                f"--user-data-dir={profile}", url,
            ], stdout=output, stderr=output, start_new_session=True)
            port_path = profile / "DevToolsActivePort"
            def ready():
                assert process.poll() is None, "isolated Chrome exited; sandbox remains enabled"
                return port_path.is_file() and port_path.read_text().splitlines()
            port = int(wait_for(ready, "Chrome DevTools did not start")[0])
            loopback = build_opener(ProxyHandler({}))
            def target():
                assert process.poll() is None, "isolated Chrome exited before exposing its fixture tab"
                try:
                    with loopback.open(f"http://127.0.0.1:{port}/json/list", timeout=2) as response:
                        tabs = json.load(response)
                except (TimeoutError, ConnectionError):
                    # The port file can exist before DevTools serves the list.
                    return None
                except URLError as exc:
                    if isinstance(exc.reason, TimeoutError) or getattr(exc.reason, "errno", None) in (
                        errno.ECONNREFUSED, errno.ECONNRESET,
                    ):
                        return None
                    raise
                return next((tab["webSocketDebuggerUrl"] for tab in tabs if tab.get("url") == url), None)
            browser = Browser(wait_for(target, "fixture tab did not load", seconds=18))
            # Stage the real attachment independently of an initial content
            # hit test while Chrome is opening its first native window. The
            # feature under test is the native click on Chrome's download row.
            navigation = browser.call("Page.navigate", url=url + "payload")
            if navigation.get("errorText") not in (None, "net::ERR_ABORTED"):
                raise AssertionError(f"attachment navigation failed: {navigation}")
            assert server.payload_sent.wait(10), "Chrome did not request the loopback attachment"
            wait_for(lambda: item.is_file() and item.read_bytes() == PAYLOAD,
                     "the browser did not save the requested fixture bytes", seconds=15)
            browser.call("Page.navigate", url="chrome://downloads/")
            browser.call("Page.bringToFront")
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
            wait_for(lambda: reveal_route(trace.read_text(), item, portal_owner),
                     f"{version}: trusted click reached Downloads, but no verified desktop reveal route")
            return version
    except Exception:
        for path in (log, trace):
            if path.is_file():
                print(path.read_text(errors="replace")[-5000:])
        raise
    finally:
        if browser is not None:
            browser.socket.close()
        if process is not None:
            # Chrome has its own fixture-only process group. Reap workers too
            # so none can recreate profile files while the parent removes it.
            try:
                os.killpg(process.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            stop(process)
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        stop(monitor)
        server.shutdown()
        server.server_close()
        thread.join(timeout=2)
