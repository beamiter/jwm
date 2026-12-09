"""Exercise Knowledge and citation launches on two displays and private profiles."""

import os
import pathlib
import re
import select
import subprocess
import sys
import tempfile
import time

binary = pathlib.Path(sys.argv[1]).resolve()
uri = "jwm-knowledge:excerpt/0123456789abcdef0123456789abcdef"

def private_display():
    read_end, write_end = os.pipe()
    process = subprocess.Popen(
        ["Xvfb", "-displayfd", str(write_end), "-screen", "0", "1280x900x24", "-nolisten", "tcp"],
        pass_fds=(write_end,),
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    os.close(write_end)
    try:
        assert select.select([read_end], [], [], 6)[0], "private X server did not start"
        number = os.read(read_end, 32).strip().decode()
        assert number.isdecimal(), f"invalid X display {number!r}"
        return process, ":" + number
    except BaseException:
        process.terminate()
        process.wait(timeout=4)
        raise
    finally:
        os.close(read_end)

def windows(display):
    output = subprocess.run(
        ["xwininfo", "-display", display, "-root", "-tree"],
        capture_output=True, text=True, check=True, timeout=3,
    ).stdout
    pids = []
    for window in re.findall(r'^\s*(0x[0-9a-f]+) "JWM Files(?:[^"]*)":', output, re.MULTILINE):
        info = subprocess.run(
            ["xprop", "-display", display, "-id", window, "_NET_WM_PID"],
            timeout=3, capture_output=True, text=True,
        ).stdout
        pid = re.search(r"= (\d+)", info)
        if pid:
            pids.append(int(pid.group(1)))
    return sorted(pids)

def until(expected, description):
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        if expected():
            return
        time.sleep(0.06)
    raise AssertionError(description)

with tempfile.TemporaryDirectory(prefix="jwm-anchor-routing-") as directory:
    path = pathlib.Path(directory)
    runtime = path / "runtime"
    runtime.mkdir(mode=0o700)
    profiles = {}
    for key in ("first", "second"):
        base = path / key
        for folder in ("home", "data", "config", "cache", "state"):
            (base / folder).mkdir(parents=True, mode=0o700)
        profiles[key] = dict(
            os.environ, HOME=str(base / "home"), XDG_DATA_HOME=str(base / "data"),
            XDG_STATE_HOME=str(base / "state"), XDG_CONFIG_HOME=str(base / "config"),
            XDG_CACHE_HOME=str(base / "cache"), XDG_RUNTIME_DIR=str(runtime),
            GDK_BACKEND="x11", GSK_RENDERER="cairo", GTK_A11Y="none",
            GIO_USE_VFS="local", GIO_USE_VOLUME_MONITOR="unix",
        )
        for name in ("XAUTHORITY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET"):
            profiles[key].pop(name, None)
    owned = []
    try:
        for _ in range(2):
            process, display = private_display()
            owned.append(process)
            if len(owned) == 1:
                first_display = display
            else:
                second_display = display

        def spawn(display, profile, *argv):
            process = subprocess.Popen(
                [str(binary), *argv],
                env=dict(profiles[profile], DISPLAY=display),
                stdout=subprocess.DEVNULL,
                stderr=None,
            )
            owned.append(process)
            print("launch", process.pid, display, profile, argv, flush=True)
            return process

        primary = spawn(first_display, "first")
        until(lambda: windows(first_display) == [primary.pid], "initial browser didn't open")
        forwarded = spawn(first_display, "first", "--open-anchor", uri)
        assert forwarded.wait(timeout=8) == 0
        until(
            lambda: windows(first_display) == [primary.pid, primary.pid],
            "citation on same display/profile did not reuse primary",
        )
        different_profile = spawn(first_display, "second", "--open-anchor", uri)
        until(
            lambda: windows(first_display) == sorted([primary.pid, primary.pid, different_profile.pid]),
            "same display citation was not isolated to its own profile",
        )
        different_display = spawn(second_display, "first", "--open-anchor", uri)
        try:
            until(
                lambda: windows(second_display) == [different_display.pid],
                "citation on a separate display did not stay there",
            )
        except AssertionError:
            print("actual windows", first_display, windows(first_display), second_display, windows(second_display), "process exit=", different_display.poll(), flush=True)
            raise
        assert windows(first_display) == sorted([primary.pid, primary.pid, different_profile.pid])
        forwarded_knowledge = spawn(first_display, "first", "--knowledge", str(path))
        assert forwarded_knowledge.wait(timeout=8) == 0
        until(
            lambda: windows(first_display) == sorted([
                primary.pid, primary.pid, primary.pid, different_profile.pid,
            ]),
            "Knowledge on same display/profile did not reuse primary",
        )
        different_knowledge_profile = spawn(first_display, "second", "--knowledge")
        until(
            lambda: windows(first_display) == sorted([
                primary.pid, primary.pid, primary.pid, different_profile.pid,
                different_knowledge_profile.pid,
            ]),
            "Knowledge launch was not isolated to its own profile",
        )
        different_knowledge_display = spawn(second_display, "first", "--knowledge", str(path))
        until(
            lambda: windows(second_display) == sorted([
                different_display.pid, different_knowledge_display.pid,
            ]),
            "Knowledge launch on a separate display did not stay there",
        )
        assert windows(first_display) == sorted([
            primary.pid, primary.pid, primary.pid, different_profile.pid,
            different_knowledge_profile.pid,
        ])
        malformed = spawn(first_display, "first", "--open-anchor", "file:///tmp/source.txt")
        assert malformed.wait(timeout=8) != 0
        malformed_knowledge = spawn(first_display, "first", "--knowledge", str(path), "extra")
        assert malformed_knowledge.wait(timeout=8) != 0
        print("Knowledge and anchor routing: reused exact display/profile; isolated mismatched profile and display; rejected malformed arguments")
    finally:
        for process in reversed(owned):
            if process.poll() is None:
                process.terminate()
            try:
                process.wait(timeout=4)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=3)
