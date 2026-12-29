#!/usr/bin/env python3
"""Verify inline voice/video cards using private Xvfb, D-Bus and local fixtures.

Only silent WAV data and a solid-color video are generated. The test never
starts playback or opens a microphone. Screenshots and a receipt can be retained.
"""
import argparse
import io
import json
import os
from pathlib import Path
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import time
import wave

ROOT = Path(__file__).resolve().parents[1]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, default=ROOT / "target/native-apps/debug")
    parser.add_argument("--evidence-dir", type=Path)
    parser.add_argument("--under-bus", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    binary = args.bin_dir.resolve() / "jwm-notes"
    if not binary.is_file():
        parser.error(f"Missing Notes binary {binary}")
    for tool in ("dbus-run-session", "Xvfb", "xdotool", "xprop", "import", "ffmpeg", "ffprobe"):
        if not shutil.which(tool):
            parser.error(f"Required tool unavailable {tool}")
    evidence = (args.evidence_dir or Path(tempfile.mkdtemp(prefix="jwm-notes-cards-evidence-"))).resolve()
    evidence.mkdir(parents=True, exist_ok=True)
    if not args.under_bus:
        with tempfile.TemporaryDirectory(prefix="jwm-notes-cards-bus-") as directory:
            env = dict(os.environ, GIO_USE_VFS="local", JWM_APP_THEME="standalone")
            for key in ("DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "DBUS_SESSION_BUS_ADDRESS", "AT_SPI_BUS_ADDRESS"):
                env.pop(key, None)
            for key in ("HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_CONFIG_HOME", "XDG_STATE_HOME", "XDG_RUNTIME_DIR"):
                path = Path(directory) / key
                path.mkdir(mode=0o700)
                env[key] = str(path)
            return subprocess.call(["dbus-run-session", "--", sys.executable, __file__,
                                    "--bin-dir", str(binary.parent), "--evidence-dir", str(evidence), "--under-bus"], env=env)
    from PIL import Image
    processes = []
    checks = []
    with tempfile.TemporaryDirectory(prefix="jwm-notes-cards-ui-") as directory:
        work = Path(directory)
        with (evidence / "apps.log").open("w+") as log:
            server = subprocess.Popen(["Xvfb", "-displayfd", "1", "-noreset", "-nolisten", "tcp", "-screen", "0", "1280x900x24"], stdout=subprocess.PIPE, stderr=log)
            processes.append(server)
            display = server.stdout.readline().decode().strip()
            server.stdout.close()
            if not display.isdigit():
                raise AssertionError("Private Xvfb did not report a display")
            env = dict(os.environ, DISPLAY=":" + display, SDL_AUDIODRIVER="dummy", GIO_USE_VFS="local", JWM_APP_THEME="standalone")
            for key in ("WAYLAND_DISPLAY", "WAYLAND_SOCKET", "AT_SPI_BUS_ADDRESS"):
                env.pop(key, None)
            for key in ("HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_CONFIG_HOME", "XDG_STATE_HOME", "XDG_RUNTIME_DIR"):
                path = work / key
                path.mkdir(mode=0o700)
                env[key] = str(path)

            def command(*argv):
                return subprocess.check_output(list(map(str, argv)), env=env, stderr=subprocess.PIPE, timeout=8).decode().strip()

            def key(*keys):
                command("xdotool", "key", "--clearmodifiers", *keys)
                time.sleep(.12)

            def wait(predicate, label):
                end = time.monotonic() + 15
                while time.monotonic() < end:
                    try:
                        value = predicate()
                        if value:
                            return value
                    except (subprocess.SubprocessError, OSError):
                        pass
                    time.sleep(.06)
                raise AssertionError(label)

            def shot(wid):
                return Image.open(io.BytesIO(subprocess.check_output(["import", "-window", wid, "png:-"], env=env, timeout=8))).convert("RGB")

            def color_points(wid, red=False, managed=True):
                frame = shot(wid)
                left = (frame.width + (236 if managed else 0)) // 2 + 18
                box = (left, 180, frame.width - 18, frame.height - 70)
                return [(x, y) for y in range(box[1], box[3]) for x in range(box[0], box[2])
                        if (lambda rgb: rgb[0] > 190 and rgb[1] < 60 and rgb[2] < 60)(frame.getpixel((x, y)))] if red else [
                        (x, y) for y in range(box[1], box[3]) for x in range(box[0], box[2])
                        if (lambda rgb: rgb[2] > 180 and rgb[2] - rgb[0] > 35 and rgb[2] - rgb[1] > 20)(frame.getpixel((x, y)))]

            def player_children(pid):
                children = set()
                for path in Path(f"/proc/{pid}/task").glob("*/children"):
                    try:
                        children.update(path.read_text().split())
                    except FileNotFoundError:
                        pass
                players = []
                for child in children:
                    try:
                        if Path(f"/proc/{child}/comm").read_text().strip() == "ffplay":
                            players.append(child)
                    except FileNotFoundError:
                        pass
                return players

            def launch(path, notebook=None):
                argv = [str(binary)] + (["--notebook", str(notebook)] if notebook else []) + ["--", str(path)]
                app = subprocess.Popen(argv, env=env, stdout=log, stderr=log)
                processes.append(app)
                wid = wait(lambda: command("xdotool", "search", "--onlyvisible", "--class", "org.jwm.Notes").splitlines(), "Notes window missing")[0]
                command("xdotool", "windowfocus", "--sync", wid)
                time.sleep(.2)
                return app, wid

            def close(app):
                key("ctrl+w")
                wait(lambda: app.poll() is not None, "Notes did not close")
                assert app.returncode == 0

            def record(name, wid, app):
                assert not player_children(app.pid), "Inline preview started playback"
                shot(wid).save(evidence / (name + ".png"))
                checks.append(name)
                print("PASS " + name, flush=True)

            def click_card(wid, points):
                point = points[len(points) // 2]
                command("xdotool", "mousemove", "--window", wid, *point, "click", "1")
                time.sleep(.3)

            try:
                voice = work / "voice.wav"
                with wave.open(str(voice), "wb") as output:
                    output.setparams((1, 2, 16000, 0, "NONE", "not compressed"))
                    # Constant PCM test pulses make the waveform measurable.
                    output.writeframes(b"".join(struct.pack("<h", 4000 if (index // 1600) % 2 else 0) for index in range(16000 * 3)))
                video = work / "video.mkv"
                command("ffmpeg", "-nostdin", "-v", "error", "-f", "lavfi", "-i", "color=c=red:s=160x90:r=5", "-t", "3", "-c:v", "ffv1", video)
                notebook = work / "notebook"
                daily = notebook / "Daily"
                daily.mkdir(mode=0o700, parents=True)
                note = daily / "cards.md"
                note.write_text("# 本次观察\n\n")
                app, wid = launch(note, notebook)
                key("ctrl+End", "ctrl+shift+a", "ctrl+a")
                command("xdotool", "type", "--clearmodifiers", "--delay", "1", "--", str(voice))
                key("Return")
                wait(lambda: "voice\\.wav" in note.read_text(), "Voice import did not insert its portable link")
                blue = wait(lambda: color_points(wid), "Voice inline card had no decoded waveform")
                record("managed-voice-card", wid, app)
                saved = note.read_bytes()
                click_card(wid, blue)
                wait(lambda: any(x < 580 for x, _ in color_points(wid, managed=False)), "Voice card did not open the larger media preview")
                record("voice-card-click-open", wid, app)
                key("Escape")
                assert note.read_bytes() == saved
                key("ctrl+End", "Return", "ctrl+s", "ctrl+shift+a", "ctrl+a")
                command("xdotool", "type", "--clearmodifiers", "--delay", "1", "--", str(video))
                key("Return")
                wait(lambda: "video\\.mkv" in note.read_text(), "Video import did not insert its portable link")
                red = wait(lambda: color_points(wid, red=True), "Video inline card had no decoded first frame")
                record("managed-video-card", wid, app)
                click_card(wid, red)
                wait(lambda: len(color_points(wid, red=True, managed=False)) > len(red) * 1.2, "Video card did not open its larger media preview")
                record("video-card-click-open", wid, app)
                key("Escape")
                close(app)
                app, wid = launch(note, notebook)
                wait(lambda: color_points(wid), "Reopened note did not show voice card")
                key("F6", "End", "F6")
                wait(lambda: color_points(wid, red=True), "Reopened note did not show video card")
                record("old-note-media-cards-reopen", wid, app)
                close(app)
                relative = work / "relative.md"
                relative.write_text("# 本地语音与视频\n\n[语音](voice.wav)\n\n[短片](video.mkv)\n")
                original = relative.read_bytes()
                app, wid = launch(relative)
                wait(lambda: color_points(wid, managed=False), "Relative voice link did not show a card")
                wait(lambda: color_points(wid, red=True, managed=False), "Relative video link did not show a card")
                assert relative.read_bytes() == original
                record("relative-media-cards", wid, app)
                key("F8")
                red = wait(lambda: color_points(wid, red=True, managed=False), "Reading mode lost the inline video card")
                record("reading-mode-media-cards", wid, app)
                click_card(wid, red)
                wait(lambda: shot(wid).getpixel((10, 20))[0] < 10, "Reading mode card did not open its modal")
                key("Escape")
                command("xdotool", "type", "--clearmodifiers", "--", "must-not-edit")
                key("ctrl+s")
                assert relative.read_bytes() == original, "Esc from a media modal left reading mode unexpectedly"
                record("reading-mode-card-return", wid, app)
                key("Escape", "ctrl+End")
                command("xdotool", "type", "--clearmodifiers", "--", "AFTER_READING")
                key("ctrl+s")
                wait(lambda: relative.read_bytes() == original + b"AFTER_READING", "Second Escape did not restore source editing")
                close(app)
                receipt = dict(status="passed", checks=checks, playback="never started", binary=str(binary), backend="private Xvfb X11")
                (evidence / "receipt.json").write_text(json.dumps(receipt, indent=2) + "\n")
                return 0
            except Exception:
                subprocess.run(["import", "-window", "root", str(evidence / "failure.png")], env=env, timeout=8, check=False)
                print("Failure evidence " + str(evidence), file=sys.stderr)
                raise
            finally:
                for process in reversed(processes):
                    if process.poll() is None:
                        process.terminate()
                        try:
                            process.wait(timeout=4)
                        except subprocess.TimeoutExpired:
                            process.kill()
                            process.wait(timeout=4)


if __name__ == "__main__":
    raise SystemExit(main())
