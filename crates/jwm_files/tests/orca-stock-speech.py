#!/usr/bin/env python3
"""Stock GTK speech control. No claim about production Files or literal audio transcription."""
from array import array
import json
import os
from pathlib import Path
import subprocess as sp
import sys
import time
import wave

TITLE = "Private Orca GTK control"
PHRASE = "violet meadow"


def control():
    import gi
    gi.require_version("Gtk", "4.0")
    from gi.repository import GLib, Gtk
    Gtk.init()
    window = Gtk.Window(title=TITLE)
    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
    first = Gtk.Button(label="First button")
    box.append(first)
    box.append(Gtk.Button(label=PHRASE))
    window.set_child(box)
    window.present()
    first.grab_focus()
    GLib.MainLoop().run()


def focused(pid, name):
    import gi
    gi.require_version("Atspi", "2.0")
    from gi.repository import Atspi
    assert Atspi.init() == 0
    Atspi.set_timeout(750, 1000)
    desktop = Atspi.get_desktop(0)
    for i in range(desktop.get_child_count()):
        app = desktop.get_child_at_index(i)
        if app is None or app.get_process_id() != pid:
            continue
        stack = [app]
        for _ in range(100):
            if not stack:
                break
            item = stack.pop()
            if (item.get_name() == name and item.get_role() == Atspi.Role.PUSH_BUTTON
                    and item.get_state_set().contains(Atspi.StateType.FOCUSED)):
                print(name, flush=True)
                return
            stack.extend(child for i in range(item.get_child_count())
                         if (child := item.get_child_at_index(i)) is not None)
    raise SystemExit(1)


def run(*args, timeout=8):
    return sp.check_output(args, text=True, timeout=timeout).strip()


def until(predicate, failure):
    deadline = time.monotonic() + 12
    while time.monotonic() < deadline:
        if predicate():
            return
        time.sleep(0.1)
    raise RuntimeError(failure)


def terminate(proc):
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=4)
        except sp.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=4)


def record(root, label, duration, action=lambda: None):
    raw = root / (label + ".pcm")
    with raw.open("wb") as stream, (root / (label + "-capture.log")).open("wb") as errors:
        capture = sp.Popen(["parec", "--raw", "--device=orca_sink.monitor", "--format=s16le",
                            "--rate=16000", "--channels=1", "--latency-msec=50"], stdout=stream, stderr=errors)
        try:
            until(lambda: raw.stat().st_size >= 800, "cannot capture from private sink")
            action()
            time.sleep(duration)
        finally:
            terminate(capture)
    data = raw.read_bytes()
    data = data[:len(data) & ~1]
    with wave.open(str(root / (label + ".wav")), "wb") as output:
        output.setparams((1, 2, 16000, 0, "NONE", "not compressed"))
        output.writeframes(data)
    pcm = array("h")
    pcm.frombytes(data)
    if sys.byteorder != "little":
        pcm.byteswap()
    return {"frames": len(pcm), "peak": max((abs(x) for x in pcm), default=0),
            "above_threshold": sum(abs(x) >= 256 for x in pcm)}


def main(root):
    assert os.environ.get("GITHUB_ACTIONS") == "true" and os.getuid() != 0
    assert os.environ.get("JWM_ORCA_X11") == os.environ["DISPLAY"]
    assert Path(os.environ["XAUTHORITY"]).is_file() and "WAYLAND_DISPLAY" not in os.environ
    assert os.environ.get("DBUS_SESSION_BUS_ADDRESS")
    root.mkdir(parents=True, exist_ok=True)
    procs = []

    def start(label, *args):
        with (root / (label + ".log")).open("wb") as output:
            proc = sp.Popen(args, stdout=output, stderr=sp.STDOUT)
        procs.append(proc)
        return proc

    try:
        runtime = Path(os.environ["XDG_RUNTIME_DIR"])
        pulse, speech = runtime / "audio", runtime / "speech"
        os.environ.update(PULSE_SERVER=f"unix:{pulse}", PULSE_SINK="orca_sink",
                          SPEECHD_ADDRESS=f"unix_socket:{speech}")
        start("pulse", "pulseaudio", "-n", "--daemonize=no", "--use-pid-file=no", "--exit-idle-time=-1",
              f"--load=module-native-protocol-unix socket={pulse}", "--load=module-null-sink sink_name=orca_sink")
        until(pulse.is_socket, "private PulseAudio socket did not appear")
        assert "orca_sink.monitor" in run("pactl", "list", "short", "sources")
        run("gdbus", "call", "--session", "--dest", "org.a11y.Bus", "--object-path", "/org/a11y/bus",
            "--method", "org.freedesktop.DBus.Properties.Set", "org.a11y.Status", "ScreenReaderEnabled", "<true>")
        start("speech-start", "speech-dispatcher", "--run-single", "--socket-path", str(speech),
              "--pid-file", str(runtime / "speech.pid"), "--log-dir", str(root))
        until(speech.is_socket, "private Speech Dispatcher socket did not appear")
        versions = {name: run(name, "--version").splitlines()[0]
                    for name in ("orca", "speech-dispatcher", "pulseaudio")}
        import speechd
        direct_events = []
        direct = speechd.SSIPClient("jwm_stock_synthesis")
        try:
            synthesis = record(root, "direct-synthesis", 4.5, lambda: direct.speak(
                "The direct synthesis control is speaking.",
                callback=lambda event, **kwargs: direct_events.append(event)))
        finally:
            direct.close()
        direct_receipt = {"versions": versions, "events": direct_events, "sink": synthesis}
        (root / "direct-synthesis.json").write_text(json.dumps(direct_receipt, indent=2) + "\n")
        print(json.dumps(direct_receipt), flush=True)
        assert direct_events[:2] == ["begin", "end"], direct_receipt
        assert synthesis["above_threshold"] >= 1600, direct_receipt

        script = str(Path(__file__).resolve())
        proc = start("stock", sys.executable, script, "--control")
        windows = []

        def control_mapped():
            if proc.poll() is not None:
                raise RuntimeError(f"stock GTK exited with status {proc.returncode}")
            query = sp.run(["xdotool", "search", "--all", "--onlyvisible", "--pid", str(proc.pid),
                            "--name", f"^{TITLE}$"], capture_output=True, text=True, timeout=3)
            windows[:] = query.stdout.splitlines()
            return len(windows) == 1

        until(control_mapped, "the stock GTK control did not map exactly one owned window")
        window, = windows
        assert window.isdecimal() and run("xdotool", "getwindowpid", window) == str(proc.pid)
        run("xdotool", "windowfocus", "--sync", window)

        def focus_is(name):
            probe = sp.run([sys.executable, script, "--focus", str(proc.pid), name],
                           capture_output=True, text=True, timeout=4)
            return probe.returncode == 0 and probe.stdout.strip() == name

        until(lambda: focus_is("First button"), "independent AT-SPI did not observe initial focus")
        debug = root / "orca-debug.log"
        start("orca", "orca", "--enable=speech", "--disable=braille", f"--debug-file={debug}")
        until(debug.is_file, "Orca did not create its debug trace")
        time.sleep(3)
        # Orca can still be reading the initial window even several seconds
        # after focus. Observe a complete quiet window before injecting Tab.
        quiet_trials = []
        for i in range(1, 9):
            quiet = record(root, f"quiet-{i}", 1.2)
            quiet_trials.append(quiet)
            if quiet["frames"] >= 16000 and quiet["above_threshold"] < 64:
                break
        else:
            raise RuntimeError(f"stock desktop never reached audible quiet: {quiet_trials}")
        offset = debug.stat().st_size
        active = record(root, "active", 3.5, lambda: run("xdotool", "key", "--clearmodifiers", "Tab"))
        focus_verified = focus_is(PHRASE)
        with debug.open("rb") as stream:
            stream.seek(offset)
            observed = stream.read().decode(errors="replace").splitlines()
        spoken_request = any("speaking" in line.lower() and PHRASE in line.lower() for line in observed)
        receipt = {"versions": versions, "x11": True, "stock_only": True, "phrase": PHRASE,
                   "speech_request_logged": spoken_request, "quiet": quiet, "quiet_trials": quiet_trials,
                   "active": active, "atspi_target_focused": focus_verified,
                   "utterance_audio_correlation": "not established"}
        (root / "receipt.json").write_text(json.dumps(receipt, indent=2) + "\n")
        print(json.dumps(receipt), flush=True)
        assert quiet["frames"] >= 16000 and quiet["above_threshold"] < 64, receipt
        assert active["frames"] >= 16000 and active["above_threshold"] >= 1600, receipt
        assert focus_verified, receipt
        assert spoken_request, receipt
    except Exception:
        for label in ("stock", "pulse", "orca", "speech-start"):
            log = root / (label + ".log")
            if log.is_file():
                print(f"{label}: {log.read_text(errors='replace')[-2000:]}", file=sys.stderr)
        raise
    finally:
        for proc in reversed(procs):
            terminate(proc)


if __name__ == "__main__":
    if sys.argv[1] == "--control":
        control()
    elif sys.argv[1] == "--focus":
        focused(int(sys.argv[2]), sys.argv[3])
    else:
        main(Path(sys.argv[1]).resolve())
