#!/usr/bin/env python3
"""Exercise the window prism on private GLX or sample an explicit live JWM session."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import socket
import struct
import subprocess
import tempfile
import time

from private_x11_glx import FIXTURE, private_desktop


def require(condition, message):
    if not condition:
        raise AssertionError(message)


def active(ipc):
    return FIXTURE.query(ipc, "get_effects")["overview"]


def idle(ipc, duration):
    """Two read-only samples. No benchmark, damage injection or IPC polling in between."""
    with socket.socket(socket.AF_UNIX) as client:
        client.connect(str(ipc))
        pid, uid, _ = struct.unpack("3i", client.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
    require(uid == os.getuid(), "unexpected IPC owner")

    def sample():
        frames = FIXTURE.query(ipc, "get_metrics")["frame_count"]
        fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
        return dict(ns=time.monotonic_ns(), frames=frames, ticks=int(fields[11]) + int(fields[12]),
                    start=fields[19], rss_pages=int(fields[21]))

    require(active(ipc), "overview must be open before idle sampling")
    before = sample()
    time.sleep(duration)
    after = sample()
    require(before["start"] == after["start"] and active(ipc), "session changed during idle")
    seconds = (after["ns"] - before["ns"]) / 1e9
    return dict(before=before, after=after, seconds=seconds,
                frame_delta=after["frames"] - before["frames"], page_size=os.sysconf("SC_PAGE_SIZE"),
                cpu_seconds=(after["ticks"] - before["ticks"]) / os.sysconf("SC_CLK_TCK"))


def measure(ipc, drive):
    """Use the compositor's own dispatch and successful frame boundaries."""
    require(active(ipc), "open the window overview before measuring")
    backend = FIXTURE.query(ipc, "get_version")["backend"]
    kind = {"x11rb": "x11_pointer_to_swap_return", "xcb": "x11_pointer_to_swap_return",
            "wayland-udev": "wayland_pointer_to_render_end"}[backend]
    FIXTURE.command(ipc, "benchmark", {"action": "start", "frames": 100000, "warmup": 3})
    try:
        drive()
    finally:
        report = FIXTURE.command(ipc, "benchmark", {"action": "stop"})["data"]
    require(active(ipc), "overview closed during the measurement")
    count = report["frame_time"]["count"]
    latency = report["input_latency"]
    require(count >= 2 and report["cadence"]["count"] == count - 1, report)
    require(latency["measurement_kind"] == kind and 0 < latency["count"] <= count, report)
    return report


def private_run(binary, backend, work, children):
    env, ipc, power = private_desktop(work, children)
    env.update(LP_NUM_THREADS="2")
    subprocess.run([binary, "--backend", backend, "--gen-config"], env=env, check=True, timeout=15)
    config = work / "XDG_CONFIG_HOME/jwm/config_x11.toml"
    text = FIXTURE.disable_desktop_shell(config.read_text())
    for section, key, value in [("status_bar", "show_bar", "false"),
                                ("behavior", "wallpaper_effect", '"off"'),
                                ("behavior", "overview_enabled", "true"),
                                ("animation", "enabled", "true")]:
        text = FIXTURE.edit_setting(text, section, key, value, False)
    config.write_text(text)
    wm = children.spawn(["dbus-run-session", "--", "env", f"LD_PRELOAD={power}",
                         binary, "--backend", backend], env, work / "jwm.log")

    def query(name):
        return FIXTURE.query(ipc, name)

    def wait(condition, label):
        deadline = time.monotonic() + 18
        while wm.poll() is None and time.monotonic() < deadline:
            try:
                if condition():
                    return
            except (TimeoutError, ConnectionRefusedError):
                pass
            time.sleep(.045)
        if wm.poll() is None and ipc.is_socket():
            for key in ("get_tab_bar", "get_effects", "get_metrics"):
                print(key, query(key), flush=True)
            for key in ("getwindowfocus", "getactivewindow"):
                subprocess.run(["xdotool", key, "getwindowname"], env=env, timeout=5)
        raise AssertionError(f"{backend} timed out waiting for {label}")

    def xdo(*args):
        return subprocess.check_output(["xdotool", *map(str, args)], env=env,
                                       timeout=15, text=True).strip()

    def tabs():
        return [w["id"] for w in query("get_tab_bar")["windows"]]

    def focused(key):
        if query("get_tab_bar")["selected_id"] != key:
            return False
        return (xdo("getwindowfocus", "getwindowname") == names[key]
                and xdo("getactivewindow", "getwindowname") == names[key])

    def open_prism():
        xdo("key", "ctrl+alt+Tab")
        wait(lambda: active(ipc), "Ctrl+Alt+Tab grab")
        xdo("key", "Home")

    wait(ipc.is_socket, "IPC")
    require(query("get_version")["backend"] == backend, "wrong backend")
    xdo("mousemove", 5, 10)
    names, apps = {}, {}
    for i in range(9):
        name = f"Prism{i}"
        app = children.spawn(["xmessage", "-name", name, "-title", name, name], env, work / name)
        wait(lambda: any(w["name"] == name for w in query("get_windows")), name)
        key = next(w["id"] for w in query("get_windows") if w["name"] == name)
        names[key], apps[key] = name, app
    wait(lambda: len(tabs()) == 9, "nine clients")
    width = query("get_monitors")[0]["w"]
    order = tabs()
    start, end = width * 11 // 12, width // 12
    xdo("mousemove", start, 340)
    FIXTURE.command(ipc, "focus_window", {"id": order[0]})
    wait(lambda: focused(order[0]), "initial X focus")
    open_prism()
    time.sleep(1.5)
    settled = idle(ipc, 1.0)
    xdo("mousedown", 1, "mousemove", end, 340)
    time.sleep(.6)
    held = idle(ipc, 1.0)
    xdo("mouseup", 1)
    require(query("get_tab_bar")["selected_id"] == order[0], "drag stole focus")
    xdo("key", "Return")
    wait(lambda: not active(ipc) and focused(order[5]), "five-face swipe and native focus")
    time.sleep(.35)
    require(focused(order[5]), "stationary EnterNotify stole confirmed focus")

    order = tabs()
    open_prism()
    xdo("mousemove", start, 340, "mousedown", 1, "mousemove", end, 340)
    # Wait for a frame with the held gesture before withdrawing the chosen X client.
    frame = query("get_metrics")["frame_count"]
    xdo("mousemove", end + 3, 340)
    wait(lambda: query("get_metrics")["frame_count"] > frame, "held drag frame")
    apps[order[5]].terminate()
    wait(lambda: len(tabs()) == 8 and order[5] not in tabs(), "withdrawn face")
    survivors = tabs()
    current = query("get_tab_bar")["selected_id"]
    xdo("mouseup", 1, "key", "Return")
    wait(lambda: not active(ipc), "stale confirmation dismissed")
    require(survivors == tabs() and focused(current), "withdrawal promoted a replacement")

    open_prism()
    xdo("key", "Next", "space")
    wait(lambda: not active(ipc) and focused(survivors[6]), "PageDown and Space")
    open_prism()
    xdo("mousemove", start, 340, "mousedown", 1)

    def sweep():
        # Uninterrupted XTEST stream. No query/response barriers between moves.
        moves = []
        for i in range(121):
            x = start - (start - end) * (20 - abs(i % 40 - 20)) // 20
            moves.extend(["mousemove", x, 340, "sleep", ".016"])
        xdo(*moves)

    report = measure(ipc, sweep)
    xdo("mouseup", 1, "click", 3)
    wait(lambda: not active(ipc) and focused(survivors[6]), "right-click cancel")
    return dict(environment="Xvfb GLX software, XTEST, DPMS on fixture", backend=backend,
                binary_sha256=hashlib.sha256(binary.read_bytes()).hexdigest(),
                settled=settled, held=held, drag=report)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument("--jwm", type=Path, help="binary for a new isolated X11 session")
    source.add_argument("--session", type=Path, help="explicit IPC socket of a dedicated live session")
    parser.add_argument("--backend", choices=("x11rb", "xcb"), default="x11rb")
    parser.add_argument("--seconds", type=float, default=10.)
    parser.add_argument("--phase", choices=("settled", "held", "drag"), default="drag")
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    if not 1 <= args.seconds <= 600:
        parser.error("--seconds must be in [1, 600]")
    if args.session:
        ipc = args.session
        result = dict(environment="operator-driven session", version=FIXTURE.query(ipc, "get_version"),
                      monitors=FIXTURE.query(ipc, "get_monitors"))
        print("Open Ctrl+Alt+Tab within five seconds. Prepare phase", args.phase, flush=True)
        time.sleep(5)
        print("Sampling", args.phase, flush=True)
        result[args.phase] = (measure(ipc, lambda: time.sleep(args.seconds))
                              if args.phase == "drag" else idle(ipc, args.seconds))
    else:
        with tempfile.TemporaryDirectory(prefix="jwm-prism-") as temp:
            work, children = Path(temp), FIXTURE.Children()
            try:
                result = private_run(args.jwm.resolve(), args.backend, work, children)
            except BaseException:
                for log in work.glob("*.log"):
                    print(log.read_text(errors="replace")[-4000:])
                raise
            finally:
                children.close()
    args.output.write_text(json.dumps(result, indent=2) + "\n")
    print(json.dumps(result, sort_keys=True))


if __name__ == "__main__":
    main()
