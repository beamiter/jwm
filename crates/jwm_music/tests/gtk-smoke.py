#!/usr/bin/python3
"""Run inside xvfb-run and dbus-run-session, with isolated library state."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sqlite3
import shutil
import tempfile
import time
import pyatspi
from gi.repository import Gio, GLib
from restart_receipt import snapshot
from advancement_receipt import AdvancementReceipt, after_timeout
from gtk_music_visibility import confirm_search_result

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--bin-dir", type=Path)
parser.add_argument("--parked-scan", action="store_true", help="exercise search and queued playback during a bounded real metadata probe")
args = parser.parse_args()
target = Path(os.environ.get("CARGO_TARGET_DIR", Path(__file__).resolve().parents[1] / "target"))
binary_dir = (args.bin_dir or target / "debug").resolve()
with tempfile.TemporaryDirectory(prefix="jwm-music-gtk-") as temporary:
    root = Path(temporary)
    music = root / "audio"
    music.mkdir()
    runtime = root / "runtime"
    runtime.mkdir(mode=0o700)
    environment = {
        **os.environ,
        "HOME": str(root),
        "XDG_DATA_HOME": str(root / "data"),
        "XDG_STATE_HOME": str(root / "state"),
        "XDG_RUNTIME_DIR": str(runtime),
        "XDG_CONFIG_HOME": str(root / "config"),
        "XDG_CACHE_HOME": str(root / "cache"),
        "GIO_USE_VFS": "local",
        "GTK_USE_PORTAL": "0",
        "GTK_A11Y": "atspi",
        "NO_AT_BRIDGE": "0",
        "GDK_BACKEND": "x11",
        "JWM_MUSIC_TRACE_TRANSPORT": "1",
        "GST_PLUGIN_FEATURE_RANK": "pulsesink:0,alsasink:0,osssink:0,oss4sink:0,jackaudiosink:0,openalsink:0,decklinkaudiosink:0",
    }
    for name in ("PULSE_SERVER", "PIPEWIRE_REMOTE", "WAYLAND_DISPLAY", "WAYLAND_SOCKET"):
        environment.pop(name, None)
    wave = music / "fixture.wav"
    subprocess.run(["ffmpeg", "-v", "error", "-y", "-f", "lavfi", "-i", "anullsrc=r=44100:cl=mono", "-t", "10", "-metadata", "title=Native Library Fixture", str(wave)], check=True)
    queue_first = music / "queue-first.wav"
    queue_second = music / "queue-second.wav"
    for path,title,duration in [(queue_first,"Queue First","2"),(queue_second,"Queue Second","4")]:
        subprocess.run(["ffmpeg","-v","error","-y","-f","lavfi","-i","anullsrc=r=44100:cl=mono","-t",duration,"-metadata",f"title={title}",str(path)],check=True)
    subprocess.run([str(binary_dir / "jwm-music-library"), "add-root", str(music)], env=environment, check=True, stdout=subprocess.DEVNULL)
    pending = music / "parked-scan-fixture.wav"
    probe_entered = root / "probe-entered"
    release_probe = root / "release-probe"
    if args.parked_scan:
        real_probe = shutil.which("ffprobe")
        assert real_probe, "ffprobe is required"
        shim_dir = root / "shims"
        shim_dir.mkdir()
        shim = shim_dir / "ffprobe"
        shim.write_text(r"""#!/usr/bin/python3
import os
from pathlib import Path
import sys
import time

target = Path(os.environ["JWM_MUSIC_TEST_PROBE_TARGET"])
entered = Path(os.environ["JWM_MUSIC_TEST_PROBE_ENTERED"])
release = Path(os.environ["JWM_MUSIC_TEST_PROBE_RELEASE"])
try:
    match = os.path.samestat(target.stat(), os.fstat(0))
except FileNotFoundError:
    match = False
if match:
    started = time.monotonic_ns()
    marker = entered.with_suffix(".tmp")
    marker.write_text(f"{os.getpid()} {started}")
    marker.replace(entered)
    while not release.exists():
        if time.monotonic_ns() - started >= 2_500_000_000:
            raise SystemExit("test probe was not released")
        time.sleep(.01)
real = os.environ["JWM_MUSIC_TEST_REAL_PROBE"]
os.execv(real, [real, *sys.argv[1:]])
""")
        shim.chmod(0o700)
        environment.update(
            PATH=f"{shim_dir}:{environment['PATH']}",
            JWM_MUSIC_TEST_PROBE_TARGET=str(pending),
            JWM_MUSIC_TEST_PROBE_ENTERED=str(probe_entered),
            JWM_MUSIC_TEST_PROBE_RELEASE=str(release_probe),
            JWM_MUSIC_TEST_REAL_PROBE=real_probe,
        )
    log = (root / "music.log").open("w+")
    process = subprocess.Popen([str(binary_dir / "jwm-music")], env=environment, stdout=log, stderr=log)
    def nodes():
        pending = [pyatspi.Registry.getDesktop(0)]
        found = []
        while pending and len(found) < 1000:
            node = pending.pop()
            found.append(node)
            try:
                pending.extend(node[index] for index in range(min(node.childCount, 100)))
            except Exception:
                pass
        return found
    def library_only(all_nodes,title):
        for node in all_nodes:
            if node.getRoleName()=="list" and node.name=="Library" and node.childCount==1:
                row=node[0]
                return row.childCount==1 and row[0].name.startswith(title+"\n")
        return False
    def wait(predicate):
        deadline = time.monotonic() + 12
        while time.monotonic() < deadline:
            assert process.poll() is None, "Music exited"
            try:
                result = predicate(nodes())
            except Exception:
                result = None
            if result:
                return result
            time.sleep(0.1)
        log.flush()
        log.seek(0)
        raise AssertionError("GTK state not observed\n" + log.read() + "\n" + str([(node.getRoleName(),node.name) for node in nodes()]))
    bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
    destination = "org.mpris.MediaPlayer2.jwm_music"
    object_path = "/org/mpris/MediaPlayer2"
    player_interface = "org.mpris.MediaPlayer2.Player"
    signals = []
    def received(_connection, _sender, _path, _interface, name, parameters, _data):
        signals.append((name, parameters.unpack()))
    subscription = bus.signal_subscribe(None,None,None,object_path,None,Gio.DBusSignalFlags.NONE,received,None)
    def call(interface,method,parameters=None):
        return bus.call_sync(destination,object_path,interface,method,parameters,None,Gio.DBusCallFlags.NONE,3000,None)
    def property_value(name):
        return call("org.freedesktop.DBus.Properties","Get",GLib.Variant("(ss)",(player_interface,name))).get_child_value(0).get_variant()
    def media_wait(predicate):
        deadline = time.monotonic()+8
        while time.monotonic() < deadline:
            context = GLib.MainContext.default()
            for _ in range(100):
                if not context.pending(): break
                context.iteration(False)
            try:
                if predicate(): return
            except (GLib.Error, AttributeError):
                pass
            time.sleep(0.05)
        log.flush();log.seek(0)
        with sqlite3.connect(root / "state/jwm/music/library.sqlite3") as debug:
            queue_debug=debug.execute("SELECT q.id,t.path,q.identity=t.identity FROM queue_items q JOIN tracks t ON t.id=q.track_id").fetchall()
        raise AssertionError("Expected MPRIS engine state not observed\n"+log.read()+"\n"+str(queue_debug)+"\n"+str([(node.getRoleName(),node.name) for node in nodes()]))
    try:
        # On GTK 4.6 a native chooser released just after show() never
        # reaches the user. Require a mapped chooser owned by this app,
        # cancel it with the keyboard, then scan the original root.
        def owned_windows(title):
            result = subprocess.run(
                ["xdotool", "search", "--onlyvisible", "--all", "--pid", str(process.pid),
                 "--name", f"^{title}$"], capture_output=True, text=True, timeout=3,
            )
            assert result.returncode in (0, 1)
            return result.stdout.splitlines()

        add = wait(lambda items: next((node for node in items
                   if node.getRoleName() == "push button" and node.name == "Add folder"
                   and node.getApplication().get_process_id() == process.pid
                   and node.getState().contains(pyatspi.STATE_SENSITIVE)), None))
        assert add.queryAction().doAction(0)
        chooser, = wait(lambda _: owned_windows("Add music folder"))
        assert chooser.isdecimal()
        subprocess.run(["xdotool", "windowfocus", "--sync", chooser], check=True, timeout=3)
        assert subprocess.check_output(["xdotool", "getwindowfocus", "-f"], text=True,
                                       timeout=3).strip() == chooser
        subprocess.run(["xdotool", "key", "--clearmodifiers", "Escape"], check=True, timeout=3)
        wait(lambda _: not owned_windows("Add music folder"))
        owner, = owned_windows("JWM Music")
        subprocess.run(["xdotool", "windowfocus", "--sync", owner], check=True, timeout=3)
        with sqlite3.connect(root / "state/jwm/music/library.sqlite3") as db:
            assert db.execute("SELECT path FROM roots").fetchall() == [(str(music),)]
        print("PASS owned Add music folder chooser stayed open until Escape", flush=True)
        button = wait(lambda all_nodes: next((node for node in all_nodes if node.name == "Scan folder"), None))
        assert button.queryAction().doAction(0)
        wait(lambda all_nodes: any("Native Library Fixture" in node.name for node in all_nodes))
        search = wait(lambda all_nodes: next((node for node in all_nodes if node.getRoleName() == "entry" and node.name == "Search music"), None))
        search.queryEditableText().setTextContents("NeverMatchingMusicTerm")
        wait(lambda all_nodes: not any("Native Library Fixture" in node.name for node in all_nodes))
        search.queryEditableText().setTextContents("Native")
        wait(lambda all_nodes: any("Native Library Fixture" in node.name for node in all_nodes))
        # An invalid query must stop reporting BUSY but keep stale rows
        # unavailable. The next valid generation must recover normally.
        assert search.queryEditableText().setTextContents("x" * 4097)
        wait(lambda all_nodes: any(node.name == "Music query exceeds 4096 bytes" for node in all_nodes)
             and any(node.getRoleName() == "list" and node.name == "Library"
                     and node.getApplication().get_process_id() == process.pid
                     and not node.getState().contains(pyatspi.STATE_SENSITIVE)
                     and not node.getState().contains(pyatspi.STATE_BUSY) for node in all_nodes))
        # Consecutive real entry edits must settle on the latest actionable
        # result. Use distinct one-row targets and the same
        # list/selection oracle used by the native scan-pressure fixture.
        controls = {("list", "Playback queue"), ("slider", "Volume"), ("slider", "Playback position")}
        wait(lambda all_nodes: controls <= {
            (node.getRoleName(), node.name) for node in all_nodes
            if node.getRoleName() in ("list", "slider")
            and node.getApplication().get_process_id() == process.pid
        })
        for query, title in [("Queue First", "Queue First"),
                             ("Queue Second", "Queue Second"),
                             ("Native", "Native Library Fixture")]:
            assert search.queryEditableText().setTextContents("NeverMatchingMusicTerm")
            assert search.queryEditableText().setTextContents("obsolete")
            started = time.monotonic_ns()
            assert search.queryEditableText().setTextContents(query)
            confirm_search_result(wait, title, process.pid, pyatspi)
            print(f"Music latest query actionable: {title}, receipt {(time.monotonic_ns()-started)/1e6:.2f}ms (including AT-SPI and focus verification)", flush=True)
        label = wait(lambda all_nodes: next((node for node in all_nodes if "Native Library Fixture" in node.name),None))
        identifier = subprocess.check_output(["xdotool","search","--onlyvisible","--name","^JWM Music$"],text=True).splitlines()[0]
        subprocess.run(["xdotool","windowfocus","--sync",identifier,"key","ctrl+p"],check=True)
        wait(lambda all_nodes: any(node.name == "Pause" for node in all_nodes))
        def advancing(all_nodes, receipt=None):
            for node in all_nodes:
                if node.getRoleName() == "slider":
                    value = node.queryValue()
                    maximum = value.maximumValue
                    current = value.currentValue if maximum >= 9 else None
                    if receipt is not None:
                        receipt.observe(maximum, current)
                    if maximum >= 9 and current > 0.1:
                        return True
            return False
        wait(advancing)
        media_wait(lambda: property_value("PlaybackStatus").unpack() == "Playing")
        metadata = property_value("Metadata")
        track_id = metadata.lookup_value("mpris:trackid",None)
        assert track_id.get_type_string() == "o"
        assert metadata.lookup_value("mpris:length",None).unpack() >= 9_000_000
        assert metadata.lookup_value("xesam:url",None).unpack() == wave.as_uri()
        media_wait(lambda: property_value("Metadata").lookup_value("xesam:title",None).unpack() == "Native Library Fixture")
        call(player_interface,"Pause")
        media_wait(lambda: property_value("PlaybackStatus").unpack() == "Paused")
        for _ in range(16):
            metadata = property_value("Metadata")
            assert metadata.lookup_value("mpris:trackid", None).unpack() == track_id.unpack()
            assert metadata.lookup_value("xesam:url", None).unpack() == wave.as_uri()
            assert metadata.lookup_value("xesam:title", None).unpack() == "Native Library Fixture"
        slider = wait(lambda all_nodes: next((
            node.queryValue() for node in all_nodes
            if node.getRoleName() == "slider" and node.name == "Playback position"
            and node.getApplication().get_process_id() == process.pid
        ), None))
        # Send the next operation without waiting for the previous flush.
        call(player_interface,"SetPosition",GLib.Variant("(ox)",(track_id.unpack(),3_000_000)))
        for offset in (1_000_000, 1_000_000, -1_000_000, 2_000_000):
            call(player_interface,"Seek",GLib.Variant("(x)",(offset,)))
        media_wait(lambda: 5.9 <= slider.currentValue <= 6.1
                   and 5_900_000 <= property_value("Position").unpack() <= 6_100_000)
        assert property_value("PlaybackStatus").unpack() == "Paused"
        assert property_value("Metadata").lookup_value("mpris:trackid",None).unpack() == track_id.unpack()
        print("PASS Music paused absolute and consecutive relative seeks reach the same slider and clock position")
        # A stale MPRIS request must not cancel a legitimate scrub. A later
        # valid position must win even after GTK's next slider refresh.
        slider.currentValue = 7.
        call(player_interface,"SetPosition",GLib.Variant("(ox)",("/org/jwm/Music/stale",1_000_000)))
        media_wait(lambda: 6_900_000 <= property_value("Position").unpack() <= 7_200_000)
        slider.currentValue = 8.
        call(player_interface,"SetPosition",GLib.Variant("(ox)",(track_id.unpack(),3_000_000)))
        media_wait(lambda: 2_900_000 <= property_value("Position").unpack() <= 3_200_000)
        media_wait(lambda: 2.9 <= slider.currentValue <= 3.2
                   and 2_900_000 <= property_value("Position").unpack() <= 3_200_000)
        media_wait(lambda: any(name == "Seeked" and 2_900_000 <= values[0] <= 3_200_000 for name,values in signals))
        call(player_interface,"SetPosition",GLib.Variant("(ox)",("/org/jwm/Music/stale",7_000_000)))
        assert 2_900_000 <= property_value("Position").unpack() <= 3_200_000
        call(player_interface,"Seek",GLib.Variant("(x)",(-1_000_000,)))
        media_wait(lambda: 1_900_000 <= property_value("Position").unpack() <= 2_200_000)
        call("org.freedesktop.DBus.Properties","Set",GLib.Variant("(ssv)",(player_interface,"Volume",GLib.Variant("d",0.32))))
        media_wait(lambda: abs(property_value("Volume").unpack()-0.32) < 0.001)
        try:
            call("org.freedesktop.DBus.Properties","Set",GLib.Variant("(ssv)",(player_interface,"Volume",GLib.Variant("d",float("nan")))))
            raise AssertionError("Non-finite volume must be rejected")
        except GLib.Error:
            pass
        assert abs(property_value("Volume").unpack()-0.32) < 0.001
        call(player_interface,"Stop")
        media_wait(lambda: property_value("PlaybackStatus").unpack() == "Stopped")
        for second_command in ("Pause", "PlayPause"):
            # No wait for Playing. The second request can arrive during preroll.
            call(player_interface, "Play")
            call(player_interface, second_command)
            media_wait(lambda: property_value("PlaybackStatus").unpack() == "Paused")
            held = property_value("Position").unpack()
            time.sleep(.18)
            assert property_value("PlaybackStatus").unpack() == "Paused", second_command
            assert abs(property_value("Position").unpack() - held) < 50_000
            assert property_value("Metadata").lookup_value("mpris:trackid", None).unpack() == track_id.unpack()
            call(player_interface, "Stop")
            media_wait(lambda: property_value("PlaybackStatus").unpack() == "Stopped")
        call(player_interface,"Play")
        media_wait(lambda: property_value("PlaybackStatus").unpack() == "Playing")
        assert property_value("Position").unpack() < 2_000_000
        call(player_interface,"PlayPause")
        media_wait(lambda: property_value("PlaybackStatus").unpack() == "Paused")
        call(player_interface,"PlayPause")
        media_wait(lambda: property_value("PlaybackStatus").unpack() == "Playing")
        call("org.mpris.MediaPlayer2","Raise")
        media_wait(lambda: any(name == "PropertiesChanged" and values[1].get("PlaybackStatus") == "Paused" for name,values in signals))
        stop = wait(lambda all_nodes: next((node for node in all_nodes if node.name == "Stop"),None))
        assert stop.queryAction().doAction(0)
        wait(lambda all_nodes: any(node.name == "Play" for node in all_nodes))
        explicit = root / "outside 中文 #?.wav"
        explicit.write_bytes(wave.read_bytes())
        subprocess.run([str(binary_dir / "jwm-music"), str(explicit)],env=environment,check=True,timeout=10)
        wait(lambda all_nodes: any(node.name == "Pause" for node in all_nodes))
        receipt = AdvancementReceipt()
        try:
            wait(lambda all_nodes: advancing(all_nodes, receipt))
        except AssertionError:
            try:
                print("MUSIC_EXPLICIT_ADVANCEMENT_TIMEOUT", json.dumps({
                    "slider_samples": receipt.report(),
                    "mpris_after_timeout": after_timeout(property_value, explicit.as_uri()),
                }, allow_nan=False), flush=True)
            except Exception as error:
                print("MUSIC_EXPLICIT_ADVANCEMENT_EVIDENCE_ERROR", type(error).__name__, flush=True)
            raise
        windows = subprocess.check_output(["xdotool","search","--onlyvisible","--name","^JWM Music$"],text=True).splitlines()
        assert len(windows) == 1, "Explicit file launch should reuse the existing window"
        output = subprocess.check_output([str(binary_dir / "jwm-music-library"),"search","outside"],env=environment,text=True)
        assert output.strip() == "[]", "Explicit playback must not opt a new folder into indexing"
        new_track = property_value("Metadata").lookup_value("mpris:trackid",None).unpack()
        assert new_track != track_id.unpack()
        media_wait(lambda: property_value("Metadata").lookup_value("xesam:url", None).unpack() == explicit.as_uri()
                   and property_value("Metadata").lookup_value("xesam:title", None).unpack() == "Native Library Fixture")
        for _ in range(16):
            metadata = property_value("Metadata")
            assert metadata.lookup_value("mpris:trackid", None).unpack() == new_track
            assert metadata.lookup_value("xesam:url", None).unpack() == explicit.as_uri()
            assert metadata.lookup_value("xesam:title", None).unpack() == "Native Library Fixture"
        print("MUSIC_MPRIS_URI 32 repeated metadata observations, two source occurrences, exact escaped URI and live title", flush=True)
        call(player_interface,"Stop")
        def queue_state():
            with sqlite3.connect(root / "state/jwm/music/library.sqlite3") as database:
                return database.execute(
                    "SELECT (SELECT count(*) FROM queue_items),cursor FROM queue_state WHERE singleton=1"
                ).fetchone()
        def queue_snapshot():
            with sqlite3.connect(root / "state/jwm/music/library.sqlite3", timeout=.05) as db:
                db.execute("BEGIN")
                rows = db.execute("SELECT q.id,t.path,q.identity=t.identity FROM queue_items q "
                                  "JOIN tracks t ON t.id=q.track_id ORDER BY q.id").fetchall()
                cursor = db.execute("SELECT cursor FROM queue_state").fetchone()[0]
                published = db.execute("SELECT count(*) FROM tracks WHERE path=?", (str(pending),)).fetchone()[0]
                return rows, cursor, published
        for title,count in [("Queue First",1),("Queue Second",2)]:
            search.queryEditableText().setTextContents(title)
            wait(lambda all_nodes: library_only(all_nodes,title))
            if not (args.parked_scan and count == 1):
                subprocess.run(["xdotool","windowfocus","--sync",identifier,"key","ctrl+Return"],check=True)
                media_wait(lambda: queue_state()[0] == count)
                continue
            media_wait(lambda: property_value("PlaybackStatus").unpack() == "Stopped")
            staged = root / "new.wav"
            subprocess.run(["ffmpeg","-v","error","-y","-f","lavfi","-i","anullsrc=r=44100:cl=mono",
                            "-t","1","-metadata","title=Parked Scan Fixture",str(staged)], check=True)
            staged.rename(pending)
            button = wait(lambda all_nodes: next((node for node in all_nodes if node.name == "Scan folder"),None))
            try:
                assert button.queryAction().doAction(0)
                wait(lambda _: probe_entered.is_file())
                probe_pid, probe_started = map(int, probe_entered.read_text().split())
                def assert_parked(stage):
                    elapsed = time.monotonic_ns() - probe_started
                    assert 0 <= elapsed < 2_500_000_000, f"{stage}: probe hold expired ({elapsed/1e6:.1f}ms)"
                    assert process.poll() is None, f"{stage}: Music exited"
                    proc_stat = Path(f"/proc/{probe_pid}/stat")
                    assert proc_stat.exists(), f"{stage}: probe exited"
                    state = proc_stat.read_text().rsplit(")",1)[1].split()[0]
                    assert state not in ("Z","X","x"), f"{stage}: probe is no longer running"
                    assert not release_probe.exists(), f"{stage}: probe released early"
                def during_scan(stage, predicate):
                    while True:
                        assert_parked(stage)
                        try:
                            result = predicate()
                        except (GLib.Error, AttributeError, sqlite3.OperationalError):
                            result = False
                        if result:
                            assert_parked(stage)
                            print(f"PASS parked scan {stage}: {(time.monotonic_ns()-probe_started)/1e6:.1f}ms",flush=True)
                            return result
                        time.sleep(.02)
                search.queryEditableText().setTextContents("NeverMatchingWhileParked")
                during_scan("no matching row", lambda: any(
                    node.getRoleName()=="list" and node.name=="Library" and node.childCount==0 for node in nodes()))
                search.queryEditableText().setTextContents("Native Library Fixture")
                during_scan("committed result", lambda: library_only(nodes(),"Native Library Fixture"))
                search.queryEditableText().setTextContents("Queue First")
                during_scan("fresh queue target", lambda: library_only(nodes(),"Queue First"))
                subprocess.run(["xdotool","windowfocus","--sync",identifier,"key","ctrl+Return"],check=True,timeout=2)
                def exact_first():
                    rows, _, published = queue_snapshot()
                    assert published == 0, "scan published before queue commit"
                    if len(rows) == 1 and rows[0][1:] == (str(queue_first),1):
                        return rows[0][0]
                    return False
                first_id = during_scan("exact queue commit", exact_first)
                queue_button = during_scan("play action", lambda: next(
                    (node for node in nodes() if node.name == "Play queue"),None))
                assert queue_button.queryAction().doAction(0)
                def correct_playing():
                    rows, cursor, published = queue_snapshot()
                    assert published == 0, "scan published before playback"
                    return (rows == [(first_id,str(queue_first),1)] and cursor == first_id
                            and property_value("Metadata").lookup_value("xesam:url",None).unpack() == queue_first.as_uri()
                            and property_value("PlaybackStatus").unpack() == "Playing"
                            and property_value("Position").unpack() > 50_000)
                during_scan("exact queued playback advancing", correct_playing)
                assert_parked("before release")
            finally:
                release_probe.touch()
            search.queryEditableText().setTextContents("Parked Scan Fixture")
            wait(lambda all_nodes: library_only(all_nodes,"Parked Scan Fixture"))
            rows, cursor, published = queue_snapshot()
            assert rows == [(first_id,str(queue_first),1)] and cursor == first_id and published == 1
            call(player_interface,"Stop")
            media_wait(lambda: property_value("PlaybackStatus").unpack() == "Stopped")
            print("PASS parked scan published new source and retained exact queue cursor",flush=True)
        rows, _, published = queue_snapshot()
        assert [row[1:] for row in rows] == [(str(queue_first), 1), (str(queue_second), 1)]
        second_id = rows[1][0]
        if args.parked_scan:
            assert rows[0][0] == first_id and published == 1
        queue_button = wait(lambda all_nodes: next((node for node in all_nodes if node.name == "Play queue"),None))
        previous_track = property_value("Metadata").lookup_value("mpris:trackid",None).unpack()
        assert queue_button.queryAction().doAction(0)
        # AT-SPI can acknowledge doAction before GTK emits clicked. The
        # stopped queue from the parked prelude may retain the same URI.
        # Require a newly accepted playback before testing its revocation.
        queue_ack = []
        def acknowledged_queue_start():
            observed = property_value("Metadata")
            track = observed.lookup_value("mpris:trackid",None)
            uri = observed.lookup_value("xesam:url",None)
            if track is None or uri is None or track.unpack() == previous_track or uri.unpack() != queue_first.as_uri():
                return False
            if (property_value("PlaybackStatus").unpack() != "Playing"
                    or property_value("Position").unpack() <= 50_000
                    or not property_value("CanGoNext").unpack()):
                return False
            confirmed = property_value("Metadata").lookup_value("mpris:trackid",None)
            if confirmed is None or confirmed.unpack() != track.unpack():
                return False
            queue_ack[:] = [track.unpack()]
            return True
        media_wait(acknowledged_queue_start)
        queue_track, = queue_ack
        # An explicit source revokes a prepared automatic handover immediately.
        subprocess.run([str(binary_dir / "jwm-music"),str(explicit)],env=environment,check=True,timeout=10)
        if args.parked_scan:
            # Keep the original explicit-open acceptance and deadline. Record
            # only bounded fixture state after the open request was submitted.
            handover_samples = []
            opened_at = time.monotonic()
            def explicit_advancing():
                sample_metadata = property_value("Metadata")
                url = sample_metadata.lookup_value("xesam:url",None)
                uri = url.unpack() if url is not None else ""
                track = sample_metadata.lookup_value("mpris:trackid",None)
                source = {explicit.as_uri():"explicit",queue_first.as_uri():"first",
                          queue_second.as_uri():"second"}.get(uri,"other" if uri else "none")
                state = property_value("PlaybackStatus").unpack()
                position = property_value("Position").unpack()
                track_changed = track is not None and track.unpack() != queue_track
                key = (source,state,track_changed)
                sample = (round((time.monotonic()-opened_at)*1000),key,position)
                # The first and final sample are retained even if transitions
                # exceed the cap; paths and track IDs are not logged.
                if not handover_samples or handover_samples[-1][1] != key:
                    if len(handover_samples) < 12:
                        handover_samples.append(sample)
                handover_tail[:] = [sample]
                return uri == explicit.as_uri() and position > 2_100_000
            handover_tail = []
            try:
                media_wait(explicit_advancing)
            finally:
                try:
                    diagnostic_queue = queue_state()
                except sqlite3.Error:
                    diagnostic_queue = "unavailable"
                print("PARKED explicit handover transitions:",handover_samples,
                      "last:",handover_tail, "queue:",diagnostic_queue,flush=True)
        else:
            media_wait(lambda:property_value("Metadata").lookup_value("xesam:url",None).unpack()==explicit.as_uri() and property_value("Position").unpack()>2_100_000)
        assert not property_value("CanGoNext").unpack()
        call(player_interface,"Stop")
        assert queue_button.queryAction().doAction(0)
        media_wait(lambda:property_value("Metadata").lookup_value("xesam:url",None).unpack()==queue_first.as_uri() and property_value("CanGoNext").unpack())
        queue_track=property_value("Metadata").lookup_value("mpris:trackid",None).unpack()
        call(player_interface,"Pause")
        media_wait(lambda: property_value("PlaybackStatus").unpack() == "Paused")
        offline = root / "temporarily-offline"
        music.rename(offline)
        media_wait(lambda: not property_value("CanGoNext").unpack())
        call(player_interface,"Next")
        assert property_value("Metadata").lookup_value("mpris:trackid",None).unpack() == queue_track
        offline.rename(music)
        media_wait(lambda: property_value("CanGoNext").unpack())
        call(player_interface,"Next")
        media_wait(lambda: property_value("Metadata").lookup_value("xesam:url",None).unpack() == queue_second.as_uri())
        media_wait(lambda: property_value("PlaybackStatus").unpack() == "Paused")
        media_wait(lambda: not property_value("CanGoNext").unpack())
        media_wait(lambda: property_value("CanGoPrevious").unpack())
        call(player_interface,"Previous")
        media_wait(lambda: property_value("Metadata").lookup_value("xesam:url",None).unpack()==queue_first.as_uri())
        media_wait(lambda: property_value("PlaybackStatus").unpack()=="Paused")
        media_wait(lambda: not property_value("CanGoPrevious").unpack())
        media_wait(lambda: property_value("CanGoNext").unpack())
        call(player_interface,"Next")
        media_wait(lambda: property_value("Metadata").lookup_value("xesam:url",None).unpack()==queue_second.as_uri())
        media_wait(lambda: property_value("PlaybackStatus").unpack()=="Paused")
        media_wait(lambda: not property_value("CanGoNext").unpack())
        media_wait(lambda: property_value("CanGoPrevious").unpack())
        previous_button=wait(lambda all_nodes:next((node for node in all_nodes if node.name=="Previous queued"),None))
        assert previous_button.queryAction().doAction(0)
        media_wait(lambda:property_value("Metadata").lookup_value("xesam:url",None).unpack()==queue_first.as_uri())
        media_wait(lambda:property_value("PlaybackStatus").unpack()=="Paused" and property_value("CanGoNext").unpack())
        call(player_interface,"Next")
        media_wait(lambda:property_value("Metadata").lookup_value("xesam:url",None).unpack()==queue_second.as_uri())
        media_wait(lambda:not property_value("CanGoNext").unpack())
        last_track = property_value("Metadata").lookup_value("mpris:trackid",None).unpack()
        call(player_interface,"Next")
        assert property_value("Metadata").lookup_value("mpris:trackid",None).unpack() == last_track
        # Native Play queue selects the retained first row; Next while stopped
        # changes its source without starting playback.
        assert queue_button.queryAction().doAction(0)
        media_wait(lambda: property_value("Metadata").lookup_value("xesam:url",None).unpack() == queue_first.as_uri())
        media_wait(lambda: property_value("CanGoNext").unpack())
        call(player_interface,"Stop")
        call(player_interface,"Next")
        media_wait(lambda: property_value("Metadata").lookup_value("xesam:url",None).unpack() == queue_second.as_uri())
        assert property_value("PlaybackStatus").unpack() == "Stopped"
        # Issue navigation before preroll finishes. Both directions must
        # carry the latest request to the next source, even from stopped.
        for follow_up in (None, "Pause", "PlayPause"):
            expected = "Playing" if follow_up is None else "Paused"
            for direction, target in (("Previous", queue_first), ("Next", queue_second)):
                call(player_interface, "Stop")
                media_wait(lambda: property_value("PlaybackStatus").unpack() == "Stopped"
                           and property_value("CanGo" + direction).unpack())
                previous_track = property_value("Metadata").lookup_value("mpris:trackid", None).unpack()
                call(player_interface, "Play")
                if follow_up:
                    call(player_interface, follow_up)
                call(player_interface, direction)
                media_wait(lambda: property_value("Metadata").lookup_value("xesam:url", None).unpack() == target.as_uri()
                           and property_value("Metadata").lookup_value("mpris:trackid", None).unpack() != previous_track
                           and property_value("PlaybackStatus").unpack() == expected)
                if expected == "Playing":
                    media_wait(lambda: property_value("Position").unpack() > 50_000)
                else:
                    held = property_value("Position").unpack()
                    time.sleep(.08)
                    assert abs(property_value("Position").unpack() - held) < 5_000
                assert property_value("PlaybackStatus").unpack() == expected
                assert property_value("Metadata").lookup_value("xesam:url", None).unpack() == target.as_uri()
        print("PASS Music immediately queued Next and Previous retain Play, Pause and PlayPause intent")
        # Keep the fixture cursor busy so Stop and an optional Play arrive
        # before the worker can return the selected source.
        for direction, target, resume in (("Previous", queue_first, False), ("Next", queue_second, True)):
            call(player_interface, "Play")
            media_wait(lambda: property_value("PlaybackStatus").unpack() == "Playing"
                       and property_value("Position").unpack() > 50_000
                       and property_value("CanGo" + direction).unpack())
            old_id = property_value("Metadata").lookup_value("mpris:trackid", None).unpack()
            database = root / "state/jwm/music/library.sqlite3"
            writer = sqlite3.connect(database, timeout=1)
            try:
                writer.execute("BEGIN IMMEDIATE")
                call(player_interface, direction)
                call(player_interface, "Stop")
                if resume:
                    call(player_interface, "Play")
                    time.sleep(.08)
                assert property_value("PlaybackStatus").unpack() == "Stopped"
                assert property_value("Position").unpack() == 0
                assert property_value("Metadata").lookup_value("mpris:trackid", None).unpack() == old_id
            finally:
                writer.rollback()
                writer.close()
            expected = "Playing" if resume else "Stopped"
            media_wait(lambda: property_value("Metadata").lookup_value("xesam:url", None).unpack() == target.as_uri()
                       and property_value("Metadata").lookup_value("mpris:trackid", None).unpack() != old_id
                       and property_value("PlaybackStatus").unpack() == expected)
            receipt = snapshot(database, target)
            assert receipt["available"] and receipt["cursor"] == receipt["expected_target"]
            if resume:
                media_wait(lambda: property_value("Position").unpack() > 50_000)
            else:
                assert property_value("Position").unpack() == 0
        print("PASS Music Stop silences the old source and queued Play reaches only the selected track")
        call(player_interface,"Play")
        media_wait(lambda: property_value("PlaybackStatus").unpack() == "Playing")
        # Let a manual skip race the first track's natural end. Holding
        # the cursor writer must not let a preloaded stream take over and
        # invalidate the manual request before its reply reaches GTK.
        assert queue_button.queryAction().doAction(0)
        media_wait(lambda: property_value("Metadata").lookup_value("xesam:url", None).unpack() == queue_first.as_uri()
                   and property_value("PlaybackStatus").unpack() == "Playing"
                   and property_value("CanGoNext").unpack()
                   and property_value("Position").unpack() >= 1_400_000)
        database = root / "state/jwm/music/library.sqlite3"
        writer = sqlite3.connect(database, timeout=1)
        try:
            writer.execute("BEGIN IMMEDIATE")
            playing = property_value("Metadata").unpack()
            assert playing["xesam:url"] == queue_first.as_uri()
            remaining = playing["mpris:length"] - property_value("Position").unpack()
            assert 0 < remaining <= 650_000
            call(player_interface, "Next")
            time.sleep(remaining / 1_000_000 + .25)
            held = snapshot(database, queue_first)
            assert held["available"] and held["cursor"] == held["expected_target"]
        finally:
            writer.rollback()
            writer.close()
        media_wait(lambda: property_value("Metadata").lookup_value("xesam:url", None).unpack() == queue_second.as_uri()
                   and property_value("PlaybackStatus").unpack() == "Playing"
                   and property_value("CanGoPrevious").unpack())
        assert property_value("Metadata").lookup_value("mpris:trackid", None).unpack() != playing["mpris:trackid"]
        advanced = property_value("Position").unpack()
        media_wait(lambda: property_value("Position").unpack() > advanced + 50_000)
        assert queue_state() == (2, second_id)
        print("PASS Music accepted Next survives a delayed queue writer across the end of the old track")
        # Finally prove the automatic EOS route independently of Next.
        assert queue_button.queryAction().doAction(0)
        media_wait(lambda: property_value("Metadata").lookup_value("xesam:url",None).unpack() == queue_first.as_uri())
        queue_track = property_value("Metadata").lookup_value("mpris:trackid",None).unpack()
        media_wait(lambda: property_value("Metadata").lookup_value("xesam:url",None).unpack() == queue_second.as_uri())
        media_wait(lambda: property_value("PlaybackStatus").unpack() == "Playing" and property_value("Position").unpack() > 50_000)
        assert property_value("Metadata").lookup_value("mpris:trackid",None).unpack() != queue_track
        call(player_interface,"Pause")
        media_wait(lambda: property_value("PlaybackStatus").unpack()=="Paused")
        resume_track=property_value("Metadata").lookup_value("mpris:trackid",None).unpack()
        call(player_interface,"SetPosition",GLib.Variant("(ox)",(resume_track,1_500_000)))
        media_wait(lambda: 1_400_000 <= property_value("Position").unpack() <=1_700_000)
        # MPRIS can publish the second track before the gapless cursor
        # commits. Keep the early sample for diagnostics and quit immediately
        # so a pending handover must still save the paused position.
        saved_cursor = queue_state()[1]
        call("org.mpris.MediaPlayer2","Quit")
        assert process.wait(timeout=5) == 0
        # Read the closed database before a new process can change it.
        restart_database = root / "state/jwm/music/library.sqlite3"
        closed = snapshot(restart_database, queue_second)
        observed_queue = None
        process = subprocess.Popen([str(binary_dir / "jwm-music")], env=environment,stdout=log,stderr=log)
        try:
            wait(lambda all_nodes: any("▶ Queue Second" in node.name for node in all_nodes))
            media_wait(lambda: property_value("PlaybackStatus").unpack()=="Paused" and 1_400_000<=property_value("Position").unpack()<=1_800_000)
            observed_queue = queue_state()
            assert observed_queue == (2, second_id)
            assert closed["available"] and closed["count"] == 2
            assert closed["cursor"] == closed["checkpoint_id"] == second_id
            assert closed["epoch"] == closed["checkpoint_epoch"]
            assert closed["state"] == "Paused" and 1_400_000 <= closed["position_us"] <= 1_800_000
        finally:
            print("MUSIC_RESTART_RECEIPT", json.dumps({
                "pre_quit_cursor": saved_cursor, "closed": closed,
                "asserted_queue": observed_queue, "reopened": snapshot(restart_database, queue_second),
            }, sort_keys=True), flush=True)
        def checkpoint():
            with sqlite3.connect(root / "state/jwm/music/library.sqlite3") as database:
                return database.execute("SELECT queue_id,position_us,state FROM queue_playback").fetchone()
        paused_checkpoint=checkpoint()
        assert paused_checkpoint[0] == second_id and paused_checkpoint[2] == "Paused"
        # Playing checkpoints restore paused until explicit transport approval.
        call(player_interface,"Play")
        media_wait(lambda: property_value("PlaybackStatus").unpack()=="Playing" and property_value("Position").unpack()>1_650_000)
        call("org.mpris.MediaPlayer2","Quit")
        assert process.wait(timeout=8)==0
        playing_checkpoint=checkpoint()
        assert playing_checkpoint[2]=="Playing" and playing_checkpoint[1]>1_600_000
        process = subprocess.Popen([str(binary_dir / "jwm-music")],env=environment,stdout=log,stderr=log)
        media_wait(lambda: property_value("PlaybackStatus").unpack()=="Paused" and abs(property_value("Position").unpack()-playing_checkpoint[1])<300_000)
        # An explicit out-of-library source must preserve the queue checkpoint.
        subprocess.run([str(binary_dir / "jwm-music"),str(explicit)],env=environment,check=True,timeout=10)
        media_wait(lambda: property_value("Metadata").lookup_value("xesam:url",None).unpack()==explicit.as_uri())
        before_explicit_quit=checkpoint()
        call("org.mpris.MediaPlayer2","Quit")
        assert process.wait(timeout=8)==0
        assert checkpoint()==before_explicit_quit
        # A saved position at EOF must remain stopped instead of autoplaying.
        with sqlite3.connect(root / "state/jwm/music/library.sqlite3") as database:
            database.execute("UPDATE queue_playback SET position_us=4000000,state='Paused'")
        process=subprocess.Popen([str(binary_dir / "jwm-music")],env=environment,stdout=log,stderr=log)
        wait(lambda all_nodes:any("already at its end" in node.name for node in all_nodes))
        assert property_value("PlaybackStatus").unpack()=="Stopped"
        call("org.mpris.MediaPlayer2","Quit")
        assert process.wait(timeout=8)==0
        # Replacement of the saved source prevents unsafe restoration.
        replacement=queue_second.with_name("replacement.wav")
        replacement.write_bytes(queue_second.read_bytes())
        replacement.replace(queue_second)
        process=subprocess.Popen([str(binary_dir / "jwm-music")],env=environment,stdout=log,stderr=log)
        wait(lambda all_nodes:any("Saved queued playback unavailable" in node.name for node in all_nodes))
        assert property_value("PlaybackStatus").unpack()=="Stopped"
        assert not property_value("CanPlay").unpack()
        call("org.mpris.MediaPlayer2","Quit")
        assert process.wait(timeout=8)==0
        assert not bus.call_sync("org.freedesktop.DBus","/org/freedesktop/DBus","org.freedesktop.DBus","NameHasOwner",GLib.Variant("(s)",(destination,)),None,Gio.DBusCallFlags.NONE,3000,None).unpack()[0]
        assert all("Position" not in values[1] for name,values in signals if name == "PropertiesChanged")
        print("PASS GTK/MPRIS Previous/Next, EOS, identity-bound time/state restore, safe restart and transient-file privacy")
    finally:
        bus.signal_unsubscribe(subscription)
        if process.poll() is None:
            process.terminate()
            process.wait(timeout=5)
        log.flush()
        log.seek(0)
        for line in log:
            if line.startswith("MUSIC_TRANSPORT "):
                print(line.rstrip(),flush=True)
        log.close()
