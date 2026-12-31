#!/usr/bin/env python3
"""Candidate driver for same-build Files and Notes on an owned X11 desktop.

Start under a private D-Bus session and private Xvfb only. The fixture note
receives a typed canonical citation; this specific lane does not test clipboard.
"""
import argparse
from collections import deque
from dataclasses import asdict
import json
import os
from pathlib import Path
import re
import shutil
import sqlite3
import subprocess
import sys
import time

from editor_window_receipt import reader_receipt
from restart_handoff_receipt import snapshot as restart_snapshot, geometry_receipt, pointer_sample, root_pointer_witness
from notes_key_sequence import (
    SaveObservation, follow_citation, persist_before_follow, send_key, xdotool,
    raise_owned_window, click_owned_center,
)
from video_capture_receipt import captured_note_uri, inspect_capture_launch
from picture_capture_receipt import (
    inspect_picture_launch, picture_rows, sample_picture, source_version,
    verify_picture_row, video_caret_left_count, picker_snapshot, capture_owned_picker_failure,
    picture_window_snapshot, picture_accessible_snapshot, exact_picture_reader_window, exact_original_picture, exact_new_window, exact_mixed_video_window,
    replacement_refusal_failure_receipt,
)
from video_launch_receipt import (
    PrerollEvidence, inspect_launch, verify_fresh_player, verify_player_state, verify_selected_tracks,
)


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


def stable_observations(root, observe, defunct):
    """Observe one local snapshot; a stale child must not hide its siblings."""
    pending = [(root, ())]
    for _ in range(512):
        if not pending:
            return
        node, path = pending.pop()
        try:
            node.clear_cache()
            observation = observe(node)
            count = max(0, min(128, node.get_child_count()))
        except defunct as error:
            if "Object does not exist at path" not in str(error):
                raise
            continue
        yield path, node, observation
        for index in range(count - 1, -1, -1):
            try:
                child = node.get_child_at_index(index)
            except defunct as error:
                if "Object does not exist at path" not in str(error):
                    raise
                continue
            if child is not None:
                pending.append((child, (*path, index)))
    raise RuntimeError("track accessibility snapshot exceeded its bound")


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


def collected_document_title(observations, basename, parent, atspi, *, receipt=None):
    """Find one exact title and parent within the same visible document row."""
    rows = {}
    titles = []
    for path, node, (role, name, eligible, *flags) in observations:
        if not eligible:
            continue
        if role == atspi.Role.LIST_ITEM:
            rows[path] = {"parents": 0, "titles": [], "flags": flags}
        elif role == atspi.Role.LABEL and name in (basename, parent):
            owner = next((rows[path[:depth]] for depth in range(len(path) - 1, -1, -1)
                          if path[:depth] in rows), None)
            if owner is None:
                continue
            # The parent route must be from this row, not another basename
            # collision elsewhere in the tree, nor from the sidebar roots.
            if name == parent:
                owner["parents"] += 1
            else:
                owner["titles"].append(node)
    for row in rows.values():
        if row["parents"] == 1:
            titles.extend((title, row["flags"]) for title in row["titles"])
    if len(titles) > 1:
        raise ValueError("ambiguous visible registered document row")
    if not titles:
        return None
    title, flags = titles[0]
    if receipt is not None and len(flags) == 2:
        receipt["row_before_input"] = {"selected": flags[0], "focused": flags[1]}
    return title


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


def capture_status(labels):
    """Allow only fixed capture outcomes; never log arbitrary label text."""
    outcomes = {
        "Range sent. Return to Notes to check insertion.": "sent",
        "Wait for the video to finish seeking before capturing its range": "seeking",
        "Mark A and B first": "markers-not-ready",
        "Select an embedded audio track before capturing the range": "audio-not-selected",
        "Select an embedded subtitle track before capturing the range": "subtitles-not-selected",
        "The video range or its tracks are no longer available": "range-or-tracks-unavailable",
        "The media requires a seekable timeline with embedded tracks": "timeline-not-seekable",
        "The requesting Notes draft expects another media version": "version-mismatch",
        "Could not deliver the range to the requesting Notes draft": "reply-undelivered",
        "The verified media file has changed": "source-changed",
        "The media source is no longer active": "source-inactive",
        "The media duration is unavailable": "duration-unavailable",
    }
    return sorted({outcomes[label] for label in labels if label in outcomes})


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


def control_center(node, atspi, *, receipt=None):
    component = node.get_component_iface()
    if component is None:
        raise RuntimeError("target has no accessible component")
    # GTK 4.14 implements window-relative extents but returns (0, 0) for SCREEN.
    bounds = component.get_extents(atspi.CoordType.WINDOW)
    if bounds.width <= 0 or bounds.height <= 0 or min(bounds.x, bounds.y) < 0:
        raise RuntimeError("control has no visible window bounds")
    if receipt is not None:
        receipt["title_bounds_window"] = [bounds.x, bounds.y, bounds.width, bounds.height]
    return bounds.x + bounds.width // 2, bounds.y + bounds.height // 2


def click_center(window, center):
    xdotool("mousemove", "--window", window, *map(str, center), "click", "1")


def click(node, atspi, window):
    click_center(window, control_center(node, atspi))


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--bin-dir", required=True, type=Path)
    p.add_argument("--fixture", required=True, type=Path)
    p.add_argument("--evidence", required=True, type=Path)
    p.add_argument("--video", action="store_true", help="exercise the seeded Video citation instead of a text quote")
    p.add_argument("--capture-video", action="store_true", help="create a fresh citation through the live Video controls")
    p.add_argument("--mixed-picture", action="store_true", help="extend marked Video with a real Picture citation in the same saved note")
    p.add_argument("--frame-witness", action="store_true", help="require an exact marked X11 window capture before track inspection")
    p.add_argument("--witness-renderer", choices=("cairo", "gl"), default="cairo",
                   help="requested GTK renderer for the private marked-frame comparison")
    args = p.parse_args()
    if args.witness_renderer != "cairo" and not args.frame_witness:
        p.error("--witness-renderer gl requires --frame-witness")
    if args.frame_witness and not args.capture_video:
        p.error("--frame-witness requires --capture-video")
    witness_evidence = None
    mixed_stage = None
    picture_command_failure = None
    restart_handoff_failure = None
    picture_reopen_failure = None
    first_picture_receipt = None
    mixed_video_success = None
    replacement_route_failure = None
    mixed_video_route_failure = None
    if args.frame_witness:
        from video_frame_witness import sample_window
        from video_seek_frame_receipt import FrameWitnessEvidence, observe_seek_frame, state_bits
        witness_evidence = FrameWitnessEvidence(mixed_picture=args.mixed_picture)
    if args.video and args.capture_video:
        p.error("choose seeded or live Video, not both")
    args.video |= args.capture_video
    repeat_video = os.environ.get("JWM_TEST_REPEAT_VIDEO_CITATION") == "1"
    if repeat_video and not args.video:
        p.error("repeat Video citation requires seeded or live Video")
    if args.mixed_picture and not (args.capture_video and args.frame_witness and repeat_video):
        p.error("mixed Picture requires live marked repeated Video")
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
    picture_fixture = fixture.get("picture") if args.mixed_picture else None
    if args.mixed_picture:
        if not picture_fixture:
            raise RuntimeError("missing registered Picture fixture")
        picture_path = Path(picture_fixture["path"]).resolve(strict=True)
        if (picture_path.parent != expected_root or picture_path == source or
                source_version(picture_path) != picture_fixture["source_version"]):
            raise RuntimeError("unexpected or stale Picture fixture")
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
    picture_binary = (args.bin_dir / "jwm-image-viewer").resolve(strict=True) if args.mixed_picture else None
    if picture_binary and picture_binary.parent != notes_binary.parent:
        raise RuntimeError("Picture executable is not an exact sibling")
    if program.parent != notes_binary.parent or (video_binary and video_binary.parent != program.parent):
        raise RuntimeError("real application executables must be siblings")
    home = data.parent
    runtime = Path(os.environ["XDG_RUNTIME_DIR"]).resolve(strict=True)
    if runtime.parent != home or runtime.stat().st_mode & 0o077:
        raise RuntimeError("private runtime must belong to this fixture")
    env = dict(os.environ, XDG_DATA_HOME=str(data), HOME=str(home / "home"),
               XDG_CONFIG_HOME=str(home / "config"), XDG_CACHE_HOME=str(home / "cache"),
               XDG_STATE_HOME=str(home / "state"), GDK_BACKEND="x11",
               GSK_RENDERER=args.witness_renderer, GTK_A11Y="atspi", GIO_USE_VFS="local",
               GIO_USE_VOLUME_MONITOR="unix", GSETTINGS_BACKEND="memory",
               XDG_SESSION_TYPE="x11", WINIT_UNIX_BACKEND="x11", LC_ALL="C.UTF-8")
    for name in ("HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME"):
        Path(env[name]).mkdir(mode=0o700, exist_ok=True)
    for name in ("WAYLAND_SOCKET", "WAYLAND_DISPLAY", "AT_SPI_BUS_ADDRESS",
                 "NO_AT_BRIDGE", "GTK_MODULES"):
        env.pop(name, None)
    if args.frame_witness:
        print(f"Marked frame witness requested GSK_RENDERER={args.witness_renderer}", flush=True)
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

    initial_preroll = PrerollEvidence()
    frame_witness = None

    def owned_video(expected=fixture, *, initial_started=None, witness_started=None, witness_details=None):
        nonlocal frame_witness
        windows = video_windows()
        if witness_details is not None:
            witness_details["window_count"] = len(windows)
        if len(windows) != 1:
            return None
        window = next(iter(windows))
        pid = pid_for_window(window)
        if not pid:
            return None
        launch = inspect_launch(pid, video_binary, expected)
        owner = bus_call("GetNameOwner", mpris)
        owner_pid = bus_call("GetConnectionUnixProcessID", owner)
        def read_state():
            return conn.call_sync(
                owner, mpris_path, "org.freedesktop.DBus.Properties", "GetAll",
                GLib.Variant("(s)", (player_iface,)), None, Gio.DBusCallFlags.NONE, 3000, None,
            ).unpack()[0]

        if witness_started is not None:
            verify_fresh_player(pid, owner, closed_players)
            if owner_pid != pid:
                if witness_details is not None:
                    witness_details["outcome"] = "owner_before"
                raise RuntimeError("Video frame witness window and MPRIS owners differ")
            identity = (window, pid, owner)
            if frame_witness is not None and frame_witness["identity"] != identity:
                if witness_details is not None:
                    witness_details["outcome"] = "owner_before"
                raise RuntimeError("Video frame witness source window changed")
            if frame_witness is None:
                def still_owned():
                    return (video_windows() == {window}
                            and pid_for_window(window) == pid
                            and bus_call("GetNameOwner", mpris) == owner
                            and bus_call("GetConnectionUnixProcessID", owner) == pid)
                observed = observe_seek_frame(
                    launch.start_ns, 0, witness_started, time.monotonic_ns,
                    still_owned, lambda: sample_window(
                        window, witness_details.setdefault("image", {}) if witness_details is not None else None
                    ), read_state=read_state, details=witness_details,
                )
                if observed is None:
                    return None
                frame_witness = {
                    "identity": identity,
                    "frame": observed["frame"],
                    "source": observed["source"],
                    "sample_start_ns_after_input": observed["sample_start_ns_after_seek"],
                    "sample_end_ns_after_input": observed["sample_end_ns_after_seek"],
                    "scope": "first matching X11 window capture observed, not first paint",
                }
            elif witness_details is not None:
                witness_details["outcome"] = "matched_waiting_controls"
        properties = read_state()
        if initial_started is not None:
            initial_preroll.observe(launch, owner_pid, properties,
                                    (time.monotonic_ns() - initial_started) // 1_000_000)
        state = verify_player_state(launch, owner_pid, properties)
        node = app(pid)
        if node is None:
            return None
        controls = tuple(traverse(node))
        repeat = f"A {launch.start_ns / 1e9:.3f} s · B {launch.end_ns / 1e9:.3f} s"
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

    closed_players = []

    def wait_for_video_exit(pid, owner):
        until("the owned Video player exited and released MPRIS", lambda: (
            not video_windows() and not bus_call("NameHasOwner", mpris)
            and not bus_call("NameHasOwner", owner) and not Path(f"/proc/{pid}").exists()
        ), (GLib.Error,))
        closed_players.append((pid, owner))

    def close_video(video):
        window, owner, launch, _ = video
        if bus_call("GetConnectionUnixProcessID", owner) != launch.pid or pid_for_window(window) != launch.pid:
            raise RuntimeError("the original Video window no longer has the expected owner")
        conn.call_sync(
            owner, mpris_path, "org.mpris.MediaPlayer2", "Quit", None,
            None, Gio.DBusCallFlags.NONE, 3000, None,
        )
        wait_for_video_exit(launch.pid, owner)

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
            initial_started = time.monotonic_ns()
            try:
                initial_video = until(
                    "initial verified Video", lambda: owned_video(initial_started=initial_started),
                    (*transient, ValueError),
                )
            except RuntimeError:
                failure = {
                    "schema": 1, "commit": os.environ["JWM_EDITOR_CHECKOUT"],
                    "stage": "initial-files-to-video-preroll",
                    "expected_status": "Paused",
                    "expected_position_us": fixture["start_ns"] // 1_000,
                    **initial_preroll.report(),
                }
                details = json.dumps(failure, indent=2) + "\n"
                args.evidence.with_suffix(".failure.json").write_text(details)
                print(details, flush=True)
                raise
            close_video(initial_video)

        def control(label, accepted, *, require_action=False):
            return until(label, lambda: named(traverse(files_app), label, Atspi, accepted,
                                              require_action=require_action), transient)

        xdotool("windowfocus", "--sync", xwindow)
        # Select the registered Markdown document, not the read-only excerpt.
        # It exists only in the citation's owning knowledge space.
        def observed_registered_note(root=files_app, *, receipt=None):
            def row_member(node):
                state = node.get_state_set()
                role = node.get_role()
                observation = role, node.get_name(), (
                    state.contains(Atspi.StateType.SHOWING)
                    and state.contains(Atspi.StateType.SENSITIVE)
                )
                if receipt is not None and role == Atspi.Role.LIST_ITEM:
                    observation += (state.contains(Atspi.StateType.SELECTED),
                                    state.contains(Atspi.StateType.FOCUSED))
                return observation

            return collected_document_title(
                stable_observations(root, row_member, transient),
                note.name, str(note.parent), Atspi, receipt=receipt,
            )

        initial_pointer = {}
        initial_target = until("exact registered Markdown row", lambda: observed_registered_note(
            receipt=initial_pointer if args.mixed_picture else None), transient)
        if args.mixed_picture:
            initial_center = control_center(initial_target, Atspi, receipt=initial_pointer)
            initial_pointer["center_window"] = list(initial_center)
            click_center(xwindow, initial_center)
            try:
                initial_sample = pointer_sample(xdotool("getmouselocation", "--shell"))
                initial_pointer["geometry"] = geometry_receipt(xwindow, initial_center, initial_sample)
            except (OSError, subprocess.SubprocessError) as error:
                initial_pointer["error_type"] = type(error).__name__
        else:
            click(initial_target, Atspi, xwindow)
        print("Selected the registered Markdown document", flush=True)
        activate(control("在 Notes 中编辑", {roles.PUSH_BUTTON}, require_action=True))
        print("Files accepted the scoped Notes handoff action", flush=True)

        route_db = data / "jwm" / "knowledge" / "knowledge.sqlite"
        with sqlite3.connect(route_db.as_uri() + "?mode=ro", uri=True) as db:
            routes = db.execute(
                "SELECT sd.space_id, s.root_revision, d.id FROM documents d "
                "JOIN space_documents sd ON sd.document_id=d.id "
                "JOIN spaces s ON s.id=sd.space_id WHERE d.current_path=?",
                (os.fsencode(note),),
            ).fetchall()
        if len(routes) != 1:
            raise RuntimeError("original registered note route is ambiguous")
        scope, revision, document = routes[0]
        expected_registered_route = f"jwm-notes-route-v1:{scope}/{revision}:{document}".encode("ascii")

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
                if (' — JWM 备忘录"' in title and len(argv) == 9 and argv[1:3] == [b"--notebook", os.fsencode(expected_root)]
                        and argv[3] == b"--expect-member" and argv[4]
                        and argv[5] == b"--registered-note-route"
                        and argv[6] == expected_registered_route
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
        opened_capture = None
        mixed_receipt = None
        expected_reopen = fixture.copy()
        if args.capture_video:
            # The seeded URI was used only to enter the correct Files space.
            # Capture must create a distinct URI at the live Notes caret.
            send_key(wid, "ctrl+End", "ctrl+k")
            until("visible Notes command search", lambda: any(
                node.get_name() == "搜索命令" and node.get_state_set().contains(Atspi.StateType.FOCUSED)
                for node in traverse(notes_app)), transient)
            xdotool("type", "--clearmodifiers", "video")
            command = "插入 Video A–B 片段"
            def visible_command_center():
                root = app(notes_pid)
                if root is None:
                    return None
                option = named(traverse(root), command, Atspi,
                               {roles.PUSH_BUTTON, roles.LIST_ITEM}, require_action=True)
                return control_center(option, Atspi) if option is not None else None

            # Query edits may replace a palette row between reading its name
            # and its bounds. Reacquire only the observation before emitting
            # exactly one click; do not retry an already emitted input event.
            center = until(command, visible_command_center, transient)
            if xdotool("getwindowfocus") != wid or pid_for_window(wid) != notes_pid:
                raise RuntimeError("owned Notes window lost focus before selecting Video capture")
            click_center(wid, center)
            print("Clicked the exact Video capture command in the owned Notes window", flush=True)
            until("visible scoped source picker", lambda: any(
                node.get_name() == "选择已收录的 Video 文件" and
                node.get_state_set().contains(Atspi.StateType.SHOWING) for node in traverse(notes_app)), transient)
            subprocess.run(["xclip", "-selection", "clipboard", "-in"], input=os.fsencode(source),
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True, timeout=3)
            send_key(wid, "ctrl+v", "Return")

            def capture_player():
                windows = video_windows()
                if len(windows) != 1:
                    return None
                window = next(iter(windows))
                pid = pid_for_window(window)
                if not pid:
                    return None
                proof = inspect_capture_launch(pid, notes_pid, video_binary, fixture)
                owner = bus_call("GetNameOwner", mpris)
                if bus_call("GetConnectionUnixProcessID", owner) != pid:
                    raise ValueError("MPRIS is not owned by the scoped capture player")
                view = app(pid)
                return (window, view, proof, owner) if view is not None else None

            capture_window, draft_player, opened_capture, capture_owner = until(
                "Video launched by this Notes draft", capture_player, (*transient, ValueError))
            verify_fresh_player(opened_capture["pid"], capture_owner, closed_players)

            def player_call(method, params=None, interface=player_iface):
                return conn.call_sync(capture_owner, mpris_path, interface, method, params,
                                      None, Gio.DBusCallFlags.NONE, 3000, None)

            def properties():
                return player_call("GetAll", GLib.Variant("(s)", (player_iface,)),
                                   "org.freedesktop.DBus.Properties").unpack()[0]

            until("capture Video prerolls paused and seekable", lambda: (
                (state := properties()).get("PlaybackStatus") == "Paused" and state.get("CanSeek")
            ), transient)

            def controls(label):
                return until(label, lambda: named(traverse(draft_player), label, Atspi,
                                                  {roles.PUSH_BUTTON}, require_action=True), transient)

            activate(controls("Choose citation tracks…"))

            def track_dialog():
                root = app(opened_capture["pid"])
                if root is None:
                    return None
                views = [node for _, node, match in stable_observations(
                    root, lambda n: n.get_name() == "Citation tracks"
                    and n.get_role() in {roles.DIALOG, roles.FRAME, roles.WINDOW}
                    and n.get_state_set().contains(Atspi.StateType.SHOWING), transient,
                ) if match]
                if len(views) > 1:
                    raise RuntimeError("more than one owned track dialog was visible")
                return views[0] if views else None

            def dialog_control(prefix):
                dialog = track_dialog()
                if dialog is None:
                    return None
                buttons = [node for _, node, match in stable_observations(
                    dialog, lambda n: n.get_name().partition(" · ")[0] == prefix
                    and n.get_role() == roles.PUSH_BUTTON
                    and n.get_state_set().contains(Atspi.StateType.SHOWING)
                    and n.get_state_set().contains(Atspi.StateType.SENSITIVE)
                    and action_index(n) is not None, transient,
                ) if match]
                if len(buttons) > 1:
                    raise RuntimeError("ambiguous named citation track control")
                return buttons[0] if buttons else None

            for control, selected in (
                ("Audio 2: Tone 880", "Audio: track 2 selected"),
                ("Subtitle 2: Saved evidence", "Subtitle: track 2 selected"),
            ):
                activate(until(control, lambda: dialog_control(control), transient))
                def selection_visible():
                    dialog = track_dialog()
                    return dialog is not None and any(
                        node.get_name() == selected and node.get_role() == roles.LABEL
                        and node.get_state_set().contains(Atspi.StateType.SHOWING)
                        for node in traverse(dialog)
                    )
                until(selected, selection_visible, transient)
            done = "Done selecting citation tracks"
            activate(until(done, lambda: dialog_control(done), transient))
            until("the citation track dialog closes", lambda: track_dialog() is None, transient)

            capture_seek_frames = {}
            def capture_window_owned():
                pid = opened_capture["pid"]
                return (video_windows() == {capture_window}
                        and pid_for_window(capture_window) == pid
                        and bus_call("GetNameOwner", mpris) == capture_owner
                        and bus_call("GetConnectionUnixProcessID", capture_owner) == pid)

            expected_reopen.update(start_ns=1_400_000_000, end_ns=2_600_000_000)
            for key, label, display in (
                ("start_ns", "Set A", "A 1.400 s · B —"),
                ("end_ns", "Set B", "A 1.400 s · B 2.600 s"),
            ):
                target_us = expected_reopen[key] // 1_000
                track_id = properties()["Metadata"]["mpris:trackid"]
                seek_started = time.monotonic_ns()
                if witness_evidence is not None:
                    witness_evidence.begin("set_a" if key == "start_ns" else "set_b", expected_reopen[key])
                player_call("SetPosition", GLib.Variant("(ox)", (track_id, target_us)))

                def exact_seek(details=None):
                    state = properties()
                    ready = state.get("PlaybackStatus") == "Paused" and state.get("Position") == target_us
                    if details is not None:
                        details["pre_state"] = state_bits(state, target_us, track_id)
                        details["outcome"] = "seek_state_ready" if ready else "seek_state_wait"
                    return ready

                until(f"exact seek before {label}",
                      (lambda: witness_evidence.poll(exact_seek)) if witness_evidence is not None else exact_seek,
                      transient)
                control = controls(label)
                if args.frame_witness:
                    def sample_mark_target(details):
                        def same_paused_position(state):
                            return (state.get("PlaybackStatus") == "Paused"
                                    and state.get("Position") == target_us
                                    and state.get("Metadata", {}).get("mpris:trackid") == track_id)

                        state = properties()
                        details["pre_state"] = state_bits(state, target_us, track_id)
                        if not same_paused_position(state):
                            details["outcome"] = "pre_state_mismatch"
                            return None
                        result = observe_seek_frame(
                            expected_reopen[key], 0, seek_started, time.monotonic_ns,
                            capture_window_owned, lambda: sample_window(capture_window, details.setdefault("image", {})),
                            details=details,
                        )
                        if result is None:
                            return None
                        state = properties()
                        details["post_state"] = state_bits(state, target_us, track_id)
                        if not same_paused_position(state):
                            details["outcome"] = "post_state_mismatch"
                            return None
                        return result
                    capture_seek_frames[label] = until(
                        f"exact owned pixels before {label}",
                        lambda: witness_evidence.poll(sample_mark_target), transient,
                    )
                activate(control)
                until(display, lambda: any(node.get_name() == display and
                                           node.get_state_set().contains(Atspi.StateType.SHOWING)
                                           for node in traverse(draft_player)), transient)
                if witness_evidence is not None:
                    witness_evidence.complete()

            def media_rows():
                database = data / "jwm" / "knowledge" / "knowledge.sqlite"
                with sqlite3.connect(database.as_uri() + "?mode=ro", uri=True) as db:
                    return dict(db.execute("SELECT id, version_id FROM excerpts WHERE anchor_kind='media-time'"))

            seed_id = fixture["excerpt_uri"].rsplit("/", 1)[1]
            rows_before = media_rows()
            if set(rows_before) != {seed_id} or note.read_bytes() != initial:
                raise RuntimeError("a capture or draft mutation occurred before the explicit Video send")
            before_send = time.monotonic_ns()
            activate(controls("Send A–B to Notes"))
            try:
                wait_for_video_exit(opened_capture["pid"], capture_owner)
            except RuntimeError:
                # Read only after the original gate fails. This neither sends a
                # second request nor changes the timing of the original action.
                try:
                    observations = {
                        "visible_video_windows": len(video_windows()),
                        "mpris_owned": bus_call("NameHasOwner", mpris),
                        "draft_changed": note.read_bytes() != initial,
                        "excerpt_count_changed": len(media_rows()) != len(rows_before),
                    }
                    print(f"Video send lifecycle: {json.dumps(observations, sort_keys=True)}", flush=True)
                except (*transient, OSError, sqlite3.Error, subprocess.SubprocessError):
                    print("Video send lifecycle unavailable after closure timeout", flush=True)
                try:
                    buttons = []
                    labels = []
                    for node in traverse(draft_player):
                        state = node.get_state_set()
                        if not state.contains(Atspi.StateType.SHOWING):
                            continue
                        label = node.get_name()
                        labels.append(label)
                        if label == "Send A–B to Notes" and node.get_role() == roles.PUSH_BUTTON:
                            buttons.append(state.contains(Atspi.StateType.SENSITIVE))
                    print("Video send controls: " + json.dumps({
                        "send_enabled": buttons, "capture_status": capture_status(labels),
                    }, sort_keys=True), flush=True)
                except (*transient, RuntimeError):
                    print("Video send controls unavailable after closure timeout", flush=True)
                raise
            xdotool("windowfocus", "--sync", wid)
            # Auto-save is a normal product path. Ctrl+S is also accepted;
            # the receipt does not credit it when asynchronous insertion raced.
            send_key(wid, "ctrl+s")
            save_sent = time.monotonic_ns()

            def observed_save():
                saved = note.read_bytes()
                if saved == initial:
                    return None
                uri = captured_note_uri(saved, initial, len(initial), fixture["excerpt_uri"])
                return saved, uri

            saved, uri = until("one fresh saved citation in the existing draft", observed_save)
            suffix = saved[len(initial):]
            save = SaveObservation(before_send, save_sent, time.monotonic_ns())
            expected_reopen["excerpt_uri"] = uri
            saved_id = uri.rsplit("/", 1)[1]
            if media_rows() != (rows_before | {saved_id: rows_before[seed_id]}):
                raise RuntimeError("expected exactly one new excerpt for the original registered media")
            opened_capture["new_excerpt_id"] = saved_id
        else:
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
        follow_started = time.monotonic_ns()
        if witness_evidence is not None:
            witness_evidence.begin("first_return", expected_reopen["start_ns"])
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
            def new_files_window(prior, *, sample=None):
                windows = xsearch("--pid", str(files.pid))
                return exact_new_window(prior, windows, sample=sample)

            if args.frame_witness:
                video = until("fresh Video, exact frame capture and paused track state",
                              lambda: witness_evidence.poll(lambda details: owned_video(
                                  expected_reopen, witness_started=follow_started, witness_details=details)),
                              (*transient, ValueError))
                new_window = until("new Files window from Notes", lambda: new_files_window(original_windows))
            else:
                new_window = until("new Files window from Notes", lambda: new_files_window(original_windows))
                video = until("new, independently witnessed paused Video", lambda: owned_video(expected_reopen), (*transient, ValueError))
            video_window, owner, launch, state = video
            verify_fresh_player(launch.pid, owner, closed_players)
            receipt = {"window": video_window, "launch": asdict(launch), "state": state}
            if args.frame_witness:
                receipt["frame_witness"] = frame_witness
                receipt["capture_seek_frames"] = capture_seek_frames
            close_video(video)
            if witness_evidence is not None:
                witness_evidence.complete()
            if repeat_video:
                def ensure_originals():
                    stat = source.stat()
                    if (wid not in xsearch("--pid", str(notes_pid))
                            or note.read_bytes() != initial + suffix
                            or source.read_bytes() != baseline_source
                            or stat.st_ino != fixture["source_inode"]
                            or stat.st_dev != fixture["source_device"]):
                        raise RuntimeError("original Notes window, draft or media version changed")

                ensure_originals()
                repeated_prior = xsearch("--pid", str(files.pid))
                xdotool("windowfocus", "--sync", wid)
                if args.frame_witness:
                    frame_witness = None
                repeated_started = time.monotonic_ns()
                if witness_evidence is not None:
                    witness_evidence.begin("second_return", expected_reopen["start_ns"])
                follow_citation(wid)
                repeated_files = until("second new Files window from the same citation",
                                       lambda: new_files_window(repeated_prior))
                reopened = until("second independently witnessed paused Video",
                                 (lambda: witness_evidence.poll(lambda details: owned_video(
                                     expected_reopen, witness_started=repeated_started, witness_details=details
                                 ))) if witness_evidence is not None else lambda: owned_video(expected_reopen),
                                 (*transient, ValueError))
                second_window, second_owner, second_launch, second_state = reopened
                verify_fresh_player(second_launch.pid, second_owner, closed_players)
                ensure_originals()
                second_receipt = {
                    "routed_window": repeated_files, "window": second_window,
                    "launch": asdict(second_launch), "state": second_state,
                }
                if args.frame_witness:
                    if frame_witness is None:
                        raise RuntimeError("second Video reopened without its own marked frame")
                    second_receipt["frame_witness"] = frame_witness
                close_video(reopened)
                ensure_originals()
                receipt["second_open"] = second_receipt
                if witness_evidence is not None:
                    witness_evidence.complete()

            if args.mixed_picture:
                mixed_stage = "prepare_picture_line"
                database = data / "jwm" / "knowledge" / "knowledge.sqlite"
                original_picture = picture_path.read_bytes()
                rows_before_picture = picture_rows(database)
                if rows_before_picture:
                    raise RuntimeError("Picture excerpt must not be seeded")
                before_picture = initial + suffix
                if note.read_bytes() != before_picture:
                    raise RuntimeError("saved Video draft changed before Picture capture")
                # Earlier Files/Video returns have opened windows above
                # Notes. On Xvfb focus alone does not change stacking.
                # Return to the exact Notes window before entering its palette.
                raise_owned_window(wid, notes_pid, pid_for_window)
                send_key(wid, "ctrl+End", "Return", "ctrl+s")
                picture_draft = before_picture + b"\n"
                until("exact Picture insertion line", lambda: note.read_bytes() == picture_draft)
                mixed_stage = "picture_command"
                send_key(wid, "ctrl+k")
                until("focused Picture command search", lambda: any(
                    n.get_name() == "搜索命令" and n.get_state_set().contains(Atspi.StateType.FOCUSED)
                    for n in traverse(notes_app)), transient)
                xdotool("type", "--clearmodifiers", "picture")

                def picture_command_center():
                    root = app(notes_pid)
                    if root is None:
                        return None
                    option = named(traverse(root), "插入 Picture 区域引用", Atspi,
                                   {roles.PUSH_BUTTON, roles.LIST_ITEM}, require_action=True)
                    return control_center(option, Atspi) if option is not None else None

                center = until("exact Picture citation palette command", picture_command_center, transient)
                if xdotool("getwindowfocus") != wid or pid_for_window(wid) != notes_pid:
                    raise RuntimeError("Notes lost focus before Picture capture")
                try:
                    click_owned_center(wid, center, notes_pid, pid_for_window)
                    until("scoped Picture source picker", lambda: any(
                        n.get_name() == "选择已收录的 Picture 文件"
                        and n.get_state_set().contains(Atspi.StateType.SHOWING)
                        for n in traverse(notes_app)), transient)
                except Exception:
                    # No compensating input or retries. Diagnose a pointer
                    # ownership mismatch or the unchanged chooser gate after
                    # failure, before fixture cleanup.
                    picture_command_failure = {
                        "click_center_window": list(center),
                        "expected_notes_pid": notes_pid, "expected_window": wid,
                    }
                    try:
                        picture_command_failure["focused_window_matches"] = xdotool("getwindowfocus") == wid
                    except Exception as error:
                        picture_command_failure["focus_error_type"] = type(error).__name__
                    picture_command_failure["screenshot"] = capture_owned_picker_failure(
                        wid, notes_pid, pid_for_window, args.evidence.with_suffix(".picture-command.png"))
                    picture_command_failure["saved_root"] = picker_snapshot(
                        notes_app, notes_pid, traverse, Atspi)
                    try:
                        picture_command_failure["fresh_root"] = picker_snapshot(
                            app(notes_pid), notes_pid, traverse, Atspi)
                    except Exception as error:
                        picture_command_failure["fresh_root_error_type"] = type(error).__name__
                    raise
                subprocess.run(["xclip", "-selection", "clipboard", "-in"], input=os.fsencode(picture_path),
                               stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True, timeout=3)
                send_key(wid, "ctrl+v", "Return")

                def owned_picture():
                    matches = []
                    for window in xsearch("--class", "org.jwm"):
                        pid = pid_for_window(window)
                        if pid is None:
                            continue
                        try:
                            if Path(f"/proc/{pid}/exe").resolve(strict=True) != picture_binary:
                                continue
                            proof = inspect_picture_launch(pid, notes_pid, picture_binary, picture_fixture)
                        except (FileNotFoundError, ValueError):
                            continue
                        matches.append((window, proof))
                    if len(matches) > 1:
                        raise RuntimeError("more than one private Picture capture")
                    return matches[0] if matches else None

                mixed_stage = "picture_owned_window"
                picture_window, picture_launch = until("Picture from the exact Notes process", owned_picture)
                def capture_picture_pixels():
                    if owned_picture() != (picture_window, picture_launch):
                        raise RuntimeError("private Picture owner changed before sampling")
                    pixels = sample_picture(picture_window)
                    if owned_picture() != (picture_window, picture_launch):
                        raise RuntimeError("private Picture owner changed during sampling")
                    return pixels
                mixed_stage = "picture_capture_pixels"
                capture_pixels = until("live oriented Picture quadrants", capture_picture_pixels,
                                       (subprocess.CalledProcessError, subprocess.TimeoutExpired))
                if note.read_bytes() != picture_draft or picture_rows(database) != rows_before_picture:
                    raise RuntimeError("Picture capture changed the note before explicit send")
                mixed_stage = "picture_send"
                xdotool("windowfocus", "--sync", picture_window)
                send_key(picture_window, "Right", "Down", "shift+Right", "Return")
                until("private Picture closes after one send", lambda: (
                    picture_window not in xsearch("--pid", str(picture_launch["pid"]))
                    and not Path(f"/proc/{picture_launch['pid']}").exists()))
                xdotool("windowfocus", "--sync", wid)
                send_key(wid, "ctrl+s")

                def observed_picture_save():
                    saved = note.read_bytes()
                    if saved == picture_draft:
                        return None
                    uri = captured_note_uri(saved, picture_draft, len(picture_draft), expected_reopen["excerpt_uri"])
                    return saved, uri

                mixed_stage = "picture_save"
                saved, picture_uri = until("one Picture citation inserted into the same saved note", observed_picture_save)
                captured_picture_rows = picture_rows(database)
                picture_anchor = verify_picture_row(captured_picture_rows, rows_before_picture, picture_uri, picture_fixture)
                suffix = saved[len(initial):]
                if media_rows() != (rows_before | {saved_id: rows_before[seed_id]}):
                    raise RuntimeError("Picture capture changed existing Video citations")

                # Close only the live editor, then reopen the same registered
                # note through the original Files owner, never a new seeded note.
                mixed_stage = "notes_restart"
                old_notes_pid, old_wid = notes_pid, wid
                send_key(wid, "ctrl+w")
                until("owned Notes process closed", lambda: (
                    old_wid not in xsearch("--pid", str(old_notes_pid))
                    and not Path(f"/proc/{old_notes_pid}").exists()))
                if len(original_accessibles) != 1 or xwindow not in xsearch("--pid", str(files.pid)):
                    raise RuntimeError("original Files window identity is ambiguous after restart")
                original_editor_route = original_accessibles[0]
                def original_route_present():
                    return original_editor_route in tuple(
                        files_app.get_child_at_index(i) for i in range(files_app.get_child_count()))
                until("original Files accessibility window retained", original_route_present, transient)
                raise_owned_window(xwindow, files.pid, pid_for_window)
                pointer = {"expected_window": xwindow, "expected_pid": files.pid, "click_sent": False}
                center = control_center(until("same registered Markdown row in the ORIGINAL Files window",
                    lambda: observed_registered_note(original_editor_route, receipt=pointer), transient), Atspi, receipt=pointer)
                pointer["center_window"] = list(center)
                def restart_click_driver(*argv):
                    result = xdotool(*argv)
                    if argv == ("getmouselocation", "--shell"):
                        pointer["pointer_after_move"] = pointer_sample(result)
                        targets = [line.partition("=")[2] for line in result.splitlines()
                                   if line.startswith("WINDOW=")]
                        pointer["target_matches"] = (len(targets) == 1 and targets[0].isdigit()
                                                     and int(targets[0]) == int(xwindow))
                    elif argv == ("click", "1"):
                        pointer["click_sent"] = True
                    return result

                def restart_reader_receipt(root):
                    return restart_snapshot(root, files.pid, note.name, str(note.parent), str(note),
                                            Atspi, stable_observations, action_index, transient,
                                            expected_body=saved.decode('utf-8'))
                try:
                    def verify_root_hit(window, point):
                        result = root_pointer_witness(window, point, pointer)
                        pointer["independent_target_matches"] = result
                        return result
                    click_owned_center(xwindow, center, files.pid, pid_for_window,
                                       driver=restart_click_driver, root_witness=verify_root_hit)
                    activate(until("same note edit action in original Files window", lambda: named(
                        traverse(original_editor_route), "在 Notes 中编辑", Atspi,
                        {roles.PUSH_BUTTON}, require_action=True), transient))
                except Exception:
                    # No fallback action or repeated click. Observe selection and reader
                    # state in the original root, then a fresh PID-owned app root.
                    pointer["geometry_at_failure"] = geometry_receipt(
                        xwindow, center, pointer.get("pointer_after_move", {}))
                    restart_handoff_failure = {"pointer": pointer, "initial_selection": initial_pointer,
                                               "original": restart_reader_receipt(original_editor_route)}
                    try:
                        fresh_app = app(files.pid)
                        restart_handoff_failure["fresh_app"] = restart_reader_receipt(fresh_app)
                        if fresh_app is not None and fresh_app.get_process_id() == files.pid:
                            count = fresh_app.get_child_count()
                            restart_handoff_failure["fresh_root_count"] = count
                            restart_handoff_failure["fresh_windows"] = [
                                {"original": child == original_editor_route, **restart_reader_receipt(child)}
                                for i in range(min(8, count))
                                if (child := fresh_app.get_child_at_index(i)) is not None
                            ]
                    except Exception as error:
                        restart_handoff_failure["fresh_error_type"] = type(error).__name__
                    raise
                restart_handoff_failure = {"pointer": pointer, "initial_selection": initial_pointer,
                                           "scoped_edit_accepted": True}
                wid, notes_pid = until("fresh scoped Notes process for the mixed saved draft", observed_editor)
                if notes_pid == old_notes_pid or note.read_bytes() != saved:
                    raise RuntimeError("restart did not preserve the saved mixed note")
                notes_app = until("reopened Notes accessibility root", lambda: app(notes_pid), transient)
                xdotool("windowfocus", "--sync", wid)
                until("reopened Notes editor focused", lambda: any(
                    n.get_name() == "备忘录正文" and n.get_state_set().contains(Atspi.StateType.FOCUSED)
                    for n in traverse(notes_app)), transient)

                def follow_picture():
                    prior = xsearch("--pid", str(files.pid))
                    accessible = tuple(files_app.get_child_at_index(i) for i in range(files_app.get_child_count()))
                    xdotool("windowfocus", "--sync", wid)
                    send_key(wid, "ctrl+End", "Left", "Left")
                    follow_citation(wid)
                    samples = deque(maxlen=8)

                    def picture_reader_window(sample=None):
                        current = xsearch("--pid", str(files.pid))
                        if sample is not None:
                            sample.update(prior_windows=len(prior), current_windows=len(current),
                                          missing_prior=len(prior - current), new_windows=len(current - prior))
                        return exact_picture_reader_window(prior, current, files.pid, pid_for_window)

                    def observed_picture():
                        sample = {"stage": "window"}
                        started = time.monotonic()
                        try:
                            window = picture_reader_window(sample)
                            if not window:
                                return None
                            sample["window"] = window
                            sample["owner_matches"] = pid_for_window(window) == files.pid
                            if not sample["owner_matches"]:
                                return None
                            sample["stage"] = "accessible"
                            candidates = [files_app.get_child_at_index(i) for i in range(files_app.get_child_count())]
                            fresh = [node for node in candidates if node and node not in accessible]
                            sample["accessible_children"] = len(candidates)
                            sample["new_accessibles"] = len(fresh)
                            if len(fresh) != 1:
                                return None
                            if (fresh[0].get_process_id() != files.pid
                                    or fresh[0].get_role() != Atspi.Role.FRAME):
                                sample["stage"] = "accessible_identity"
                                return None
                            sample["stage"] = "labels"
                            labels = {n.get_name() for n in traverse(fresh[0])
                                      if n.get_state_set().contains(Atspi.StateType.SHOWING)}
                            region_label = "图片区域（9, 17）至（26, 49），原图 32 × 64 像素"
                            sample["labels"] = {
                                "located": "已定位图片摘录原文。" in labels,
                                "source": str(picture_path) in labels,
                                "region": region_label in labels,
                            }
                            if not all(sample["labels"].values()):
                                return None
                            sample["stage"] = "image"
                            picture, count = exact_original_picture(traverse(fresh[0]), files.pid, Atspi)
                            sample["image_count"] = count
                            if picture is None or picture.get_component_iface() is None:
                                return None
                            bounds = picture.get_component_iface().get_extents(Atspi.CoordType.WINDOW)
                            crop = (bounds.x, bounds.y, bounds.x+bounds.width, bounds.y+bounds.height)
                            sample["bounds"] = list(crop)
                            sample["stage"] = "pixels"
                            frame = picture_fixture["frame"]
                            pixels = sample_picture(window, crop, frame=(frame["width"], frame["height"]),
                                                    sample=sample)
                            if pixels is None:
                                return None
                            sample["stage"] = "owner_after"
                            if picture_reader_window() != window or pid_for_window(window) != files.pid:
                                raise RuntimeError("Picture reader owner changed during sampling")
                            sample["stage"] = "saved_source"
                            if note.read_bytes() != saved or picture_path.read_bytes() != original_picture or (
                                source_version(picture_path) != picture_fixture["source_version"]
                            ):
                                raise RuntimeError("saved note or unchanged Picture source changed")
                            sample["stage"] = "matched"
                            return {"window": window, "region": region_label, "pixels": pixels}
                        except Exception as error:
                            sample["error_type"] = type(error).__name__
                            raise
                        finally:
                            sample["lookup_ms"] = round((time.monotonic() - started) * 1000, 3)
                            samples.append(sample)

                    try:
                        return until("exact Picture source, region label and oriented pixels in new Files window",
                                     observed_picture, (*transient, subprocess.CalledProcessError, subprocess.TimeoutExpired))
                    except Exception:
                        nonlocal picture_reopen_failure
                        picture_reopen_failure = {"samples": list(samples)}
                        # The exact reader gate failed. Record bounded topology
                        # and accessibility evidence without retrying input.
                        try:
                            picture_reopen_failure["x11"] = picture_window_snapshot(
                                prior, xsearch("--pid", str(files.pid)), files.pid, pid_for_window)
                        except Exception as error:
                            picture_reopen_failure["x11_error_type"] = type(error).__name__
                        picture_reopen_failure["accessibility"] = picture_accessible_snapshot(
                            files_app, accessible, files.pid, traverse, Atspi, picture_path)
                        raise

                mixed_stage = "picture_first_reopen"
                mixed_receipt = {
                    "capture": picture_launch, "capture_pixels": capture_pixels,
                    "uri": picture_uri, "anchor": picture_anchor, "restarted_notes_pid": notes_pid,
                    "restart_handoff": restart_handoff_failure,
                    "first_picture": follow_picture(),
                }

                first_picture_receipt = mixed_receipt["first_picture"]
                # Reopen the EARLIER Video citation after restart by moving
                # through the exact canonical suffix, independent of line wrap.
                def seek_video_caret():
                    xdotool("windowfocus", "--sync", wid)
                    send_key(wid, "ctrl+End", *(["Left"] * video_caret_left_count(saved, expected_reopen["excerpt_uri"])))

                mixed_stage = "video_after_restart"
                seek_video_caret()
                prior = xsearch("--pid", str(files.pid))
                prior_topology = picture_window_snapshot(
                    set(), prior, files.pid, pid_for_window, limit=8)
                follow_started = time.monotonic_ns()
                witness_evidence.begin("mixed_video_after_restart", expected_reopen["start_ns"])
                frame_witness = None
                follow_citation(wid)
                route_samples = deque(maxlen=8)
                def observed_mixed_video_route():
                    sample = {}
                    try:
                        current = xsearch("--pid", str(files.pid))
                        exact_new_window(prior, current, sample=sample)
                        if len(current - prior) != 1 or len(prior - current) > 1:
                            return None
                        topology = picture_window_snapshot(prior, current, files.pid, pid_for_window)
                        sample["topology"] = topology
                        return exact_mixed_video_window(
                            prior, current, prior_topology, topology, first_picture_receipt["window"])
                    finally:
                        route_samples.append(sample)
                try:
                    new_files = until("new Files window for earlier Video after restart", observed_mixed_video_route)
                except Exception:
                    mixed_video_route_failure = {"samples": list(route_samples), "prior_topology": prior_topology}
                    try:
                        current = xsearch("--pid", str(files.pid))
                        mixed_video_route_failure["x11"] = picture_window_snapshot(
                            prior, current, files.pid, pid_for_window)
                        mixed_video_route_failure["picture_reader_still_visible"] = (
                            first_picture_receipt["window"] in current)
                    except Exception as error:
                        mixed_video_route_failure["x11_error_type"] = type(error).__name__
                    try:
                        mixed_video_route_failure["video_windows"] = len(video_windows())
                        mixed_video_route_failure["video_bus_owner"] = bool(bus_call("NameHasOwner", mpris))
                    except Exception as error:
                        mixed_video_route_failure["video_error_type"] = type(error).__name__
                    raise
                reopened = until("exact earlier Video after mixed Notes restart", lambda: witness_evidence.poll(
                    lambda details: owned_video(expected_reopen, witness_started=follow_started, witness_details=details)),
                    (*transient, ValueError))
                video_window, owner, launch, state = reopened
                verify_fresh_player(launch.pid, owner, closed_players)
                if frame_witness is None:
                    raise RuntimeError("mixed Video did not show its own marked frame")
                mixed_receipt["video_after_restart"] = {
                    "routed_window": new_files, "window": video_window,
                    "prior_topology": prior_topology, "route_samples": list(route_samples),
                    "launch": asdict(launch), "state": state, "frame_witness": frame_witness,
                }
                mixed_video_success = mixed_receipt["video_after_restart"]
                close_video(reopened)
                witness_evidence.complete()
                seek_video_caret()
                print("Live mixed Picture capture, saved Notes restart and both exact source opens: PASS", flush=True)

            # Same path and exact bytes must never authorize a replacement inode.
            if args.mixed_picture:
                mixed_stage = "video_replacement_refusal"
            moved = home / "original-outside-notebook.mkv"
            source.rename(moved)
            shutil.copyfile(moved, source)
            if source.stat().st_ino == fixture["source_inode"] or source.read_bytes() != baseline_source:
                raise RuntimeError("same-name replacement control did not change only the inode/version")
            negative_windows = xsearch("--pid", str(files.pid))
            # Classify the bounded owned topology before the existing one
            # follow action. A disappearing XID could be a transient menu
            # or a real reader; the count alone does not prove which.
            negative_topology = picture_window_snapshot(set(), negative_windows, files.pid,
                                                        pid_for_window, limit=8)
            negative_accessibles = tuple(files_app.get_child_at_index(i) for i in range(files_app.get_child_count()))
            xdotool("windowfocus", "--sync", wid)
            follow_citation(wid)

            refusal_samples = deque(maxlen=8)

            def refused_replacement():
                sample = {}
                started = time.monotonic()
                try:
                    windows = video_windows()
                    sample["video_windows"] = len(windows)
                    owner = False
                    if not windows:
                        owner = bus_call("NameHasOwner", mpris)
                        sample["video_bus_owner"] = bool(owner)
                    if windows or owner:
                        raise RuntimeError("same-name byte-identical replacement launched a Video player")
                    if args.mixed_picture:
                        current = xsearch("--pid", str(files.pid))
                        exact_new_window(negative_windows, current, sample=sample)
                        if len(current - negative_windows) not in (1, 2) or len(negative_windows - current) > 1:
                            window = None
                        else:
                            topology = picture_window_snapshot(negative_windows, current, files.pid, pid_for_window)
                            sample["topology"] = topology
                            window = exact_mixed_video_window(
                                negative_windows, current, negative_topology, topology,
                                first_picture_receipt["window"], allow_new_menu=True)
                    else:
                        window = new_files_window(negative_windows, sample=sample)
                    if not window:
                        sample["result"] = "window_not_ready"
                        return None
                    candidates = [files_app.get_child_at_index(i) for i in range(files_app.get_child_count())]
                    new = [node for node in candidates if node and node not in negative_accessibles]
                    sample["accessible_children"] = len(candidates)
                    sample["new_accessibles"] = len(new)
                    if len(new) != 1:
                        sample["result"] = "accessible_not_ready"
                        return None
                    if args.mixed_picture and (new[0].get_process_id() != files.pid
                            or new[0].get_role() != Atspi.Role.FRAME):
                        sample["result"] = "accessible_identity"
                        return None
                    refusal = {"来源已被替换。", "媒体版本已变化。请重新读取后保存新摘录。"}
                    sample["visited_nodes"] = 0
                    def counted_nodes():
                        for node in traverse(new[0]):
                            sample["visited_nodes"] += 1
                            if not args.mixed_picture or (node.get_process_id() == files.pid
                                    and node.get_state_set().contains(Atspi.StateType.SHOWING)):
                                yield node

                    result = next((n.get_name() for n in counted_nodes() if n.get_name() in refusal), None)
                    if args.mixed_picture and result:
                        if video_windows() or bus_call("NameHasOwner", mpris):
                            raise RuntimeError("same-name byte-identical replacement launched a Video player")
                        if pid_for_window(window) != files.pid:
                            raise RuntimeError("replacement refusal reader owner changed")
                    sample["result"] = "refusal_found" if result in refusal else "refusal_not_found"
                    return result
                except Exception as error:
                    sample["error_type"] = type(error).__name__
                    raise
                finally:
                    sample["lookup_ms"] = round((time.monotonic() - started) * 1000, 3)
                    refusal_samples.append(sample)

            try:
                receipt["replacement_refusal"] = until(
                    "same-name replacement visibly refused", refused_replacement, transient
                )
            except Exception:
                replacement_route_failure = replacement_refusal_failure_receipt(
                    os.environ["JWM_EDITOR_CHECKOUT"], negative_windows, negative_topology,
                    refusal_samples, files.pid, lambda: xsearch("--pid", str(files.pid)),
                    pid_for_window, mixed_picture=args.mixed_picture)
                print("REPLACEMENT_REFUSAL_FAILURE " + json.dumps(replacement_route_failure, sort_keys=True), flush=True)
                raise
            if args.mixed_picture:
                mixed_stage = "picture_after_video_replacement"
                mixed_receipt["replacement_route"] = {"prior_topology": negative_topology,
                                                      "samples": list(refusal_samples)}
                mixed_receipt["picture_after_video_replacement"] = follow_picture()
                if picture_rows(database) != captured_picture_rows:
                    raise RuntimeError("Picture receipt unexpectedly changed after reopening")
                verify_picture_row(picture_rows(database), rows_before_picture, picture_uri, picture_fixture)
                receipt["mixed_picture"] = mixed_receipt
                print("Video replacement visibly refused; unchanged Picture citation still reopens: PASS", flush=True)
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
            **({"requested_gsk_renderer": args.witness_renderer} if args.frame_witness else {}),
            "entry": "public Files citation route; selected the scoped Markdown document", "files_window": xwindow, "notes_window": wid,
            "routed_window": new_window, "excerpt_uri": expected_reopen["excerpt_uri"],
            "save": asdict(save), "predates_autosave": None if args.capture_video else save.predates_autosave,
            "receipt": receipt, "capture": opened_capture,
            "citation_input": "live Video send, not seeded or typed citation" if args.capture_video else "typed fixture URI, not clipboard",
            "scope": ("live Video and Picture → same saved Notes → fresh Notes → exact Video and picture pixels; not physical input or audible evidence" if args.mixed_picture else
                      "live Video → Notes → Files → fresh Video; not audible/pixel evidence" if args.capture_video else
                      "seeded Notes → Files → Video; not Video capture or audible/pixel evidence" if args.video else "Notes → Files exact text"),
        }, ensure_ascii=False, indent=2) + "\n")
    except Exception:
        if witness_evidence is not None and witness_evidence.stage is not None:
            failure = {"schema": 1, "commit": os.environ["JWM_EDITOR_CHECKOUT"],
                       "kind": "marked-frame-witness", "requested_gsk_renderer": args.witness_renderer,
                       **witness_evidence.report()}
            if args.mixed_picture and mixed_stage is not None:
                failure["mixed_stage"] = mixed_stage
                if picture_command_failure is not None:
                    failure["picture_command"] = picture_command_failure
                    print("PICTURE_COMMAND_FAILURE " + json.dumps(picture_command_failure), flush=True)
                if restart_handoff_failure is not None:
                    failure["restart_handoff"] = restart_handoff_failure
                if picture_reopen_failure is not None:
                    failure["picture_reopen"] = picture_reopen_failure
                if first_picture_receipt is not None:
                    failure["first_picture"] = first_picture_receipt
                if mixed_video_route_failure is not None:
                    failure["mixed_video_route"] = mixed_video_route_failure
                if mixed_video_success is not None:
                    failure["mixed_video_success"] = mixed_video_success
                print("MIXED_PICTURE_FAILURE " + json.dumps({"stage": mixed_stage}), flush=True)
            if replacement_route_failure is not None:
                failure["replacement_route"] = replacement_route_failure
            args.evidence.with_suffix(".failure.json").write_text(json.dumps(failure, indent=2) + "\n")
            witness_evidence.write_failure_image(args.evidence.with_suffix(".failure.png"))
        elif replacement_route_failure is not None:
            # The seeded non-mixed lane has no marked-frame witness; retain
            # its timeout topology rather than only printing a log line.
            args.evidence.with_suffix(".failure.json").write_text(
                json.dumps(replacement_route_failure, indent=2) + "\n")
        raise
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
