#!/usr/bin/env python3
"""Check Notes formats and local media on private Xvfb and D-Bus sessions.

Build target/native-apps/debug/jwm-notes first. Requires Xvfb, xdotool,
xprop, xclip, ImageMagick import, D-Bus and Pillow. FFmpeg checks run when
ffmpeg, ffprobe and ffplay are available. Audio playback uses SDL's dummy
output. Screenshots and a JSON receipt are retained under /tmp by default.
"""
import argparse
import io
import json
import math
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
    for tool in ("dbus-run-session", "Xvfb", "xdotool", "xprop", "xclip", "import"):
        if not shutil.which(tool):
            raise SystemExit(f"Required tool unavailable: {tool}")
    binary = args.bin_dir.resolve() / "jwm-notes"
    if not binary.is_file():
        raise SystemExit(f"Build Notes before running this check: {binary}")
    evidence = args.evidence_dir or Path(tempfile.mkdtemp(prefix="jwm-notes-formats-evidence-"))
    evidence = evidence.resolve()
    evidence.mkdir(parents=True, exist_ok=True)
    if not args.under_bus:
        with tempfile.TemporaryDirectory(prefix="jwm-formats-bus-") as temporary:
            env = dict(os.environ, GIO_USE_VFS="local", JWM_APP_THEME="standalone")
            for name in ("DBUS_SESSION_BUS_ADDRESS", "AT_SPI_BUS_ADDRESS", "DISPLAY",
                         "WAYLAND_DISPLAY", "WAYLAND_SOCKET"):
                env.pop(name, None)
            for name in ("HOME", "XDG_CACHE_HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME",
                         "XDG_STATE_HOME", "XDG_RUNTIME_DIR"):
                path = Path(temporary) / name
                path.mkdir(mode=0o700)
                env[name] = str(path)
            return subprocess.call(["dbus-run-session", "--", sys.executable, __file__,
                                    "--bin-dir", str(args.bin_dir.resolve()),
                                    "--evidence-dir", str(evidence), "--under-bus"], env=env)

    from PIL import Image

    owned = []
    results = []
    with tempfile.TemporaryDirectory(prefix="jwm-formats-ui-") as temporary:
        work = Path(temporary)
        with (evidence / "apps.log").open("w+") as log:
            server = subprocess.Popen(["Xvfb", "-displayfd", "1", "-noreset", "-nolisten", "tcp",
                                       "-screen", "0", "1280x900x24"],
                                      stdout=subprocess.PIPE, stderr=log)
            owned.append(server)
            display_number = server.stdout.readline().decode().strip()
            server.stdout.close()
            if not display_number.isdigit():
                raise AssertionError("Private Xvfb did not report a display")
            runtime = work / "runtime"
            runtime.mkdir(mode=0o700)
            env = dict(os.environ, DISPLAY=":" + display_number, HOME=str(work),
                       XDG_RUNTIME_DIR=str(runtime), XDG_DATA_HOME=str(work / "data"),
                       XDG_CACHE_HOME=str(work / "cache"), XDG_CONFIG_HOME=str(work / "config"),
                       XDG_STATE_HOME=str(work / "state"), JWM_APP_THEME="standalone",
                       GIO_USE_VFS="local", SDL_AUDIODRIVER="dummy")
            for name in ("WAYLAND_DISPLAY", "WAYLAND_SOCKET", "AT_SPI_BUS_ADDRESS"):
                env.pop(name, None)

            def command(*argv, timeout=5):
                return subprocess.check_output(list(map(str, argv)), env=env,
                                               stderr=subprocess.PIPE, timeout=timeout).decode().strip()

            def screenshot(identifier):
                data = subprocess.check_output(["import", "-window", str(identifier), "png:-"],
                                               env=env, timeout=5)
                return Image.open(io.BytesIO(data)).convert("RGB")

            def wait(predicate, message, timeout=10):
                deadline = time.monotonic() + timeout
                last_error = None
                while time.monotonic() < deadline:
                    try:
                        value = predicate()
                        if value:
                            return value
                    except subprocess.SubprocessError as error:
                        last_error = repr(error)
                    time.sleep(.05)
                raise AssertionError(f"{message}\nLast probe error {last_error}")

            def find_window(name):
                identifiers = command("xdotool", "search", "--onlyvisible", "--class",
                                      "org.jwm").splitlines()
                return next((wid for wid in identifiers if re.search(
                    name, command("xprop", "-id", wid, "_NET_WM_NAME"))), None)

            def launch(path, *, notebook=None, title=None):
                argv = [str(binary)]
                if notebook:
                    argv += ["--notebook", str(notebook)]
                argv += ["--", str(path)]
                process = subprocess.Popen(argv, env=env, stdout=log, stderr=log)
                owned.append(process)
                wid = wait(lambda: find_window(re.escape(title or path.name)),
                           f"No window for {path.name}")
                command("xdotool", "windowfocus", "--sync", wid)
                time.sleep(.2)
                return process, wid

            def key(*keys):
                command("xdotool", "key", "--clearmodifiers", *keys)
                time.sleep(.12)

            def type_text(text):
                command("xdotool", "type", "--clearmodifiers", "--delay", "1", "--", text)
                time.sleep(.12)

            def close(process):
                key("ctrl+w")
                wait(lambda: process.poll() is not None, "Notes window did not close")
                assert process.returncode == 0

            def split_visible(wid):
                image = screenshot(wid)
                x = image.width // 2
                rows = range(145, image.height - 75)
                different = sum(sum(abs(a-b) for a, b in zip(image.getpixel((x, y)),
                                                            image.getpixel((x+3, y)))) > 30
                                for y in rows)
                return different > len(rows) * .75

            def red_visible(wid):
                image = screenshot(wid)
                return sum(red > 180 and green < 70 and blue < 70
                           for red, green, blue in image.getdata()) > 8000

            def red_bounds(wid):
                frame = screenshot(wid)
                mask = Image.new("L", frame.size)
                mask.putdata([255 if red > 180 and green < 70 and blue < 70 else 0
                              for red, green, blue in frame.getdata()])
                return mask.getbbox()

            def playhead_fraction(wid):
                frame = screenshot(wid)
                # NativeMedia::timeline_rect uses the body viewport and shares
                # its painted rectangle with the pointer hit map.
                row = frame.height - 86
                candidates = [x for x in range(12, frame.width - 12)
                              if min(frame.getpixel((x, row))) > 210]
                return ((sum(candidates) / len(candidates) - 16) / (frame.width - 32)
                        if candidates else None)

            def click_fraction(wid, fraction):
                frame = screenshot(wid)
                command("xdotool", "mousemove", "--window", wid,
                        int(16 + (frame.width - 32) * fraction), frame.height - 82,
                        "click", "1")
                time.sleep(.12)

            def near_playhead(wid, target, tolerance=.04):
                fraction = playhead_fraction(wid)
                return fraction is not None and abs(fraction - target) < tolerance

            def ffplay_children(process):
                children = set()
                for path in Path(f"/proc/{process.pid}/task").glob("*/children"):
                    try:
                        children.update(path.read_text().split())
                    except FileNotFoundError:
                        pass
                return [pid for pid in children if Path(f"/proc/{pid}/comm").exists()
                        and Path(f"/proc/{pid}/comm").read_text().strip() == "ffplay"]

            def player_stopped(pid):
                try:
                    return any(line.startswith("State:") and "T" in line.split()[1]
                               for line in Path(f"/proc/{pid}/status").read_text().splitlines())
                except FileNotFoundError:
                    return False

            def record(name, wid):
                screenshot(wid).save(evidence / f"{name}.png")
                results.append(name)
                print(f"PASS {name}", flush=True)

            try:
                fixtures = {
                    "format.html": "<!doctype html>\r\n<h1>Native HTML</h1>\r\n<p>Visible <b>bold</b> &amp; text.</p>\r\n",
                    "format.tsx": "export default function View() {\r\n  return <main><h1>Native TSX</h1><p>{42}</p></main>;\r\n}\r\n",
                    "format.md5": "# Native checksum list\r\n0123456789abcdef0123456789abcdef  sample.txt\r\nmalformed row\r\n",
                }
                bom = b"\xef\xbb\xbf"
                for name, source in fixtures.items():
                    path = work / name
                    original = bom + source.encode()
                    path.write_bytes(original)
                    process, wid = launch(path)
                    wait(lambda: split_visible(wid), f"{name} did not default to split preview")
                    record(name.replace(".", "-"), wid)
                    # Tab inserts source indentation only in the monospace view.
                    key("ctrl+Home", "Tab", "ctrl+s")
                    wait(lambda: path.read_bytes() == bom + b"\t" + source.encode(),
                         f"{name} did not default to the editable code view")
                    key("ctrl+z", "ctrl+s")
                    wait(lambda: path.read_bytes() == original, f"{name} indent undo changed bytes")
                    key("F6", "Home")
                    type_text("must-not-edit")
                    key("ctrl+s")
                    assert path.read_bytes() == original, "Read-only preview edited source"
                    key("F6", "ctrl+shift+p")
                    wait(lambda: not split_visible(wid), "Preview toggle did not close split")
                    key("ctrl+shift+p")
                    wait(lambda: split_visible(wid), "Preview toggle did not restore split")
                    key("ctrl+End")
                    type_text("// native edit")
                    key("Return")
                    type_text("// added line")
                    key("ctrl+s")
                    expected = original + b"// native edit\r\n// added line"
                    wait(lambda: path.read_bytes() == expected,
                         f"{name} source edits lost BOM, CRLF or source focus")
                    key("ctrl+shift+s", "ctrl+a", "ctrl+c")
                    proposed = command("xclip", "-selection", "clipboard", "-o")
                    assert Path(proposed).suffix == path.suffix, f"Save As changed extension {proposed}"
                    key("Escape")
                    record(name.replace(".", "-") + "-edited", wid)
                    close(process)

                image = work / "photo.png"
                Image.new("RGB", (320, 180), (240, 20, 20)).save(image)
                image_bytes = image.read_bytes()
                process, wid = launch(image)
                wait(lambda: red_visible(wid), "CLI image preview did not render image pixels")
                key("ctrl+a", "Delete", "ctrl+s")
                assert image.read_bytes() == image_bytes, "Read-only image preview modified media"
                record("media-image-cli", wid)
                fitted = red_bounds(wid)
                key("minus")
                wait(lambda: red_bounds(wid) is not None and
                     red_bounds(wid)[2] - red_bounds(wid)[0] < fitted[2] - fitted[0] - 40,
                     "Image minus key did not reduce the preview")
                key("0")
                wait(lambda: red_bounds(wid) == fitted, "Image fit key did not restore fitted pixels")
                command("xdotool", "mousemove", "--window", wid, 420, 330, "click", "5")
                wait(lambda: red_bounds(wid) is not None and
                     red_bounds(wid)[2] - red_bounds(wid)[0] < fitted[2] - fitted[0] - 40,
                     "Image wheel did not reduce the preview")
                key("0")
                wait(lambda: red_bounds(wid) == fitted, "Fit did not restore image after wheel zoom")
                key("minus")
                wait(lambda: red_bounds(wid) is not None and
                     red_bounds(wid)[2] - red_bounds(wid)[0] < fitted[2] - fitted[0] - 40,
                     "Image minus key did not reduce the preview after reset")
                key("equal")
                wait(lambda: red_bounds(wid) == fitted, "Image equal key did not restore zoom")
                record("media-image-zoom-fit", wid)
                close(process)

                links = work / "relative-links.md"
                link_source = b"[Local image](photo.png)\r\n"
                links.write_bytes(link_source)
                process, wid = launch(links)
                key("ctrl+Home", "Right", "ctrl+Return")
                wait(lambda: red_visible(wid), "Ctrl+Enter did not open relative media link")
                record("media-relative-link", wid)
                key("Escape")
                assert links.read_bytes() == link_source
                key("ctrl+o", "ctrl+a")
                type_text(str(image))
                key("Return")
                wait(lambda: red_visible(wid), "Ctrl+O did not open direct media preview")
                record("media-image-open", wid)
                key("Escape")
                close(process)

                notebook = work / "notebook"
                notebook.mkdir()
                managed = notebook / "managed.md"
                managed.write_text("Managed media\n\n")
                process, wid = launch(managed, notebook=notebook, title="Managed media")
                key("ctrl+End", "ctrl+shift+a", "ctrl+a")
                type_text(str(image))
                key("Return")
                wait(lambda: ".jwm-attachments/" in managed.read_text(),
                     "Managed image import did not insert a portable attachment")
                imported = managed.read_bytes()
                key("Left", "ctrl+Return")
                wait(lambda: red_visible(wid), "Managed attachment did not open media preview")
                record("media-managed-attachment", wid)
                key("Escape")
                assert managed.read_bytes() == imported
                assert image.read_bytes() == image_bytes
                close(process)

                if all(shutil.which(tool) for tool in ("ffmpeg", "ffprobe", "ffplay")):
                    audio = work / "voice.wav"
                    with wave.open(str(audio), "wb") as output:
                        output.setparams((1, 2, 16000, 0, "NONE", "not compressed"))
                        output.writeframes(b"".join(struct.pack("<h", int(8000 * math.sin(
                            2 * math.pi * 440 * index / 16000))) for index in range(16000 * 12)))
                    video = work / "video.mp4"
                    command("ffmpeg", "-v", "error", "-f", "lavfi", "-i",
                            "color=c=red:s=320x180:r=10:d=12", "-c:v", "mpeg4", "-y", video)
                    process, wid = launch(audio)
                    def waveform_visible():
                        frame = screenshot(wid)
                        body = frame.crop((20, 150, frame.width-20, frame.height-120))
                        return sum(blue > 160 and blue-red > 35 and blue-green > 20
                                   for red, green, blue in body.getdata()) > 1000
                    wait(waveform_visible, "Audio preview did not render decoded waveform")
                    record("media-audio-waveform", wid)
                    wait(lambda: near_playhead(wid, 0.), "Audio timeline did not start at zero")
                    key("Right")
                    wait(lambda: near_playhead(wid, 5 / 12), "Right did not seek idle audio by five seconds")
                    assert not ffplay_children(process), "Idle seek unexpectedly started playback"
                    key("Left")
                    wait(lambda: near_playhead(wid, 0.), "Left did not seek back to zero")
                    click_fraction(wid, .25)
                    wait(lambda: near_playhead(wid, .25), "Audio timeline click did not set position")
                    assert not ffplay_children(process), "Timeline click unexpectedly started playback"
                    key("space")
                    pid = wait(lambda: ffplay_children(process), "Space did not start explicit audio playback")[0]
                    key("space")
                    wait(lambda: player_stopped(pid), "Space did not pause the audio process")
                    paused_fraction = playhead_fraction(wid)
                    time.sleep(.25)
                    assert near_playhead(wid, paused_fraction, .01), "Paused playhead kept advancing"
                    key("Right")
                    wait(lambda: not ffplay_children(process), "Paused seek left a player running")
                    wait(lambda: near_playhead(wid, paused_fraction + 5 / 12),
                         "Paused seek did not update the timeline")
                    record("media-audio-pause-seek", wid)
                    key("space")
                    resumed = wait(lambda: ffplay_children(process), "Space did not resume after paused seek")[0]
                    assert not player_stopped(resumed), "Resumed player stayed stopped"
                    key("s")
                    wait(lambda: not ffplay_children(process), "S did not stop audio playback")
                    wait(lambda: near_playhead(wid, 0.), "Stop did not reset the audio playhead")
                    record("media-audio-stop-reset", wid)
                    close(process)
                    process, wid = launch(video)
                    wait(lambda: red_visible(wid), "Video preview did not render its first frame")
                    record("media-video-first-frame", wid)
                    key("space")
                    wait(lambda: ffplay_children(process), "Space did not start explicit video playback")
                    player = wait(lambda: command("xdotool", "search", "--onlyvisible", "--class", "ffplay").splitlines(),
                                  "Video playback did not open a separate ffplay window")[0]
                    screenshot(player).save(evidence / "media-video-player.png")
                    command("xdotool", "windowfocus", "--sync", wid)
                    key("space")
                    pid = wait(lambda: ffplay_children(process), "Video player disappeared before pause")[0]
                    wait(lambda: player_stopped(pid), "Space did not pause video playback")
                    key("space")
                    wait(lambda: not player_stopped(pid), "Space did not continue video playback")
                    click_fraction(wid, .5)
                    wait(lambda: near_playhead(wid, .5), "Video timeline click did not seek")
                    command("xdotool", "windowfocus", "--sync", wid)
                    key("s")
                    wait(lambda: not ffplay_children(process), "S did not stop video playback")
                    wait(lambda: near_playhead(wid, 0.), "Stop did not reset video playhead")
                    record("media-video-pause-seek-stop", wid)
                    close(process)
                    results.append("media-playback-start-stop")
                else:
                    print("SKIP audio/video tools unavailable", flush=True)
                receipt = {"status": "passed", "checks": results,
                           "display": env["DISPLAY"], "evidence": str(evidence)}
                (evidence / "receipt.json").write_text(json.dumps(receipt, indent=2) + "\n")
                (evidence / "failure.png").unlink(missing_ok=True)
                print(f"Evidence {evidence}", flush=True)
                return 0
            except Exception:
                try:
                    subprocess.run(["import", "-window", "root", str(evidence / "failure.png")],
                                   env=env, timeout=5, check=False)
                except subprocess.SubprocessError:
                    pass
                print(f"Failure evidence {evidence}", file=sys.stderr)
                raise
            finally:
                for process in reversed(owned):
                    if process.poll() is None:
                        process.terminate()
                for process in reversed(owned):
                    try:
                        process.wait(timeout=4)
                    except subprocess.TimeoutExpired:
                        process.kill()
                        process.wait(timeout=4)


if __name__ == "__main__":
    raise SystemExit(main())
