#!/usr/bin/env python3
"""Check pasted and inline Notes images on a disposable local X11 session.

Requires Xvfb, xdotool, xprop, xclip, ImageMagick, D-Bus and Pillow. It creates
its own chart PNG, clipboard selection, notebook, display and XDG profile.
"""
import argparse
import io
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time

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
    for tool in ("dbus-run-session", "Xvfb", "xdotool", "xprop", "xclip", "import"):
        if not shutil.which(tool):
            parser.error(f"Required tool unavailable {tool}")
    evidence = (args.evidence_dir or Path(tempfile.mkdtemp(prefix="jwm-notes-images-evidence-"))).resolve()
    evidence.mkdir(parents=True, exist_ok=True)
    if not args.under_bus:
        with tempfile.TemporaryDirectory(prefix="jwm-notes-images-bus-") as temporary:
            env = dict(os.environ, GIO_USE_VFS="local", JWM_APP_THEME="standalone")
            for name in ("DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "DBUS_SESSION_BUS_ADDRESS", "AT_SPI_BUS_ADDRESS"):
                env.pop(name, None)
            for name in ("HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_CONFIG_HOME", "XDG_STATE_HOME", "XDG_RUNTIME_DIR"):
                directory = Path(temporary) / name
                directory.mkdir(mode=0o700)
                env[name] = str(directory)
            return subprocess.call(["dbus-run-session", "--", sys.executable, __file__,
                                    "--bin-dir", str(binary.parent), "--evidence-dir", str(evidence),
                                    "--under-bus"], env=env)
    from PIL import Image, ImageDraw, ImageFont
    owned = []
    checks = []
    with tempfile.TemporaryDirectory(prefix="jwm-notes-images-ui-") as temporary:
        work = Path(temporary)
        with (evidence / "apps.log").open("w+") as log:
            server = subprocess.Popen(["Xvfb", "-displayfd", "1", "-noreset", "-nolisten", "tcp", "-screen", "0", "1280x900x24"],
                                      stdout=subprocess.PIPE, stderr=log)
            owned.append(server)
            display = server.stdout.readline().decode().strip()
            server.stdout.close()
            if not display.isdigit():
                raise AssertionError("Private Xvfb failed to start")
            env = dict(os.environ, DISPLAY=":" + display, GIO_USE_VFS="local", JWM_APP_THEME="standalone")
            for name in ("HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_CONFIG_HOME", "XDG_STATE_HOME", "XDG_RUNTIME_DIR"):
                directory = work / name
                directory.mkdir(mode=0o700)
                env[name] = str(directory)
            for name in ("WAYLAND_DISPLAY", "WAYLAND_SOCKET", "AT_SPI_BUS_ADDRESS"):
                env.pop(name, None)

            def command(*argv):
                return subprocess.check_output(list(map(str, argv)), env=env, stderr=subprocess.PIPE, timeout=8).decode().strip()

            def wait(predicate, label, seconds=12):
                deadline = time.monotonic() + seconds
                while time.monotonic() < deadline:
                    try:
                        value = predicate()
                        if value:
                            return value
                    except (subprocess.SubprocessError, FileNotFoundError):
                        pass
                    time.sleep(.05)
                raise AssertionError(label)

            def key(*keys):
                command("xdotool", "key", "--clearmodifiers", *keys)
                time.sleep(.15)

            def shot(wid):
                return Image.open(io.BytesIO(subprocess.check_output(["import", "-window", wid, "png:-"], env=env, timeout=8))).convert("RGB")

            def chart_visible(wid):
                frame = shot(wid)
                crop = frame.crop((frame.width // 2 + 12, 145, frame.width - 18, frame.height - 62))
                colors = list(crop.getdata())
                teal = sum(red < 90 and green > 135 and blue > 125 for red, green, blue in colors)
                red = sum(red > 190 and green < 75 and blue < 85 for red, green, blue in colors)
                return teal > 400 and red > 25

            def teal_bounds(wid):
                frame = shot(wid)
                mask = Image.new("L", frame.size)
                mask.putdata([255 if red < 90 and green > 135 and blue > 125 else 0
                              for red, green, blue in frame.getdata()])
                return mask.getbbox()

            def divider_x(wid, managed=True):
                frame = shot(wid)
                left = 236 if managed else 0
                rows = list(range(150, frame.height - 70, 4))
                candidates = []
                for x in range(left + 150, frame.width - 150):
                    score = sum(sum(abs(a - b) for a, b in zip(frame.getpixel((x, y)),
                                frame.getpixel((x + 3, y)))) > 30 for y in rows)
                    if score > len(rows) * .8:
                        candidates.append((score, x))
                return max(candidates)[1] if candidates else None

            def split_open(wid, managed=True):
                return divider_x(wid, managed) is not None

            def drag(wid, start, end):
                command("xdotool", "mousemove", "--window", wid, *start, "mousedown", "1",
                        "mousemove", "--sync", "--window", wid, *end, "mouseup", "1")
                time.sleep(.2)

            def capture(name, wid):
                shot(wid).save(evidence / (name + ".png"))
                checks.append(name)
                print("PASS " + name, flush=True)

            def launch(path, notebook=None):
                argv = [str(binary)]
                if notebook:
                    argv += ["--notebook", str(notebook)]
                app = subprocess.Popen([*argv, "--", str(path)], env=env, stdout=log, stderr=log)
                owned.append(app)
                wid = wait(lambda: command("xdotool", "search", "--onlyvisible", "--class", "org.jwm.Notes").splitlines(), "Notes window missing")[0]
                command("xdotool", "windowfocus", "--sync", wid)
                time.sleep(.2)
                return app, wid

            def close(app):
                key("ctrl+w")
                wait(lambda: app.poll() is not None, "Notes failed to close")
                assert app.returncode == 0

            clipboard_owner = None
            def clipboard(path, mime):
                nonlocal clipboard_owner
                # -quiet retains selection ownership in this tracked process.
                owner = subprocess.Popen(["xclip", "-quiet", "-selection", "clipboard", "-t", mime, "-i", str(path)], env=env,
                                         stdout=log, stderr=log)
                owned.append(owner)
                if clipboard_owner is not None and clipboard_owner.poll() is None:
                    clipboard_owner.terminate()
                clipboard_owner = owner
                time.sleep(.2)

            try:
                chart = Image.new("RGBA", (1000, 600), (247, 250, 252, 255))
                draw = ImageDraw.Draw(chart)
                font_file = Path("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc")
                font = ImageFont.truetype(str(font_file), 30) if font_file.exists() else ImageFont.load_default()
                small = ImageFont.truetype(str(font_file), 21) if font_file.exists() else ImageFont.load_default()
                draw.text((46, 28), "训练记录 · Policy reward", fill=(25, 45, 65), font=font)
                draw.text((48, 80), "本地示例图 · 日记与剪贴板", fill=(86, 108, 127), font=small)
                for y in range(150, 480, 65):
                    draw.line((68, y, 936, y), fill=(218, 228, 236), width=2)
                draw.line((68, 135, 68, 480, 936, 480), fill=(75, 99, 121), width=3)
                for index, height in enumerate([80, 135, 170, 215, 240, 270]):
                    x = 112 + index * 130
                    draw.rounded_rectangle((x, 480 - height, x + 54, 480), radius=7, fill=(30, 166, 159))
                points = [(100 + index * 130, 420 - height) for index, height in enumerate([0, 40, 80, 75, 140, 190, 225])]
                draw.line(points, fill=(237, 137, 43), width=7)
                for x, y in points:
                    draw.ellipse((x - 6, y - 6, x + 6, y + 6), fill=(237, 137, 43))
                draw.rectangle((72, 523, 106, 549), fill=(226, 47, 63))
                draw.text((120, 520), "验证曲线", font=small, fill=(40, 62, 80))
                draw.rectangle((360, 523, 394, 549), fill=(30, 166, 159))
                draw.text((410, 520), "样本数量", font=small, fill=(40, 62, 80))
                sample = evidence / "Policy_reward.png"
                chart.save(sample)
                notebook = work / "notebook"
                daily = notebook / "Daily"
                daily.mkdir(parents=True, mode=0o700)
                note = daily / "2026-12-29.md"
                original = "# 观测日志\n\n"
                note.write_text(original)
                app, wid = launch(note, notebook)
                key("ctrl+End")
                clipboard(sample, "image/png")
                key("ctrl+v")
                wait(lambda: "![" in note.read_text() and ".jwm-attachments/" in note.read_text(), "Clipboard PNG did not create a managed image reference")
                inserted = note.read_text()
                link = re.search(r"!\[[^\n]*\]\(<([^>]+)>\)", inserted)
                assert link, inserted
                target = (note.parent / link.group(1)).resolve()
                assert target.parent == notebook / ".jwm-attachments"
                assert re.fullmatch(r"[0-9a-f]{64}", target.name)
                with Image.open(target) as stored:
                    assert stored.size == chart.size
                    assert stored.convert("RGBA").tobytes() == chart.tobytes()
                wait(lambda: chart_visible(wid), "Pasted image did not expand the native inline preview")
                capture("clipboard-image-inline", wid)
                middle = wait(lambda: divider_x(wid), "Pasted image has no split divider")
                drag(wid, (middle, 420), (middle - 115, 420))
                wait(lambda: divider_x(wid) is not None and divider_x(wid) < middle - 80,
                     "Dragging the divider did not widen the image preview")
                wait(lambda: chart_visible(wid), "Image vanished after widening the preview")
                capture("clipboard-image-divider-drag", wid)
                moved = divider_x(wid)
                command("xdotool", "keydown", "ctrl")
                try:
                    command("xdotool", "mousemove", "--window", wid, moved, 420, "click", "1")
                finally:
                    command("xdotool", "keyup", "ctrl")
                wait(lambda: divider_x(wid) is not None and abs(divider_x(wid) - middle) < 3,
                     "Control-click did not restore the divider midpoint")
                key("alt+Left")
                wait(lambda: divider_x(wid) is not None and divider_x(wid) < middle - 20,
                     "Alt+Left did not widen the preview")
                key("alt+Right")
                wait(lambda: divider_x(wid) is not None and abs(divider_x(wid) - middle) < 3,
                     "Alt+Right did not restore the source width")
                key("alt+Left", "alt+0")
                wait(lambda: divider_x(wid) is not None and abs(divider_x(wid) - middle) < 3,
                     "Alt+0 did not restore the divider midpoint")
                assert note.read_text() == inserted, "Divider actions modified source bytes"
                capture("clipboard-image-divider-keyboard", wid)
                inline_bounds = teal_bounds(wid)
                frame = shot(wid)
                point = next((x, y) for y in range(160, frame.height - 70)
                             for x in range(frame.width // 2 + 24, frame.width - 24)
                             if frame.getpixel((x, y))[0] < 90 and
                             frame.getpixel((x, y))[1] > 135 and
                             frame.getpixel((x, y))[2] > 125)
                command("xdotool", "mousemove", "--window", wid, *point, "click", "1")
                wait(lambda: teal_bounds(wid) and
                     teal_bounds(wid)[2] - teal_bounds(wid)[0] > inline_bounds[2] - inline_bounds[0] + 70,
                     "Clicking an inline picture did not open the larger media preview")
                fitted = teal_bounds(wid)
                key("minus")
                wait(lambda: teal_bounds(wid) and
                     teal_bounds(wid)[2] - teal_bounds(wid)[0] < fitted[2] - fitted[0] - 40,
                     "Expanded inline picture did not zoom out")
                key("0")
                wait(lambda: teal_bounds(wid) == fitted, "Expanded inline picture did not restore fit")
                capture("clipboard-image-click-zoom-fit", wid)
                key("equal")
                before_pan = shot(wid).crop((200, 180, 760, 470)).tobytes()
                drag(wid, (480, 330), (545, 355))
                wait(lambda: shot(wid).crop((200, 180, 760, 470)).tobytes() != before_pan,
                     "Dragging the zoomed picture did not pan its pixels")
                capture("clipboard-image-pan", wid)
                key("0")
                wait(lambda: teal_bounds(wid) == fitted, "Fit did not recenter the panned picture")
                key("Escape")
                caret_text = work / "caret.txt"
                caret_text.write_text("__CARET_AFTER_IMAGE__")
                clipboard(caret_text, "UTF8_STRING")
                key("ctrl+v", "ctrl+s")
                wait(lambda: note.read_text() == inserted + caret_text.read_text(),
                     "Closing expanded image changed the source caret or editor focus")
                key("ctrl+z", "ctrl+s")
                wait(lambda: note.read_text() == inserted, "Caret witness paste was not one undo edit")
                capture("clipboard-image-return-caret", wid)
                key("ctrl+z", "ctrl+s")
                wait(lambda: note.read_text() == original, "Undo did not remove the image insertion as one edit")
                key("ctrl+shift+z", "ctrl+s")
                wait(lambda: note.read_text() == inserted, "Redo did not restore the portable image reference")
                wait(lambda: chart_visible(wid), "Redo did not restore image pixels")
                capture("clipboard-image-undo-redo", wid)
                close(app)
                app, wid = launch(note, notebook)
                wait(lambda: split_open(wid), "Reopened image note did not enable preview automatically")
                wait(lambda: chart_visible(wid), "Reload did not resolve the nested notebook image")
                capture("clipboard-image-reopen", wid)
                plain = work / "clipboard.txt"
                plain.write_text("普通文本粘贴仍进入正文")
                clipboard(plain, "UTF8_STRING")
                key("ctrl+End", "Return", "ctrl+v", "ctrl+s")
                wait(lambda: plain.read_text() in note.read_text(), "Ordinary text clipboard stopped working")
                before_find = note.read_bytes()
                count_before = sorted(path.name for path in target.parent.iterdir())
                key("ctrl+f")
                clipboard(sample, "image/png")
                key("ctrl+v", "Escape")
                assert note.read_bytes() == before_find, "Image clipboard changed source while search had focus"
                assert sorted(path.name for path in target.parent.iterdir()) == count_before, "Search field unexpectedly imported an image"
                capture("image-clipboard-search-isolation", wid)
                close(app)
                legacy = daily / "legacy.md"
                legacy.write_text("# 既有图片链接\n\n[Policy\\_reward\\.png](<../.jwm-attachments/" + target.name + ">)\n")
                app, wid = launch(legacy, notebook)
                wait(lambda: split_open(wid), "Legacy image link did not enable preview automatically")
                wait(lambda: chart_visible(wid), "Legacy ordinary attachment link did not display the image inline")
                capture("legacy-image-link-inline", wid)
                close(app)
                external = work / "external.md"
                external_original = "# 外部 Markdown\n\n"
                external.write_text(external_original)
                app, wid = launch(external)
                clipboard(sample, "image/png")
                key("ctrl+End", "ctrl+v")
                wait(lambda: chart_visible(wid), "External Markdown paste did not display inline image")
                assert external.read_text() == external_original, "External image paste unexpectedly saved the source"
                copy = work / "external-copy.md"
                key("ctrl+shift+s", "ctrl+a")
                command("xdotool", "type", "--clearmodifiers", "--delay", "1", "--", str(copy))
                key("Return")
                wait(lambda: copy.exists() and "![" in copy.read_text(), "External image Save As did not preserve the reference")
                assert external.read_text() == external_original
                copy_bytes = copy.read_bytes()
                objects_before = sorted(path.name for path in (work / ".jwm-attachments").iterdir())
                key("ctrl+f")
                clipboard(sample, "image/png")
                key("ctrl+v", "Escape", "Escape")
                assert copy.read_bytes() == copy_bytes, "Find field changed the external Markdown source"
                assert sorted(path.name for path in (work / ".jwm-attachments").iterdir()) == objects_before
                capture("external-markdown-image-save-as", wid)
                close(app)
                app, wid = launch(copy)
                wait(lambda: split_open(wid, managed=False), "External saved image note did not enable preview automatically")
                wait(lambda: chart_visible(wid), "External saved copy did not reopen its private image")
                capture("external-markdown-image-reopen", wid)
                close(app)
                receipt = {"status": "passed", "checks": checks, "display": env["DISPLAY"], "image_pixels": list(chart.size)}
                (evidence / "receipt.json").write_text(json.dumps(receipt, indent=2) + "\n")
                (evidence / "failure.png").unlink(missing_ok=True)
                print("Evidence " + str(evidence), flush=True)
                return 0
            except Exception:
                subprocess.run(["import", "-window", "root", str(evidence / "failure.png")], env=env, timeout=8, check=False)
                print("Failure evidence " + str(evidence), file=sys.stderr)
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
