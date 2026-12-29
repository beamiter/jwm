#!/usr/bin/env python3
"""Exercise Notes voice capture on private X11 with a synthetic recorder.

Uses disposable D-Bus/Xvfb/XDG directories and never opens a microphone or
starts audio playback. Requires an accessibility-enabled jwm-notes binary.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time
import wave

MOCK = r'''#!/usr/bin/python3
import json, os, pathlib, signal, sys, time, wave
root = pathlib.Path(os.environ["JWM_VOICE_FIXTURE_ROOT"]).resolve()
args = sys.argv[1:]
if "pulse" not in args:
    # Decoder calls have no role in the recording persistence witness.
    sys.exit(1)
output = pathlib.Path(args[-1]).resolve()
if not output.is_relative_to(root / "tmp"):
    sys.exit(2)
receipt = root / "recorder.jsonl"
def log(event):
    with receipt.open("a") as stream:
        stream.write(json.dumps({"event": event, "pid": os.getpid(), "output": str(output)}) + "\n")
stopped = False
def stop(*_):
    global stopped
    stopped = True
signal.signal(signal.SIGINT, stop)
signal.signal(signal.SIGTERM, stop)
with wave.open(str(output), "wb") as stream:
    stream.setnchannels(1)
    stream.setsampwidth(2)
    stream.setframerate(16000)
    stream.writeframes(b"\0" * 6400)
    log("started")
    while not stopped:
        time.sleep(.02)
log("stopped")
'''


def command(*args):
    return subprocess.run(args, check=True, capture_output=True, text=True, timeout=5).stdout.strip()


def wait_for(check, stage, seconds=10):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        value = check()
        if value:
            return value
        time.sleep(.04)
    raise RuntimeError(f"timed out waiting for {stage}")


def worker(binary, root):
    import gi
    gi.require_version("Atspi", "2.0")
    from gi.repository import Atspi, Gio, GLib
    Atspi.init()
    Atspi.set_timeout(1000, 2000)
    bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
    bus.call_sync("org.a11y.Bus", "/org/a11y/bus", "org.freedesktop.DBus.Properties", "Set",
                  GLib.Variant("(ssv)", ("org.a11y.Status", "ScreenReaderEnabled", GLib.Variant("b", True))),
                  None, Gio.DBusCallFlags.NONE, 3000, None)
    notebook = root / "notebook"
    notebook.mkdir(mode=0o700)
    note = notebook / "voice.md"
    initial = "# Voice fixture\n\n"
    note.write_text(initial)
    log = (root / "notes.log").open("w")
    app = subprocess.Popen([str(binary), "--notebook", str(notebook), "--", str(note)],
                           stdin=subprocess.DEVNULL, stdout=log, stderr=log)

    def tree():
        desktop = Atspi.get_desktop(0)
        desktop.clear_cache()
        todo = [desktop.get_child_at_index(i) for i in range(desktop.get_child_count())]
        target = next((item for item in todo if item and item.get_process_id() == app.pid), None)
        if target is None:
            return []
        todo, nodes = [target], []
        while todo:
            item = todo.pop()
            try:
                item.clear_cache()
                nodes.append((item.get_name(), item.get_role(), item))
                count = item.get_child_count()
                if count < 0 or count > 256:
                    continue
                todo.extend(item.get_child_at_index(i) for i in range(count))
                todo = [item for item in todo if item]
            except GLib.Error:
                continue
            if len(nodes) > 256:
                raise RuntimeError("unexpected accessibility tree size")
        return nodes

    def named(label):
        return next((node for name, _, node in tree() if name == label), None)

    def recordings():
        receipt = root / "recorder.jsonl"
        return [json.loads(line) for line in receipt.read_text().splitlines()] if receipt.exists() else []

    def press(*keys):
        if command("xdotool", "getwindowfocus") != window:
            raise RuntimeError("owned Notes window lost focus")
        command("xdotool", "key", "--clearmodifiers", *keys)

    def type_text(text):
        command("xdotool", "type", "--clearmodifiers", "--delay", "0", text)

    report = {"microphone": "synthetic WAV only", "backend": "private Xvfb X11"}
    try:
        window = wait_for(lambda: command("xdotool", "search", "--onlyvisible", "--pid", str(app.pid)).splitlines()[0]
                          if app.poll() is None and subprocess.run(["xdotool", "search", "--onlyvisible", "--pid", str(app.pid)], capture_output=True).returncode == 0 else None,
                          "Notes window")
        command("xdotool", "windowfocus", "--sync", window)
        wait_for(lambda: named("备忘录正文"), "accessible editor")
        press("ctrl+End")
        press("ctrl+shift+r")
        wait_for(lambda: named("录制语音便签"), "recording dialog")
        wait_for(lambda: len([item for item in recordings() if item["event"] == "started"]) == 1, "synthetic recorder start")
        if note.read_text() != initial:
            raise RuntimeError("starting recording changed note bytes")
        if named("备忘录正文"):
            raise RuntimeError("editor remained exposed through recording modal")
        press("Return")
        wait_for(lambda: re.search(r"\]\(<?(\.jwm-attachments/[0-9a-f]{64})>?\)", note.read_text()), "saved voice attachment")
        saved = note.read_text()
        if not saved.startswith(initial):
            raise RuntimeError("recording import changed the original note prefix")
        relative = re.search(r"\]\(<?(\.jwm-attachments/[0-9a-f]{64})>?\)", saved).group(1)
        attachment = notebook / relative
        with wave.open(str(attachment), "rb") as audio:
            if (audio.getnchannels(), audio.getsampwidth(), audio.getframerate(), audio.getnframes()) != (1, 2, 16000, 3200):
                raise RuntimeError("imported WAV does not match synthetic source")
            if audio.readframes(audio.getnframes()) != b"\0" * 6400:
                raise RuntimeError("imported WAV sample bytes changed")
        if attachment.name != hashlib.sha256(attachment.read_bytes()).hexdigest():
            raise RuntimeError("attachment path does not match its content digest")
        wait_for(lambda: named("备忘录正文"), "editor after saved recording")
        if any(Path(item["output"]).exists() for item in recordings()):
            raise RuntimeError("saved recording temporary file was not cleaned")
        press("End")
        type_text(" AFTER_VOICE")
        press("ctrl+s")
        wait_for(lambda: "AFTER_VOICE" in note.read_text(), "editing after recording")
        report["start_stop_save_edit"] = "passed"

        # Reopen the inserted attachment from its actual Markdown link.
        press("ctrl+Home", "Down", "Down", "Home", "Right", "Right")
        press("ctrl+Return")
        wait_for(lambda: named("语音 / 音频"), "recorded voice media preview")
        if not named("播放"):
            # Labels can include the shortcut in the native media footer.
            if not any("播放" in name for name, _, _ in tree()):
                raise RuntimeError("voice preview has no playback control")
        press("Escape")
        wait_for(lambda: named("备忘录正文"), "editor after voice preview")
        report["attachment_reopen"] = "passed"

        before_cancel = note.read_bytes()
        objects_before = sorted(path.name for path in (notebook / ".jwm-attachments").iterdir())
        press("ctrl+End", "ctrl+shift+r")
        wait_for(lambda: len([item for item in recordings() if item["event"] == "started"]) == 2, "second synthetic recorder")
        wait_for(lambda: named("录制语音便签"), "second recording dialog")
        second_pid = [item["pid"] for item in recordings() if item["event"] == "started"][-1]
        press("Escape")
        wait_for(lambda: named("备忘录正文"), "editor after cancelled recording")
        wait_for(lambda: not Path(f"/proc/{second_pid}").exists(), "cancelled recorder exit")
        if note.read_bytes() != before_cancel:
            raise RuntimeError("cancelled recording changed note bytes")
        if sorted(path.name for path in (notebook / ".jwm-attachments").iterdir()) != objects_before:
            raise RuntimeError("cancelled recording imported an attachment")
        if any(Path(item["output"]).exists() for item in recordings()):
            raise RuntimeError("cancelled recording left a temporary file")
        type_text(" AFTER_CANCEL")
        press("ctrl+s")
        wait_for(lambda: "AFTER_CANCEL" in note.read_text(), "editing after cancellation")
        report["escape_cancel_cleanup_edit"] = "passed"
        report["outcome"] = "passed"
        (root / "result.json").write_text(json.dumps(report, indent=2) + "\n")
        print(json.dumps(report, ensure_ascii=False))
    finally:
        app.terminate()
        try:
            app.wait(timeout=5)
        except subprocess.TimeoutExpired:
            app.kill()
            app.wait(timeout=5)
        log.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("target/native-apps/debug/jwm-notes"))
    parser.add_argument("--artifacts", type=Path, help="retain isolated evidence in a new directory")
    parser.add_argument("--worker-root", type=Path, help=argparse.SUPPRESS)
    args = parser.parse_args()
    binary = args.binary.resolve()
    if args.worker_root:
        worker(binary, args.worker_root)
        return
    if not binary.is_file():
        parser.error(f"binary is missing: {binary}")
    for tool in ("dbus-run-session", "xvfb-run", "xdotool"):
        if shutil.which(tool) is None:
            parser.error(f"required tool is missing: {tool}")
    temporary = tempfile.TemporaryDirectory(prefix="jwm-notes-voice-") if args.artifacts is None else None
    root = Path(temporary.name) if temporary else args.artifacts.resolve()
    if not temporary:
        root.mkdir(mode=0o700, parents=False, exist_ok=False)
    for name in ("home", "config", "cache", "data", "state", "runtime", "tmp", "bin"):
        (root / name).mkdir(mode=0o700)
    mock = root / "bin" / "ffmpeg"
    mock.write_text(MOCK)
    mock.chmod(0o700)
    # Deny other capture and playback tools in this invocation as well.
    for name in ("arecord", "ffplay"):
        path = root / "bin" / name
        path.write_text("#!/bin/sh\nexit 99\n")
        path.chmod(0o700)
    env = os.environ.copy()
    for name in ("DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "DBUS_SESSION_BUS_ADDRESS", "AT_SPI_BUS_ADDRESS", "NO_AT_BRIDGE", "GTK_A11Y", "XAUTHORITY"):
        env.pop(name, None)
    env.update(HOME=str(root / "home"), XDG_CONFIG_HOME=str(root / "config"),
               XDG_CACHE_HOME=str(root / "cache"), XDG_DATA_HOME=str(root / "data"),
               XDG_STATE_HOME=str(root / "state"), XDG_RUNTIME_DIR=str(root / "runtime"),
               TMPDIR=str(root / "tmp"), PATH=str(root / "bin") + os.pathsep + env.get("PATH", ""),
               LANG="C.UTF-8", LC_ALL="C.UTF-8", WINIT_UNIX_BACKEND="x11",
               XDG_SESSION_TYPE="x11", GSETTINGS_BACKEND="memory", JWM_VOICE_FIXTURE_ROOT=str(root))
    try:
        subprocess.run(["dbus-run-session", "--", "xvfb-run", "-a", "-s", "-screen 0 1280x900x24 -nolisten tcp -noreset",
                        "/usr/bin/python3", str(Path(__file__).resolve()), "--binary", str(binary), "--worker-root", str(root)],
                       env=env, check=True, timeout=90)
    finally:
        if temporary:
            temporary.cleanup()


if __name__ == "__main__":
    main()
