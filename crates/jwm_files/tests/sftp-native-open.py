#!/usr/bin/env python3
"""Real SFTP → native GTK selection → private default-application acceptance.

Run only on a disposable GitHub Actions runner. Each case owns its OpenSSH
daemon, keys, loopback TCP proxy, Xvfb or headless Sway, D-Bus and XDG directories.
The fault cases observe actual incomplete local staging before injecting a
native cancel or a TCP disconnect; encrypted transport counts are not used
as evidence that a file transfer started.
"""

import argparse
import ctypes
from contextlib import contextmanager
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import pwd
import re
import shutil
import signal
import socket
import stat
import struct
import subprocess
import sys
import tempfile
import time
import traceback
from urllib.parse import quote


SCRIPT = Path(__file__).resolve()
REPOSITORY = SCRIPT.parents[3]
PROXY = REPOSITORY / "scripts" / "remote-fault-proxy.py"
SPEC = importlib.util.spec_from_file_location("docker_native_open", SCRIPT.with_name("docker-native-open.py"))
shared = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(shared)
NAME = "JWM SFTP 文档 % cafe\u0301.txt"
# JWM deliberately renders this combining character with Rust's character
# debug escape. Keep the independent display oracle separate from the exact
# raw basename that must be delivered to the default app.
DISPLAY_NAME = r"JWM SFTP 文档 % cafe\u{301}.txt"
LITERAL_ESCAPE_NAME = DISPLAY_NAME
LITERAL_ESCAPE_DISPLAY = r"JWM SFTP 文档 % cafe\\u{301}.txt"
shared.NAME = DISPLAY_NAME
SMALL = b"JWM real SFTP complete document, including the final byte.\n" * 4096
LARGE = (SMALL * (8 * 1024 * 1024 // len(SMALL) + 1))[:8 * 1024 * 1024]
RECONNECTED = ("新连接把完整文档交给默认应用。\n".encode() + b"new SFTP generation\n") * 4096
RECONNECT_SENTINEL = "SFTP fresh listing after reconnect.txt"
CASES = ("open", "cancel", "disconnect", "reconnect")
DECOYS = {"000-wrong-document.txt": b"wrong first row\n",
          NAME + ".bak": b"wrong nearly-identical name\n",
          LITERAL_ESCAPE_NAME: b"wrong literal-backslash spelling\n",
          "zz-wrong-document.txt": b"wrong last row\n"}
SLOT = re.compile(r"jwm-files-remote-open-[0-9]{3}\Z")
ACCEPTED = "已将本地只读副本交给默认应用。"
CANCELLED = "已取消打开远程文件。"
FAILED = "无法打开远程文件："
run, wait_for = shared.run, shared.wait_for


def atomic_json(path, value):
    staging = path.with_name(path.name + ".tmp")
    staging.write_text(json.dumps(value, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    staging.replace(path)


def read_document(path):
    """Independent default-app observation, including every byte and inode mode."""
    path = Path(path)
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    try:
        before = os.fstat(fd)
        assert stat.S_ISREG(before.st_mode), "handler received a non-regular file"
        digest, count = hashlib.sha256(), 0
        while block := os.read(fd, 65536):
            digest.update(block)
            count += len(block)
        after = os.fstat(fd)
        assert (before.st_dev, before.st_ino, before.st_size, before.st_mtime_ns) == (
            after.st_dev, after.st_ino, after.st_size, after.st_mtime_ns
        ), "handler file changed during its complete read"
        visible = path.lstat()
        assert (visible.st_dev, visible.st_ino) == (after.st_dev, after.st_ino)
        parent = path.parent.lstat()
        return {"path": str(path), "name": path.name, "bytes": count,
                "sha256": digest.hexdigest(), "mode": stat.S_IMODE(after.st_mode),
                "uid": after.st_uid, "nlink": after.st_nlink,
                "regular": stat.S_ISREG(after.st_mode), "symlink": stat.S_ISLNK(visible.st_mode),
                "parent_mode": stat.S_IMODE(parent.st_mode), "parent_uid": parent.st_uid}
    finally:
        os.close(fd)


def validate_receipt(evidence, runtime, expected_name, expected_payload):
    """Fail closed on a stale, partial, wrong-row or overly permissive receipt."""
    path, runtime = Path(evidence["path"]), Path(runtime)
    assert path.is_absolute() and runtime.is_absolute(), evidence
    assert path.parent.parent == runtime and SLOT.fullmatch(path.parent.name), evidence
    assert not runtime.is_symlink() and not path.parent.is_symlink() and not path.is_symlink(), evidence
    assert path.resolve(strict=True).parent.parent == runtime.resolve(strict=True), evidence
    assert path.name == expected_name and evidence["name"] == expected_name, evidence
    assert evidence["bytes"] == len(expected_payload), evidence
    assert evidence["sha256"] == hashlib.sha256(expected_payload).hexdigest(), evidence
    assert evidence["mode"] == 0o400, evidence
    assert evidence["uid"] == os.getuid() and evidence["nlink"] == 1, evidence
    assert evidence["regular"] is True and evidence["symlink"] is False, evidence
    assert evidence["parent_mode"] == 0o700 and evidence["parent_uid"] == os.getuid(), evidence
    current = read_document(path)
    assert all(evidence.get(key) == value for key, value in current.items()), (evidence, current)
    return path


def write_receipt(directory, document):
    # The invocation is evidence even if its argument was already deleted or
    # cannot be read. Recording only successful reads would hide a bad late
    # launch after cancellation. Publish this event before touching the file.
    fd, temporary = tempfile.mkstemp(prefix=".launch-", dir=directory)
    event_id = Path(temporary).name.removeprefix(".launch-")
    invocation = {"event_id": event_id, "handler_pid": os.getpid(), "path": str(document)}
    with os.fdopen(fd, "w", encoding="utf-8") as output:
        json.dump(invocation, output, ensure_ascii=False)
        output.write("\n")
    Path(temporary).replace(Path(directory) / f"launch-{event_id}.json")
    evidence = {**read_document(document), **invocation}
    atomic_json(Path(directory) / f"receipt-{event_id}.json", evidence)


def receipts(root):
    return [json.loads(path.read_text(encoding="utf-8"))
            for path in sorted((root / "receipts").glob("receipt-*.json"))]


def launches(root):
    return [json.loads(path.read_text(encoding="utf-8"))
            for path in sorted((root / "receipts").glob("launch-*.json"))]


def slots(runtime):
    return sorted(path.name for path in runtime.iterdir() if SLOT.fullmatch(path.name))


def snapshot_fds(pid, runtime):
    """Observe named and anonymous O_TMPFILE stages without a product hook."""
    result = []
    try:
        descriptors = list(Path(f"/proc/{pid}/fd").iterdir())
    except FileNotFoundError:
        return result
    for descriptor in descriptors:
        try:
            target = os.readlink(descriptor).removesuffix(" (deleted)")
            relative = Path(target).relative_to(runtime)
            if not relative.parts or not SLOT.fullmatch(relative.parts[0]):
                continue
            metadata = descriptor.stat()
            result.append({"fd": int(descriptor.name), "slot": relative.parts[0],
                           "bytes": metadata.st_size, "regular": stat.S_ISREG(metadata.st_mode),
                           "mode": stat.S_IMODE(metadata.st_mode), "nlink": metadata.st_nlink})
        except (FileNotFoundError, ValueError, PermissionError):
            continue
    return result


def quiet_no_handoff(root, seconds=1):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        assert launches(root) == [] and receipts(root) == [], "cancelled/failed operation reached the default application"
        time.sleep(0.05)
    return int(seconds * 1000)


def native_close(window):
    """Send the standard WM_DELETE_WINDOW request without requiring a WM."""
    class Data(ctypes.Union):
        _fields_ = [("bytes", ctypes.c_char * 20), ("shorts", ctypes.c_short * 10),
                    ("longs", ctypes.c_long * 5)]

    class ClientMessage(ctypes.Structure):
        _fields_ = [("type", ctypes.c_int), ("serial", ctypes.c_ulong),
                    ("send_event", ctypes.c_int), ("display", ctypes.c_void_p),
                    ("window", ctypes.c_ulong), ("message_type", ctypes.c_ulong),
                    ("format", ctypes.c_int), ("data", Data)]

    class Event(ctypes.Union):
        _fields_ = [("client", ClientMessage), ("pad", ctypes.c_long * 24)]

    x11 = ctypes.CDLL("libX11.so.6")
    x11.XOpenDisplay.argtypes, x11.XOpenDisplay.restype = [ctypes.c_char_p], ctypes.c_void_p
    x11.XInternAtom.argtypes, x11.XInternAtom.restype = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_int], ctypes.c_ulong
    x11.XSendEvent.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int, ctypes.c_long, ctypes.POINTER(Event)]
    x11.XFlush.argtypes = [ctypes.c_void_p]
    x11.XCloseDisplay.argtypes = [ctypes.c_void_p]
    display = x11.XOpenDisplay(None)
    assert display, "private X display unavailable for WM_DELETE_WINDOW"
    try:
        event = Event()
        event.client.type, event.client.send_event = 33, 1
        event.client.display, event.client.window = display, int(window)
        event.client.message_type = x11.XInternAtom(display, b"WM_PROTOCOLS", 0)
        event.client.format = 32
        event.client.data.longs[0] = x11.XInternAtom(display, b"WM_DELETE_WINDOW", 0)
        assert x11.XSendEvent(display, int(window), 0, 0, ctypes.byref(event)) != 0
        x11.XFlush(display)
    finally:
        x11.XCloseDisplay(display)


def x11_key(*keys):
    delay = ("--delay", "100") if len(keys) > 1 else ()
    run("xdotool", "key", "--clearmodifiers", *delay, *keys)


def sway_nodes(node):
    yield node
    for child in node.get("nodes", []) + node.get("floating_nodes", []):
        yield from sway_nodes(child)


def sway_files_window(tree, pid):
    candidates = [node for node in sway_nodes(tree)
                  if node.get("pid") == pid and node.get("app_id") == "org.jwm.Files"
                  and (node.get("name") or "").startswith("JWM Files · ")]
    assert len(candidates) <= 1, "ambiguous native Files window"
    return candidates[0] if candidates else None


def wayland_key_delivered(trace, keys):
    # wtype creates a local keymap in command order. Code 1 is our
    # Shift_L primer, and requested keys start at 2, not Linux evdev.
    presses = [int(code) for code in re.findall(
        r"wl_keyboard@\d+\.key\(\s*\d+,\s*\d+,\s*(\d+),\s*1\s*\)", trace)
               if code != "1"]
    if presses != list(range(2, 2 + len(keys))):
        return False
    return "ctrl+f" not in keys or bool(re.search(r"wl_keyboard@\d+\.modifiers\(\d+, 4,", trace))


def verify_wayland_input(trace, case, batches):
    keys = [key for batch in batches for key in batch]
    assert {"ctrl+f", "Escape", "Home", "Return"}.issubset(keys), "missing Files key receipts"
    assert keys.count("Return") == (2 if case in ("cancel", "reconnect") else 1), "wrong activation count"
    if case == "cancel":
        assert {"Tab", "space"}.issubset(keys), "missing native cancel keys"
    if case == "reconnect":
        assert keys.count("F5") == 1, "missing exact native remote refresh"
    assert len(re.findall(r"xdg_toplevel@\d+\.close\(\)", trace)) == 1, \
        "did not receive exactly one native Wayland close"
    return {"keyboard_batches": batches, "xdg_toplevel_close": True}


def verify_owned_socket(path, owner):
    assert owner.poll() is None and path.is_socket(), "private Sway not running"
    with socket.socket(socket.AF_UNIX) as probe:
        probe.settimeout(2)
        probe.connect(str(path))
        pid, uid, _ = struct.unpack("3i", probe.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
    assert (pid, uid) == (owner.pid, os.getuid()), f"unexpected private compositor peer: {path.name}"


class WaylandKeys:
    def __init__(self, owner, anchor, wayland, ipc, trace):
        self.owner, self.anchor = owner, anchor
        self.wayland, self.ipc, self.trace = wayland, ipc, trace
        self.batches = []
        self.pid = None
        self.window_id = None

    def message(self, *args):
        verify_owned_socket(self.ipc, self.owner)
        return json.loads(run("swaymsg", "-s", str(self.ipc), "-r", *args))

    def target(self):
        return sway_files_window(self.message("-t", "get_tree"), self.pid)

    def claim(self, pid):
        self.pid = pid
        node = wait_for(self.target, "private Sway did not expose the exact Files window")
        self.window_id = node["id"]
        assert type(self.window_id) is int
        response = self.message(f"[con_id={self.window_id}] focus")
        assert response and all(item.get("success") for item in response)
        wait_for(self.focused, "private Sway could not focus the exact Files window")

    def focused(self):
        node = self.target()
        return node and node["id"] == self.window_id and node.get("focused") is True

    def key(self, *keys):
        assert self.anchor.poll() is None, "persistent Wayland keyboard exited"
        assert self.focused(), "native input refused: private Files window is not focused"
        verify_owned_socket(self.wayland, self.owner)
        args = ["-k", "Shift_L", "-s", "120"]  # Establish the virtual keyboard.
        for key in keys:
            if key == "ctrl+f":
                args.extend(("-M", "ctrl", "-k", "f", "-m", "ctrl"))
            else:
                args.extend(("-k", key))
            if len(keys) > 1:
                args.extend(("-s", "100"))
        before = self.trace.stat().st_size
        run("wtype", *args, env={**os.environ, "WAYLAND_DISPLAY": self.wayland.name})

        def received():
            with self.trace.open("rb") as log:
                log.seek(before)
                return wayland_key_delivered(log.read().decode(errors="replace"), keys)

        wait_for(received, f"GTK did not receive exactly the native key batch {keys}", seconds=2)
        self.batches.append(list(keys))

    def close(self):
        assert self.focused(), "native close refused: private Files window is not focused"
        response = self.message(f"[con_id={self.window_id}] kill")
        assert response and all(item.get("success") for item in response)


@contextmanager
def display_session(root, display):
    if display == "x11":
        assert os.environ.get("DISPLAY") and os.environ.get("GDK_BACKEND") == "x11"
        yield None
        return
    runtime = root / "run"
    assert display == "wayland" and os.environ.get("GDK_BACKEND") == "wayland"
    assert os.environ.get("XDG_RUNTIME_DIR") == str(runtime)
    assert not any(os.environ.get(key) for key in ("DISPLAY", "XAUTHORITY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET",
                                                  "SWAYSOCK"))
    config = root / "sway.conf"
    config.write_text("xwayland disable\noutput HEADLESS-1 resolution 1280x800\n"
                      "default_border none\nfocus_follows_mouse no\n", encoding="utf-8")
    with (root / "sway.log").open("w", encoding="utf-8") as log:
        owner = subprocess.Popen(["sway", "--unsupported-gpu", "-c", str(config)],
                                 env={**os.environ, "WLR_BACKENDS": "headless", "WLR_RENDERER": "pixman",
                                      "WLR_LIBINPUT_NO_DEVICES": "1"}, stdout=log, stderr=log, start_new_session=True)

    def socket_for(pattern):
        assert owner.poll() is None, "private Sway exited before exposing its sockets"
        matches = [p for p in runtime.glob(pattern) if p.is_socket()]
        assert len(matches) <= 1, f"ambiguous private Sway socket {pattern}"
        return matches[0] if matches else None

    anchor = None
    try:
        wayland = wait_for(lambda: socket_for("wayland-*"), "private Wayland socket absent")
        ipc = wait_for(lambda: socket_for("sway-ipc.*.sock"), "private Sway IPC absent")
        verify_owned_socket(wayland, owner)
        verify_owned_socket(ipc, owner)
        os.environ["WAYLAND_DISPLAY"] = wayland.name
        # Leaving the last virtual keyboard disconnected makes Sway send
        # capabilities(0), which revokes GTK and AT-SPI focus between keys.
        # Keep a private idle device attached for the complete case.
        anchor = subprocess.Popen(["wtype", "-s", "100", "-k", "Shift_L", "-s", "120000"],
                                  stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
        yield WaylandKeys(owner, anchor, wayland, ipc, root / "files.log")
    finally:
        os.environ.pop("WAYLAND_DISPLAY", None)
        try:
            stop_process(anchor)
        finally:
            stop_process(owner)


def select_exact(atspi, pid, press_key=x11_key):
    press_key("ctrl+f")
    wait_for(lambda: shared.filter_focused(atspi, pid), "Ctrl+F did not focus the native filter")
    press_key("Escape", "Home")
    # Selection is not inferred from a hard-coded row number or coordinates.
    # Walk the actual list and independently inspect the exact native name.
    for steps in range(len(DECOYS) + 2):
        try:
            wait_for(lambda: shared.exact_focused(atspi, pid), "next row", seconds=0.3)
            return {"name": NAME, "display_name": DISPLAY_NAME, "exact_focused": True, "down_keys": steps,
                    "input": "Ctrl+F → Escape → Home → Down as needed"}
        except AssertionError:
            press_key("Down")
    raise AssertionError("native keyboard did not focus the exact Unicode document among decoys")


def cancel_button(atspi, pid):
    app = shared.application(atspi, pid)
    if app is not None:
        for item in shared.descendants(app):
            if item.get_name() == "取消打开" and item.get_role() == atspi.Role.PUSH_BUTTON:
                if item.get_state_set().contains(atspi.StateType.SHOWING):
                    return item
    return None


def focus_cancel_button(atspi, pid, *, press_key=None, max_tabs=40, seconds=6,
                        sleep=time.sleep, clock=time.monotonic, transient_errors=()):
    """Navigate the real GTK focus chain; AT-SPI only observes the exact button.

    Some GTK4 versions expose the component interface but do not implement
    AT-SPI GrabFocus. Native Tab input exercises the ordinary UI route and is
    bounded by both a key count and a wall-clock deadline.
    """
    if press_key is None:
        press_key = x11_key
    started, tabs, button = clock(), 0, None
    while True:
        focused = False
        try:
            if button is None:
                button = cancel_button(atspi, pid)
            if button is not None:
                state = button.get_state_set()
                focused = state.contains(atspi.StateType.SHOWING) and state.contains(atspi.StateType.FOCUSED)
        except transient_errors:
            # A stale accessibility object may be replaced. Never swallow a
            # keyboard failure or a non-accessibility programming error.
            button = None
        elapsed = clock() - started
        if elapsed > seconds:
            raise AssertionError(f"native Tab did not focus Cancel Open within {max_tabs} keys / {seconds}s")
        if focused:
            return {"route": "native Tab → focused Cancel Open → Space", "tab_keys": tabs,
                    "max_tab_keys": max_tabs, "focus_deadline_ms": int(seconds * 1000),
                    "focus_elapsed_ms": round(elapsed * 1000, 3)}
        if tabs >= max_tabs or elapsed >= seconds:
            raise AssertionError(f"native Tab did not focus Cancel Open within {max_tabs} keys / {seconds}s")
        if button is not None:
            press_key("Tab")
            tabs += 1
        sleep(0.04)


def inside(binary, root, case, location, wayland):
    import gi
    gi.require_version("Atspi", "2.0")
    from gi.repository import Atspi, GLib

    payload = SMALL if case == "open" else LARGE
    runtime = root / "run"
    display = "Wayland" if wayland is not None else "X11"
    press_key = wayland.key if wayland is not None else x11_key
    outcome = {"case": case, "backend": "SFTP", "display": display, "result": "failed",
               "expected": {"name": NAME, "bytes": len(payload),
                            "sha256": hashlib.sha256(payload).hexdigest()}}
    run("gdbus", "call", "--session", "--dest", "org.a11y.Bus", "--object-path",
        "/org/a11y/bus", "--method", "org.a11y.Bus.GetAddress")
    assert Atspi.init() == 0, "private AT-SPI unavailable"
    Atspi.set_timeout(750, 1000)
    local = root / "launcher-control.txt"
    local.write_bytes(b"private default text application control\n")
    run("gio", "open", str(local))
    wait_for(lambda: len(receipts(root)) == 1, "local default application positive control failed")
    control = receipts(root)[0]
    assert control["path"] == str(local) and control["sha256"] == hashlib.sha256(local.read_bytes()).hexdigest()
    assert len(launches(root)) == 1 and launches(root)[0]["event_id"] == control["event_id"]
    outcome["local_control"] = control
    outcome["local_control_launch"] = launches(root)[0]
    for receipt in (root / "receipts").glob("receipt-*.json"):
        receipt.rename(root / "control-receipt.json")
    for launch in (root / "receipts").glob("launch-*.json"):
        launch.rename(root / "control-launch.json")

    reconnect_trace = []

    def mark_reconnect(step):
        reconnect_trace.append({"step": step, "monotonic_ns": time.monotonic_ns()})

    with (root / "files.log").open("w", encoding="utf-8") as output:
        process_env = {**os.environ, "WAYLAND_DEBUG": "client"} if wayland is not None else None
        proc = subprocess.Popen([binary, location], env=process_env, stdout=output, stderr=output)
        closed = False
        try:
            def observed(call):
                returncode = proc.poll()
                assert returncode is None, f"Files exited unexpectedly (return code {returncode})"
                try:
                    return call()
                except GLib.Error:
                    return None

            wait_for(lambda: observed(lambda: shared.document_row(Atspi, proc.pid)),
                     "real SFTP tab did not expose the exact Unicode document", seconds=20)
            wait_for(lambda: observed(lambda: LITERAL_ESCAPE_DISPLAY in shared.report_visible(Atspi, proc.pid)),
                     "literal-backslash decoy was not distinguishable from the combining-character row")
            if wayland is not None:
                wayland.claim(proc.pid)
                outcome["native_window"] = {"con_id": wayland.window_id, "pid": proc.pid,
                                            "x11_available": False}
            else:
                windows = run("xdotool", "search", "--onlyvisible", "--pid", str(proc.pid), "--name",
                              "^JWM Files · ").splitlines()
                assert len(windows) == 1, windows
                run("xdotool", "windowfocus", "--sync", windows[0])
            outcome["selection"] = select_exact(Atspi, proc.pid, press_key)
            assert launches(root) == [] and receipts(root) == [] and slots(runtime) == []
            press_key("Return")

            def status(prefix):
                return observed(lambda: next((item for item in shared.report_visible(Atspi, proc.pid)
                                              if item.startswith(prefix)), None))

            if case != "open":
                def partial():
                    assert launches(root) == [] and receipts(root) == [], "fault did not arrive before handoff"
                    return next((entry for entry in snapshot_fds(proc.pid, runtime)
                                 if entry["regular"] and 0 < entry["bytes"] < len(payload)), None)
                outcome["partial_stage"] = wait_for(partial, "no nonzero incomplete local stage observed", seconds=15)
                assert cancel_button(Atspi, proc.pid), "no native cancel button during partial read"
                if case == "cancel":
                    outcome["cancel_input"] = focus_cancel_button(
                        Atspi, proc.pid, press_key=press_key, transient_errors=(GLib.Error,))
                    press_key("space")
                    outcome["terminal_status"] = wait_for(lambda: status(CANCELLED), "native cancellation not acknowledged")
                else:
                    # The outer owner terminates only this fixture's TCP proxy.
                    # Both actual SSH streams close; no fake backend result is injected.
                    (root / "disconnect.request").write_text("disconnect this fixture\n", encoding="utf-8")
                    wait_for((root / "disconnect.ack").is_file, "TCP proxy did not disconnect")
                    outcome["terminal_status"] = wait_for(lambda: status(FAILED), "no visible disconnected-open error", seconds=20)
                start = time.monotonic()
                wait_for(lambda: not slots(runtime) and not snapshot_fds(proc.pid, runtime),
                         "failed/cancelled open leaked its stage or snapshot", seconds=12)
                outcome["failure_cleanup"] = {"slots": slots(runtime), "open_fds": snapshot_fds(proc.pid, runtime),
                                              "elapsed_ms": round((time.monotonic() - start) * 1000, 3)}
                outcome["late_handoff_quiet_ms"] = quiet_no_handoff(root)
                outcome["failed_operation_handoffs"] = len(launches(root))
                if case == "reconnect":
                    assert observed(lambda: RECONNECT_SENTINEL not in shared.report_visible(Atspi, proc.pid))
                    mark_reconnect("before_relay_restart")
                    (root / "reconnect.request").touch(exist_ok=False)
                    wait_for((root / "reconnect.json").is_file, "the same TCP endpoint did not return")
                    reconnect = json.loads((root / "reconnect.json").read_text(encoding="utf-8"))
                    assert reconnect["port_closed_before_restart"] and reconnect["same_port"]
                    assert reconnect["original_proxy_pid"] != reconnect["new_proxy_pid"]
                    mark_reconnect("same_port_relay_restored")
                    assert launches(root) == [] and receipts(root) == [], "unexpected automatic reopen"
                    mark_reconnect("before_f5")
                    press_key("F5")
                    mark_reconnect("after_f5")
                    wait_for(lambda: observed(lambda: RECONNECT_SENTINEL in shared.report_visible(Atspi, proc.pid)),
                             "same-tab F5 did not display the new server-side entry", seconds=20)
                    mark_reconnect("fresh_entry_seen")
                    assert observed(lambda: location in shared.report_visible(Atspi, proc.pid)), \
                        "original remote URI is not visible after refresh"
                    outcome["reconnect"] = {**reconnect, "fresh_listing": RECONNECT_SENTINEL,
                                            "same_files_pid": proc.pid, "same_sftp_uri": True,
                                            "expected_sha256": hashlib.sha256(RECONNECTED).hexdigest()}
                    payload = RECONNECTED
                if case in ("cancel", "reconnect"):
                    # Reopening through the same native Files/GVfs session
                    # proves the original failure did not poison the next operation.
                    outcome["recovery_selection"] = select_exact(Atspi, proc.pid, press_key)
                    press_key("Return")

            if case in ("open", "cancel", "reconnect"):
                wait_for(lambda: len(receipts(root)) >= 1, "default handler never received the full document", seconds=35)
                handoffs = receipts(root)
                assert len(handoffs) == 1, "duplicate default-application launch"
                assert len(launches(root)) == 1 and launches(root)[0]["event_id"] == handoffs[0]["event_id"]
                path = validate_receipt(handoffs[0], runtime, NAME, payload)
                outcome["receipt"] = handoffs[0]
                outcome["launch"] = launches(root)[0]
                outcome["accepted_status"] = wait_for(lambda: status(ACCEPTED), "no default-application acknowledgement")
                assert slots(runtime) == [path.parent.name], "unexpected extra successful-open slots"

            if wayland is not None:
                wayland.close()
                outcome["close_route"] = "Sway → xdg_toplevel.close → normal Files exit 0"
            else:
                native_close(windows[0])
                outcome["close_route"] = "WM_DELETE_WINDOW → normal Files exit 0"
            proc.wait(timeout=10)
            assert proc.returncode == 0, f"Files native close exited {proc.returncode}"
            closed = True
            if wayland is not None:
                outcome["native_protocol"] = verify_wayland_input(
                    (root / "files.log").read_text(encoding="utf-8", errors="replace"), case, wayland.batches)
            if case in ("open", "cancel", "reconnect"):
                validate_receipt(outcome["receipt"], runtime, NAME, payload)
                outcome["accepted_copy_retained_after_close"] = True
                assert len(receipts(root)) == 1 and len(launches(root)) == 1, "late duplicate application launch"
                outcome["total_handoffs"] = 1
            else:
                outcome["late_handoff_quiet_ms"] += quiet_no_handoff(root)
                assert slots(runtime) == []
                outcome["total_handoffs"] = 0
            assert read_document(root / "source" / NAME)["sha256"] == hashlib.sha256(payload).hexdigest()
            assert all((root / "source" / name).read_bytes() == data for name, data in DECOYS.items())
            if case == "reconnect":
                assert (root / "source" / RECONNECT_SENTINEL).read_bytes() == b"fresh listing from restored host\n"
                outcome["fixture_replacement_unchanged"] = True
            else:
                outcome["source_unchanged"] = True
            outcome["result"] = "passed"
        except Exception as error:
            outcome["error"] = f"{type(error).__name__}: {error}"
            outcome["files_pid"] = proc.pid
            outcome["files_exit_before_cleanup"] = proc.poll()
            if reconnect_trace:
                outcome["reconnect_trace"] = reconnect_trace
            try:
                outcome["visible_labels"] = shared.report_visible(Atspi, proc.pid)
            except GLib.Error:
                pass
            outcome["remaining_slots"] = slots(runtime)
            outcome["remaining_snapshot_fds"] = snapshot_fds(proc.pid, runtime)
            raise
        finally:
            if not closed and proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=4)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=3)
            atomic_json(root / "case.json", outcome)
            print(json.dumps(outcome, ensure_ascii=False), flush=True)


def setup(root, payload):
    for name in ("home", "config", "data", "state", "cache", "run", "receipts", "source", "fixture-bin"):
        (root / name).mkdir(mode=0o700)
    for name, data in {NAME: payload, **DECOYS}.items():
        target = root / "source" / name
        target.write_bytes(data)
        target.chmod(0o400)
    applications = root / "data" / "applications"
    applications.mkdir(mode=0o700)
    (applications / "org.jwm.Files.SftpReceipt.desktop").write_text(
        "[Desktop Entry]\nType=Application\nName=Private SFTP document receipt\n"
        f'Exec=/usr/bin/python3 "{SCRIPT}" --receipt "{root / "receipts"}" %f\n'
        "MimeType=text/plain;\nNoDisplay=true\n", encoding="utf-8")
    (root / "config" / "mimeapps.list").write_text(
        "[Default Applications]\ntext/plain=org.jwm.Files.SftpReceipt.desktop;\n", encoding="utf-8")
    run("update-desktop-database", str(applications))


def environment(root, display):
    env = os.environ.copy()
    for key in ("DBUS_SESSION_BUS_ADDRESS", "AT_SPI_BUS_ADDRESS", "GTK_MODULES", "NO_AT_BRIDGE",
                "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "SWAYSOCK", "DISPLAY", "XAUTHORITY",
                "WAYLAND_DEBUG", "SSH_AUTH_SOCK", "SSH_ASKPASS",
                "GVFS_DISABLE_FUSE", "GVFS_REMOTE_VOLUME_MONITOR_IGNORE"):
        env.pop(key, None)
    env.update(HOME=str(root / "home"), XDG_CONFIG_HOME=str(root / "config"),
               XDG_DATA_HOME=str(root / "data"), XDG_STATE_HOME=str(root / "state"),
               XDG_CACHE_HOME=str(root / "cache"), XDG_RUNTIME_DIR=str(root / "run"),
               GDK_BACKEND=display, GSK_RENDERER="cairo", GTK_A11Y="atspi",
               GIO_USE_VFS="gvfs", GIO_USE_VOLUME_MONITOR="unix", XDG_CURRENT_DESKTOP="jwm",
               LC_ALL="C.UTF-8", PATH=str(root / "fixture-bin") + os.pathsep + os.environ["PATH"],
               JWM_FIXTURE_SSH_CONFIG=str(root / "ssh_config"),
               JWM_FIXTURE_SSH_LOG=str(root / "ssh.log"))
    return env


def process_table():
    table = {}
    for path in Path("/proc").glob("[0-9]*/stat"):
        try:
            fields = path.read_text().rsplit(")", 1)[1].split()
            table[int(path.parent.name)] = (int(fields[1]), fields[0], int(fields[19]))
        except (FileNotFoundError, ProcessLookupError, PermissionError, ValueError, IndexError):
            # A procfs entry can vanish after readdir with ENOENT or ESRCH.
            continue
    return table


def observe_children(parent, identities):
    table = process_table()
    if parent in identities and parent in table and identities[parent] != table[parent][2]:
        return  # Never adopt descendants of a reused, unrelated root PID.
    todo = [parent]
    while todo:
        pid = todo.pop()
        if pid in table:
            identities[pid] = table[pid][2]
        todo.extend(child for child, info in table.items() if info[0] == pid)


def live_processes(identities):
    table = process_table()
    return {pid: start for pid, start in identities.items()
            if pid in table and table[pid][2] == start and table[pid][1] != "Z"}


def stop_owned_processes(proc, identities, privileged=False):
    if proc is not None and proc.poll() is None:
        observe_children(proc.pid, identities)
    # pidfds + recorded start times prevent a stale PID from targeting an
    # unrelated process. Only descendants observed under our own child count.
    helper = """import json, os, signal, sys
for pid, start in json.loads(sys.argv[1]).items():
    pid = int(pid)
    try:
        fd = os.pidfd_open(pid)
        try:
            fields = open('/proc/%d/stat' % pid).read().rsplit(')', 1)[1].split()
            if int(fields[19]) == start:
                signal.pidfd_send_signal(fd, int(sys.argv[2]))
        finally:
            os.close(fd)
    except (ProcessLookupError, FileNotFoundError):
        pass
"""
    for sig in (signal.SIGTERM, signal.SIGKILL):
        living = live_processes(identities)
        if not living:
            break
        command = (["sudo", "-n"] if privileged else []) + [
            "/usr/bin/python3", "-c", helper, json.dumps(living), str(int(sig))]
        subprocess.run(command,
                       check=True, timeout=7, stdout=subprocess.DEVNULL)
        deadline = time.monotonic() + 3
        while live_processes(identities) and time.monotonic() < deadline:
            time.sleep(0.05)
    if proc is not None:
        proc.wait(timeout=3)
    assert not live_processes(identities), "owned fixture descendants still running"


def enable_subreaper():
    # D-Bus services may daemonize before /proc polling observes their parent.
    # Keep such orphaned grandchildren under this disposable fixture process
    # so the final scoped descendant sweep can also observe and reap them.
    libc = ctypes.CDLL(None, use_errno=True)
    if libc.prctl(36, 1, 0, 0, 0) != 0:  # PR_SET_CHILD_SUBREAPER
        raise OSError(ctypes.get_errno(), "cannot enable fixture child subreaper")


def reap_adopted_children():
    while True:
        try:
            if os.waitpid(-1, os.WNOHANG)[0] == 0:
                return
        except ChildProcessError:
            return


def port_closed(port):
    try:
        with socket.create_connection(("127.0.0.1", port), timeout=0.2):
            return False
    except (ConnectionRefusedError, TimeoutError, OSError):
        return True


def stop_process(proc):
    if proc is not None and proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=4)
        except subprocess.TimeoutExpired:
            os.killpg(proc.pid, signal.SIGKILL)
            proc.wait(timeout=3)


def control_socket_budget(root):
    size = len(os.fsencode(Path(root) / "run" / "gvfsd-sftp" / ("f" * 40))) + 17
    assert size < 108, "fixture GVfs/OpenSSH control socket would exceed Linux sun_path"
    return size


def execute_case(binary, case, output, display):
    user = pwd.getpwuid(os.getuid()).pw_name
    assert os.getuid() != 0 and re.fullmatch(r"[a-zA-Z0-9_-]+", user)
    result = {"case": case, "display": {"x11": "X11", "wayland": "Wayland"}[display], "result": "failed"}
    # GVfs adds its own OpenSSH ControlPath below XDG_RUNTIME_DIR; OpenSSH
    # appends a random suffix when creating that Unix socket. Keep every case
    # root uniformly short so the socket fits Linux's 108-byte sun_path.
    temporary = tempfile.TemporaryDirectory(prefix="jwmsftp-", dir="/tmp")
    root = Path(temporary.name)
    daemon = proxy = restored_proxy = native = None
    identities, native_identities, proxy_identities, restored_identities = {}, {}, {}, {}
    server_port = proxy_port = None
    control_socket_bytes = None
    try:
        control_socket_bytes = control_socket_budget(root)
        setup(root, SMALL if case == "open" else LARGE)
        for key in ("host", "client"):
            run("/usr/bin/ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", str(root / key))
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as reservation:
            reservation.bind(("127.0.0.1", 0))
            server_port = reservation.getsockname()[1]
        config = root / "sshd_config"
        config.write_text(
            f"Port {server_port}\nListenAddress 127.0.0.1\nHostKey {root / 'host'}\n"
            f"AuthorizedKeysFile {root / 'client.pub'}\nPidFile {root / 'sshd.pid'}\n"
            f"AllowUsers {user}\nStrictModes no\nUsePAM yes\n"
            "PermitRootLogin no\nPasswordAuthentication no\nKbdInteractiveAuthentication no\n"
            "AuthenticationMethods publickey\nDisableForwarding yes\nPermitTTY no\n"
            "Subsystem sftp internal-sftp\nForceCommand internal-sftp -R\n", encoding="utf-8")
        with (root / "sshd.log").open("w", encoding="utf-8") as log:
            daemon = subprocess.Popen(["sudo", "-n", "/usr/sbin/sshd", "-D", "-e", "-f", str(config)],
                                      stdout=log, stderr=log, start_new_session=True)
        def server_ready():
            assert daemon.poll() is None, "fixture sshd exited"
            observe_children(daemon.pid, identities)
            return not port_closed(server_port)
        wait_for(server_ready, "fixture sshd did not start")
        proxy_command = ["/usr/bin/python3", str(PROXY), "--upstream-host", "127.0.0.1",
                   "--upstream-port", str(server_port), "--chunk-bytes", "8192", "--max-connections", "8"]
        command = proxy_command.copy()
        if case != "open":
            command += ["--s2c-bytes-per-second", "524288"]
        with (root / "proxy.log").open("w", encoding="utf-8") as log:
            proxy = subprocess.Popen(command, stdout=log, stderr=log, start_new_session=True)
        def proxy_ready(process, log_name, tracked):
            assert process.poll() is None, "fixture TCP proxy exited"
            observe_children(process.pid, tracked)
            lines = (root / log_name).read_text(encoding="utf-8").splitlines()
            return json.loads(lines[0])["listening"][1] if lines else None
        proxy_port = wait_for(lambda: proxy_ready(proxy, "proxy.log", proxy_identities), "fixture TCP proxy did not start")
        identity = (root / "host.pub").read_text(encoding="utf-8").split()[:2]
        known = root / "known_hosts"
        known.write_text("".join(f"[127.0.0.1]:{port} {' '.join(identity)}\n"
                                 for port in (server_port, proxy_port)), encoding="utf-8")
        client = root / "ssh_config"
        client.write_text(
            f"Host *\n  IdentityFile {root / 'client'}\n  UserKnownHostsFile {known}\n"
            "  GlobalKnownHostsFile /dev/null\n  StrictHostKeyChecking yes\n  UpdateHostKeys no\n"
            "  BatchMode yes\n  IdentitiesOnly yes\n  IdentityAgent none\n  ConnectTimeout 3\n"
            "  Compression no\n  ControlMaster no\n  ControlPath none\n", encoding="utf-8")
        shim = root / "fixture-bin" / "ssh"
        shim.write_text('#!/bin/sh\nexec /usr/bin/ssh -F "$JWM_FIXTURE_SSH_CONFIG" '
                        '-E "$JWM_FIXTURE_SSH_LOG" "$@"\n', encoding="utf-8")
        shim.chmod(0o700)
        listing = run("/usr/bin/sftp", "-F", str(client), "-P", str(server_port), "-b", "-",
                      f"{user}@127.0.0.1", input=f"ls {root / 'source'}\n", timeout=8)
        assert NAME in listing and all(name in listing for name in DECOYS), "real SFTP positive control failed"
        location = f"sftp://{user}@127.0.0.1:{proxy_port}{quote(str(root / 'source'), safe='/')}"
        entry = ["dbus-run-session", "--"]
        if display == "x11":
            entry.extend(("xvfb-run", "-a", "-s", "-screen 0 1280x800x24 -nolisten tcp -noreset"))
        with (root / "native.log").open("w", encoding="utf-8") as log:
            native = subprocess.Popen(
                [*entry, "/usr/bin/python3", str(SCRIPT), "--inside", binary, str(root), case, location,
                 display], env=environment(root, display), stdout=log, stderr=log, start_new_session=True)
        deadline = time.monotonic() + 110
        while native.poll() is None:
            observe_children(daemon.pid, identities)
            observe_children(native.pid, native_identities)
            if proxy.poll() is None:
                observe_children(proxy.pid, proxy_identities)
            if restored_proxy is not None:
                assert restored_proxy.poll() is None, "replacement TCP proxy died early"
                observe_children(restored_proxy.pid, restored_identities)
            if (root / "disconnect.request").exists() and not (root / "disconnect.ack").exists():
                stop_process(proxy)
                assert port_closed(proxy_port), "proxy still accepting connections after disconnect"
                (root / "disconnect.ack").write_text("all proxy sessions closed\n", encoding="utf-8")
            if case == "reconnect" and (root / "reconnect.request").is_file() and restored_proxy is None:
                assert (root / "disconnect.ack").is_file() and proxy.poll() is not None
                assert daemon.poll() is None and port_closed(proxy_port), "bad pre-reconnect process state"
                replacement = root / "source" / ".reconnect-replacement.tmp"
                replacement.write_bytes(RECONNECTED)
                replacement.chmod(0o400)
                replacement.replace(root / "source" / NAME)
                sentinel = root / "source" / RECONNECT_SENTINEL
                sentinel.write_bytes(b"fresh listing from restored host\n")
                sentinel.chmod(0o400)
                restored_command = [*proxy_command, "--listen-host", "127.0.0.1", "--listen-port", str(proxy_port)]
                with (root / "restored-proxy.log").open("w", encoding="utf-8") as log:
                    restored_proxy = subprocess.Popen(restored_command, stdout=log, stderr=log, start_new_session=True)
                restored_port = wait_for(lambda: proxy_ready(restored_proxy, "restored-proxy.log", restored_identities),
                                         "replacement TCP proxy did not start")
                assert restored_port == proxy_port
                atomic_json(root / "reconnect.json",
                            {"same_port": True, "port_closed_before_restart": True, "port": proxy_port,
                             "original_proxy_pid": proxy.pid, "new_proxy_pid": restored_proxy.pid})
            if time.monotonic() > deadline:
                raise TimeoutError("private native session exceeded 110 seconds")
            time.sleep(0.05)
        if (root / "case.json").is_file():
            result = json.loads((root / "case.json").read_text(encoding="utf-8"))
        result["native_exit_code"] = native.returncode
        assert native.returncode == 0, f"native case exited {native.returncode}; see {case}-native.log"
        assert result["result"] == "passed", result
    except Exception as error:
        result["result"] = "failed"
        (root / "runner-error.log").write_text(traceback.format_exc(), encoding="utf-8")
        diagnostic = f"{type(error).__name__}: {error}"
        if "error" in result:
            result["runner_error"] = diagnostic
        else:
            result["error"] = diagnostic
    finally:
        cleanup, errors = {}, []
        result["control_socket_path_bytes_with_suffix"] = control_socket_bytes
        # Attempt every owned resource even when one teardown fails.
        for label, process, tracked, privileged in (
                ("native", native, native_identities, False),
                ("restored_proxy", restored_proxy, restored_identities, False),
                ("proxy", proxy, proxy_identities, False),
                ("sshd", daemon, identities, True)):
            try:
                if process is not None:
                    stop_owned_processes(process, tracked, privileged)
                cleanup[f"{label}_remaining_processes"] = list(live_processes(tracked))
                cleanup[f"{label}_observed_processes"] = len(tracked)
            except Exception as error:
                errors.append(f"{label}: {type(error).__name__}: {error}")
        try:
            adopted = {}
            observe_children(os.getpid(), adopted)
            adopted.pop(os.getpid(), None)
            cleanup["adopted_descendant_count"] = len(adopted)
            # This final process tree includes only children of this runner;
            # privileged cleanup is needed if an unobserved sshd child adopted
            # by the subreaper outlived its original supervisor.
            stop_owned_processes(None, adopted, privileged=True)
            cleanup["fixture_remaining_processes"] = list(live_processes(adopted))
            reap_adopted_children()
        except Exception as error:
            errors.append(f"adopted children: {type(error).__name__}: {error}")
        for label, port in (("proxy", proxy_port), ("sshd", server_port)):
            if port is not None:
                cleanup[f"{label}_port_closed"] = port_closed(port)
                if not cleanup[f"{label}_port_closed"]:
                    errors.append(f"{label} loopback port remains open")
        # Explicit allowlist: private keys and SSH configuration are never artifacts.
        try:
            for name in ("files.log", "ssh.log", "sshd.log", "proxy.log", "restored-proxy.log", "native.log", "sway.log",
                         "reconnect.json", "runner-error.log", "control-receipt.json",
                         "control-launch.json", "case.json"):
                source = root / name
                if source.is_file():
                    shutil.copyfile(source, output / f"{case}-{name}")
        except Exception as error:
            errors.append(f"evidence copy: {type(error).__name__}: {error}")
        try:
            temporary.cleanup()
        except Exception as error:
            errors.append(f"runtime cleanup: {type(error).__name__}: {error}")
        cleanup["private_runtime_removed"] = not root.exists()
        if not cleanup["private_runtime_removed"]:
            errors.append("private runtime remains present")
        if errors:
            cleanup["errors"] = errors
            result["result"] = "failed"
        result["fixture_cleanup"] = cleanup
        atomic_json(output / f"{case}.json", result)
    return result


def preflight(binary, display):
    missing = []
    mode_tools = ("xvfb-run", "Xvfb", "xauth", "xdotool") if display == "x11" else ("sway", "swaymsg", "wtype")
    for command in ("sudo", "ssh", "sftp", "ssh-keygen", "dbus-run-session", "gdbus", "gio",
                    "update-desktop-database", *mode_tools):
        if shutil.which(command) is None:
            missing.append(command)
    if not Path("/usr/sbin/sshd").is_file():
        missing.append("/usr/sbin/sshd")
    if not binary or not Path(binary).is_file() or not os.access(binary, os.X_OK):
        missing.append("executable Files binary (--binary)")
    native_modules = subprocess.run(["/usr/bin/python3", "-c",
                                    "import gi; gi.require_version('Atspi', '2.0'); from gi.repository import Atspi"],
                                   capture_output=True, text=True)
    if native_modules.returncode:
        missing.append("system Python GI / AT-SPI 2.0")
    if os.getuid() == 0:
        missing.append("unprivileged runner user")
    if os.environ.get("GITHUB_ACTIONS") != "true":
        missing.append("disposable GitHub Actions runner (GITHUB_ACTIONS=true)")
    return {"schema_version": 1, "kind": "sftp-native-preflight", "display": display,
            "result": "blocked" if missing else "ready", "missing": missing,
            "native_cases_executed": 0}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary")
    parser.add_argument("--display", choices=("x11", "wayland"), default="x11")
    parser.add_argument("--case", dest="cases", action="append", choices=CASES,
                        help="run only the named lifecycle case; may be repeated")
    parser.add_argument("--output", type=Path)
    parser.add_argument("--preflight", action="store_true")
    args = parser.parse_args()
    if args.cases and len(set(args.cases)) != len(args.cases):
        parser.error("--case values must be distinct")
    if args.output is not None:
        if args.output.exists() and any(args.output.iterdir()):
            parser.error("--output must be empty so an old successful summary cannot survive this run")
        args.output.mkdir(parents=True, exist_ok=True)
    check = preflight(args.binary, args.display)
    if args.preflight or check["result"] != "ready":
        if args.output:
            atomic_json(args.output / "preflight.json", check)
        print(json.dumps(check, ensure_ascii=False), flush=True)
        return 0 if check["result"] == "ready" else 2
    if args.output is None:
        parser.error("--output is required for native evidence")
    enable_subreaper()
    binary = str(Path(args.binary).resolve(strict=True))
    report = {"schema_version": 1, "kind": "sftp-native-open-lifecycle", "result": "running",
              "display": args.display, "source_commit": run("git", "-C", str(REPOSITORY), "rev-parse", "HEAD"),
              "tool_sha256": hashlib.sha256(SCRIPT.read_bytes()).hexdigest(),
              "binary_sha256": hashlib.sha256(Path(binary).read_bytes()).hexdigest(), "cases": []}
    for case in args.cases or CASES:
        result = execute_case(binary, case, args.output, args.display)
        report["cases"].append(result)
        atomic_json(args.output / "summary.json", report)
        print(json.dumps(result, ensure_ascii=False), flush=True)
    report["result"] = "passed" if all(case["result"] == "passed" for case in report["cases"]) else "failed"
    atomic_json(args.output / "summary.json", report)
    print(json.dumps(report, ensure_ascii=False), flush=True)
    return 0 if report["result"] == "passed" else 1


if __name__ == "__main__":
    if len(sys.argv) > 1 and sys.argv[1] == "--receipt":
        write_receipt(Path(sys.argv[2]), Path(sys.argv[3]))
    elif len(sys.argv) > 1 and sys.argv[1] == "--inside":
        with display_session(Path(sys.argv[3]), sys.argv[6]) as wayland:
            inside(sys.argv[2], Path(sys.argv[3]), sys.argv[4], sys.argv[5], wayland)
    else:
        sys.exit(main())
