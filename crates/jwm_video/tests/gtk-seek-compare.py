#!/usr/bin/python3
"""Measure the real paused slider and direct MPRIS routes, not physical input.

Run once on a harness-owned Xvfb/D-Bus. Every measured command begins at
the same verified marked frame for its direction and is sent exactly once.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

from seek_pair_receipt import PLAN, summarize

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "scripts/knowledge-notes"))
from video_frame_witness import sample_window, verify_fixture
from video_seek_frame_receipt import observe_seek_frame


def run(binary, fixture, output):
    import pyatspi
    from gi.repository import Gio, GLib

    verify_fixture(fixture, 0)
    source_hash = hashlib.sha256(fixture.read_bytes()).hexdigest()
    with tempfile.TemporaryDirectory(prefix="jwm-video-seek-pair-") as directory:
        root = Path(directory)
        runtime = root / "runtime"
        runtime.mkdir(mode=0o700)
        env = {**os.environ, "XDG_RUNTIME_DIR": str(runtime),
               "XDG_CONFIG_HOME": str(root / "config"), "XDG_STATE_HOME": str(root / "state"),
               "XDG_CACHE_HOME": str(root / "cache"), "XDG_DATA_HOME": str(root / "data"),
               "GTK_A11Y": "atspi", "NO_AT_BRIDGE": "0", "GIO_USE_VFS": "local",
               "GTK_USE_PORTAL": "0", "GDK_BACKEND": "x11",
               "GST_PLUGIN_FEATURE_RANK": "nvh264sldec:NONE,nvh264dec:NONE"}
        for key in ("PULSE_SERVER", "PIPEWIRE_REMOTE", "WAYLAND_DISPLAY", "WAYLAND_SOCKET"):
            env.pop(key, None)
        with (root / "video.log").open("w+") as log:
            process = subprocess.Popen([str(binary), "--", str(fixture)], env=env,
                                       stdout=log, stderr=log)
            bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
            service = "org.mpris.MediaPlayer2.jwm_video"
            path = "/org/mpris/MediaPlayer2"
            player = service.rsplit(".", 1)[0] + ".Player"

            def call(dest, obj, iface, method, args=None):
                return bus.call_sync(dest, obj, iface, method, args, None,
                                     Gio.DBusCallFlags.NONE, 3000, None)

            def dbus(method, name):
                return call("org.freedesktop.DBus", "/org/freedesktop/DBus",
                            "org.freedesktop.DBus", method, GLib.Variant("(s)", (name,))).unpack()[0]

            def state(dest):
                return call(dest, path, "org.freedesktop.DBus.Properties", "GetAll",
                            GLib.Variant("(s)", (player,))).unpack()[0]

            def windows():
                result = subprocess.run(["xdotool", "search", "--onlyvisible", "--name", "^JWM Video$"],
                                        capture_output=True, text=True, timeout=2)
                return result.stdout.split() if result.returncode == 0 else []

            def wait(predicate):
                deadline = time.monotonic() + 12
                while time.monotonic() < deadline:
                    assert process.poll() is None, "Video exited"
                    try:
                        witness = predicate()
                        if witness:
                            return witness
                    except GLib.Error:
                        pass
                    time.sleep(.005)
                raise AssertionError("required exact Video state not observed")

            def find_scale():
                nodes = [pyatspi.Registry.getDesktop(0)]
                found = []
                for _ in range(1000):
                    if not nodes:
                        return found[0] if len(found) == 1 else None
                    node = nodes.pop()
                    if node is None:
                        continue
                    try:
                        if (node.get_process_id() == process.pid and node.getRoleName() == "slider"
                                and 3.9 <= node.queryValue().maximumValue <= 4.1
                                and node.getState().contains(pyatspi.STATE_SHOWING)
                                and node.getState().contains(pyatspi.STATE_SENSITIVE)):
                            found.append(node)
                        nodes.extend(node[i] for i in range(min(node.childCount, 100)))
                    except (GLib.Error, RuntimeError):
                        continue
                raise AssertionError("bounded accessibility traversal exceeded")

            receipts = []
            try:
                owner = wait(lambda: dbus("GetNameOwner", service))
                assert dbus("GetConnectionUnixProcessID", owner) == process.pid
                def single_window():
                    current = windows()
                    return current[0] if len(current) == 1 else None

                window = wait(single_window)

                def owned():
                    if (process.poll() is not None or windows() != [window]
                            or dbus("GetNameOwner", service) != owner
                            or dbus("GetConnectionUnixProcessID", owner) != process.pid):
                        return False
                    return int(subprocess.check_output(["xdotool", "getwindowpid", window],
                                                       timeout=2)) == process.pid

                def playing_state():
                    current = state(owner)
                    return current if current.get("PlaybackStatus") == "Playing" else None

                initial = wait(playing_state)
                track = initial["Metadata"]["mpris:trackid"]
                assert initial["Metadata"]["xesam:url"] == fixture.as_uri()
                call(owner, path, player, "Pause")

                def read_state():
                    current = state(owner)
                    assert current["Metadata"]["mpris:trackid"] == track
                    assert current["Metadata"]["xesam:url"] == fixture.as_uri()
                    assert current["Rate"] == 1.0
                    return current

                def seek(frame):
                    call(owner, path, player, "SetPosition",
                         GLib.Variant("(ox)", (track, frame * 40_000)))

                def observe(frame, started):
                    return wait(lambda: observe_seek_frame(
                        frame * 40_000_000, 0, started, time.monotonic_ns, owned,
                        lambda: sample_window(window), read_state=read_state))

                for index, (start, target, arm) in enumerate(PLAN):
                    seek(start)
                    observe(start, time.monotonic_ns())
                    scale = wait(find_scale).queryValue()
                    # The normal refresh must show the exact starting value.
                    wait(lambda: abs(scale.currentValue - start / 25) < .000001)
                    assert owned()
                    started = time.monotonic_ns()
                    if arm == "scale":
                        scale.currentValue = target / 25
                    else:
                        seek(target)
                    dispatch = time.monotonic_ns()
                    proof = observe(target, started)
                    verified = time.monotonic_ns()
                    row = dict(index=index, start_frame=start, target_frame=target,
                               arm=arm, observed_frame=proof["frame"], source=proof["source"],
                               position_us=target * 40_000, paused=True, same_track=True,
                               same_window=True, dispatch_ms=(dispatch-started)/1e6,
                               sample_start_ms=proof["sample_start_ns_after_seek"]/1e6,
                               sample_end_ms=proof["sample_end_ns_after_seek"]/1e6,
                               verified_ms=(verified-started)/1e6)
                    receipts.append(row)
                    print(json.dumps(row), flush=True)
                call(owner, path, service.rsplit(".", 1)[0], "Quit")
                assert process.wait(timeout=5) == 0
                assert hashlib.sha256(fixture.read_bytes()).hexdigest() == source_hash
                report = dict(scope="native X11 observed pixels and exact MPRIS position; "
                                    "AT-SPI slider versus direct MPRIS, not physical input or first paint",
                              source_sha256=source_hash,
                              binary_sha256=hashlib.sha256(binary.read_bytes()).hexdigest(),
                              receipts=receipts, summary=summarize(receipts))
                with output.open("x") as stream:
                    json.dump(report, stream, indent=2)
                print(json.dumps(report["summary"]), flush=True)
            finally:
                if process.poll() is None:
                    process.terminate()
                    process.wait(timeout=5)
                log.flush()
                log.seek(0)
                print(log.read()[-8000:], file=sys.stderr)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--fixture", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    run(args.binary.resolve(), args.fixture.resolve(), args.output.resolve())
