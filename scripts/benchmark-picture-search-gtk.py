#!/usr/bin/python3
"""Time a GTK 3 search client connected to Picture's Rust PhotoSearch worker.

The shipping viewer uses winit. These samples include debounce, IPC and GTK
model updates through GdkFrameClock::after-paint on a private display. They
exclude fixture setup, physical input, compositor presentation and scanout.
"""

import argparse
import contextlib
import json
import math
import os
from pathlib import Path
import secrets
import select
import signal
import socket
import statistics
import subprocess
import tempfile
import threading
import time

ROOT = Path(__file__).resolve().parents[1]
QUERIES = (
    "name:nonmatch",
    "name:nonmatcher",
    "camera:orchid",
    "camera:orchid lens:35",
    "camera:absent",
    "name:take camera:orchid",
    "name:take-0000 camera:orchid",
)
CARGO = [
    "cargo", "test", "--release", "--locked", "--manifest-path",
    "crates/jwm_apps/Cargo.toml", "--lib", "--",
]
TEST = [
    "viewer::search::bench::gtk_bridge", "--ignored", "--exact", "--nocapture",
    "--test-threads=1",
]


@contextlib.contextmanager
def process(command, **options):
    with subprocess.Popen(command, start_new_session=True, **options) as child:
        try:
            yield child
        finally:
            if child.poll() is None:
                os.killpg(child.pid, signal.SIGTERM)
                try:
                    child.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    os.killpg(child.pid, signal.SIGKILL)


def display_number(server):
    if not select.select([server.stdout], [], [], 15)[0]:
        raise TimeoutError("X server did not report a display")
    return int(server.stdout.readline())


@contextlib.contextmanager
def private_xwayland(client, runtime):
    # Xwayland accepts a pre-bound listener, so even on hosts without
    # filesystem sockets the only X11 endpoint is authenticated loopback.
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen(8)
        number = listener.getsockname()[1] - 6000
        if number <= 0:
            raise RuntimeError("invalid ephemeral X11 port")
        auth = runtime / "Xauthority"
        auth.touch(mode=0o600, exist_ok=False)
        display = f"127.0.0.1:{number}"
        os.environ.update(XAUTHORITY=str(auth), DISPLAY=display)
        subprocess.run(["xauth", "-q"], check=True, text=True,
                       input=f"add {display} MIT-MAGIC-COOKIE-1 {secrets.token_hex(16)}\n")
        with process(
            ["Xwayland", f":{number}", "-listenfd", str(listener.fileno()), "-displayfd", "1",
             "-nolisten", "tcp", "-nolisten", "unix", "-nolisten", "local", "-auth", str(auth),
             "-geometry", "1280x800", "-shm", "-noreset"],
            env=dict(os.environ, WAYLAND_SOCKET=str(client.fileno())),
            pass_fds=(client.fileno(), listener.fileno()), stdout=subprocess.PIPE,
        ) as server:
            client.close()
            listener.close()
            if display_number(server) != number:
                raise RuntimeError("wrong private Xwayland display")
            denied = subprocess.run(["xdpyinfo"], env=dict(os.environ, XAUTHORITY="/dev/null"),
                                    stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, timeout=5)
            if denied.returncode == 0:
                raise RuntimeError("Xwayland allowed an unauthenticated connection")
            subprocess.run(["xdpyinfo"], check=True, stdout=subprocess.DEVNULL, timeout=5)
            yield


@contextlib.contextmanager
def private_display(backend, runtime, xwayland):
    for name in ("DISPLAY", "XAUTHORITY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET",
                 "WAYLAND_SERVER_SOCKET", "DBUS_SESSION_BUS_ADDRESS", "AT_SPI_BUS_ADDRESS",
                 "GTK_MODULES"):
        os.environ.pop(name, None)
    os.environ.update(GDK_BACKEND=backend, XDG_SESSION_TYPE=backend, NO_AT_BRIDGE="1",
                      XDG_RUNTIME_DIR=str(runtime), GSETTINGS_BACKEND="memory")
    if backend == "x11" and not xwayland:
        # Fail before Xvfb enumerates every display if the host forbids listeners.
        with socket.socket(socket.AF_UNIX) as probe:
            probe.bind(str(runtime / "probe"))
        auth = runtime / "Xauthority"
        auth.touch(mode=0o600, exist_ok=False)
        os.environ["XAUTHORITY"] = str(auth)
        cookie = secrets.token_hex(16)

        def authorize(display):
            subprocess.run(["xauth", "-q"], check=True, text=True,
                           input=f"add {display} MIT-MAGIC-COOKIE-1 {cookie}\n")

        # The server reads the cookie at startup. Install the client record
        # once Xvfb has selected a free display.
        authorize(":0")
        with process(["Xvfb", "-displayfd", "1", "-screen", "0", "1280x800x24",
                      "-auth", str(auth), "-nolisten", "tcp"], stdout=subprocess.PIPE) as server:
            os.environ["DISPLAY"] = f":{display_number(server)}"
            authorize(os.environ["DISPLAY"])
            yield
    else:
        # Single-client Weston uses no global display name. libwayland takes
        # ownership of the client fd when GTK opens the display.
        server, client = socket.socketpair()
        with server, client, process(
            ["weston", "--backend=headless-backend.so", "--no-config", "--use-pixman",
             "--shell=kiosk-shell.so", "--idle-time=0", "--width=1280", "--height=800"],
            env=dict(os.environ, WAYLAND_SERVER_SOCKET=str(server.fileno())),
            pass_fds=(server.fileno(),),
        ):
            server.close()
            if xwayland:
                with private_xwayland(client, runtime):
                    yield
            else:
                os.environ["WAYLAND_SOCKET"] = str(client.detach())
                yield


def validate(reply, query, previous, count):
    stop = min(count, 1000) if "name:take-0000" in query else count
    indices = range(0, stop, 100) if "camera:orchid" in query else range(0)
    if (reply["query"] != query or reply["revision"] <= previous
            or reply["scanned"] != count or reply["unavailable"] != 0
            or reply["matches"] != len(indices)
            or len(reply["rows"]) != min(512, len(indices))
            or not reply["status"].startswith(f"{len(indices)} 项匹配 · 已检查 {count}/{count}")):
        raise AssertionError(f"incorrect or incomplete search for {query!r}")
    for expected, (index, title, summary) in zip(indices[:512], reply["rows"], strict=True):
        if (index != expected or title != f"take-{index:07}.jpg"
                or "orchid" not in summary.lower() or "35" not in summary):
            raise AssertionError(f"bad row for {query!r} at index {expected}")


def run(args, bridge, output):
    import gi
    gi.require_version("Gtk", "3.0")
    gi.require_version("Gdk", "3.0")
    gi.require_foreign("cairo")
    from gi.repository import Gdk, GLib, Gtk

    display = Gdk.Display.get_default()
    expected = {"x11": "GdkX11Display", "wayland": "GdkWaylandDisplay"}[args.backend]
    if display is None or display.__gtype__.name != expected:
        raise RuntimeError(f"expected {expected}, got {display!r}")

    def wait(predicate, description, seconds=30):
        expired = False

        def timeout():
            nonlocal expired
            expired = True
            return False

        source = GLib.timeout_add_seconds(seconds, timeout)
        try:
            while not predicate():
                if expired:
                    raise TimeoutError(description)
                GLib.MainContext.default().iteration(True)
        finally:
            if not expired:
                GLib.source_remove(source)

    replies = []

    def read_bridge():
        for line in bridge.stdout:
            _, marker, payload = line.partition("JWM_BRIDGE ")
            if marker:
                GLib.idle_add(replies.append, payload)
        GLib.idle_add(replies.append, None)

    def receive(seconds):
        wait(lambda: replies, "waiting for Rust search bridge", seconds)
        payload = replies.pop(0)
        if payload is None:
            raise RuntimeError("Rust search bridge closed before sending a result")
        return json.loads(payload)

    threading.Thread(target=read_bridge, daemon=True).start()
    ready = receive(1800)
    if not ready["ready"] or ready["count"] != args.count:
        raise AssertionError("wrong fixture scope")

    window = Gtk.Window(title="Picture metadata search benchmark")
    window.set_default_size(920, 640)
    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
    window.add(box)
    entry, status, tree = Gtk.SearchEntry(), Gtk.Label(), Gtk.TreeView()
    for column, heading in enumerate(("Photo", "Metadata")):
        tree.append_column(Gtk.TreeViewColumn(heading, Gtk.CellRendererText(), text=column))
    scroller = Gtk.ScrolledWindow()
    scroller.add(tree)
    box.pack_start(entry, False, False, 0)
    box.pack_start(status, False, False, 0)
    box.pack_start(scroller, True, True, 0)
    window.show_all()
    wait(lambda: window.get_mapped() and tree.get_mapped(), "mapping GTK window")
    clock = window.get_frame_clock()
    drawn, frames = {}, []

    def draw(widget, _context):
        drawn[widget] = clock.get_frame_counter()
        return False

    def after_paint(frame_clock):
        frame = frame_clock.get_frame_counter()
        if drawn.get(tree) == frame == drawn.get(status):
            frames.append((time.perf_counter_ns(), frame))

    for widget in (tree, status):
        widget.connect_after("draw", draw)
    clock.connect("after-paint", after_paint)

    def paint():
        frames.clear()
        drawn.clear()
        tree.queue_draw()
        status.queue_draw()
        wait(lambda: frames, "waiting for result list and status to paint together")
        return frames[0]

    paint()
    times = {query: [] for query in QUERIES}
    mode = os.environ.get("JWM_PHOTO_BENCH_MODE", "unspecified")
    server = "Xwayland+Weston" if args.xwayland else ("Xvfb" if args.backend == "x11" else "Weston")
    previous = -1
    for trial in range(args.warmup + args.samples):
        for query in QUERIES:
            starts = []

            def changed(widget):
                if widget.get_text() == query:
                    starts.append(time.perf_counter_ns())

            handler = entry.connect("changed", changed)
            entry.set_text(query)
            entry.disconnect(handler)
            start, = starts
            print(query, file=bridge.stdin, flush=True)
            reply = receive(600)
            received = time.perf_counter_ns()
            model = Gtk.ListStore(str, str)
            for _, title, summary in reply["rows"]:
                model.append([title, summary])
            tree.set_model(model)
            status.set_text(reply["status"])
            end, frame = paint()
            validate(reply, query, previous, args.count)
            previous = reply["revision"]
            visible = tree.get_visible_range()
            if (entry.get_text() != query or status.get_text() != reply["status"]
                    or len(model) != len(reply["rows"])
                    or (len(model) and (not visible or visible[0].to_string() != "0"
                                        or list(model[0]) != reply["rows"][0][1:]))):
                raise AssertionError(f"wrong GTK state for {query!r}")
            warmup = trial < args.warmup
            record = dict(mode=mode, backend=args.backend, server=server,
                          display_type=expected, count=args.count,
                          trial=trial, warmup=warmup, query=query, revision=previous,
                          matches=reply["matches"], rows=len(model), frame=frame,
                          changed_to_reply_ns=received - start,
                          reply_to_after_paint_ns=end - received,
                          changed_to_after_paint_ns=end - start)
            print(json.dumps(record), file=output, flush=True)
            if not warmup:
                times[query].append((end - start) / 1e6)

    window.destroy()
    display.sync()
    return times


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--backend", choices=("x11", "wayland"), required=True)
    parser.add_argument("--xwayland", action="store_true",
                        help="use private Xwayland on Weston instead of Xvfb for X11")
    parser.add_argument("--test-binary", type=Path,
                        help="prebuilt jwm-apps release library test binary")
    parser.add_argument("--count", type=int, default=100_000)
    parser.add_argument("--samples", type=int, default=3, help="retained rounds")
    parser.add_argument("--warmup", type=int, default=1, help="excluded rounds")
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    if not (1 <= args.count <= 1_000_000 and 1 <= args.samples <= 100 and 0 <= args.warmup <= 20):
        parser.error("expected count 1..1000000, samples 1..100 and warmup 0..20")
    if args.xwayland and args.backend != "x11":
        parser.error("--xwayland requires --backend x11")
    command = ([str(args.test_binary.resolve())] if args.test_binary else CARGO) + TEST
    args.output.parent.mkdir(exist_ok=True, parents=True)
    with tempfile.TemporaryDirectory(prefix="picture-gtk-") as directory:
        root = Path(directory)
        photos = root / "photos"
        photos.mkdir()
        with private_display(args.backend, root, args.xwayland):
            env = dict(os.environ, JWM_PHOTO_BENCH_DIR=str(photos),
                       JWM_PHOTO_BENCH_COUNT=str(args.count))
            with process(command, cwd=ROOT, env=env, stdin=subprocess.PIPE,
                         stdout=subprocess.PIPE, encoding="utf-8") as bridge:
                with args.output.open("w", encoding="utf-8") as output:
                    times = run(args, bridge, output)
                bridge.stdin.close()
                if bridge.wait(timeout=120) != 0:
                    raise RuntimeError("Rust search bridge failed")
    for query, values in times.items():
        p95 = sorted(values)[math.ceil(0.95 * len(values)) - 1]
        print(f"{args.backend} {args.count} {query!r} n={len(values)} "
              f"changed→after-paint P50/P95 {statistics.median(values):.3f}/{p95:.3f} ms")


if __name__ == "__main__":
    main()
