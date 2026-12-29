#!/usr/bin/env python3
"""Check native Markdown writing actions in a disposable X11 session.

Requires Xvfb, D-Bus, xdotool, xprop, xclip, ImageMagick and Pillow. The test
owns its display, clipboard, notebooks and HOME/XDG directories.
"""
import argparse
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=ROOT / "target/native-apps/debug/jwm-notes")
    parser.add_argument("--evidence-dir", type=Path)
    parser.add_argument("--under-bus", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    binary = args.binary.resolve()
    if not binary.is_file():
        parser.error(f"Missing Notes binary {binary}")
    for program in ("dbus-run-session", "Xvfb", "xdotool", "xprop", "xclip", "import"):
        if not shutil.which(program):
            parser.error(f"Missing tool {program}")
    evidence = (args.evidence_dir or Path(tempfile.mkdtemp(prefix="jwm-notes-writing-evidence-"))).resolve()
    evidence.mkdir(parents=True, exist_ok=True)
    if not args.under_bus:
        with tempfile.TemporaryDirectory(prefix="jwm-notes-writing-bus-") as private:
            env = dict(os.environ)
            for name in ("DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "AT_SPI_BUS_ADDRESS",
                         "DBUS_SESSION_BUS_ADDRESS", "XAUTHORITY"):
                env.pop(name, None)
            for name in ("HOME", "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME"):
                directory = Path(private) / name
                directory.mkdir(mode=0o700)
                env[name] = str(directory)
            return subprocess.call(["dbus-run-session", "--", sys.executable, __file__, "--binary", str(binary),
                                    "--evidence-dir", str(evidence), "--under-bus"], env=env)
    from PIL import Image, ImageChops
    checks = []
    owned = []
    active = None
    with tempfile.TemporaryDirectory(prefix="jwm-notes-writing-ui-") as private, (evidence / "apps.log").open("w+") as log:
        work = Path(private)
        env = dict(os.environ, JWM_APP_THEME="standalone", GIO_USE_VFS="local", LANG="C.UTF-8", LC_ALL="C.UTF-8")
        for name in ("HOME", "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "TMPDIR"):
            directory = work / name
            directory.mkdir(mode=0o700)
            env[name] = str(directory)
        for name in ("WAYLAND_DISPLAY", "WAYLAND_SOCKET", "AT_SPI_BUS_ADDRESS"):
            env.pop(name, None)
        display = subprocess.Popen(["Xvfb", "-displayfd", "1", "-noreset", "-nolisten", "tcp", "-screen", "0", "1280x900x24"],
                                   stdout=subprocess.PIPE, stderr=log)
        owned.append(display)
        number = display.stdout.readline().decode().strip()
        display.stdout.close()
        if not number.isdigit():
            raise RuntimeError("Private Xvfb did not report a display")
        env["DISPLAY"] = ":" + number

        def command(*argv):
            return subprocess.check_output(list(map(str, argv)), env=env, stderr=subprocess.PIPE, timeout=7).decode().strip()

        def wait(predicate, message):
            deadline = time.monotonic() + 10
            while time.monotonic() < deadline:
                try:
                    result = predicate()
                    if result:
                        return result
                except (subprocess.SubprocessError, FileNotFoundError):
                    pass
                time.sleep(.05)
            raise AssertionError(message)

        def key(*keys):
            command("xdotool", "key", "--clearmodifiers", *keys)
            time.sleep(.14)

        def paste(value):
            subprocess.run(["xclip", "-selection", "clipboard", "-in"], input=value.encode(), env=env,
                           stdout=subprocess.DEVNULL, stderr=log, check=True, timeout=5)
            key("ctrl+v")

        def shot(name=None):
            image = Image.open(io.BytesIO(subprocess.check_output(["import", "-window", active, "png:-"], env=env, timeout=7))).convert("RGB")
            if name:
                image.save(evidence / (name + ".png"))
            return image

        def record(name):
            checks.append(name)
            print("PASS " + name, flush=True)

        def launch(path, notebook=None):
            nonlocal active
            argv = [str(binary)]
            if notebook:
                argv += ["--notebook", str(notebook)]
            app = subprocess.Popen([*argv, "--", str(path)], env=env, stdout=log, stderr=log)
            owned.append(app)
            active = wait(lambda: command("xdotool", "search", "--onlyvisible", "--class", "org.jwm.Notes").splitlines(), "Notes window did not appear")[0]
            command("xdotool", "windowfocus", "--sync", active)
            time.sleep(.25)
            return app

        def close(app):
            key("ctrl+w")
            wait(lambda: app.poll() is not None, "Notes did not close")
            assert app.returncode == 0

        def expect(path, expected, message):
            wait(lambda: path.read_bytes() == expected, message)

        def select_word():
            key("ctrl+Home", "shift+Right", "shift+Right", "shift+Right", "shift+Right")

        bom = b"\xef\xbb\xbf"
        source = "bird 河岸观察\r\n\r\n## 本周记录\r\n- 记录地点和时间\r\n- 保存原始图片与录音\r\n"
        original = bom + source.encode()
        try:
            for name, shortcut, marker in [("bold", "ctrl+b", "**"), ("italic", "ctrl+i", "_"), ("inline-code", "ctrl+grave", "`")]:
                path = work / (name + ".md")
                path.write_bytes(original)
                app = launch(path)
                select_word()
                key(shortcut, "ctrl+s")
                formatted = bom + (marker + "bird" + marker + source[4:]).encode()
                expect(path, formatted, f"{name} did not format the exact selection")
                key(shortcut, "ctrl+s")
                expect(path, original, f"{name} did not remove its own markers")
                key("ctrl+z", "ctrl+s")
                expect(path, formatted, f"{name} undo was not one transaction")
                key("ctrl+z", "ctrl+s")
                expect(path, original, f"{name} second undo did not restore original bytes")
                key("ctrl+shift+z", "ctrl+s")
                expect(path, formatted, f"{name} redo did not restore markers")
                record("markdown-" + name + "-selection-undo-redo")
                close(app)

            path = work / "tasks.md"
            path.write_bytes(original)
            app = launch(path)
            key("ctrl+Home", "ctrl+shift+x", "ctrl+s")
            checked = bom + ("- [x] " + source).encode()
            expect(path, checked, "ToggleTask did not mark the current line complete")
            key("ctrl+shift+x", "ctrl+s")
            unchecked = bom + ("- [ ] " + source).encode()
            expect(path, unchecked, "ToggleTask did not clear completion")
            key("ctrl+z", "ctrl+s")
            expect(path, checked, "Task completion undo did not restore exact source")
            key("ctrl+z", "ctrl+s")
            expect(path, original, "Task prefix undo did not restore exact source")
            record("markdown-task-toggle-current-line")
            close(app)

            path = work / "continuation.md"
            initial = bom + "# 记录\r\n- [x] 发布前复核".encode()
            path.write_bytes(initial)
            app = launch(path)
            key("ctrl+End", "Return", "ctrl+s")
            expect(path, initial + b"\r\n- [ ] ", "New task did not reset completion")
            key("Return", "ctrl+s")
            expect(path, initial + b"\r\n", "Empty task did not end the list")
            key("ctrl+z", "ctrl+z", "ctrl+s")
            expect(path, initial, "Undo did not restore the original task")
            key("ctrl+End", "shift+Return", "ctrl+s")
            expect(path, initial + b"\r\n", "Shift+Enter did not insert a plain line break")
            record("task-continuation-and-empty-exit")
            close(app)

            path = work / "palette.md"
            path.write_bytes(original)
            app = launch(path)
            select_word()
            key("ctrl+k")
            paste("markdown bold")
            key("Return", "ctrl+s")
            expect(path, bom + ("**bird**" + source[4:]).encode(), "Command palette did not format the preserved selection")
            record("markdown-palette-command-selection")
            key("ctrl+Home", "ctrl+shift+p")
            before = shot()
            key("ctrl+shift+m")
            expanded = shot("markdown-writing-toolbar")
            region = (0, 64, expanded.width, 164)
            difference = ImageChops.difference(before.crop(region), expanded.crop(region)).convert("L")
            assert sum(count for value, count in enumerate(difference.histogram()) if value > 8) > 1000, "Writing toolbar did not change visible controls"
            key("ctrl+shift+m")
            collapsed = shot()
            difference = ImageChops.difference(expanded.crop(region), collapsed.crop(region)).convert("L")
            assert sum(count for value, count in enumerate(difference.histogram()) if value > 8) > 1000, "Writing toolbar did not collapse"
            key("ctrl+s")
            expect(path, bom + ("**bird**" + source[4:]).encode(), "Toolbar visibility changed source bytes")
            record("markdown-toolbar-toggle-preserves-source")
            key("ctrl+shift+m", "ctrl+Home", "Right", "Right", "shift+Right", "shift+Right", "shift+Right", "shift+Right")
            command("xdotool", "mousemove", "--window", active, 48, 130, "click", "1")
            key("ctrl+s")
            expect(path, original, "Mouse formatting did not preserve the selected content")
            key("ctrl+z", "ctrl+s")
            expect(path, bom + ("**bird**" + source[4:]).encode(), "Mouse formatting undo did not restore the whole transaction")
            shot("markdown-mouse-format-selection")
            record("markdown-toolbar-mouse-format-and-undo")
            close(app)

            path = work / "reading.md"
            path.write_bytes(original)
            app = launch(path)
            key("ctrl+Home", "Right", "Right", "Right", "Right")
            key("F8")
            reading = shot("markdown-reading-mode")
            paste("MUST_NOT_ENTER_SOURCE")
            key("ctrl+b", "ctrl+s")
            expect(path, original, "Immersive reading changed source")
            key("F8")
            paste(" RETURN")
            key("ctrl+s")
            restored = bom + ("bird RETURN" + source[4:]).encode()
            expect(path, restored, "F8 did not restore the original source caret")
            key("ctrl+z", "ctrl+s", "F8", "Escape")
            paste(" ESC")
            key("ctrl+s")
            expect(path, bom + ("bird ESC" + source[4:]).encode(), "Escape did not leave reading mode at the original caret")
            shot("markdown-reading-return-caret")
            record("markdown-reading-read-only-and-caret-return")
            close(app)
            (evidence / "receipt.json").write_text(json.dumps({"status": "passed", "checks": checks, "binary": str(binary),
                "backend": "private Xvfb X11"}, ensure_ascii=False, indent=2) + "\n")
            (evidence / "failure.png").unlink(missing_ok=True)
            print("Evidence " + str(evidence), flush=True)
        except BaseException:
            if active:
                shot("failure")
            raise
        finally:
            for app in reversed(owned):
                if app.poll() is None:
                    app.terminate()
                    try:
                        app.wait(4)
                    except subprocess.TimeoutExpired:
                        app.kill()
                        app.wait(4)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
