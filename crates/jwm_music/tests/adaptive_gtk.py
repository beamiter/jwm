#!/usr/bin/python3
"""Run in a private dbus-run-session and X11 or Wayland display on Linux.

Real GTK actions, real ffprobe, no gate or synthetic probe results. The latency
endpoint is an actionable row observable over AT-SPI, not physical presentation.
"""
import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
import csv
import gzip
import hashlib
import json
import math
import os
from pathlib import Path
import select
import shutil
import sqlite3
import struct
import subprocess
import tempfile
import threading
import time

from metadata_scan_gate import PROBE_ARGUMENTS
from unchanged_scan_pressure import identity, invoke, seed


def environment(args, work):
    runtime = work / "runtime"
    runtime.mkdir(mode=0o700)
    env = dict(os.environ, HOME=str(work), XDG_RUNTIME_DIR=str(runtime),
               XDG_CONFIG_HOME=str(work / "config"), XDG_DATA_HOME=str(work / "data"),
               XDG_STATE_HOME=str(work / "state"), XDG_CACHE_HOME=str(work / "cache"),
               GDK_BACKEND=args.backend, GTK_A11Y="atspi", NO_AT_BRIDGE="0",
               GIO_USE_VFS="local", GTK_USE_PORTAL="0",
               JWM_MUSIC_SCAN_ENTRIES=str(1250000 if args.tracks > 100000 else 100000),
               JWM_MUSIC_MAX_PROBES=str(args.max_probes),
               GST_PLUGIN_FEATURE_RANK="pulsesink:0,alsasink:0,osssink:0,oss4sink:0,"
                                       "jackaudiosink:0,openalsink:0,decklinkaudiosink:0")
    for key in ("PULSE_SERVER", "PIPEWIRE_REMOTE", "WAYLAND_SOCKET"):
        env.pop(key, None)
    if args.backend == "wayland":
        env.pop("DISPLAY", None)
        env["XDG_RUNTIME_DIR"] = os.environ["XDG_RUNTIME_DIR"]
        socket = Path(env["WAYLAND_DISPLAY"])
        if not socket.is_absolute():
            socket = Path(os.environ["XDG_RUNTIME_DIR"]) / socket
        assert socket.is_absolute() and socket.is_socket(), socket
        env["WAYLAND_DISPLAY"] = str(socket)
    else:
        env.pop("WAYLAND_DISPLAY", None)
        assert env["DISPLAY"]
    return env


def silence(path, seconds):
    # Sparse PCM, so a long cold scan does not need a multi-GB audio payload.
    size = seconds * 16000
    with path.open("wb") as stream:
        stream.write(struct.pack("<4sI4s4sIHHIIHH4sI", b"RIFF", 36 + size, b"WAVE",
                                 b"fmt ", 16, 1, 1, 8000, 16000, 2, 16, b"data", size))
        stream.truncate(44 + size)


def fixture(binary, work, args):
    # Two fixed playback/search controls in a separate, unscanned root.
    _, original, target = seed(binary, work, 2)
    silence(target, args.timeout + 60)
    root = work / "catalog"  # sorts before "music", the dropdown's initial selection
    root.mkdir()
    invoke(binary, original, "add-root", root)
    tagged = work / "tagged.wav"
    subprocess.run(["ffmpeg", "-v", "error", "-f", "lavfi", "-i", "anullsrc=r=8000:cl=mono",
                    "-t", "0.01", "-metadata", "title=Currentfixture", str(tagged)],
                   check=True, timeout=15)
    current = tagged.read_bytes()
    previous = (work / "filler.wav").read_bytes()
    with sqlite3.connect(original) as db:
        db.execute("UPDATE tracks SET identity=?, duration=? WHERE path=?",
                   (identity(target), args.timeout + 60, str(target)))
        root_id = db.execute("SELECT id FROM roots WHERE path=?", (str(root),)).fetchone()[0]

        def sources():
            for i in range(args.tracks):
                path = root / f"source-{i:06}.wav"
                path.write_bytes(current if args.cold else previous)
                if not args.cold:
                    yield root_id, str(path), identity(path), "Oldfixture", "", "", .001

        db.executemany("INSERT INTO tracks(root_id,path,identity,title,artist,album,duration) "
                       "VALUES(?,?,?,?,?,?,?)", sources())
    if not args.cold:
        for i in range(args.changed):
            (root / f"source-{i:06}.wav").write_bytes(current)

    directory = work / "state/jwm/music"
    directory.mkdir(mode=0o700, parents=True)
    database = directory / "library.sqlite3"
    with sqlite3.connect(original) as source, sqlite3.connect(database) as destination:
        source.backup(destination)
    return database, root, root_id, target


def verify_catalog(db, root, root_id, args):
    # Stable identities for replacements; for a fresh root compare assigned
    # IDs to the directory's traversal order, never to completion order.
    rows = db.execute("SELECT id,path,identity,title,artist,album,duration FROM tracks "
                      "WHERE root_id=? ORDER BY id", (root_id,))
    with os.scandir(root) as entries:
        paths = ((Path(entry.path) for entry in entries) if args.cold else
                 (root / f"source-{i:06}.wav" for i in range(args.tracks)))
        count = 0
        for index, (path, row) in enumerate(zip(paths, rows, strict=True)):
            changed = args.cold or index < args.changed
            assert row == (index + 3, str(path), identity(path),
                           "Currentfixture" if changed else "Oldfixture", "", "",
                           .01 if changed else .001), row
            count += 1
        assert count == args.tracks
    for title, total in [("Currentfixture", args.changed), ("Oldfixture", count - args.changed)]:
        assert db.execute("SELECT count(*),count(t.id) FROM search LEFT JOIN tracks t "
                          "ON t.id=search.rowid AND t.root_id=? AND t.title=? WHERE search MATCH ?",
                          (root_id, title, "title:" + title)).fetchone() == (total, total)


def process_children(pid):
    # Some kernels omit task/*/children. Build one same-user PPID index
    # per sample there, not one /proc walk per newly discovered child.
    if Path(f"/proc/{pid}/task/{pid}/children").exists():
        return None
    children = {}
    for proc in Path("/proc").iterdir():
        if not proc.name.isdecimal():
            continue
        try:
            if proc.stat().st_uid == os.getuid():
                fields = (proc / "stat").read_bytes().rsplit(b")", 1)[1].split()
                children.setdefault(int(fields[1]), []).append(int(proc.name))
        except (FileNotFoundError, ProcessLookupError):
            pass
    return children


def exited(pid):
    # During exit procfs can deny fd/0 or exe access before the process
    # disappears. Never count an unreadable child as a verified probe.
    try:
        fd = os.pidfd_open(pid)
    except ProcessLookupError:
        return True
    try:
        events = select.poll()
        events.register(fd, select.POLLIN)
        return any(mask & (select.POLLIN | select.POLLHUP) for _, mask in events.poll(10))
    finally:
        os.close(fd)


def sample(pid, root, probe, counters=None):
    """One best-effort process tree sample. Count shared RSS in each process."""
    children = process_children(pid)
    pending, rss, pinned = [pid], {}, {}
    while pending:
        child = pending.pop()
        if child in rss:
            continue
        proc = Path("/proc") / str(child)
        try:
            rss[child] = int((proc / "statm").read_text().split()[1]) * os.sysconf("SC_PAGE_SIZE")
            if children is None:
                for task in (proc / "task").iterdir():
                    try:
                        pending.extend(map(int, (task / "children").read_text().split()))
                    except (FileNotFoundError, ProcessLookupError):
                        pass
            else:
                pending.extend(children.get(child, ()))
            if child != pid and (proc / "exe").samefile(probe):
                argv = (proc / "cmdline").read_bytes().split(b"\0")[1:-1]
                if argv == [arg.encode() for arg in PROBE_ARGUMENTS]:
                    source = proc / "fd/0"
                    path = source.readlink()
                    assert path.parent == root and source.samefile(path), path
                    pinned[child] = path.name
        except (FileNotFoundError, ProcessLookupError):
            if child == pid:
                raise
        except PermissionError:
            if child == pid or not exited(child):
                raise
            if counters is not None:
                counters["denied_during_exit"] += 1
    # A process can exit between reading the first and last child.
    active = {}
    for child, name in pinned.items():
        try:
            assert Path(f"/proc/{child}/fd/0").samefile(root / name), name
            active[child] = name
        except (FileNotFoundError, ProcessLookupError):
            continue
        except PermissionError:
            if not exited(child):
                raise
            if counters is not None:
                counters["denied_during_exit"] += 1
    return rss, active


def record_tree(pid, root, output, ready, stop, playing, ceiling):
    probe = Path(shutil.which("ffprobe")).resolve(strict=True)
    peaks = Counter()
    # Once more than the ceiling of distinct sources have been observed
    # after the live Pause label, all pre-playback parallel slots must
    # have drained. No further parallel starts are allowed in this phase.
    observed = set()
    with gzip.open(output / "tree.csv.gz", "xt", compresslevel=1) as raw:
        writer = csv.writer(raw)
        writer.writerow(["monotonic_ns", "read_ns", "playing", "app_rss", "tree_rss",
                         "probe_rss", "process_count", "active_pid_to_source"])
        while not stop.is_set():
            start = time.monotonic_ns()
            phase = int(playing.is_set())
            rss, active = sample(pid, root, probe, peaks)
            end = time.monotonic_ns()
            total, probes = sum(rss.values()), sum(rss[p] for p in active)
            writer.writerow([start, end-start, phase, rss[pid], total, probes, len(rss),
                             json.dumps(active, separators=(",", ":"))])
            peaks["samples"] += 1
            peaks["peak_tree_bytes"] = max(peaks["peak_tree_bytes"], total)
            peaks["peak_probe_bytes"] = max(peaks["peak_probe_bytes"], probes)
            peaks["peak_pinned"] = max(peaks["peak_pinned"], len(active))
            if active:
                peaks["last_probe_ns"] = start
                ready.set()
                if phase:
                    if len(observed) <= ceiling:
                        observed.update(active.values())
                    if len(observed) > ceiling:
                        peaks["peak_after_drain"] = max(peaks["peak_after_drain"], len(active))
                    peaks["last_playing_probe_ns"] = start
                    peaks["peak_playing_pinned"] = max(peaks["peak_playing_pinned"], len(active))
            stop.wait(.02)
    return peaks


def percentile(histogram, p):
    # Nearest rank, microsecond bins. Raw clocks remain unrounded.
    n = math.ceil(sum(histogram.values()) * p)
    for value, count in sorted(histogram.items()):
        n -= count
        if n <= 0:
            return value / 1000
    raise AssertionError("no observations")


def exercise(process, db, root, target, args):
    import pyatspi
    from gi.repository import Gio, GLib

    bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
    service = "org.mpris.MediaPlayer2.jwm_music"
    player = "org.mpris.MediaPlayer2.Player"

    def call(interface, method, params=None):
        return bus.call_sync(service, "/org/mpris/MediaPlayer2", interface, method, params,
                             None, Gio.DBusCallFlags.NONE, 3000, None)

    def prop(name):
        return call("org.freedesktop.DBus.Properties", "Get",
                    GLib.Variant("(ss)", (player, name))).get_child_value(0).get_variant().unpack()

    def wait(predicate, seconds=12):
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            assert process.poll() is None, "Music exited"
            try:
                result = predicate()
                if result:
                    return result
            except (GLib.Error, IndexError, AttributeError):
                pass
            time.sleep(.01)
        raise TimeoutError(f"GTK receipt missing at line {predicate.__code__.co_firstlineno}")

    def find(role, name):
        desktop = pyatspi.Registry.getDesktop(0)
        pending = [app for app in desktop if app.get_process_id() == process.pid]
        while pending:
            node = pending.pop()
            kind = node.getRoleName()
            if kind == role and node.name == name and node.getState().contains(pyatspi.STATE_SHOWING):
                return node
            if kind != "list":
                pending.extend(node[i] for i in range(min(node.childCount, 100)))
        return None

    def activate(button):
        assert button.getState().contains(pyatspi.STATE_SENSITIVE)
        assert button.queryAction().doAction(0)

    search = wait(lambda: find("entry", "Search music")).queryEditableText()
    listing = wait(lambda: find("list", "Library"))
    scan = wait(lambda: find("push button", "Scan folder"))
    play = wait(lambda: find("push button", "Play queue"))

    def selected(title):
        state = listing.getState()
        return (state.contains(pyatspi.STATE_SENSITIVE) and not state.contains(pyatspi.STATE_BUSY)
                and listing.childCount == 1 and listing[0].childCount == 1
                and listing[0].getState().contains(pyatspi.STATE_SELECTED)
                and listing[0][0].name.startswith(title + "\n")
                and listing[0][0].getState().contains(pyatspi.STATE_SHOWING))

    def query(title):
        start = time.monotonic_ns()
        assert search.setTextContents(title)
        wait(lambda: selected(title))
        return start, time.monotonic_ns()

    # Restrict MPRIS commands to our own app, even on a misconfigured bus.
    owner = wait(lambda: bus.call_sync(
        "org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus",
        "GetConnectionUnixProcessID", GLib.Variant("(s)", (service,)), None,
        Gio.DBusCallFlags.NONE, 3000, None).unpack()[0])
    assert owner == process.pid
    query("Pressure Target")
    activate(wait(lambda: find("push button", "Add selected to queue")))
    status = wait(lambda: find("label", "Track added to queue"))

    def message():
        status.clear_cache()
        return status.name

    def queue():
        return db.execute("SELECT q.id,t.path,q.identity=t.identity FROM queue_items q "
                          "JOIN tracks t ON t.id=q.track_id ORDER BY q.id").fetchall()

    before = queue()
    assert len(before) == 1 and before[0][1:] == (str(target), 1)
    queue_id = before[0][0]
    expected = f"Indexed {args.changed}, unchanged {args.tracks-args.changed}, removed 0, rejected 0"
    ready, stop, playing = threading.Event(), threading.Event(), threading.Event()
    histogram = Counter()
    first_end = first_media = last_media = advanced_at = None
    with ThreadPoolExecutor(max_workers=1) as pool, (args.output / "gui.csv").open("x") as raw:
        writer = csv.writer(raw)
        writer.writerow(["start_ns", "selected_ns", "title", "observed_ns", "position_us"])
        monitor = pool.submit(record_tree, process.pid, root, args.output, ready, stop, playing, args.max_probes)
        try:
            started = time.monotonic_ns()
            deadline = time.monotonic() + args.timeout
            activate(scan)
            wait(lambda: message() == "Scanning music in the background…")
            while not ready.wait(.02):
                if monitor.done():
                    monitor.result()
                assert process.poll() is None and time.monotonic() < deadline, status.name
                assert message() == "Scanning music in the background…", status.name
            if not args.idle:
                play_start = time.monotonic_ns()
                activate(play)
                wait(lambda: prop("PlaybackStatus") == "Playing"
                     and prop("Metadata").get("xesam:url") == target.as_uri()
                     and prop("Position") > 50000)
                play_latency = (time.monotonic_ns() - play_start) / 1e6
                epoch, cursor = db.execute("SELECT epoch,cursor FROM queue_session,queue_state").fetchone()
                assert cursor == queue_id
                wait(lambda: find("push button", "Pause"))
                playing.set()
            title = "Fixture 0"
            while (current := message()) != expected:
                assert current in ("Scanning music in the background…", str(target)), current
                assert process.poll() is None and time.monotonic() < deadline, current
                if monitor.done():
                    monitor.result()
                start, end = query(title)
                position = None
                if not args.idle:
                    assert prop("PlaybackStatus") == "Playing"
                    assert prop("Metadata").get("xesam:url") == target.as_uri()
                    position = prop("Position")
                    assert last_media is None or position >= last_media, (last_media, position)
                    if first_media is None:
                        first_media = position
                    last_media = position
                observed = time.monotonic_ns()
                if not args.idle and advanced_at is None and position - first_media > 50000:
                    advanced_at = observed
                writer.writerow([start, end, title, observed, position])
                if first_end is None:
                    first_end = observed
                histogram[(end-start)//1000] += 1
                title = "Pressure Target" if title == "Fixture 0" else "Fixture 0"
                time.sleep(.1)
            finished = time.monotonic_ns()
        finally:
            stop.set()
            summary = dict(monitor.result())
    assert 1 <= summary["peak_pinned"] <= args.max_probes, summary
    assert first_end and summary["last_probe_ns"] > first_end, "no query overlapped extraction"
    if not args.idle:
        assert advanced_at and summary.get("last_playing_probe_ns", 0) > advanced_at, (
            "no playback progress bracketed by real metadata probes")
        if args.assert_serial_playback:
            assert summary.get("peak_after_drain") == 1, summary
        summary["play_action_to_50ms_ms"] = play_latency
        call(player, "Pause")
        wait(lambda: prop("PlaybackStatus") == "Paused")

        def saved():
            row = db.execute("SELECT queue_id,session_epoch,position_us,state,cursor,epoch "
                             "FROM queue_playback,queue_state,queue_session").fetchone()
            return (row and row[:2] == (queue_id, epoch) and row[2] >= last_media
                    and row[3:] == ("Paused", queue_id, epoch))
        wait(saved)
        summary["media_advance_us"] = last_media - first_media
    assert queue() == before
    call("org.mpris.MediaPlayer2", "Quit")
    assert process.wait(timeout=10) == 0
    summary.update(scan_action_to_status_ms=(finished-started)/1e6,
                   edits=histogram.total(), edit_p50_ms=percentile(histogram, .5),
                   edit_p95_ms=percentile(histogram, .95))
    return summary


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True, help="new directory for this run")
    parser.add_argument("--backend", choices=["x11", "wayland"], required=True)
    parser.add_argument("--max-probes", type=int, choices=range(1, 5), default=2)
    parser.add_argument("--tracks", type=int, choices=[10000, 100000, 1000000], default=100000)
    workload = parser.add_mutually_exclusive_group()
    workload.add_argument("--changed", type=int, default=64)
    workload.add_argument("--cold", action="store_true", help="all inputs new in the scanned root")
    parser.add_argument("--assert-serial-playback", action="store_true",
                        help="require new probes to be serial after playback (candidate only)")
    parser.add_argument("--idle", action="store_true", help="keep the player idle during scanning")
    parser.add_argument("--timeout", type=int, default=180, help="scan deadline in seconds")
    args = parser.parse_args()
    if args.idle and args.assert_serial_playback:
        parser.error("serial playback assertion requires active playback")
    if args.cold:
        args.changed = args.tracks
    if not __debug__ or not 1 <= args.changed <= args.tracks or not 1 <= args.timeout <= 250000:
        parser.error("requires assertions, 1..tracks changes and a timeout of 1..250000 seconds")
    if "DBUS_SESSION_BUS_ADDRESS" not in os.environ:
        parser.error("run under dbus-run-session")
    args.output.mkdir(parents=True)
    binary = args.bin_dir.resolve(strict=True) / "jwm-music"
    with tempfile.TemporaryDirectory(prefix="jwm-adaptive-") as temp:
        work = Path(temp).resolve()
        env = environment(args, work)
        with binary.open("rb") as stream:
            digest = hashlib.file_digest(stream, "sha256").hexdigest()
        metadata = {**vars(args), "binary_sha256": digest,
                    "cpus": sorted(os.sched_getaffinity(0)),
                    "ffprobe": subprocess.check_output(["ffprobe", "-version"], text=True).splitlines()[0]}
        (args.output / "config.json").write_text(json.dumps(metadata, default=str, indent=2))
        database, root, root_id, target = fixture(binary.with_name("jwm-music-library"), work, args)
        with (args.output / "music.log").open("x") as log, sqlite3.connect(database) as db:
            process = subprocess.Popen([binary], env=env, stdout=log, stderr=log)
            try:
                summary = exercise(process, db, root, target, args)
            finally:
                if process.poll() is None:
                    process.terminate()
                    process.wait(timeout=8)
            verify_catalog(db, root, root_id, args)
        (args.output / "summary.json").write_text(json.dumps(summary, indent=2))
        print(json.dumps(summary), flush=True)


if __name__ == "__main__":
    main()
