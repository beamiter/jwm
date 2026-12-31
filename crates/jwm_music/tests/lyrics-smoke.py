#!/usr/bin/python3
"""Owned Xvfb/D-Bus acceptance for local timed/plain lyrics and source authority."""
import argparse
import os
import shutil
from pathlib import Path
import sqlite3
import subprocess
import tempfile
import time

import pyatspi
from gi.repository import Gio, GLib

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--bin-dir", type=Path)
parser.add_argument("--evidence-dir", type=Path)
args = parser.parse_args()
if args.evidence_dir:
    args.evidence_dir = args.evidence_dir.resolve()
    args.evidence_dir.mkdir(parents=True, exist_ok=True)
target = Path(os.environ.get("CARGO_TARGET_DIR", Path(__file__).resolve().parents[1] / "target"))
binaries = (args.bin_dir or target / "debug").resolve()

with tempfile.TemporaryDirectory(prefix="jwm-music-lyrics-") as temporary:
    root = Path(temporary)
    music = root / "music"
    music.mkdir()
    runtime = root / "runtime"
    runtime.mkdir(mode=0o700)
    environment = {
        **os.environ, "XDG_STATE_HOME": str(root / "state"),
        "XDG_RUNTIME_DIR": str(runtime), "XDG_CONFIG_HOME": str(root / "config"),
        "XDG_CACHE_HOME": str(root / "cache"), "GIO_USE_VFS": "local",
        "GTK_USE_PORTAL": "0", "GTK_A11Y": "atspi", "NO_AT_BRIDGE": "0", "GDK_BACKEND": "x11",
        "GST_PLUGIN_FEATURE_RANK": "pulsesink:0,alsasink:0,osssink:0,oss4sink:0,jackaudiosink:0,openalsink:0,decklinkaudiosink:0",
    }
    for name in ("PULSE_SERVER", "PIPEWIRE_REMOTE", "WAYLAND_DISPLAY", "WAYLAND_SOCKET"):
        environment.pop(name, None)

    def wave(path, title, duration=8):
        subprocess.run(["ffmpeg", "-v", "error", "-y", "-f", "lavfi", "-i",
                        "anullsrc=r=44100:cl=mono", "-t", str(duration), "-metadata", f"title={title}", str(path)], check=True)

    first = music / "song.wav"
    wave(first, "Lyrics First")
    first.with_suffix(".lrc").write_text("[ti:Ignored Sidecar Header]\n[offset:500]\n[00:00.500]ALPHA\n[00:02.500]BETA\n[00:04.500]GAMMA\n")
    plain = music / "plain.wav"
    wave(plain, "Lyrics Plain")
    plain_text = "Local plain verse\n\n第二段\n[00:01] literal plain text"
    plain.with_suffix(".txt").write_text(plain_text)
    race_one, race_two = music / "race-one.wav", music / "race-two.wav"
    for path, title, marker in [(race_one, "Race One", "STALE_SOURCE"), (race_two, "Race Two", "LATEST_SOURCE")]:
        wave(path, title)
        path.with_suffix(".lrc").write_text(f"[00:00]{marker}\n")
    queue_one, queue_two = music / "queue-one.wav", music / "queue-two.wav"
    wave(queue_one, "Queue Lyrics One", 2)
    wave(queue_two, "Queue Lyrics Two", 4)
    queue_one.with_suffix(".lrc").write_text("[00:00]QUEUE_ONE\n[00:01]QUEUE_ONE_END\n")
    queue_two.with_suffix(".lrc").write_text("[00:00]QUEUE_SECOND\n[00:01]QUEUE_SECOND_NEXT\n")
    log = (root / "app.log").open("w+")
    process = subprocess.Popen([str(binaries / "jwm-music"), str(first)], env=environment, stdout=log, stderr=log)
    bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
    destination, object_path = "org.mpris.MediaPlayer2.jwm_music", "/org/mpris/MediaPlayer2"
    player = "org.mpris.MediaPlayer2.Player"

    def call(interface, method, parameters=None):
        return bus.call_sync(destination, object_path, interface, method, parameters, None, Gio.DBusCallFlags.NONE, 3000, None)

    def prop(name):
        return call("org.freedesktop.DBus.Properties", "Get", GLib.Variant("(ss)", (player, name))).get_child_value(0).get_variant().unpack()

    def nodes():
        desktop=pyatspi.Registry.getDesktop(0)
        pending,result=[],[]
        for index in range(desktop.childCount):
            try:
                application=desktop[index]
                if application.get_process_id()==process.pid:
                    pending.append(application)
            except GLib.Error:
                pass
        while pending and len(result)<1200:
            node=pending.pop()
            try:
                node.getRoleName()
                result.append(node)
                pending.extend(node[index] for index in range(min(node.childCount,100)))
            except (GLib.Error,IndexError):
                pass
        return result

    def active_line():
        for node in nodes():
            if node.getRoleName() == "label" and node.description == "Current timed lyric":
                return node.name
        return None

    def plain_visible():
        for node in nodes():
            if node.getRoleName() in ("text", "entry"):
                try:
                    text = node.queryText().getText(0, -1)
                    if text == plain_text:
                        return True
                except Exception:
                    pass
        return False

    def wait(predicate, timeout=10):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if process.poll() is not None:
                log.flush();log.seek(0)
                raise AssertionError(f"Music exited unexpectedly ({process.returncode})\n"+log.read())
            try:
                result=predicate()
                if result:
                    return result
            except (GLib.Error, AttributeError, LookupError):
                pass
            time.sleep(0.05)
        log.flush()
        log.seek(0)
        raise AssertionError("Lyrics state not observed\n" + log.read() + "\n" + str([(node.getRoleName(), node.name, node.description) for node in nodes()]))

    def open_file(path):
        subprocess.run([str(binaries / "jwm-music"), str(path)], env=environment, check=True, timeout=10)
        wait(lambda: prop("Metadata").get("xesam:url") == path.as_uri())

    def seek(position_us):
        track = prop("Metadata")["mpris:trackid"]
        call(player, "SetPosition", GLib.Variant("(ox)", (track, position_us)))
        wait(lambda: abs(prop("Position") - position_us) < 200_000)

    def button(name):
        found=wait(lambda:next((node for node in nodes() if node.getRoleName()=="push button" and node.name==name),None))
        assert found.queryAction().doAction(0)

    def library_only(title):
        for node in nodes():
            if node.getRoleName() == "list" and node.name == "Library" and node.childCount == 1:
                return node[0].childCount == 1 and node[0][0].name.startswith(title + "\n")
        return False

    try:
        wait(lambda: active_line() == "ALPHA" and prop("PlaybackStatus") == "Playing")
        wait(lambda: prop("Metadata").get("xesam:title")=="Lyrics First")
        call(player, "Pause")
        wait(lambda: prop("PlaybackStatus") == "Paused")
        before = prop("Position")
        time.sleep(0.2)
        assert abs(prop("Position") - before) < 100_000
        assert active_line() == "ALPHA"
        seek(2_500_000)
        wait(lambda: active_line() == "BETA")
        seek(500_000)
        wait(lambda: active_line() == "ALPHA")
        seek(7_000_000)
        wait(lambda: active_line() == "GAMMA")
        replacement = first.with_suffix(".new-lrc")
        replacement.write_text("[00:00]UPDATED_ALPHA\n[00:02]UPDATED_BETA\n[00:04]UPDATED_GAMMA\n")
        replacement.replace(first.with_suffix(".lrc"))
        wait(lambda: active_line() == "UPDATED_GAMMA")
        # Admit the full 8192-cue budget through the real sidecar worker,
        # preserving paused transport and exact current/next lyric ownership.
        dense_lines = ["[00:00.000]DENSE_ALPHA", "[00:02.000]DENSE_BETA", "[00:04.000]DENSE_GAMMA"]
        for offset in range(0, 8189, 64):
            stamps = []
            for i in range(offset, min(offset + 64, 8189)):
                ms = 10_000 + i
                stamps.append(f"[00:{ms // 1000:02}.{ms % 1000:03}]")
            dense_lines.append("".join(stamps) + "合成标记")
        dense = "\n".join(dense_lines) + "\n"
        assert len(dense.encode()) < 256 * 1024
        track = prop("Metadata")["mpris:trackid"]
        replacement.write_text(dense)
        replacement.replace(first.with_suffix(".lrc"))
        wait(lambda: active_line() == "DENSE_GAMMA")
        seek(2_500_000)
        wait(lambda: active_line() == "DENSE_BETA")
        wait(lambda: any(node.getRoleName() == "label" and node.description == "Next timed lyric"
                         and node.name == "DENSE_GAMMA" for node in nodes()))
        replacement.write_text(dense + "[00:30.000]OVER_LIMIT\n")
        replacement.replace(first.with_suffix(".lrc"))
        wait(lambda: active_line() == "Local lyrics exceed 8192 cues")
        assert prop("PlaybackStatus") == "Paused" and prop("Metadata")["mpris:trackid"] == track
        assert abs(prop("Position") - 2_500_000) < 200_000
        replacement.write_text(dense)
        replacement.replace(first.with_suffix(".lrc"))
        wait(lambda: active_line() == "DENSE_BETA")
        seek(7_000_000)
        wait(lambda: active_line() == "DENSE_GAMMA")
        assert prop("PlaybackStatus") == "Paused" and prop("Metadata")["mpris:trackid"] == track
        print("PASS 8192 timed cues, 8193 refusal and atomic refresh recovery preserve exact paused source and lyric")
        # A simultaneous group preserves original/translated lines in source
        # order, ignoring empty duplicates. Crossing the 16-line budget
        # rejects the whole document; a fresh valid sidecar recovers.
        translations = [f"TRANSLATION_{index:02} 译文" for index in range(16)]
        simultaneous = "[00:06]\n" + "".join(
            f"[00:06]{line}\n[00:06]\n" for line in translations
        ) + "[00:07.500]NEXT_VERSE\n"
        replacement.write_text(simultaneous)
        replacement.replace(first.with_suffix(".lrc"))
        wait(lambda: active_line() == "\n".join(translations))
        wait(lambda: any(node.getRoleName() == "label" and node.description == "Next timed lyric"
                         and node.name == "NEXT_VERSE" for node in nodes()))
        replacement.write_text(simultaneous + "[00:06]OVER_LIMIT\n")
        replacement.replace(first.with_suffix(".lrc"))
        wait(lambda: active_line() == "Simultaneous LRC text exceeds its display budget")
        assert prop("PlaybackStatus") == "Paused" and prop("Metadata")["mpris:trackid"] == track
        assert abs(prop("Position") - 7_000_000) < 200_000
        replacement.write_text(simultaneous)
        replacement.replace(first.with_suffix(".lrc"))
        wait(lambda: active_line() == "\n".join(translations))
        assert prop("PlaybackStatus") == "Paused" and prop("Metadata")["mpris:trackid"] == track
        assert abs(prop("Position") - 7_000_000) < 200_000
        print("PASS 16 simultaneous lines in exact source order, 17th refusal and paused refresh recovery")
        first.with_suffix(".lrc").unlink()
        secret = root / "unrelated-secret"
        secret.write_text("PRIVATE_SHOULD_NEVER_RENDER")
        first.with_suffix(".lrc").symlink_to(secret)
        wait(lambda: active_line() is not None and "unavailable" in active_line())
        assert not any("PRIVATE_SHOULD_NEVER_RENDER" in node.name for node in nodes())
        first.with_suffix(".lrc").unlink()
        first.with_suffix(".lrc").write_text("[00:00]WRONG_MEDIA_LYRICS\n")
        replacement = music / "replacement.wav"
        wave(replacement, "Replaced Source")
        replacement.replace(first)
        wait(lambda: active_line() is not None and "Media source changed" in active_line())
        assert not any("WRONG_MEDIA_LYRICS" in node.name for node in nodes())
        open_file(plain)
        wait(plain_visible)
        open_file(race_one)
        open_file(race_two)
        wait(lambda: active_line() == "LATEST_SOURCE")
        time.sleep(0.2)
        assert active_line() == "LATEST_SOURCE"
        call(player,"Pause")
        wait(lambda:prop("PlaybackStatus")=="Paused")
        database = root / "state/jwm/music/library.sqlite3"
        with sqlite3.connect(database) as connection:
            assert connection.execute("SELECT count(*) FROM tracks").fetchone()[0] == 0
            assert connection.execute("SELECT count(*) FROM roots").fetchone()[0] == 0
        for command in [("add-root", str(music)), ("scan", str(music))]:
            subprocess.run([str(binaries / "jwm-music-library"), *command], env=environment, check=True, stdout=subprocess.DEVNULL)
        search=wait(lambda:next((node for node in nodes() if node.getRoleName()=="entry" and node.name=="Search music"),None))
        identifier = subprocess.check_output(["xdotool", "search", "--onlyvisible", "--name", "^JWM Music$"], text=True).splitlines()[0]
        for title, count in [("Queue Lyrics One", 1), ("Queue Lyrics Two", 2)]:
            search.queryEditableText().setTextContents(title)
            wait(lambda: library_only(title))
            subprocess.run(["xdotool", "windowfocus", "--sync", identifier, "key", "ctrl+Return"], check=True)
            def queued():
                with sqlite3.connect(database) as connection:
                    return connection.execute("SELECT count(*) FROM queue_items").fetchone()[0] == count
            wait(queued)
        button("Play queue")
        wait(lambda: prop("Metadata").get("xesam:url") == queue_one.as_uri() and active_line() == "QUEUE_ONE")
        wait(lambda: prop("Metadata").get("xesam:url") == queue_two.as_uri() and active_line() == "QUEUE_SECOND")
        call(player, "Pause")
        wait(lambda: prop("PlaybackStatus") == "Paused")
        seek(2_500_000)
        wait(lambda: active_line() == "QUEUE_SECOND_NEXT")
        with sqlite3.connect(database) as connection:
            assert connection.execute("SELECT count(*) FROM tracks WHERE path LIKE '%.lrc' OR path LIKE '%.txt'").fetchone()[0] == 0
        if args.evidence_dir and shutil.which("import"):
            identifier = subprocess.check_output(["xdotool","search","--onlyvisible","--name","^JWM Music$"],text=True).splitlines()[0]
            subprocess.run(["import","-window",identifier,str(args.evidence_dir / "lyrics.png")],check=True)
        call("org.mpris.MediaPlayer2", "Quit")
        assert process.wait(timeout=8) == 0
        print("PASS owned GTK LRC/plain, actual pause/seek, sidecar refresh/symlink/media replacement, source generation, automatic queue and privacy")
    finally:
        if process.poll() is None:
            process.terminate()
            process.wait(timeout=5)
        log.close()
