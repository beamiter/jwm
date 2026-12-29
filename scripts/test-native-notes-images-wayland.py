#!/usr/bin/env python3
"""Check Ctrl+V PNG and inline Notes images on a private headless Wayland seat.

Requires Sway, swaymsg, wtype, grim, wl-copy, wl-paste, D-Bus and Pillow.
All app data, clipboard ownership and compositor sockets are disposable.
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

ROOT = Path(__file__).resolve().parents[1]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, default=ROOT / "target/native-apps/debug")
    parser.add_argument("--evidence-dir", type=Path)
    parser.add_argument("--scale", type=int, choices=(1, 2), default=1)
    parser.add_argument("--under-bus", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    for tool in ("dbus-run-session", "sway", "swaymsg", "wtype", "grim", "wl-copy", "wl-paste"):
        if not shutil.which(tool):
            parser.error(f"Missing tool {tool}")
    binary = args.bin_dir.resolve() / "jwm-notes"
    if not binary.is_file():
        parser.error(f"Missing Notes binary {binary}")
    evidence = (args.evidence_dir or Path(tempfile.mkdtemp(prefix="jwm-notes-images-wayland-evidence-"))).resolve()
    evidence.mkdir(parents=True, exist_ok=True)
    if not args.under_bus:
        with tempfile.TemporaryDirectory(prefix="jwm-notes-images-wayland-bus-") as temporary:
            env = dict(os.environ, GIO_USE_VFS="local", JWM_APP_THEME="standalone")
            for name in ("DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "SWAYSOCK", "DBUS_SESSION_BUS_ADDRESS", "AT_SPI_BUS_ADDRESS"):
                env.pop(name, None)
            for name in ("HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_CONFIG_HOME", "XDG_STATE_HOME", "XDG_RUNTIME_DIR"):
                directory = Path(temporary) / name
                directory.mkdir(mode=0o700)
                env[name] = str(directory)
            return subprocess.call(["dbus-run-session", "--", sys.executable, __file__,
                                    "--bin-dir", str(binary.parent), "--evidence-dir", str(evidence),
                                    "--scale", str(args.scale), "--under-bus"], env=env)

    from PIL import Image, ImageDraw
    owned = []
    checks = []
    with tempfile.TemporaryDirectory(prefix="jwm-notes-images-wayland-ui-") as temporary:
        work = Path(temporary)
        env = dict(os.environ, WLR_BACKENDS="headless", WLR_RENDERER="pixman",
                   WLR_LIBINPUT_NO_DEVICES="1", GIO_USE_VFS="local", JWM_APP_THEME="standalone")
        for name in ("DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "SWAYSOCK", "AT_SPI_BUS_ADDRESS"):
            env.pop(name, None)
        for name in ("HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_CONFIG_HOME", "XDG_STATE_HOME", "XDG_RUNTIME_DIR"):
            directory = work / name
            directory.mkdir(mode=0o700)
            env[name] = str(directory)
        runtime = Path(env["XDG_RUNTIME_DIR"])
        config = work / "sway.conf"
        scale = args.scale
        config.write_text("xwayland disable\n"
                          f"output HEADLESS-1 resolution {1280 * scale}x{900 * scale} scale {scale}\n"
                          "default_border none\nfocus_follows_mouse no\n")
        with (evidence / "apps.log").open("w+") as log:
            def spawn(*argv, **kwargs):
                process = subprocess.Popen(list(map(str, argv)), env=env, stdout=log, stderr=log, **kwargs)
                owned.append(process)
                return process

            def command(*argv, binary_output=False):
                data = subprocess.check_output(list(map(str, argv)), env=env, stderr=subprocess.PIPE, timeout=8)
                return data if binary_output else data.decode().strip()

            def wait(predicate, stage, seconds=12):
                deadline = time.monotonic() + seconds
                last_error = None
                while time.monotonic() < deadline:
                    try:
                        value = predicate()
                        if value:
                            return value
                    except (OSError, subprocess.SubprocessError) as error:
                        last_error = str(error)
                    time.sleep(.05)
                raise AssertionError(f"{stage}\nLast probe error {last_error}")

            def nodes(node):
                yield node
                for child in node.get("nodes", []) + node.get("floating_nodes", []):
                    yield from nodes(child)

            def window():
                tree = json.loads(command("swaymsg", "-t", "get_tree", "-r"))
                return next((node for node in nodes(tree) if (node.get("app_id") or "").startswith("org.jwm.Notes")), None)

            def keys(*args):
                # A headless seat needs a keyboard capability announcement before
                # winit can bind the first actual shortcut from each wtype client.
                command("wtype", "-k", "Shift_L", "-s", "250", *args)
                time.sleep(.10)

            def shortcut(key, shift=False):
                modifiers = ["-M", "ctrl"] + (["-M", "shift"] if shift else [])
                releases = (["-m", "shift"] if shift else []) + ["-m", "ctrl"]
                keys(*modifiers, "-k", key, *releases)

            def capture(name):
                path = evidence / (name + ".png")
                command("grim", "-o", "HEADLESS-1", path)
                return path

            def picture_visible(managed=True):
                with Image.open(capture("latest")) as frame:
                    start = ((1280 + (236 if managed else 0)) // 2 + 12) * scale
                    crop = frame.convert("RGB").crop((start, 145 * scale, frame.width - 20 * scale, frame.height - 65 * scale))
                    pixels = list(crop.getdata())
                red = sum(r > 180 and g < 70 and b < 70 for r, g, b in pixels)
                green = sum(r < 70 and g > 160 and b < 70 for r, g, b in pixels)
                return red > 8000 * scale and green > 1200 * scale

            def split_open():
                with Image.open(capture("latest")) as frame:
                    frame = frame.convert("RGB")
                    x = ((1280 + 236) // 2) * scale
                    rows = range(145 * scale, frame.height - 65 * scale)
                    return sum(sum(abs(a - b) for a, b in zip(frame.getpixel((x, y)),
                               frame.getpixel((x + 3 * scale, y)))) > 30 for y in rows) > len(rows) * .75

            def await_optional_picture(seconds=1.2):
                deadline = time.monotonic() + seconds
                while time.monotonic() < deadline:
                    if picture_visible():
                        return True
                    time.sleep(.05)
                return False

            def record(name):
                capture(name)
                checks.append(name)
                print("PASS " + name, flush=True)

            def launch(note, notebook=None):
                argv = [binary]
                if notebook:
                    argv += ["--notebook", notebook]
                process = spawn(*argv, "--", note)
                node = wait(window, "Native Notes window did not appear")
                command("swaymsg", f"[con_id={node['id']}] focus")
                keys("-k", "Shift_L")
                return process

            def close(process):
                shortcut("w")
                wait(lambda: process.poll() is not None, "Native Notes window did not close")
                assert process.returncode == 0

            owner = None
            def clipboard(path, mime):
                nonlocal owner
                with path.open("rb") as source:
                    next_owner = spawn("wl-copy", "--foreground", "--type", mime, stdin=source)
                wait(lambda: mime in command("wl-paste", "--list-types").splitlines(), "Private clipboard offer missing")
                if owner is not None and owner.poll() is None:
                    owner.terminate()
                    owner.wait(timeout=3)
                owner = next_owner

            try:
                spawn("sway", "--unsupported-gpu", "-c", config)
                env["SWAYSOCK"] = str(wait(lambda: next(runtime.glob("sway-ipc.*.sock"), None), "Private Sway socket"))
                env["WAYLAND_DISPLAY"] = wait(lambda: next((p.name for p in runtime.glob("wayland-*") if p.is_socket()), None), "Private Wayland socket")
                image = Image.new("RGBA", (320, 180), (240, 20, 20, 255))
                draw = ImageDraw.Draw(image)
                draw.rectangle((16, 16, 125, 95), fill=(20, 210, 20, 255))
                draw.rectangle((230, 115, 300, 165), fill=(30, 40, 230, 128))
                sample = evidence / "clipboard-source.png"
                image.save(sample)
                notebook = work / "notebook"
                daily = notebook / "Daily"
                daily.mkdir(parents=True, mode=0o700)
                note = daily / "images.md"
                original = "# Wayland 图片便签\n\n"
                note.write_text(original)
                app = launch(note, notebook)
                shortcut("End")
                clipboard(sample, "image/png")
                shortcut("v")
                wait(lambda: "![" in note.read_text() and ".jwm-attachments/" in note.read_text(), "Wayland Ctrl+V did not save an image attachment")
                inserted = note.read_text()
                link = re.search(r"!\[[^\n]*\]\(<([^>]+)>\)", inserted)
                assert link, inserted
                target = (note.parent / link.group(1)).resolve()
                assert target.parent == notebook / ".jwm-attachments"
                assert re.fullmatch(r"[a-f0-9]{64}", target.name)
                assert hashlib.sha256(target.read_bytes()).hexdigest() == target.name
                assert target.stat().st_mode & 0o777 == 0o400
                with Image.open(target) as stored:
                    assert stored.convert("RGBA").tobytes() == image.tobytes()
                wait(picture_visible, "Pasted image pixels did not appear in the inline preview")
                record("wayland-clipboard-image-inline")
                shortcut("z")
                shortcut("s")
                wait(lambda: note.read_text() == original, "Undo did not remove the image as one source edit")
                shortcut("z", shift=True)
                shortcut("s")
                wait(lambda: note.read_text() == inserted, "Redo did not restore the image reference")
                wait(picture_visible, "Redo did not restore image pixels")
                record("wayland-image-undo-redo")
                shortcut("End")
                keys("-k", "Return")
                shortcut("v")
                wait(lambda: note.read_text().count("![") == 2, "Second image paste did not insert a second reference")
                objects = [entry.name for entry in target.parent.iterdir() if re.fullmatch(r"[a-f0-9]{64}", entry.name)]
                assert objects == [target.name], objects
                record("wayland-image-deduplication")
                close(app)
                app = launch(note, notebook)
                # Image-containing notes can open their split automatically.
                # Give that default a chance before requesting a hidden split.
                if not await_optional_picture() and not split_open():
                    shortcut("p", shift=True)
                wait(picture_visible, "Restart did not resolve the nested notebook image")
                record("wayland-image-reopen")
                plain = work / "plain.txt"
                plain.write_text("Wayland 文本粘贴")
                clipboard(plain, "text/plain;charset=utf-8")
                shortcut("End")
                keys("-k", "Return")
                shortcut("v")
                shortcut("s")
                wait(lambda: plain.read_text() in note.read_text(), "Text clipboard stopped working after image paste")
                record("wayland-text-after-image")
                close(app)
                external = work / "external.md"
                external_original = "# 外部文档\n\n"
                external.write_text(external_original)
                app = launch(external)
                shortcut("End")
                clipboard(sample, "image/png")
                shortcut("v")
                wait(lambda: picture_visible(False), "External Markdown image did not display")
                assert external.read_text() == external_original, "External image paste unexpectedly autosaved the source"
                shortcut("s")
                wait(lambda: "![" in external.read_text(), "Explicit save did not save the external image reference")
                record("wayland-external-image-explicit-save")
                close(app)
                result = {"status": "passed", "backend": "private headless Wayland", "scale": scale, "checks": checks}
                (evidence / "receipt.json").write_text(json.dumps(result, ensure_ascii=False, indent=2) + "\n")
                (evidence / "failure.png").unlink(missing_ok=True)
                print("Evidence " + str(evidence), flush=True)
            except BaseException:
                if env.get("WAYLAND_DISPLAY"):
                    try:
                        capture("failure")
                    except subprocess.SubprocessError:
                        pass
                raise
            finally:
                for process in reversed(owned):
                    if process.poll() is None:
                        process.terminate()
                        try:
                            process.wait(timeout=3)
                        except subprocess.TimeoutExpired:
                            process.kill()
                            process.wait(timeout=3)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
