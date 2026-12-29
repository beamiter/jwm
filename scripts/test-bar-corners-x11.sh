#!/usr/bin/env bash
# Check one or more built Cairo bars on Linux. Requires xvfb-run and python3-xlib.
# -nolisten unix leaves the abstract listener available without a filesystem socket.
set -euo pipefail
if (( $# == 0 )); then
    set -- "$(dirname "$0")/../target/bar-install/winit_softbuffer_bar/release/winit_softbuffer_bar"
fi
exec xvfb-run -a -s '-screen 0 1280x720x24 -nolisten unix' python3 - "$@" <<'PY'
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

from Xlib import X, display, error


def check(binary, env, composited):
    # Claim only the CM selection. Read the actual window pixels before
    # composition so a transparent zero and an opaque black are distinguishable.
    owner = root.create_window(0, 0, 1, 1, 0, X.CopyFromParent)
    if composited:
        owner.set_selection_owner(selection, X.CurrentTime)
    assert server.get_selection_owner(selection) == (owner if composited else X.NONE)
    edge, theme = ("top", "light") if composited else ("bottom", "dark")
    Path(env["XBAR_CONFIG"]).write_text(f'theme = "{theme}"\nui_theme = "standalone"\n')
    bar = subprocess.Popen([binary], env=env | {"JWM_BAR_POSITION": edge})
    last = None
    try:
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline and bar.poll() is None:
            time.sleep(0.05)
            for window in root.query_tree().children:
                try:
                    if window.get_attributes().map_state != X.IsViewable:
                        continue
                    g = window.get_geometry()
                    if (g.width, g.height) != (1280, 42):
                        continue
                    kind = window.get_full_property(window_type, X.AnyPropertyType)
                    image = window.get_image(0, 0, 1280, 42, X.ZPixmap, 0xffffffff)
                except (error.BadMatch, error.BadWindow, error.BadDrawable):
                    continue  # Toolkit startup can briefly map a different window.

                def pixel(x, y):
                    offset = (1280 * y + x) * 4
                    return int.from_bytes(image.data[offset:offset + 4], sys.byteorder)

                # Sample the arc outside the capsule but inside JWM's smaller
                # window radius, where the original black crescents appeared.
                corners = [pixel(x, y) for x in (7, 1272) for y in (2, 39)]
                fill = pixel(640, 3)
                dock = kind is not None and dock_type in kind.value
                last = g.depth, dock, hex(fill), list(map(hex, corners))
                if not dock or not fill & 0xffffff:
                    continue
                if composited:
                    if g.depth != 32 or not 146 <= fill >> 24 <= 150 or any(corners):
                        continue
                elif any(not c & 0xffffff or (g.depth == 32 and c >> 24 != 255) for c in corners):
                    continue
                print(binary.name, edge, theme, last)
                return
        raise AssertionError(f"{binary} {edge} exit={bar.poll()} last frame={last}")
    finally:
        bar.terminate()
        try:
            bar.wait(timeout=2)
        except subprocess.TimeoutExpired:
            bar.kill()
            bar.wait()
        owner.destroy()
        server.sync()


server = display.Display()
root = server.screen().root
selection = server.intern_atom("_NET_WM_CM_S0")
window_type = server.intern_atom("_NET_WM_WINDOW_TYPE")
dock_type = server.intern_atom("_NET_WM_WINDOW_TYPE_DOCK")
with tempfile.TemporaryDirectory() as work:
    env = {k: v for k, v in os.environ.items()
           if not k.startswith(("JWM_", "XBAR_", "WAYLAND_"))}
    env.update(XDG_CONFIG_HOME=work, XDG_RUNTIME_DIR=work, XBAR_CONFIG=f"{work}/xbar.toml",
               DBUS_SESSION_BUS_ADDRESS=f"unix:path={work}/bus", GTK_USE_PORTAL="0",
               GDK_BACKEND="x11", LIBGL_ALWAYS_SOFTWARE="1", JWM_BAR_THICKNESS="42",
               JWM_BAR_LAYOUT="single", JWM_DESKTOP_SHELL="1", RUST_LOG="error")
    for path in sys.argv[1:]:
        for active in (True, False):
            check(Path(path).resolve(), env, active)
server.close()
PY
