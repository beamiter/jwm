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
import shutil
import subprocess
import sys
import time

from editor_window_receipt import reader_receipt
from notes_key_sequence import follow_citation, persist_before_follow, send_key, xdotool
from video_launch_receipt import inspect_launch, verify_player_state, verify_selected_tracks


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
    p.add_argument("--video", action="store_true", help="exercise the seeded Video citation instead of a text quote")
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
    video_binary = (args.bin_dir / "jwm-video").resolve(strict=True) if args.video else None
    if program.parent != notes_binary.parent or (video_binary and video_binary.parent != program.parent):
        raise RuntimeError("real application executables must be siblings")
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
    if args.video:
        # Isolated CI has no audio hardware. Keep real stream selection and
        # decoding without routing fixture audio outside the private session.
        env["GST_PLUGIN_FEATURE_RANK"] = (
            "pulsesink:0,pipewiresink:0,alsasink:0,osssink:0,oss4sink:0,jackaudiosink:0,openalsink:0"
        )
    initial = fixture["note_initial"].encode()
    baseline_source = source.read_bytes() if args.video else fixture["source_text"].encode()
    if args.video:
        original_stat = source.stat()
        if (original_stat.st_dev, original_stat.st_ino, original_stat.st_size) != (
            fixture["source_device"], fixture["source_inode"], fixture["source_size"]
        ):
            raise RuntimeError("generated video fixture no longer matches its original witness")

    bus_name = "org.freedesktop.DBus"
    bus_path = "/org/freedesktop/DBus"
    mpris = "org.mpris.MediaPlayer2.jwm_video"
    mpris_path = "/org/mpris/MediaPlayer2"
    player_iface = "org.mpris.MediaPlayer2.Player"

    def bus_call(method, name):
        return conn.call_sync(
            bus_name, bus_path, bus_name, method, GLib.Variant("(s)", (name,)),
            None, Gio.DBusCallFlags.NONE, 3000, None,
        ).unpack()[0]

    def video_windows():
        return xsearch("--name", "^JWM Video$")

    opened_details = set()

    def owned_video():
        windows = video_windows()
        if len(windows) != 1:
            return None
        window = next(iter(windows))
        pid = pid_for_window(window)
        if not pid:
            return None
        launch = inspect_launch(pid, video_binary, fixture)
        owner = bus_call("GetNameOwner", mpris)
        owner_pid = bus_call("GetConnectionUnixProcessID", owner)
        properties = conn.call_sync(
            owner, mpris_path, "org.freedesktop.DBus.Properties", "GetAll",
            GLib.Variant("(s)", (player_iface,)), None, Gio.DBusCallFlags.NONE, 3000, None,
        ).unpack()[0]
        state = verify_player_state(launch, owner_pid, properties)
        node = app(pid)
        if node is None:
            return None
        controls = tuple(traverse(node))
        repeat = "A 1.200 s · B 2.200 s"
        if not any(c.get_name() == repeat and c.get_state_set().contains(Atspi.StateType.SHOWING) for c in controls):
            return None

        # GTK4's ComboBox AT-SPI Selection does not implement GetSelectedChild.
        # Read the engine's measured selection from the same PID's real
        # Playback information window, not the requested launch arguments.
        details_name = "Playback information"
        if pid not in opened_details:
            button = named(controls, details_name, Atspi, {Atspi.Role.PUSH_BUTTON}, require_action=True)
            if button is None:
                return None
            activate(button)
            opened_details.add(pid)
            return None
        panels = [
            c for c in controls if c.get_name() == details_name
            and c.get_role() in {Atspi.Role.FRAME, Atspi.Role.DIALOG, Atspi.Role.WINDOW}
            and c.get_state_set().contains(Atspi.StateType.SHOWING)
        ]
        if len(panels) != 1:
            return None
        track_rows = [
            c.get_name().split(": ", 1)
            for c in traverse(panels[0])
            if c.get_role() == Atspi.Role.LABEL
            and c.get_state_set().contains(Atspi.StateType.SHOWING)
            and c.get_name().startswith(("Audio track: ", "Subtitle track: "))
        ]
        selected = verify_selected_tracks(track_rows, launch)
        return window, owner, launch, state | {"repeat": repeat, "selected": selected}

    def close_video(video):
        window, owner, launch, _ = video
        if bus_call("GetConnectionUnixProcessID", owner) != launch.pid or pid_for_window(window) != launch.pid:
            raise RuntimeError("the original Video window no longer has the expected owner")
        conn.call_sync(
            owner, mpris_path, "org.mpris.MediaPlayer2", "Quit", None,
            None, Gio.DBusCallFlags.NONE, 3000, None,
        )
        until("the owned Video window closed and released MPRIS", lambda: (
            not video_windows() and not bus_call("NameHasOwner", mpris)
        ), (GLib.Error,))

    if args.video and bus_call("NameHasOwner", mpris):
        raise RuntimeError("the private session already has a Video MPRIS owner")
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
        if args.video:
            # Opening Files by the public citation route also starts one
            # player. Close its exact process before the Notes return leg.
            initial_video = until("initial verified Video", owned_video, (*transient, ValueError))
            close_video(initial_video)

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

        if args.video:
            def new_files_window(prior):
                windows = xsearch("--pid", str(files.pid))
                return next(iter(windows - prior)) if prior <= windows and len(windows - prior) == 1 else None

            new_window = until("new Files window from Notes", lambda: new_files_window(original_windows))
            video = until("new, independently witnessed paused Video", owned_video, (*transient, ValueError))
            video_window, _, launch, state = video
            if launch.pid == initial_video[2].pid or video_window == initial_video[0]:
                raise RuntimeError("observed the setup player instead of a new citation player")
            receipt = {"window": video_window, "launch": asdict(launch), "state": state}
            close_video(video)

            # Same path and exact bytes must never authorize a replacement inode.
            moved = home / "original-outside-notebook.mkv"
            source.rename(moved)
            shutil.copyfile(moved, source)
            if source.stat().st_ino == fixture["source_inode"] or source.read_bytes() != baseline_source:
                raise RuntimeError("same-name replacement control did not change only the inode/version")
            negative_windows = xsearch("--pid", str(files.pid))
            negative_accessibles = tuple(files_app.get_child_at_index(i) for i in range(files_app.get_child_count()))
            xdotool("windowfocus", "--sync", wid)
            follow_citation(wid)

            def refused_replacement():
                if video_windows() or bus_call("NameHasOwner", mpris):
                    raise RuntimeError("same-name byte-identical replacement launched a Video player")
                window = new_files_window(negative_windows)
                if not window:
                    return None
                candidates = [files_app.get_child_at_index(i) for i in range(files_app.get_child_count())]
                new = [node for node in candidates if node and node not in negative_accessibles]
                if len(new) != 1:
                    return None
                refusal = {"来源已被替换。", "媒体版本已变化。请重新读取后保存新摘录。"}
                return next((n.get_name() for n in traverse(new[0]) if n.get_name() in refusal), None)

            receipt["replacement_refusal"] = until(
                "same-name replacement visibly refused", refused_replacement, transient
            )
        else:
            new_window, receipt = until(
                "new Files window and exact second quote", routed, (*transient, ReceiptNotReady)
            )
            receipt = asdict(receipt)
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
            "receipt": receipt, "citation_input": "typed fixture URI, not clipboard",
            "scope": "seeded Notes → Files → Video; not Video capture or audible/pixel evidence" if args.video else "Notes → Files exact text",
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
