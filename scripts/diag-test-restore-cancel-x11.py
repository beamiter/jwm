#!/usr/bin/env python3
"""Check workspace, tab and switcher actions on isolated X11RB and XCB sessions.

Build jwm first. Requires Xvfb with GLX, dbus-run-session, xmessage and xdotool.
Each test owns its display, runtime directory, session bus and all test windows.
"""
import argparse
import importlib.util
import json
from pathlib import Path
import socket
import subprocess
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location("private_desktop", ROOT / "eva/tests/desktop-ipc.py")
FIXTURE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(FIXTURE)


def run_case(binary, backend, work, children):
    env = FIXTURE.isolated_environment()
    for var in ("HOME", "XDG_CONFIG_HOME", "XDG_RUNTIME_DIR", "XDG_CACHE_HOME",
                "XDG_STATE_HOME", "XDG_DATA_HOME"):
        (work / var).mkdir(mode=0o700)
        env[var] = str(work / var)
    env.update(LIBGL_ALWAYS_SOFTWARE="1", LP_NUM_THREADS="2", JWM_COMPOSITOR_API="glx",
               DBUS_SYSTEM_BUS_ADDRESS="unix:path=" + str(work / "no-system-bus"))
    env["DISPLAY"] = children.display("Xvfb", env, work)
    ipc = work / "XDG_RUNTIME_DIR/jwm-ipc.sock"
    subprocess.run([binary, "--backend", backend, "--gen-config"], env=env, check=True, timeout=15)
    config = work / "XDG_CONFIG_HOME/jwm/config_x11.toml"
    text = FIXTURE.disable_desktop_shell(config.read_text())
    text = FIXTURE.edit_setting(text, "status_bar", "show_bar", "false")
    text = FIXTURE.edit_setting(text, "animation", "enabled", "false")
    text = FIXTURE.edit_setting(text, "behavior", "wallpaper_effect", '"off"', False)
    config.write_text(text)
    wm = children.spawn(["dbus-run-session", "--", binary, "--backend", backend],
                        env, work / "jwm.log")

    def query(name):
        return FIXTURE.query(ipc, name)

    def wait(predicate, label):
        deadline = time.monotonic() + 12
        while time.monotonic() < deadline and wm.poll() is None:
            try:
                if predicate():
                    return
            except TimeoutError:
                # Only repeat read-only probes during busy software rendering.
                pass
            time.sleep(.04)
        raise AssertionError(f"{backend} did not reach {label}")

    def xdo(*args):
        subprocess.run(["xdotool", *map(str, args)], env=env, check=True, timeout=8)

    def require(condition, label):
        if not condition:
            raise AssertionError(f"{backend} {label}")

    def tabs():
        return [w["id"] for w in query("get_tab_bar")["windows"]]

    def selected():
        focused = [w["id"] for w in query("get_windows") if w["is_focused"]]
        require(len(focused) <= 1, "more than one focused window")
        return focused[0] if focused else None

    def panel():
        return query("get_system_ui")["kind"]

    wait(ipc.is_socket, "IPC startup")
    require(query("get_version")["backend"] == backend, "unexpected backend")
    named = {}
    for name in ("AuxAlphaX11", "BetaWindowProof", "VisibleNeighbor"):
        children.spawn(["xmessage", "-name", name, "-title", name, name], env, work / name)
        wait(lambda: any(w["name"] == name for w in query("get_windows")), name)
        named[name] = next(w["id"] for w in query("get_windows") if w["name"] == name)
    alpha, beta, neighbor = (named[k] for k in ("AuxAlphaX11", "BetaWindowProof", "VisibleNeighbor"))

    def states():
        return {w["id"]: w["is_minimized"] for w in query("get_windows") if w["id"] in named.values()}

    def cmd(name, args):
        return FIXTURE.command(ipc, name, args)

    for window in (alpha, beta):
        cmd("focus_window", {"id": window})
        wait(lambda: selected() == window, f"focus {window} before minimizing")
        cmd("minimize", {})
        wait(lambda: states().get(window) is True, f"minimize {window}")
    cmd("focus_window", {"id": neighbor})
    wait(lambda: selected() == neighbor, "active neighbor")
    snapshot = {alpha: True, beta: True, neighbor: False}
    require(states() == snapshot, "initial two minimized windows")
    active_tags = query("get_monitors")[0]["active_tags"]

    def open_restore():
        cmd("restore_preview", {})
        wait(lambda: query("get_system_ui")["active"], "restore chooser")
        require(states() == snapshot, "opening restore chooser changed window states")

    open_restore()
    xdo("key", "--clearmodifiers", "Escape")
    wait(lambda: not query("get_system_ui")["active"], "Escape closes restore chooser")
    require(states() == snapshot and selected() == neighbor, "Escape changed minimization or focus")
    require(query("get_monitors")[0]["active_tags"] == active_tags, "Escape changed the workspace")

    open_restore()
    xdo("key", "--clearmodifiers", *list("betawindowproof"))
    xdo("key", "--clearmodifiers", "Return")
    wait(lambda: not query("get_system_ui")["active"], "Return confirms filtered restore")
    wait(lambda: selected() == beta, "exact filtered Beta window now focused")
    require(states() == {alpha: True, beta: False, neighbor: False}, "restored the wrong window or more than one")
    require(query("get_monitors")[0]["active_tags"] == active_tags, "confirm changed the workspace")
    print(json.dumps({"backend": backend, "cancel_preserved": True, "confirmed": "BetaWindowProof",
                      "unselected_still_minimized": True, "workspace_unchanged": True,
                      "open_transport": "IPC restore_preview", "keys": "XTEST", "physical_gesture": False}))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--jwm", type=Path, default=ROOT / "target/debug/jwm")
    args = parser.parse_args()
    for backend in ("x11rb", "xcb"):
        with tempfile.TemporaryDirectory(prefix="jwm-navigation-") as tmp:
            children = FIXTURE.Children()
            try:
                run_case(args.jwm.resolve(), backend, Path(tmp), children)
                print(f"PASS {backend} native restore picker Escape and filtered Return")
            except Exception:
                log = Path(tmp) / "jwm.log"
                if log.exists():
                    print(log.read_text(errors="replace")[-2000:])
                raise
            finally:
                children.close()


if __name__ == "__main__":
    main()
