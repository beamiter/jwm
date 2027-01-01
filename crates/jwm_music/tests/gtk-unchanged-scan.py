#!/usr/bin/python3
"""Isolated X11/AT-SPI queue input during unchanged or actual metadata scan."""
import argparse
import json
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess
import tempfile
import time

import pyatspi
from gi.repository import Gio, GLib

from gtk_controls import activate_button
from unchanged_scan_pressure import catalog_digest, identity, seed
from metadata_scan_gate import (PROBE_ARGUMENTS, install_metadata_gate,
                                install_parallel_metadata_gate, read_metadata_gate)
from sparse_removal_receipt import retained_digest, verify_removal, removal_trace_lines, verify_removal_trace


def run(binaries, count, metadata_scan=False, cancel_scan=False, sparse_removal=False,
        pair_fixture=None, pair_variant=None, pair_receipt=None, permuted_prior=False, removal_count=16,
        dual_metadata_scan=False, prior_reuse=False):
    assert not prior_reuse or not (metadata_scan or cancel_scan or sparse_removal or permuted_prior or pair_fixture is not None)
    assert not dual_metadata_scan or (metadata_scan and cancel_scan)
    if dual_metadata_scan:
        assert len(os.sched_getaffinity(0)) >= 4, "parallel metadata gate needs four available CPUs"
    assert removal_count in (16, 256, 257) and (sparse_removal or removal_count == 16)
    if pair_fixture is not None:
        assert not (metadata_scan or cancel_scan or sparse_removal or permuted_prior)
        assert pair_variant in ("baseline", "candidate") and pair_receipt is not None
    if permuted_prior:
        assert sparse_removal and count == 100000 and removal_count == 16
    if pair_fixture is not None or permuted_prior:
        from music_prior_pair import admission, parse_trace, permute_catalog, validate_trace, BASELINE, CANDIDATE
    assert not cancel_scan or metadata_scan
    assert not sparse_removal or (not metadata_scan and not cancel_scan and count >= 4096)
    with tempfile.TemporaryDirectory(prefix="jwm-music-unchanged-gtk-") as temp:
        work = Path(temp)
        runtime = work / "runtime"
        runtime.mkdir(mode=0o700)
        # Use the same isolated database path as the actual GTK product.
        state = work / "state"
        directory = state / "jwm/music"
        directory.mkdir(mode=0o700, parents=True)
        metadata = directory.lstat()
        assert directory.is_dir() and not directory.is_symlink()
        assert metadata.st_uid == os.geteuid() and metadata.st_mode & 0o777 == 0o700
        # The product caps a complete scan at 100,000 entries. In the
        # metadata case one entry is new: do not exceed that unchanged gate.
        existing_count = count - (2 if dual_metadata_scan else 1) if metadata_scan else count
        if pair_fixture is None:
            root, fixture_db, target = seed(binaries / "jwm-music-library", work, existing_count)
            if permuted_prior:
                permute_catalog(fixture_db, count)
        else:
            root, fixture_db, target = (Path(pair_fixture[key]) for key in ("root", "database", "target"))
            assert root.is_dir() and not root.is_symlink() and target.parent == root
        database = directory / "library.sqlite3"
        with sqlite3.connect(fixture_db) as source, sqlite3.connect(database) as destination:
            source.backup(destination)
        before = catalog_digest(database)
        if pair_fixture is not None:
            assert before == pair_fixture["catalog_sha256"]
            assert admission(database, root) == pair_fixture["sample"]
        if permuted_prior:
            assert admission(database, root)["bulk"]
        removed = []
        if sparse_removal:
            removed = [root / f"track-{i:06}.wav" for i in range(removal_count)]
            after_removal = retained_digest(database, removed)
            for path in removed:
                assert path.is_file() and path != target
                path.unlink()
            # Physical deletions are confined to owned fixture files; the
            # committed catalog is deliberately still the old snapshot.
            assert catalog_digest(database) == before
        new_track = root / "new-metadata-pressure.wav"
        if metadata_scan:
            # This file is absent from the committed catalog and has a real
            # ffprobe-visible title/duration. Never seed the new row.
            subprocess.run(["ffmpeg", "-v", "error", "-y", "-f", "lavfi",
                            "-i", "anullsrc=r=8000:cl=mono", "-t", "1",
                            "-metadata", "title=New Metadata Pressure", str(new_track)],
                           check=True, timeout=10)
            expected_new_identity = identity(new_track)
            new_tracks = [(new_track, expected_new_identity, "New Metadata Pressure")]
            if dual_metadata_scan:
                second = root / "second-metadata-pressure.wav"
                subprocess.run(["ffmpeg", "-v", "error", "-y", "-f", "lavfi",
                                "-i", "anullsrc=r=8000:cl=mono", "-t", "1",
                                "-metadata", "title=Second Metadata Pressure", str(second)],
                               check=True, timeout=10)
                new_tracks.append((second, identity(second), "Second Metadata Pressure"))
        ready, release = work / "probe-entered", work / "probe-release"
        real_probe = shutil.which("ffprobe")
        assert real_probe
        shims = work / "shims"
        shims.mkdir()
        shim = shims / "ffprobe"
        if dual_metadata_scan:
            install_parallel_metadata_gate(shim)
        elif metadata_scan:
            install_metadata_gate(shim, count_preflights=cancel_scan)
        else:
            shim.write_text(r"""#!/usr/bin/python3
import os
from pathlib import Path
import sys
import time
if sys.argv[1:] != ["-version"]:
    raise SystemExit("unchanged scan must not re-extract metadata")
entered = Path(os.environ["JWM_TEST_PROBE_READY"])
release = Path(os.environ["JWM_TEST_PROBE_RELEASE"])
marker = entered.with_suffix(".tmp")
marker.write_text(str(os.getpid()))
marker.replace(entered)
deadline = time.monotonic() + 30
while not release.exists():
    if time.monotonic() >= deadline:
        raise SystemExit("unchanged scan preflight was not released")
    time.sleep(.01)
real = os.environ["JWM_TEST_REAL_PROBE"]
os.execv(real, [real, *sys.argv[1:]])
""")
        shim.chmod(0o700)
        environment = {
            **os.environ, "XDG_STATE_HOME": str(state), "XDG_RUNTIME_DIR": str(runtime),
            "XDG_CONFIG_HOME": str(work / "config"), "XDG_CACHE_HOME": str(work / "cache"),
            "GIO_USE_VFS": "local", "GTK_USE_PORTAL": "0", "GTK_A11Y": "atspi",
            "NO_AT_BRIDGE": "0", "GDK_BACKEND": "x11",
            "GST_PLUGIN_FEATURE_RANK": "pulsesink:0,alsasink:0,osssink:0,jackaudiosink:0,openalsink:0,decklinkaudiosink:0",
            "PATH": f"{shims}:{os.environ['PATH']}",
            "JWM_TEST_PROBE_READY": str(ready), "JWM_TEST_PROBE_RELEASE": str(release),
            "JWM_TEST_REAL_PROBE": real_probe,
            "JWM_TEST_METADATA_TARGET": str(new_track),
            "JWM_TEST_PREFLIGHT_LOG": str(work / "preflights"),
        }
        if dual_metadata_scan:
            environment["JWM_TEST_METADATA_SECOND_TARGET"] = str(second)
        if prior_reuse:
            environment["JWM_MUSIC_TRACE_PRIOR_REUSE"] = "1"
        if sparse_removal:
            environment["JWM_MUSIC_TRACE_SPARSE_REMOVAL"] = "1"
            environment["JWM_MUSIC_TRACE_BROAD_REMOVAL"] = "1"
        for name in ("PULSE_SERVER", "PIPEWIRE_REMOTE", "WAYLAND_DISPLAY", "WAYLAND_SOCKET"):
            environment.pop(name, None)
        with (work / "music.log").open("w+") as log:
            process = subprocess.Popen([str(binaries / "jwm-music")], env=environment,
                                       stdout=log, stderr=log)
            bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
            player = "org.mpris.MediaPlayer2.Player"
            service = "org.mpris.MediaPlayer2.jwm_music"
            obj = "/org/mpris/MediaPlayer2"

            def call(interface, method, parameters=None):
                return bus.call_sync(service, obj, interface, method, parameters, None,
                                     Gio.DBusCallFlags.NONE, 3000, None)

            def prop(name):
                return call("org.freedesktop.DBus.Properties", "Get",
                            GLib.Variant("(ss)", (player, name))).get_child_value(0).get_variant().unpack()

            def nodes():
                desktop = pyatspi.Registry.getDesktop(0)
                pending, found = [], []
                for i in range(desktop.childCount):
                    try:
                        app = desktop[i]
                        if app.get_process_id() == process.pid:
                            pending.append(app)
                    except (GLib.Error, IndexError):
                        pass
                while pending and len(found) < 1000:
                    node = pending.pop()
                    try:
                        node.getRoleName()
                        found.append(node)
                        pending.extend(node[i] for i in range(min(node.childCount, 100)))
                    except (GLib.Error, IndexError):
                        pass
                return found

            def wait(predicate, seconds=12):
                deadline = time.monotonic() + seconds
                while time.monotonic() < deadline:
                    assert process.poll() is None, "Music exited"
                    try:
                        result = predicate()
                        if result:
                            return result
                    except (GLib.Error, AttributeError, LookupError, sqlite3.OperationalError):
                        pass
                    time.sleep(.025)
                log.flush()
                log.seek(0)
                raise AssertionError("GTK state not observed\n" + log.read()
                                     + "\n" + str([(node.getRoleName(), node.name) for node in nodes()]))

            def button(name):
                activate_button(name, nodes, wait, process.pid)

            def owned_window():
                windows = subprocess.check_output(
                    ["xdotool", "search", "--onlyvisible", "--all", "--pid",
                     str(process.pid), "--name", "^JWM Music$"], text=True, timeout=5
                ).splitlines()
                assert len(windows) == 1, windows
                return windows[0]

            def pointer_button(name):
                # Deliberately use XTEST pointer input for this focused
                # regression, not AT-SPI action activation or a direct job.
                node = wait(lambda: next((n for n in nodes()
                    if n.name == name and n.getRoleName() == "push button"
                    and n.getState().contains(pyatspi.STATE_SHOWING)
                    and n.getState().contains(pyatspi.STATE_SENSITIVE)), None))
                bounds = node.queryComponent().getExtents(pyatspi.WINDOW_COORDS)
                assert bounds.x >= 0 and bounds.y >= 0 and bounds.width > 0 and bounds.height > 0
                window = owned_window()
                subprocess.run(["xdotool", "windowfocus", "--sync", window,
                                "mousemove", "--window", window,
                                str(bounds.x + bounds.width // 2),
                                str(bounds.y + bounds.height // 2), "click", "1"],
                               check=True, timeout=5)

            def queue_input():
                subprocess.run(["xdotool", "windowfocus", "--sync", owned_window(),
                                "key", "--clearmodifiers", "ctrl+Return"],
                               check=True, timeout=5)

            def named_status(name):
                return any(n.name == name and n.getState().contains(pyatspi.STATE_SHOWING)
                           for n in nodes())

            def preflights():
                log_path = work / "preflights"
                if not log_path.exists():
                    return []
                records = [tuple(map(int, line.split())) for line in log_path.read_text().splitlines()]
                assert all(pid > 0 and stamp > 0 for pid, stamp in records)
                assert all(a[1] < b[1] for a, b in zip(records, records[1:]))
                return records

            def library_target():
                for node in nodes():
                    if (node.getRoleName() == "list" and node.name == "Library"
                            and node.getState().contains(pyatspi.STATE_SENSITIVE)
                            and node.childCount == 1 and node[0].childCount == 1
                            and node[0].getState().contains(pyatspi.STATE_SELECTED)):
                        label = node[0][0]
                        if (label.name.startswith("Pressure Target\n")
                                and label.getState().contains(pyatspi.STATE_SHOWING)):
                            return True
                return False

            def state():
                with sqlite3.connect(database, timeout=.05) as connection:
                    connection.execute("BEGIN")
                    rows = connection.execute(
                        "SELECT q.id,t.path,q.identity=t.identity FROM queue_items q "
                        "JOIN tracks t ON t.id=q.track_id ORDER BY q.id"
                    ).fetchall()
                    cursor = connection.execute("SELECT cursor FROM queue_state").fetchone()[0]
                    checkpoint = connection.execute(
                        "SELECT queue_id,session_epoch,position_us,state FROM queue_playback"
                    ).fetchone()
                    return rows, cursor, checkpoint

            try:
                search = wait(lambda: next((n for n in nodes() if n.name == "Search music"
                                           and n.getRoleName() == "entry"), None))
                search.queryEditableText().setTextContents("Pressure Target")
                wait(library_target)
                if cancel_scan:
                    queue_input()
                    first_id = wait(lambda: state()[0][0][0]
                                    if len(state()[0]) == 1 else False)
                    button("Play queue")
                    wait(lambda: prop("PlaybackStatus") == "Playing"
                         and prop("Metadata").get("xesam:url") == target.as_uri()
                         and prop("Position") > 50_000)
                    call(player, "Pause")
                    wait(lambda: prop("PlaybackStatus") == "Paused")
                    def original_pause():
                        rows, cursor, checkpoint = state()
                        if (rows == [(first_id, str(target), 1)] and cursor == first_id
                                and checkpoint and checkpoint[0] == first_id
                                and checkpoint[2] > 0 and checkpoint[3] == "Paused"):
                            return checkpoint
                        return False
                    original_checkpoint = wait(original_pause)
                    assert not preflights()
                button("Scan folder")
                markers = ([Path(str(ready) + "-0"), Path(str(ready) + "-1")]
                           if dual_metadata_scan else [ready])

                def read_probes():
                    wait(lambda: all(marker.is_file() for marker in markers))
                    if metadata_scan:
                        probes = [read_metadata_gate(marker) for marker in markers]
                        assert len({pid for pid, _ in probes}) == len(markers)
                        return probes
                    return [(int(ready.read_text()), None)]

                probes = read_probes()
                # Keep the preflight and real metadata observations separate.
                def assert_parked():
                    assert not release.exists()
                    for index, (probe_pid, started) in enumerate(probes):
                        proc = Path(f"/proc/{probe_pid}")
                        assert proc.joinpath("stat").read_text().rsplit(")", 1)[1].split()[0] not in ("Z", "X", "x")
                        command = proc.joinpath("cmdline").read_bytes().split(b"\0")
                        assert str(shim).encode() in command
                        if metadata_scan:
                            elapsed = time.monotonic_ns() - started
                            assert 0 <= elapsed < 2_500_000_000, f"metadata hold expired: {elapsed/1e6:.1f} ms"
                            assert command[-len(PROBE_ARGUMENTS)-1:-1] == [s.encode() for s in PROBE_ARGUMENTS]
                            source = new_tracks[index][0]
                            assert os.path.samestat(source.stat(), proc.joinpath("fd/0").stat())
                            with sqlite3.connect(database, timeout=.05) as observe:
                                assert observe.execute("SELECT count(*) FROM tracks WHERE path=?",
                                                       (str(source),)).fetchone() == (0,)

                assert_parked()
                if cancel_scan:
                    assert len(preflights()) == 1
                    old_probes = probes
                    old_started = min(stamp for _, stamp in old_probes)
                    if dual_metadata_scan:
                        print("PASS two distinct pinned child identities simultaneously parked", flush=True)
                    queue_input()
                    def extra_queue():
                        rows, cursor, checkpoint = state()
                        if (len(rows) == 2 and rows[0] == (first_id, str(target), 1)
                                and rows[1][0] > first_id and rows[1][1:] == (str(target), 1)):
                            return rows
                        return False
                    expected_rows = wait(extra_queue)
                    wait(lambda: named_status("Track added to queue"))
                    assert_parked()
                    # The status must change from the queue acknowledgment to
                    # the successful scan admission, while the original
                    # metadata child is still pinned. This witnesses a second
                    # accepted job instead of guessing from duplicate clicks.
                    pointer_button("Scan folder")
                    wait(lambda: named_status("Scanning music in the background…"))
                    assert_parked()
                    print("PASS accepted queued scan while original metadata child parked", flush=True)

                    def unchanged_pause():
                        rows, cursor, checkpoint = state()
                        assert rows == expected_rows and cursor == first_id
                        assert checkpoint and checkpoint[:2] == original_checkpoint[:2]
                        assert checkpoint[3] == "Paused"
                        assert abs(checkpoint[2] - original_checkpoint[2]) < 100_000
                        assert prop("PlaybackStatus") == "Paused"
                        assert prop("Metadata").get("xesam:url") == target.as_uri()

                    cancel_at = time.monotonic_ns()
                    pointer_button("Cancel scan")
                    # Both the explicit cancellation event and reaping must
                    # arrive before the unchanged gate's real deadline.
                    remaining = (old_started + 2_500_000_000 - time.monotonic_ns()) / 1e9
                    assert remaining > 0, "cancel input missed the metadata gate"
                    wait(lambda: named_status("Music scan cancelled")
                         and all(not Path(f"/proc/{pid}").exists() for pid, _ in old_probes), seconds=remaining)
                    assert time.monotonic_ns() - old_started < 2_500_000_000
                    assert not release.exists()
                    assert len(preflights()) == 1
                    if dual_metadata_scan:
                        print(f"PASS native Cancel input reaped both pinned metadata children {(time.monotonic_ns()-cancel_at)/1e6:.1f}ms", flush=True)
                    else:
                        print(f"PASS native Cancel input reaped pinned metadata child {(time.monotonic_ns()-cancel_at)/1e6:.1f}ms", flush=True)
                    assert catalog_digest(database) == before
                    unchanged_pause()
                    if dual_metadata_scan:
                        with sqlite3.connect(database, timeout=1) as observe:
                            assert observe.execute("SELECT rowid FROM search WHERE search MATCH 'metadata pressure'").fetchall() == []

                    # Re-arm only the private test fixture after its first
                    # actual child has exited; do not edit production state.
                    for marker in markers:
                        marker.unlink()
                    pointer_button("Scan folder")
                    probes = read_probes()
                    assert min(stamp for _, stamp in probes) > max(stamp for _, stamp in old_probes)
                    assert len(preflights()) == 2
                    assert_parked()
                    assert catalog_digest(database) == before
                    release.touch()
                    expected = f"Indexed {len(new_tracks)}, unchanged {existing_count}, removed 0, rejected 0"
                    wait(lambda: named_status(expected), seconds=30)
                    with sqlite3.connect(database, timeout=1) as observe:
                        for source, exact_identity, title in new_tracks:
                            assert observe.execute(
                                "SELECT identity,title,artist,album,duration FROM tracks WHERE path=?",
                                (str(source),)).fetchall() == [(exact_identity, title, "", "", 1.)]
                    assert catalog_digest(database, exclude_paths=[source for source, _, _ in new_tracks]) == before
                    if dual_metadata_scan:
                        assert all(not Path(f"/proc/{pid}").exists() for pid, _ in probes)
                        with sqlite3.connect(database, timeout=1) as observe:
                            assert observe.execute(
                                "SELECT t.path,t.title FROM search JOIN tracks t ON t.id=search.rowid "
                                "WHERE search MATCH 'metadata pressure' ORDER BY t.path"
                            ).fetchall() == sorted((str(source), title) for source, _, title in new_tracks)
                    unchanged_pause()
                    # A final real no-op scan is an ordered worker barrier.
                    # Exactly three preflights prove the earlier queued scan
                    # never reached probing, rather than being allowed to
                    # fail on the one-use gate or stealing the retry.
                    final_digest = catalog_digest(database)
                    pointer_button("Scan folder")
                    wait(lambda: named_status(f"Indexed 0, unchanged {count}, removed 0, rejected 0"), seconds=30)
                    assert len(preflights()) == 3
                    assert catalog_digest(database) == final_digest
                    unchanged_pause()
                    wait(library_target)
                    call("org.mpris.MediaPlayer2", "Quit")
                    assert process.wait(timeout=8) == 0
                    if dual_metadata_scan:
                        print(f"PASS {count} native dual Cancel queued scan skipped; fresh retry indexed both exactly once; queue IDs, epoch, paused checkpoint and no-op barrier preserved", flush=True)
                    else:
                        print(f"PASS {count} native Cancel queued scan skipped; fresh retry indexed exactly once; queue IDs, epoch, paused checkpoint and no-op barrier preserved", flush=True)
                    return

                start = time.monotonic_ns()
                windows = subprocess.check_output(
                    ["xdotool", "search", "--onlyvisible", "--all", "--pid",
                     str(process.pid), "--name", "^JWM Music$"], text=True, timeout=5
                ).splitlines()
                assert len(windows) == 1, windows
                subprocess.run(["xdotool", "windowfocus", "--sync", windows[0],
                                "key", "--clearmodifiers", "ctrl+Return"],
                               check=True, timeout=5)
                def queue_added():
                    rows, _, _ = state()
                    if len(rows) == 1 and rows[0][1:] == (str(target), 1):
                        return rows[0][0]
                    return False
                queue_id = wait(queue_added)
                wait(lambda: any(n.name == "Pressure Target"
                                 and n.getState().contains(pyatspi.STATE_SHOWING) for n in nodes()))
                assert_parked()
                phase = "actual pinned-file metadata extraction" if metadata_scan else "preflight"
                queue_input_ms = (time.monotonic_ns()-start)/1e6
                print(f"PASS {count} queue input during {phase} {queue_input_ms:.1f}ms",
                      flush=True)
                if metadata_scan:
                    # The original input has committed while the new file is
                    # still unpublished and the exact real probe is blocked.
                    # Release now, allowing the real ffprobe and transaction.
                    assert_parked()
                    release.touch()
                    expected = f"Indexed 1, unchanged {existing_count}, removed 0, rejected 0"
                    wait(lambda: any(n.name == expected for n in nodes()), seconds=30)
                    with sqlite3.connect(database, timeout=1) as observe:
                        row = observe.execute(
                            "SELECT identity,title,artist,album,duration FROM tracks WHERE path=?",
                            (str(new_track),)).fetchone()
                        assert row == (expected_new_identity, "New Metadata Pressure", "", "", 1.), row
                    assert catalog_digest(database, exclude=new_track) == before
                    assert state()[0] == [(queue_id, str(target), 1)]
                    wait(library_target)
                button("Play queue")
                wait(lambda: prop("PlaybackStatus") == "Playing"
                     and prop("Metadata").get("xesam:url") == target.as_uri()
                     and prop("Position") > 50_000)
                call(player, "Pause")
                wait(lambda: prop("PlaybackStatus") == "Paused")
                def paused_checkpoint():
                    rows, cursor, checkpoint = state()
                    if (rows == [(queue_id, str(target), 1)] and cursor == queue_id
                            and checkpoint and checkpoint[0] == queue_id
                            and checkpoint[2] > 0 and checkpoint[3] == "Paused"):
                        return checkpoint
                    return False
                prior = wait(paused_checkpoint)
                if not metadata_scan:
                    assert_parked()
                if sparse_removal:
                    def trace_count(line):
                        # Independent descriptor: never seek the live child's
                        # shared stdout file description while it is running.
                        return (work / "music.log").read_text().splitlines().count(line)

                    branch, staged, committed = removal_trace_lines(len(removed))
                    def trace_check(staged_count, committed_count):
                        verify_removal_trace((work / "music.log").read_text().splitlines(),
                                             len(removed), staged_count, committed_count)
                    # Hold a real independent writer during staging. The
                    # trace proves the expected removal branch is ready, not
                    # merely that the preflight child exited.
                    with sqlite3.connect(database, timeout=5) as writer:
                        writer.execute("BEGIN IMMEDIATE")
                        release.touch()
                        wait(lambda: trace_count(staged) == 1, seconds=30)
                        assert trace_count(committed) == 0
                        trace_check(1, 0)
                        assert catalog_digest(database) == before
                        pointer_button("Cancel scan")
                        wait(lambda: named_status("Music scan cancelled"))
                        assert trace_count(committed) == 0
                        trace_check(1, 0)
                        assert catalog_digest(database) == before
                        assert state()[:2] == ([(queue_id, str(target), 1)], queue_id)
                        writer.rollback()
                    unchanged = wait(paused_checkpoint)
                    assert unchanged[:2] == prior[:2] and abs(unchanged[2] - prior[2]) < 100_000
                    assert prop("PlaybackStatus") == "Paused"
                    print(f"PASS native {branch} removal cancelled behind held writer; original catalog and paused queue intact", flush=True)

                    # Re-arm the existing owned preflight gate and perform a
                    # fresh real native scan. No failed attempt counts as success.
                    ready.unlink()
                    release.unlink()
                    pointer_button("Scan folder")
                    probes = read_probes()
                    assert_parked()
                    queue_input()
                    def second_queue():
                        rows, cursor, checkpoint = state()
                        if (len(rows) == 2 and rows[0] == (queue_id, str(target), 1)
                                and rows[1][0] > queue_id and rows[1][1:] == (str(target), 1)
                                and cursor == queue_id and checkpoint and checkpoint[:2] == prior[:2]
                                and checkpoint[3] == "Paused" and abs(checkpoint[2]-prior[2]) < 100_000):
                            return rows
                        return False
                    expected_rows = wait(second_queue)
                    assert_parked()
                    release.touch()
                    expected = f"Indexed 0, unchanged {count-len(removed)}, removed {len(removed)}, rejected 0"
                    wait(lambda: named_status(expected), seconds=30)
                    assert trace_count(staged) == 2 and trace_count(committed) == 1
                    trace_check(2, 1)
                    verify_removal(database, removed, count, after_removal)
                    assert state()[0] == expected_rows
                    assert state()[1] == queue_id
                    checkpoint = state()[2]
                    assert checkpoint[:2] == prior[:2] and checkpoint[3] == "Paused"
                    assert abs(checkpoint[2] - prior[2]) < 100_000
                    assert prop("PlaybackStatus") == "Paused" and prop("Metadata").get("xesam:url") == target.as_uri()
                    wait(library_target)
                    pointer_button("Scan folder")
                    wait(lambda: named_status(f"Indexed 0, unchanged {count-len(removed)}, removed 0, rejected 0"), seconds=30)
                    assert trace_count(committed) == 1
                    trace_check(2, 1)
                    verify_removal(database, removed, count, after_removal)
                    assert state()[0] == expected_rows and state()[1] == queue_id
                    checkpoint = state()[2]
                    assert checkpoint[:2] == prior[:2] and checkpoint[3] == "Paused"
                    assert abs(checkpoint[2] - prior[2]) < 100_000
                    call("org.mpris.MediaPlayer2", "Quit")
                    assert process.wait(timeout=8) == 0
                    if permuted_prior:
                        records = parse_trace((work/"music.log").read_text().splitlines())
                        assert [r["tracks"] for r in records] == [count, count, count-len(removed)]
                        assert all(r["bulk"] and r["count"] == 64 and
                                   r["ascending"] >= 16 and r["descending"] >= 16 for r in records)
                        print("PASS permuted prior bulk branch on cancel, retry and no-op: "
                              + json.dumps(records), flush=True)
                    print(f"PASS {count} native {branch} removal exact {len(removed)}; cancellation, fresh retry, FTS, two queue IDs, paused checkpoint and no-op barrier preserved", flush=True)
                    return
                # Hold the real writer across the complete no-op traversal
                # and publication validation, then permit future checkpoints.
                if not metadata_scan:
                    with sqlite3.connect(database, timeout=5) as writer:
                        writer.execute("BEGIN IMMEDIATE")
                        start = time.monotonic_ns()
                        release.touch()
                        expected = f"Indexed 0, unchanged {count}, removed 0, rejected 0"
                        wait(lambda: any(n.name == expected for n in nodes()), seconds=30)
                        if pair_fixture is not None:
                            scan_ms = (time.monotonic_ns()-start)/1e6
                            # Measure the exact actionable selection and
                            # visible current queue row before the fixture's
                            # expensive independent digest verification.
                            wait(lambda: library_target() and any(n.name == "▶ Pressure Target"
                                 and n.getState().contains(pyatspi.STATE_SHOWING) for n in nodes()))
                            actionable_ms = (time.monotonic_ns()-start)/1e6
                        assert catalog_digest(database) == before
                        assert state()[:2] == ([(queue_id, str(target), 1)], queue_id)
                        first_scan_ms = (time.monotonic_ns()-start)/1e6
                        if prior_reuse:
                            # Keep the same independent WAL writer held, so
                            # no other connection can commit between the
                            # exact no-op and the second scan. Re-arm the
                            # private preflight marker; prove a new accepted
                            # native click before accepting its completion.
                            receipt = f"JWM_MUSIC_PRIOR_REUSE count={count}"
                            def reuse_count():
                                return (work / "music.log").read_text().splitlines().count(receipt)
                            assert reuse_count() == 0
                            first_probe = probes[0][0]
                            ready.unlink()
                            release.unlink()
                            pointer_button("Scan folder")
                            probes = read_probes()
                            assert probes[0][0] != first_probe
                            assert_parked()
                            wait(lambda: named_status("Scanning music in the background…"))
                            assert reuse_count() == 0
                            repeated_start = time.monotonic_ns()
                            release.touch()
                            wait(lambda: named_status(expected) and reuse_count() == 1, seconds=30)
                            assert catalog_digest(database) == before
                            assert state()[:2] == ([(queue_id, str(target), 1)], queue_id)
                            saved = state()[2]
                            assert saved[:2] == prior[:2] and saved[3] == "Paused"
                            assert abs(saved[2] - prior[2]) < 100_000
                            assert prop("PlaybackStatus") == "Paused" and prop("Metadata").get("xesam:url") == target.as_uri()
                            print(f"PASS {count} repeated native no-op reused exact prior with held WAL writer, {(time.monotonic_ns()-repeated_start)/1e6:.1f}ms", flush=True)
                        writer.rollback()
                    first_ms = first_scan_ms if prior_reuse else (time.monotonic_ns()-start)/1e6
                    print(f"PASS {count} full no-op scan under held WAL writer {first_ms:.1f}ms",
                          flush=True)
                wait(library_target)
                wait(lambda: any(n.name == "▶ Pressure Target"
                                 and n.getState().contains(pyatspi.STATE_SHOWING) for n in nodes()))
                after = wait(paused_checkpoint)
                assert after[:2] == prior[:2] and abs(after[2]-prior[2]) < 100_000
                assert prop("PlaybackStatus") == "Paused" and prop("Metadata").get("xesam:url") == target.as_uri()
                assert catalog_digest(database, exclude=new_track if metadata_scan else None) == before
                call("org.mpris.MediaPlayer2", "Quit")
                assert process.wait(timeout=8) == 0
                if pair_fixture is not None:
                    trace_lines = (work/"music.log").read_text().splitlines()
                    records = parse_trace(trace_lines)
                    assert len(records) == 1
                    trace = records[0]
                    validate_trace(trace, pair_fixture, pair_variant)
                    assert 0 < trace["stage_ms"] <= scan_ms <= actionable_ms
                    receipt = {k: pair_fixture[k] for k in ("layout", "catalog_sha256", "payload_sha256", "sample", "tracks")}
                    receipt.update(variant=pair_variant, revision=BASELINE if pair_variant=="baseline" else CANDIDATE,
                        outcome="native-noop-queue-checkpoint-exact", trace=trace,
                        stage_ms=trace["stage_ms"], scan_ms=scan_ms, actionable_ms=actionable_ms,
                        queue_input_ms=queue_input_ms)
                    with pair_receipt.with_suffix(".trace").open("x") as output:
                        output.write("\n".join(line for line in trace_lines
                                               if line.startswith("JWM_MUSIC_PRIOR_TEST "))+"\n")
                    with pair_receipt.open("x") as output:
                        json.dump(receipt,output,indent=2)
                status = "post-scan playback and paused checkpoint exact" if metadata_scan else "paused checkpoint preserved"
                print(f"PASS {count} queue identity, visible row, {status}", flush=True)
            finally:
                release.touch()
                if process.poll() is None:
                    process.terminate()
                    process.wait(timeout=5)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, required=True)
    parser.add_argument("--metadata-scan", action="store_true", help="park actual new-file metadata, not preflight")
    parser.add_argument("--cancel-metadata-scan", action="store_true", help="native pointer cancellation, queued scan and fresh retry")
    parser.add_argument("--dual-metadata-scan", action="store_true", help="require two real pinned metadata children during native Cancel and retry")
    parser.add_argument("--prior-reuse", action="store_true", help="repeat exact no-op under the same held WAL writer")
    parser.add_argument("--permuted-prior", action="store_true", help="private instrumented 100K sparse fixture with permuted catalog IDs")
    parser.add_argument("--sparse-removal", action="store_true", help="cancel sparse removal under held writer, retry with active queue")
    parser.add_argument("--removal-count", type=int, choices=(16, 256, 257), default=16,
                        help="owned fixture missing paths; 256/257 exercise the precise branch boundary")
    parser.add_argument("--tracks", type=int, choices=(10_000, 100_000), nargs="+",
                        default=(10_000, 100_000))
    args = parser.parse_args()
    if args.prior_reuse and (args.metadata_scan or args.cancel_metadata_scan or args.dual_metadata_scan or args.sparse_removal or args.permuted_prior):
        parser.error("prior reuse requires an unchanged fixture")
    if args.dual_metadata_scan and (args.metadata_scan or args.cancel_metadata_scan or args.sparse_removal or args.permuted_prior):
        parser.error("dual metadata is an independent fixture mode")
    if args.sparse_removal and (args.metadata_scan or args.cancel_metadata_scan):
        parser.error("sparse removal is independent of metadata modes")
    if args.removal_count != 16 and (not args.sparse_removal or args.tracks != [100000]):
        parser.error("removal boundary requires a single 100K removal fixture")
    if args.permuted_prior and (not args.sparse_removal or args.tracks != [100000] or args.removal_count != 16):
        parser.error("permuted prior requires a single 100K sparse removal fixture")
    for count in args.tracks:
        run(args.bin_dir.resolve(strict=True), count, args.metadata_scan or args.cancel_metadata_scan or args.dual_metadata_scan, args.cancel_metadata_scan or args.dual_metadata_scan, args.sparse_removal, permuted_prior=args.permuted_prior, removal_count=args.removal_count, dual_metadata_scan=args.dual_metadata_scan, prior_reuse=args.prior_reuse)
