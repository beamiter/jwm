#!/usr/bin/env python3
"""Stock GTK speech control. No claim about production Files or literal audio transcription."""
from array import array
import json
import os
import select
import socket
import socketserver
from pathlib import Path
import subprocess as sp
import sys
import threading
import time
import wave
import xml.etree.ElementTree as ET

TITLE = "Private Orca GTK control"
PHRASE = "violet meadow"
STOCK_LINE = "amber harbor"
BODY = {"alpha": "alpha compass", "beta": "beta lantern"}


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
    view = Gtk.TextView(editable=False, accepts_tab=False, monospace=True)
    view.get_buffer().set_text(STOCK_LINE)
    box.append(view)
    window.set_child(box)
    window.present()
    first.grab_focus()
    GLib.MainLoop().run()


def focused(pid, name, caret=None):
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
            if item.get_state_set().contains(Atspi.StateType.FOCUSED):
                if name == STOCK_LINE or name in BODY.values() or caret is not None:
                    iface = item.get_text_iface()
                    matched = (iface is not None and
                               Atspi.Text.get_text(iface, 0, -1) == name and
                               (caret is None or Atspi.Text.get_caret_offset(iface) == caret))
                else:
                    matched = item.get_name() == name and item.get_role() == Atspi.Role.PUSH_BUTTON
                if matched:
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


def record(root, label, duration, action=lambda: None, done=None):
    raw = root / (label + ".pcm")
    with raw.open("wb") as stream, (root / (label + "-capture.log")).open("wb") as errors:
        capture = sp.Popen(["parec", "--raw", "--device=orca_sink.monitor", "--format=s16le",
                            "--rate=16000", "--channels=1", "--latency-msec=50"], stdout=stream, stderr=errors)
        try:
            until(lambda: raw.stat().st_size >= 800, "cannot capture from private sink")
            action()
            if done is None:
                time.sleep(duration)
            else:
                deadline = time.monotonic() + duration
                while time.monotonic() < deadline and not done():
                    time.sleep(0.12)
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


class SpeechTrace(socketserver.ThreadingUnixStreamServer):
    """Unmodified forwarder for the private, synthetic Orca control only."""

    daemon_threads = True

    def __init__(self, address, upstream):
        super().__init__(str(address), SpeechTraceHandler)
        self.upstream = str(upstream)
        self.events = []
        self.lock = threading.Lock()
        self.sequence = 0

    def snapshot(self):
        with self.lock:
            return list(self.events)


class SpeechTraceHandler(socketserver.BaseRequestHandler):
    def handle(self):
        trace = self.server
        with trace.lock:
            trace.sequence += 1
            connection = trace.sequence
        with socket.socket(socket.AF_UNIX) as upstream:
            upstream.settimeout(4)
            upstream.connect(trace.upstream)
            self.request.settimeout(4)
            peers = {self.request: (upstream, "request"), upstream: (self.request, "reply")}
            pending = {peer: b"" for peer in peers}
            while True:
                ready, _, _ = select.select(list(peers), [], [], 8)
                for peer in ready:
                    data = peer.recv(8192)
                    if not data:
                        return
                    recipient, direction = peers[peer]
                    lines = (pending[peer] + data).split(b"\r\n")
                    pending[peer] = lines.pop()
                    if len(pending[peer]) > 65536:
                        raise RuntimeError("unexpectedly long SSIP line")
                    with trace.lock:
                        if len(trace.events) + len(lines) > 20000:
                            raise RuntimeError("SSIP trace limit exceeded")
                        trace.events.extend(
                            (connection, direction, time.monotonic_ns(), line.decode(errors="replace"))
                            for line in lines)
                    recipient.sendall(data)


def correlate_speech(events, phrase, start_ns):
    from collections import defaultdict
    clients = defaultdict(list)
    for connection, direction, timestamp, line in events:
        clients[connection].append((direction, timestamp, line))

    matches = []
    for connection, lines in clients.items():
        data = None
        waiting = None
        replies = []
        utterances = {}
        notifications = defaultdict(list)
        for direction, timestamp, line in lines:
            if direction == "request":
                if data is not None:
                    if line == ".":
                        waiting = (timestamp, "\n".join(data))
                        data = None
                    else:
                        data.append(line)
                elif line.upper() == "SPEAK":
                    data = []
                continue
            if len(line) < 4 or not line[:3].isdecimal():
                continue
            code, separator = int(line[:3]), line[3]
            if separator == "-":
                replies.append((code, line[4:]))
            elif separator == " ":
                fields = [field for field_code, field in replies if field_code == code]
                replies.clear()
                if code in (701, 702, 703) and fields and fields[0].isdigit():
                    notifications[int(fields[0])].append((code, timestamp))
                elif waiting and code == 225 and fields and fields[0].isdigit():
                    utterances[int(fields[0])] = waiting
                    waiting = None
                elif waiting and 300 <= code < 700:
                    waiting = None
        for message_id, (queued_after, body) in utterances.items():
            if body.startswith("<speak>"):
                try:
                    body = "".join(ET.fromstring(body).itertext())
                except ET.ParseError:
                    continue
            folded = " ".join(body.casefold().split())
            if queued_after >= start_ns and phrase.casefold() in folded:
                received = notifications[message_id]
                matches.append({"connection": connection, "id": message_id, "text": body,
                                "events": [code for code, _ in received],
                                "ordered": len(received) == 2 and
                                start_ns <= queued_after <= received[0][1] <= received[1][1]})
    return matches



def confirm_text_caret(pid, phrase, caret):
    probe = sp.run([sys.executable, str(Path(__file__).resolve()), "--caret",
                    str(pid), phrase, str(caret)], capture_output=True, text=True, timeout=4)
    return probe.returncode == 0 and probe.stdout.strip() == phrase


def wait_for_quiet(root, label):
    passed = 0
    quiet_trials = []
    for attempt in range(1, 13):
        quiet = record(root, f"{label}-quiet-{attempt}", 1.2)
        quiet_trials.append(quiet)
        passed = passed + 1 if quiet["frames"] >= 16000 and quiet["above_threshold"] < 64 else 0
        # Enforce a minimum observed settle time as well as two quiet windows.
        if passed >= 2 and attempt >= 3:
            break
    else:
        raise RuntimeError(f"{label}: focus speech did not settle; KP_Up was not sent")
    return quiet, quiet_trials


def reset_to_verified_caret(root, label, pid, phrase):
    """A real widget caret move, not a Flat Review or Find action."""
    original = run("xdotool", "getwindowfocus")
    assert original.isdecimal() and run("xdotool", "getwindowpid", original) == str(pid)
    proof = []
    for key, offset in (("Home", 0), ("End", len(phrase)), ("Home", 0)):
        assert run("xdotool", "getwindowfocus") == original
        run("xdotool", "key", "--clearmodifiers", key)
        until(lambda: confirm_text_caret(pid, phrase, offset),
              f"{label}: native {key} never produced exact focused caret {offset}")
        proof.append({"key": key, "caret": offset})
    quiet, quiet_trials = wait_for_quiet(root, label)
    assert run("xdotool", "getwindowfocus") == original and confirm_text_caret(pid, phrase, 0)
    print(json.dumps({"caret_reset": label, "pid": pid, "window": original,
                      "sequence": proof, "quiet_trials": quiet_trials}), flush=True)
    return quiet, quiet_trials


def review_current_line(root, trace, label, phrase):
    key_time = []

    def review():
        key_time.append(time.monotonic_ns())
        run("xdotool", "key", "--clearmodifiers", "KP_Up")

    def reviewed():
        exact = correlate_speech(trace.snapshot(), phrase, key_time[0])
        return any(row["events"] == [701, 702] and row["ordered"] for row in exact)

    # Do not release the native preview on a fixed timer. Escape changes
    # focus and cancels the queued full line before the dispatcher speaks it.
    capture = record(root, label, 22.0, review, done=reviewed)
    events = trace.snapshot()
    matching = correlate_speech(events, phrase, key_time[0])
    return capture, events, matching, key_time[0]


def lifecycle_command(executable, mode):
    args = [str(executable.resolve(strict=True)), "--exact",
            "index_native_name_acceptance::native_recursive_search_distinguishes_escaped_names_and_reveals_renamed_inode",
            "--ignored", "--nocapture"]
    if mode == "native":
        return args
    assert mode in ("debugger", "fatal-critical")
    gdb = ["gdb", "--nx", "--quiet", "--batch", "--return-child-result",
           "-ex", "set startup-with-shell off", "-ex", "set auto-load off",
           "-ex", "set debuginfod enabled off", "-ex", "set pagination off",
           "-ex", "set disable-randomization off", "-ex", "set print frame-arguments none"]
    if mode == "fatal-critical":
        gdb += ["-ex", "set environment G_DEBUG=fatal-criticals"]
    return gdb + ["-ex", "run", "-ex", "thread apply all bt 20", "-ex", "info sharedlibrary",
                  "--args"] + args


def verify_fixture_pid(pid, proc, executable, mode):
    assert pid.isascii() and pid.isdecimal() and int(pid) > 1
    inferior = Path("/proc") / pid
    assert (inferior / "exe").resolve(strict=True) == executable.resolve(strict=True)
    if mode == "native":
        assert int(pid) == proc.pid
    else:
        parent = next(line for line in (inferior / "status").read_text().splitlines()
                      if line.startswith("PPid:"))
        assert int(parent.split()[1]) == proc.pid
    return int(pid)


def exercise_files(root, executable, trace):
    handshake = Path(os.environ["XDG_RUNTIME_DIR"]) / "files-orca"
    handshake.mkdir(mode=0o700)
    os.environ.update(JWM_FILE_SEARCH_ORCA_HANDSHAKE=str(handshake),
                      JWM_FILE_SEARCH_PRIVATE_DISPLAY=os.environ["DISPLAY"],
                      JWM_FILE_SEARCH_PREVIEW_ATSPI="1",
                      GIO_USE_VFS="local", GIO_USE_VOLUME_MONITOR="unix")
    mode = os.environ["JWM_ORCA_LIFECYCLE_MODE"]
    with (root / "files-native.log").open("wb") as output:
        proc = sp.Popen(lifecycle_command(executable, mode), cwd="crates/jwm_files",
                        stdout=output, stderr=sp.STDOUT)
    cases = []
    fixture_pid = None
    completed_exit = False
    try:
        order = [("alpha", "beta"), ("beta", "alpha")]
        if os.environ.get("JWM_FILE_SEARCH_ORCA_ORDER") == "beta-alpha":
            order.reverse()
        print(json.dumps({"preview_order": [name for name, _ in order]}), flush=True)
        for name, other in order:
            marker = handshake / f"{name}.ready"

            def ready():
                if proc.poll() is not None:
                    raise RuntimeError(f"Files fixture exited before {name} with status {proc.returncode}")
                return marker.is_file()

            until(ready, f"Files fixture did not focus the {name} preview")
            try:
                pid, condition = marker.read_text().split()
                current_pid = verify_fixture_pid(pid, proc, executable, mode)
                assert fixture_pid is None or fixture_pid == current_pid
                fixture_pid = current_pid
                pending = os.environ["JWM_FILE_SEARCH_ORCA_PENDING_FILE"]
                assert pending in BODY
                assert condition == ("pending" if name == pending else "loaded")
                window = run("xdotool", "getwindowfocus")
                assert window.isdecimal() and run("xdotool", "getwindowpid", window) == pid
                def body_focused():
                    reply = sp.run([sys.executable, str(Path(__file__).resolve()),
                                    "--focus", pid, BODY[name]], capture_output=True,
                                   text=True, timeout=4)
                    return reply.returncode == 0 and reply.stdout.strip() == BODY[name]
                until(body_focused, f"Files {name} exact body not focused before bare review")
                bare_quiet, _ = wait_for_quiet(root, f"files-{name}-bare")
                assert run("xdotool", "getwindowfocus") == window and body_focused()
                bare_pcm, bare_events, bare_hits, bare_key = review_current_line(
                    root, trace, f"files-{name}-bare", BODY[name])
                bare_other = correlate_speech(bare_events, BODY[other], bare_key)
                bare = {"matches": bare_hits, "other": bare_other, "quiet": bare_quiet,
                        "capture": bare_pcm,
                        "expected_completed": any(x["events"] == [701, 702] and x["ordered"]
                                                  for x in bare_hits),
                        "stale_completed": any(x["events"] == [701, 702] for x in bare_other)}
                case = {"case": name, "focus_before_load": condition == "pending",
                        "bare": bare, "reset_started": True}
                cases.append(case)
                quiet, quiet_trials = reset_to_verified_caret(
                    root, f"files-{name}", fixture_pid, BODY[name])
                pcm, events, expected, key_time = review_current_line(
                    root, trace, f"files-{name}-flat", BODY[name])
                other_utterances = correlate_speech(events, BODY[other], key_time)
                confirmed = any(x["events"] == [701, 702] and x["ordered"] for x in expected)
                stale_completed = any(x["events"] == [701, 702] for x in other_utterances)
                case.update({"expected": expected, "stale": other_utterances,
                             "quiet": quiet, "quiet_trials": quiet_trials, "capture": pcm,
                             "expected_completed": confirmed,
                             "stale_completed": stale_completed})
            finally:
                (handshake / f"{name}.observed").touch()
        returncode = proc.wait(timeout=45)
        completed_exit = True
        assert returncode == 0, f"full native Files lifecycle failed, returncode={returncode}"
    finally:
        raw_exit = proc.poll()
        lifecycle = {"mode": mode, "launcher_pid": proc.pid, "fixture_pid": fixture_pid,
                     "launcher_exit": raw_exit, "wait_completed": completed_exit,
                     "native_signal": -raw_exit if mode == "native" and raw_exit is not None
                     and raw_exit < 0 else None}
        (root / "files-lifecycle.json").write_text(json.dumps(lifecycle, indent=2) + "\n")
        print(json.dumps(lifecycle), flush=True)
        terminate(proc)
        (root / "files-ssip-wire.log").write_text(
            "\n".join(json.dumps(row) for row in trace.snapshot()) + "\n")
        print((root / "files-native.log").read_text(errors="replace")[-6000:], flush=True)
        (root / "files-receipt.json").write_text(json.dumps(cases, indent=2) + "\n")
        print(json.dumps({"files_orca_cases": cases}), flush=True)
    assert len(cases) == 2 and all(row["expected_completed"] and not row["stale_completed"]
                                 and row["capture"]["above_threshold"] >= 1600 for row in cases), cases


def main(root, files=None):
    assert os.environ.get("GITHUB_ACTIONS") == "true" and os.getuid() != 0
    assert os.environ.get("JWM_ORCA_X11") == os.environ["DISPLAY"]
    assert Path(os.environ["XAUTHORITY"]).is_file() and "WAYLAND_DISPLAY" not in os.environ
    assert os.environ.get("DBUS_SESSION_BUS_ADDRESS")
    root.mkdir(parents=True, exist_ok=True)
    procs = []
    trace = None
    observer = None
    direct = None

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
        speech_service = start("speech-start", "speech-dispatcher", "--run-single", "--socket-path", str(speech),
              "--pid-file", str(runtime / "speech.pid"), "--log-dir", str(root))
        until(speech.is_socket, "private Speech Dispatcher socket did not appear")
        versions = {name: run(name, "--version").splitlines()[0]
                    for name in ("orca", "speech-dispatcher", "pulseaudio")}
        versions["gtk"] = run("dpkg-query", "-W", "-f=\x24{Version}", "libgtk-4-1")
        versions["atspi"] = run("dpkg-query", "-W", "-f=\x24{Version}", "at-spi2-core")
        import speechd
        direct_events = []
        direct = speechd.SSIPClient("jwm_stock_synthesis")
        # Keep the known-good connection open across both phases. In CI
        # the private listener refused reconnections after closing this client.
        synthesis = record(root, "direct-synthesis", 4.5, lambda: direct.speak(
            "The direct synthesis control is speaking.",
            callback=lambda event, **kwargs: direct_events.append(event)))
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
        if speech_service.poll() is not None:
            raise RuntimeError(f"private Speech Dispatcher exited with status {speech_service.returncode}")
        with socket.socket(socket.AF_UNIX) as probe_socket:
            probe_socket.settimeout(3)
            probe_socket.connect(str(speech))
        observer_path = runtime / "trace"
        trace = SpeechTrace(observer_path, speech)
        observer = threading.Thread(target=trace.serve_forever, daemon=True)
        observer.start()
        os.environ["SPEECHD_ADDRESS"] = f"unix_socket:{observer_path}"
        orca_proc = start("orca", "orca", "--enable=speech", "--disable=braille", f"--debug-file={debug}")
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
        input_time = []

        def tab():
            input_time.append(time.monotonic_ns())
            run("xdotool", "key", "--clearmodifiers", "Tab")

        active = record(root, "active", 3.5, tab)
        events = trace.snapshot()
        (root / "ssip-wire.log").write_text("\n".join(json.dumps(row) for row in events) + "\n")
        correlated = correlate_speech(events, PHRASE, input_time[0])
        focus_verified = focus_is(PHRASE)
        with debug.open("rb") as stream:
            stream.seek(offset)
            observed = stream.read().decode(errors="replace").splitlines()
        spoken_request = any("speaking" in line.lower() and PHRASE in line.lower() for line in observed)
        receipt = {"versions": versions, "x11": True, "stock_only": True, "phrase": PHRASE,
                   "speech_request_logged": spoken_request, "quiet": quiet, "quiet_trials": quiet_trials,
                   "active": active, "atspi_target_focused": focus_verified,
                   "phrase_notifications": correlated,
                   "pcm_scope": "isolated capture interval, not literal transcription"}
        (root / "receipt.json").write_text(json.dumps(receipt, indent=2) + "\n")
        print(json.dumps(receipt), flush=True)
        assert quiet["frames"] >= 16000 and quiet["above_threshold"] < 64, receipt
        assert active["frames"] >= 16000 and active["above_threshold"] >= 1600, receipt
        assert focus_verified, receipt
        # Orca debug text is version-specific; exact SSIP lifecycle is authoritative.
        assert len(correlated) == 1 and correlated[0]["events"] == [701, 702], receipt
        assert correlated[0]["ordered"], receipt
        if files is not None:
            run("xdotool", "key", "--clearmodifiers", "Tab")
            until(lambda: focus_is(STOCK_LINE), "stock GtkTextView did not receive focus")
            stock_bare_quiet, _ = wait_for_quiet(root, "stock-text-bare")
            stock_bare_pcm, _, stock_bare_hits, _ = review_current_line(
                root, trace, "stock-text-bare", STOCK_LINE)
            stock_before, _ = reset_to_verified_caret(root, "stock-text", proc.pid, STOCK_LINE)
            stock_pcm, _, stock_matches, _ = review_current_line(root, trace, "stock-text-flat", STOCK_LINE)
            stock_text = {"phrase": STOCK_LINE, "matches": stock_matches,
                          "quiet": stock_before, "capture": stock_pcm,
                          "bare": {"quiet": stock_bare_quiet, "capture": stock_bare_pcm,
                                   "matches": stock_bare_hits}}
            (root / "stock-text-receipt.json").write_text(json.dumps(stock_text, indent=2) + "\n")
            print(json.dumps({"stock_text": stock_text}), flush=True)
            assert any(x["events"] == [701, 702] and x["ordered"] for x in stock_matches), stock_text
            assert stock_pcm["above_threshold"] >= 1600, stock_text
            terminate(proc)
            exercise_files(root, files, trace)
            terminate(orca_proc)
    except Exception:
        for label in ("stock", "pulse", "orca", "speech-start"):
            log = root / (label + ".log")
            if log.is_file():
                print(f"{label}: {log.read_text(errors='replace')[-2000:]}", file=sys.stderr)
        raise
    finally:
        if direct is not None:
            direct.close()
        for proc in reversed(procs):
            terminate(proc)
        if observer is not None:
            trace.shutdown()
            observer.join(timeout=2)
        if trace is not None:
            trace.server_close()


if __name__ == "__main__":
    if sys.argv[1] == "--control":
        control()
    elif sys.argv[1] == "--focus":
        focused(int(sys.argv[2]), sys.argv[3])
    elif sys.argv[1] == "--caret":
        focused(int(sys.argv[2]), sys.argv[3], int(sys.argv[4]))
    else:
        main(Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve() if len(sys.argv) > 2 else None)
