#!/usr/bin/python3
"""Isolated X11/AT-SPI queue input during a real unchanged scan."""
import argparse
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
from unchanged_scan_pressure import catalog_digest, seed


def run(binaries, count):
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
        root, fixture_db, target = seed(binaries / "jwm-music-library", work, count)
        database = directory / "library.sqlite3"
        with sqlite3.connect(fixture_db) as source, sqlite3.connect(database) as destination:
            source.backup(destination)
        before = catalog_digest(database)
        ready, release = work / "probe-entered", work / "probe-release"
        real_probe = shutil.which("ffprobe")
        assert real_probe
        shims = work / "shims"
        shims.mkdir()
        shim = shims / "ffprobe"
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
        }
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
                button("Scan folder")
                wait(ready.is_file)
                probe_pid = int(ready.read_text())
                # The actual scan worker is parked only at the preflight,
                # not at the SQLite validation phase. Keep the two observations separate.
                def assert_parked():
                    assert not release.exists()
                    assert Path(f"/proc/{probe_pid}/stat").read_text().rsplit(")", 1)[1].split()[0] not in ("Z", "X", "x")
                    assert str(shim).encode() in Path(f"/proc/{probe_pid}/cmdline").read_bytes().split(b"\0")
                assert_parked()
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
                print(f"PASS {count} queue input during preflight {(time.monotonic_ns()-start)/1e6:.1f}ms",
                      flush=True)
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
                assert_parked()
                # Hold the real writer across the complete no-op traversal
                # and publication validation, then permit future checkpoints.
                with sqlite3.connect(database, timeout=5) as writer:
                    writer.execute("BEGIN IMMEDIATE")
                    start = time.monotonic_ns()
                    release.touch()
                    expected = f"Indexed 0, unchanged {count}, removed 0, rejected 0"
                    wait(lambda: any(n.name == expected for n in nodes()), seconds=30)
                    assert catalog_digest(database) == before
                    assert state()[:2] == ([(queue_id, str(target), 1)], queue_id)
                    writer.rollback()
                print(f"PASS {count} full no-op scan under held WAL writer {(time.monotonic_ns()-start)/1e6:.1f}ms",
                      flush=True)
                wait(library_target)
                wait(lambda: any(n.name == "▶ Pressure Target"
                                 and n.getState().contains(pyatspi.STATE_SHOWING) for n in nodes()))
                after = wait(paused_checkpoint)
                assert after[:2] == prior[:2] and abs(after[2]-prior[2]) < 100_000
                assert prop("PlaybackStatus") == "Paused" and prop("Metadata").get("xesam:url") == target.as_uri()
                assert catalog_digest(database) == before
                call("org.mpris.MediaPlayer2", "Quit")
                assert process.wait(timeout=8) == 0
                print(f"PASS {count} queue identity, visible row, paused checkpoint preserved", flush=True)
            finally:
                release.touch()
                if process.poll() is None:
                    process.terminate()
                    process.wait(timeout=5)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, required=True)
    parser.add_argument("--tracks", type=int, choices=(10_000, 100_000), nargs="+",
                        default=(10_000, 100_000))
    args = parser.parse_args()
    for count in args.tracks:
        run(args.bin_dir.resolve(strict=True), count)
