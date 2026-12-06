#!/usr/bin/env python3
"""Candidate driver for same-build Files and Notes on an owned X11 desktop.

Start under a private D-Bus session and private Xvfb only. The fixture note
receives a typed canonical citation; this specific lane does not test clipboard.
"""
import argparse
from dataclasses import asdict
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time

from editor_window_receipt import reader_receipt
from notes_key_sequence import follow_citation, persist_before_follow, send_key, xdotool


class ReceiptNotReady(RuntimeError):
    """The new window exists, but has not painted the expected excerpt yet."""


def until(description, observe, transient=(), seconds=10):
    until_time = time.monotonic() + seconds
    last = None
    while time.monotonic() < until_time:
        try:
            result = observe()
            if result:
                return result
        except transient as exc:
            last = exc
        time.sleep(0.075)
    raise RuntimeError(f"{description}: {last or 'not observed'}")


def traverse(root):
    pending = [root]
    for _ in range(512):
        if not pending:
            return
        node = pending.pop()
        node.clear_cache()
        yield node
        pending.extend(
            child for i in range(max(0, min(128, node.get_child_count())))
            if (child := node.get_child_at_index(i)) is not None
        )
    raise RuntimeError("fixture accessibility tree exceeded its bound")


def named(nodes, label, atspi, roles, *, require_action=False):
    """Filter homonymous label children before insisting on one control."""
    matches = []
    observed = []
    for node in nodes:
        if node.get_name() != label:
            continue
        state = node.get_state_set()
        if not state.contains(atspi.StateType.SHOWING):
            continue
        role = node.get_role()
        observed.append(node.get_role_name())
        if role not in roles or not state.contains(atspi.StateType.SENSITIVE):
            continue
        if require_action and action_index(node) is None:
            continue
        matches.append(node)
    if len(matches) > 1:
        raise ValueError(f"ambiguous visible control {label!r}; roles={observed[:12]}")
    return matches[0] if matches else None


def action_index(node):
    action = node.get_action_iface()
    if action is None:
        return None
    count = action.get_n_actions()
    if not 0 <= count <= 16:
        raise RuntimeError("unexpected action count")
    for name in ("click", "activate", "toggle", "press"):
        matches = [i for i in range(count) if action.get_action_name(i).casefold() == name]
        if len(matches) > 1:
            raise RuntimeError(f"ambiguous accessible action {name!r}")
        if matches:
            return matches[0]
    return None


def activate(node):
    index = action_index(node)
    if index is None or not node.get_action_iface().do_action(index):
        raise RuntimeError("target did not accept its accessible action")


def xsearch(*criteria):
    try:
        return set(xdotool("search", "--onlyvisible", *criteria).splitlines())
    except subprocess.CalledProcessError as error:
        if error.returncode != 1:
            raise
        return set()


def pid_for_window(window):
    value = subprocess.run(
        ["xprop", "-id", window, "_NET_WM_PID"],
        check=True, capture_output=True, text=True, timeout=3
    ).stdout
    match = re.search(r"= (\d+)", value)
    return int(match[1]) if match else None


def click(node, atspi, window):
    component = node.get_component_iface()
    if component is None:
        raise RuntimeError("target has no accessible component")
    # GTK 4.14 implements window-relative extents but returns (0, 0) for SCREEN.
    bounds = component.get_extents(atspi.CoordType.WINDOW)
    if bounds.width <= 0 or bounds.height <= 0 or min(bounds.x, bounds.y) < 0:
        raise RuntimeError("control has no visible window bounds")
    xdotool(
        "mousemove", "--window", window,
        str(bounds.x + bounds.width // 2), str(bounds.y + bounds.height // 2),
        "click", "1",
    )


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--bin-dir", required=True, type=Path)
    p.add_argument("--fixture", required=True, type=Path)
    p.add_argument("--evidence", required=True, type=Path)
    args = p.parse_args()
    fixture = json.loads(args.fixture.read_text())
    data = args.fixture.resolve().parent
    expected_root = Path(fixture["root"]).resolve(strict=True)
    note = Path(fixture["note"]).resolve(strict=True)
    source = Path(fixture["source"]).resolve(strict=True)
    if (not os.environ.get("DBUS_SESSION_BUS_ADDRESS") or
        not re.fullmatch(r":\d+(?:\.0)?", os.environ.get("DISPLAY", "")) or
        os.environ.get("JWM_EDITOR_PRIVATE_X11") != "1" or
        not data.is_relative_to("/tmp") or expected_root.parent != data or
        note.parent != expected_root or source.parent != expected_root or
        not re.fullmatch(r"jwm-knowledge:excerpt/[0-9a-f]{32}", fixture["excerpt_uri"])):
        raise RuntimeError("requires private X11, D-Bus and generated local fixture")
    if xsearch("--name", ".+"):
        raise RuntimeError("private display is not empty")

    import gi
    gi.require_version("Atspi", "2.0")
    from gi.repository import Atspi, Gio, GLib
    conn = Gio.bus_get_sync(Gio.BusType.SESSION, None)
    conn.call_sync(
        "org.a11y.Bus", "/org/a11y/bus", "org.freedesktop.DBus.Properties", "Set",
        GLib.Variant("(ssv)", ("org.a11y.Status", "ScreenReaderEnabled", GLib.Variant("b", True))),
        None, Gio.DBusCallFlags.NONE, 3000, None,
    )
    if Atspi.init() != 0:
        raise RuntimeError("AT-SPI initialization failed")
    Atspi.set_timeout(1000, 1500)

    def app(pid):
        desktop = Atspi.get_desktop(0)
        for i in range(desktop.get_child_count()):
            node = desktop.get_child_at_index(i)
            if node is not None and node.get_process_id() == pid:
                return node
        return None

    program = (args.bin_dir / "jwm-files").resolve(strict=True)
    notes_binary = (args.bin_dir / "jwm-notes").resolve(strict=True)
    if program.parent != notes_binary.parent:
        raise RuntimeError("real Notes and Files executables must be siblings")
    home = data.parent
    runtime = Path(os.environ["XDG_RUNTIME_DIR"]).resolve(strict=True)
    if runtime.parent != home or runtime.stat().st_mode & 0o077:
        raise RuntimeError("private runtime must belong to this fixture")
    env = dict(os.environ, XDG_DATA_HOME=str(data), HOME=str(home / "home"),
               XDG_CONFIG_HOME=str(home / "config"), XDG_CACHE_HOME=str(home / "cache"),
               XDG_STATE_HOME=str(home / "state"), GDK_BACKEND="x11",
               GSK_RENDERER="cairo", GTK_A11Y="atspi", GIO_USE_VFS="local",
               GIO_USE_VOLUME_MONITOR="unix", GSETTINGS_BACKEND="memory",
               XDG_SESSION_TYPE="x11", WINIT_UNIX_BACKEND="x11", LC_ALL="C.UTF-8")
    for name in ("HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME"):
        Path(env[name]).mkdir(mode=0o700, exist_ok=True)
    for name in ("WAYLAND_SOCKET", "WAYLAND_DISPLAY", "AT_SPI_BUS_ADDRESS",
                 "NO_AT_BRIDGE", "GTK_MODULES"):
        env.pop(name, None)
    initial = fixture["note_initial"].encode()
    baseline_source = fixture["source_text"].encode()
    if note.read_bytes() != initial or source.read_bytes() != baseline_source:
        raise RuntimeError("test fixture changed before launch")
    # Enter the owning knowledge space through the real public citation route.
    # This is setup only; the proof below still needs new Notes → Files delivery.
    initial_route = [str(program), "--open-anchor", fixture["excerpt_uri"]]
    files = subprocess.Popen(initial_route, env=env, start_new_session=True)
    try:
        transient = (GLib.Error,)
        print("Started Files through the public citation CLI", flush=True)
        xwindow = until("one initial Files window", lambda: next(iter(ws)) if len(ws := xsearch("--pid", str(files.pid))) == 1 else None)
        files_app = until("Files accessibility root", lambda: app(files.pid), transient)

        roles = Atspi.Role

        def control(label, accepted, *, require_action=False):
            return until(label, lambda: named(traverse(files_app), label, Atspi, accepted,
                                              require_action=require_action), transient)

        xdotool("windowfocus", "--sync", xwindow)
        # Select the registered Markdown document, not the read-only excerpt.
        # It exists only in the citation's owning knowledge space.
        click(control(str(note), {roles.LABEL}), Atspi, xwindow)
        print("Selected the registered Markdown document", flush=True)
        activate(control("在 Notes 中编辑", {roles.PUSH_BUTTON}, require_action=True))
        print("Files accepted the scoped Notes handoff action", flush=True)

        def observed_editor():
            # Winit puts Unicode in _NET_WM_NAME, not xdotool's legacy name.
            candidates = xsearch("--class", "org.jwm")
            matches = []
            for w in candidates:
                pid = pid_for_window(w)
                if pid is None:
                    continue
                try:
                    if Path(f"/proc/{pid}/exe").resolve(strict=True) != notes_binary:
                        continue
                    argv = Path(f"/proc/{pid}/cmdline").read_bytes().rstrip(b"\0").split(b"\0")
                except FileNotFoundError:
                    continue
                title = subprocess.run(
                    ["xprop", "-id", w, "_NET_WM_NAME"], check=True,
                    capture_output=True, encoding="utf-8", errors="replace", timeout=3,
                ).stdout
                if (' — JWM 备忘录"' in title and len(argv) == 7 and argv[1:3] == [b"--notebook", os.fsencode(expected_root)]
                        and argv[3] == b"--expect-member" and argv[4]
                        and argv[-2:] == [b"--", os.fsencode(note)]):
                    matches.append((w, pid))
            return matches[0] if len(matches) == 1 else None

        wid, notes_pid = until("real sibling Notes window", observed_editor)
        print("Observed real Notes sibling and exact notebook launch", flush=True)
        notes_app = until("Notes accessibility root", lambda: app(notes_pid), transient)
        xdotool("windowfocus", "--sync", wid)
        until("focused Notes editor", lambda: any(
            n.get_name() == "备忘录正文" and n.get_state_set().contains(Atspi.StateType.FOCUSED)
            for n in traverse(notes_app)), transient)
        if note.read_bytes() != initial:
            raise RuntimeError("opening Notes unexpectedly changed the fixture")
        citation = f"[Fixture source]({fixture['excerpt_uri']})"
        suffix = b"\n" + citation.encode()

        def edit():
            send_key(wid, "ctrl+End", "Return")
            if xdotool("getwindowfocus") != wid:
                raise RuntimeError("owned Notes window lost focus before typing")
            xdotool("type", "--clearmodifiers", "--delay", "3", citation)

        save = persist_before_follow(wid, note, initial, initial + suffix, edit)
        print("Observed the exact saved bytes in the fixture note", flush=True)
        original_windows = xsearch("--pid", str(files.pid))
        original_accessibles = tuple(files_app.get_child_at_index(i) for i in range(files_app.get_child_count()))
        if xwindow not in original_windows:
            raise RuntimeError("owning Files window lost before activation")
        send_key(wid, "End", "Left", "Left")
        follow_citation(wid)

        def routed():
            windows = xsearch("--pid", str(files.pid))
            if not original_windows <= windows or len(windows - original_windows) != 1:
                return None
            candidates = [
                files_app.get_child_at_index(i) for i in range(files_app.get_child_count())
            ]
            new = [node for node in candidates if node and node not in original_accessibles]
            if len(new) != 1:
                return None
            try:
                return next(iter(windows - original_windows)), reader_receipt(Atspi, traverse(new[0]), fixture)
            except ValueError as error:
                raise ReceiptNotReady(str(error)) from error

        new_window, receipt = until(
            "new Files window and exact second quote", routed, (*transient, ReceiptNotReady)
        )
        if wid not in xsearch("--pid", str(notes_pid)):
            raise RuntimeError("Notes closed instead of keeping the note open")
        if source.read_bytes() != baseline_source or note.read_bytes() != initial + suffix:
            raise RuntimeError("source or saved note changed after citation follow")
        args.evidence.write_text(json.dumps({
            "schema": 1, "commit": os.environ["JWM_EDITOR_CHECKOUT"],
            "backend": "private X11 with AT-SPI",
            "entry": "public Files citation route; selected the scoped Markdown document", "files_window": xwindow, "notes_window": wid,
            "routed_window": new_window, "excerpt_uri": fixture["excerpt_uri"],
            "save": asdict(save), "predates_autosave": save.predates_autosave,
            "receipt": asdict(receipt), "citation_input": "typed fixture URI, not clipboard",
        }, ensure_ascii=False, indent=2) + "\n")
    finally:
        if files.poll() is None:
            import signal
            os.killpg(files.pid, signal.SIGTERM)
            try:
                files.wait(timeout=4)
            except subprocess.TimeoutExpired:
                os.killpg(files.pid, signal.SIGKILL)
                files.wait(timeout=3)


if __name__ == "__main__":
    sys.exit(main())
