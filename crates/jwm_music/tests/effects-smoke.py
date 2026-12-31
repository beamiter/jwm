#!/usr/bin/python3
"""Owned GTK/MPRIS acceptance for neutral defaults, real RG tags and EQ controls."""
import argparse
import os
from pathlib import Path
import subprocess
import tempfile
import time

import pyatspi
from gi.repository import Gio, GLib
from gtk_controls import activate_button, slider_labeled

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--bin-dir", type=Path)
args = parser.parse_args()
target = Path(os.environ.get("CARGO_TARGET_DIR", Path(__file__).resolve().parents[1] / "target"))
binaries = (args.bin_dir or target / "debug").resolve()
with tempfile.TemporaryDirectory(prefix="jwm-music-effects-") as temporary:
    root = Path(temporary)
    runtime = root / "runtime"
    runtime.mkdir(mode=0o700)
    environment = {**os.environ, "XDG_STATE_HOME": str(root / "state"), "XDG_RUNTIME_DIR": str(runtime),
                   "XDG_CONFIG_HOME": str(root / "config"), "XDG_CACHE_HOME": str(root / "cache"),
                   "GIO_USE_VFS": "local", "GTK_USE_PORTAL": "0", "GTK_A11Y": "atspi", "NO_AT_BRIDGE": "0", "GDK_BACKEND": "x11",
                   "GST_PLUGIN_FEATURE_RANK": "pulsesink:0,alsasink:0,osssink:0,oss4sink:0,jackaudiosink:0,openalsink:0,decklinkaudiosink:0"}
    for name in ("PULSE_SERVER", "PIPEWIRE_REMOTE", "WAYLAND_DISPLAY", "WAYLAND_SOCKET"):
        environment.pop(name, None)
    tagged, plain = root / "tagged.flac", root / "plain.wav"
    for path, tags in [(tagged, True), (plain, False)]:
        command = ["ffmpeg", "-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i", "anullsrc=r=44100:cl=mono", "-t", "20"]
        if tags:
            command += ["-metadata", "REPLAYGAIN_TRACK_GAIN=-6.0206 dB", "-metadata", "REPLAYGAIN_ALBUM_GAIN=-12.0412 dB", "-metadata", "REPLAYGAIN_TRACK_PEAK=0.125"]
        subprocess.run([*command, str(path)], check=True)
    log = (root / "app.log").open("w+")
    process = subprocess.Popen([str(binaries / "jwm-music"), str(tagged)], env=environment, stdout=log, stderr=log)
    bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
    destination, object_path = "org.mpris.MediaPlayer2.jwm_music", "/org/mpris/MediaPlayer2"
    player = "org.mpris.MediaPlayer2.Player"

    def call(interface, method, parameters=None):
        return bus.call_sync(destination, object_path, interface, method, parameters, None, Gio.DBusCallFlags.NONE, 3000, None)

    def prop(name):
        return call("org.freedesktop.DBus.Properties", "Get", GLib.Variant("(ss)", (player, name))).get_child_value(0).get_variant().unpack()

    def nodes():
        desktop, pending, result = pyatspi.Registry.getDesktop(0), [], []
        for index in range(desktop.childCount):
            try:
                application = desktop[index]
                if application.get_process_id() == process.pid:
                    pending.append(application)
            except GLib.Error:
                pass
        while pending and len(result) < 1000:
            node = pending.pop()
            try:
                node.getRoleName()
                result.append(node)
                pending.extend(node[index] for index in range(min(node.childCount, 100)))
            except (GLib.Error, IndexError):
                pass
        return result

    def wait(predicate):
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            if process.poll() is not None:
                break
            try:
                value = predicate()
                if value:
                    return value
            except (GLib.Error, AttributeError, LookupError):
                pass
            time.sleep(0.05)
        log.flush()
        log.seek(0)
        raise AssertionError("Effects state not observed\n" + log.read() + "\n" + str([(node.getRoleName(), node.name, node.description) for node in nodes()]))

    def button(name):
        activate_button(name, nodes, wait, process.pid)

    def status_contains(text):
        return any(node.getRoleName() == "label" and text in node.name for node in nodes())

    def choose_mode(index):
        button(["Off","Track","Album"][index])

    def focus_reset():
        def focused():
            return next((node for node in nodes()
                         if node.getState().contains(pyatspi.STATE_FOCUSED)), None)

        # Keyboard traversal must bring the last action into the visible
        # viewport, including when a short display forces vertical scrolling.
        for _ in range(12):
            before = wait(focused)
            if before.name == "Reset audio effects":
                return
            subprocess.run(["xdotool", "key", "--clearmodifiers", "Tab"], check=True, timeout=3)
            wait(lambda: (after := focused()) is not None and after != before)
        raise AssertionError("Reset audio effects was unreachable by keyboard")

    try:
        wait(lambda: prop("PlaybackStatus") == "Playing")
        call(player, "Pause")
        wait(lambda: prop("PlaybackStatus") == "Paused")
        button("Audio effects")
        wait(lambda: status_contains("Neutral"))
        sliders = wait(lambda: [node for node in nodes() if node.getRoleName() == "slider" and node.queryValue().minimumValue == -24 and node.queryValue().maximumValue == 12])
        assert len(sliders) == 3
        assert all(node.queryValue().currentValue == 0 for node in sliders)
        choose_mode(1)
        wait(lambda: status_contains("Track gain -6.0 dB"))
        call("org.freedesktop.DBus.Properties", "Set", GLib.Variant("(ssv)", (player, "Volume", GLib.Variant("d", 0.4))))
        bass = wait(lambda: slider_labeled(sliders, "Bass (100 Hz)"))
        bass.queryValue().currentValue = 6.0
        wait(lambda: bass.queryValue().currentValue == 6.0)
        assert abs(prop("Volume") - 0.4) < 0.001
        choose_mode(2)
        wait(lambda: status_contains("Album gain -12.0 dB"))
        focus_reset()
        button("Reset audio effects")
        wait(lambda: status_contains("Neutral"))
        assert all(node.queryValue().currentValue == 0 for node in sliders)
        assert abs(prop("Volume") - 0.4) < 0.001
        choose_mode(1)
        wait(lambda: status_contains("Track gain -6.0 dB"))
        subprocess.run([str(binaries / "jwm-music"), str(plain)], env=environment, check=True, timeout=10)
        wait(lambda: prop("Metadata").get("xesam:url") == plain.as_uri())
        wait(lambda: status_contains("ReplayGain unavailable for this track"))
        assert abs(prop("Volume") - 0.4) < 0.001
        call("org.mpris.MediaPlayer2", "Quit")
        assert process.wait(timeout=8) == 0
        print("PASS owned GTK neutral effects, Track/Album real tags, EQ controls/reset, missing-tag reset and independent MPRIS volume")
    finally:
        if process.poll() is None:
            process.terminate()
            process.wait(timeout=5)
        log.close()
