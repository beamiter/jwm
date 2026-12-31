#!/usr/bin/python3
"""Owned GTK/MPRIS acceptance for typed command search and guarded action dispatch."""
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
with tempfile.TemporaryDirectory(prefix="jwm-music-commands-") as temporary:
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
        # Without a window manager X11 can leave focus on the root window
        # after either confirming or cancelling a palette action.
        wait(lambda: not any(node.getRoleName() == "dialog" for node in nodes()))
        subprocess.run(["xdotool", "windowfocus", "--sync", window], check=True, timeout=3)
        activate_button(name, nodes, wait, process.pid)

    def status_contains(text):
        return any(node.getRoleName() == "label" and text in node.name for node in nodes())

    def choose_mode(index):
        button(["Off","Track","Album"][index])

    def key(chord):
        subprocess.run(["xdotool", "key", "--clearmodifiers", chord], check=True)

    def close_effects():
        key("Escape")
        # The popover can still own the keyboard as it closes on X11.
        wait(lambda: not status_contains("Bass (100 Hz)"))

    def palette(query):
        subprocess.run(["xdotool", "windowfocus", "--sync", window], check=True)
        key("ctrl+k")
        wait(lambda: any(node.name == "Search commands" and node.getState().contains(pyatspi.STATE_FOCUSED) for node in nodes()))
        subprocess.run(["xdotool", "type", "--clearmodifiers", "--delay", "10", query], check=True)

    try:
        wait(lambda: prop("PlaybackStatus") == "Playing")
        window = subprocess.check_output(["xdotool", "search", "--onlyvisible", "--pid", str(process.pid), "--name", "JWM Music"], text=True).splitlines()[0]
        subprocess.run(["xdotool", "windowfocus", "--sync", window], check=True)
        palette("halt")
        key("Escape")
        wait(lambda: not any(node.getRoleName() == "dialog" for node in nodes()))
        assert prop("PlaybackStatus") == "Playing"
        palette("Next queued track")
        wait(lambda: status_contains("No matching commands"))
        key("Return")
        assert prop("PlaybackStatus") == "Playing"
        assert any(node.getRoleName() == "dialog" for node in nodes())
        key("Escape")
        palette("halt")
        key("Return")
        wait(lambda: prop("PlaybackStatus") == "Stopped")
        palette("resume")
        key("Return")
        wait(lambda: prop("PlaybackStatus") == "Playing")
        palette("Show audio effects")
        key("Return")
        sliders = wait(lambda: [node for node in nodes() if node.getRoleName() == "slider" and node.queryValue().minimumValue == -24 and node.queryValue().maximumValue == 12])
        bass = wait(lambda: slider_labeled(sliders, "Bass (100 Hz)"))
        bass.queryValue().currentValue = 6.0
        wait(lambda: bass.queryValue().currentValue == 6.0)
        close_effects()
        palette("Reset audio effects")
        key("Escape")
        button("Audio effects")
        sliders = wait(lambda: [node for node in nodes() if node.getRoleName() == "slider" and node.queryValue().minimumValue == -24])
        assert any(node.queryValue().currentValue == 6.0 for node in sliders)
        close_effects()
        palette("Reset audio effects")
        key("Return")
        button("Audio effects")
        sliders = wait(lambda: [node for node in nodes() if node.getRoleName() == "slider" and node.queryValue().minimumValue == -24])
        assert all(node.queryValue().currentValue == 0 for node in sliders)
        close_effects()
        palette("Search music library")
        key("Return")
        wait(lambda: not any(node.getRoleName() == "dialog" for node in nodes()))
        # With no window manager, restore the X11 window focus after closing the
        # palette. The command must still choose the receiving GTK widget.
        subprocess.run(["xdotool", "windowfocus", "--sync", window], check=True)
        wait(lambda: any(
            node.getRoleName() == "entry" and node.name == "Search music"
            and node.getState().contains(pyatspi.STATE_FOCUSED)
            for node in nodes()
        ))
        call("org.mpris.MediaPlayer2", "Quit")
        assert process.wait(timeout=8) == 0
        print("PASS Music Ctrl+K typed keyword search, Return transport/effects actions, Escape cancellation, and library focus")
    finally:
        if process.poll() is None:
            process.terminate()
            process.wait(timeout=5)
        log.close()
