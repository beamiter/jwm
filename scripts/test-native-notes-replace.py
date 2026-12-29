#!/usr/bin/env python3
"""Exercise native Notes find/replace on disposable X11 and D-Bus sessions.

Uses private HOME/XDG directories and Xvfb. Checks exact BOM/CRLF saves,
current/all replacement, grouped undo/redo, selection seeding, pointer fields
and actions, empty replacement, managed-note autosave, Unicode search modes,
and normal editing.
Requires Xvfb, xdotool, xprop, xclip, ImageMagick import, D-Bus and Pillow.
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
    parser.add_argument("--binary", type=Path, default=ROOT / "target/native-apps/debug/jwm-notes")
    parser.add_argument("--evidence-dir", type=Path)
    parser.add_argument("--under-bus", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    for tool in ("dbus-run-session", "Xvfb", "xdotool", "xprop", "xclip", "import"):
        if not shutil.which(tool):
            parser.error(f"required tool is unavailable: {tool}")
    binary = args.binary.resolve()
    if not binary.is_file():
        parser.error(f"binary is missing: {binary}")
    evidence = args.evidence_dir or Path(tempfile.mkdtemp(prefix="jwm-notes-replace-evidence-"))
    evidence = evidence.resolve()
    evidence.mkdir(parents=True, exist_ok=True)
    if not args.under_bus:
        with tempfile.TemporaryDirectory(prefix="jwm-replace-bus-") as private:
            env = os.environ.copy()
            for name in ("DBUS_SESSION_BUS_ADDRESS", "AT_SPI_BUS_ADDRESS", "DISPLAY",
                         "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "NO_AT_BRIDGE", "XAUTHORITY"):
                env.pop(name, None)
            for name in ("HOME", "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME", "XDG_CACHE_HOME",
                         "XDG_DATA_HOME", "XDG_STATE_HOME"):
                path = Path(private) / name
                path.mkdir(mode=0o700)
                env[name] = str(path)
            return subprocess.call(["dbus-run-session", "--", sys.executable, __file__,
                                    "--binary", str(binary), "--evidence-dir", str(evidence),
                                    "--under-bus"], env=env)

    from PIL import Image
    owned = []
    checks = []
    active = None
    with tempfile.TemporaryDirectory(prefix="jwm-replace-ui-") as private:
        work = Path(private)
        with (evidence / "apps.log").open("w+") as log:
            server = subprocess.Popen(["Xvfb", "-displayfd", "1", "-noreset", "-nolisten", "tcp",
                                       "-screen", "0", "1280x900x24"],
                                      stdout=subprocess.PIPE, stderr=log)
            owned.append(server)
            display = server.stdout.readline().decode().strip()
            server.stdout.close()
            if not display.isdigit():
                raise RuntimeError("private Xvfb did not report its display")
            env = os.environ.copy()
            env.update(DISPLAY=":" + display, JWM_APP_THEME="standalone", GIO_USE_VFS="local",
                       LANG="C.UTF-8", LC_ALL="C.UTF-8", WINIT_UNIX_BACKEND="x11")
            for name in ("HOME", "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME", "XDG_CACHE_HOME",
                         "XDG_DATA_HOME", "XDG_STATE_HOME", "TMPDIR"):
                path = work / name
                path.mkdir(mode=0o700)
                env[name] = str(path)
            for name in ("WAYLAND_DISPLAY", "WAYLAND_SOCKET", "AT_SPI_BUS_ADDRESS"):
                env.pop(name, None)

            def command(*argv, timeout=5):
                return subprocess.check_output(list(map(str, argv)), env=env,
                                               stderr=subprocess.PIPE, timeout=timeout).decode().strip()

            def wait(predicate, stage):
                deadline = time.monotonic() + 10
                last_error = None
                while time.monotonic() < deadline:
                    try:
                        result = predicate()
                        if result:
                            return result
                    except subprocess.SubprocessError as error:
                        last_error = repr(error)
                    time.sleep(.04)
                raise AssertionError(f"timed out waiting for {stage}, last probe {last_error}")

            def key(*keys):
                command("xdotool", "key", "--clearmodifiers", *keys)
                time.sleep(.12)

            def paste(text):
                subprocess.run(["xclip", "-selection", "clipboard", "-in"], input=text.encode(),
                               env=env, stdout=subprocess.DEVNULL, stderr=log, timeout=5, check=True)
                key("ctrl+v")

            def screenshot(name):
                image = Image.open(io.BytesIO(subprocess.check_output(
                    ["import", "-window", str(active), "png:-"], env=env, timeout=5)))
                image.save(evidence / (name + ".png"))

            def record(name):
                checks.append(name)
                print("PASS", name, flush=True)

            def window(title):
                ids = command("xdotool", "search", "--onlyvisible", "--class", "org.jwm").splitlines()
                return next((wid for wid in ids if title in command("xprop", "-id", wid, "_NET_WM_NAME")), None)

            def launch(path, title=None, notebook=None):
                nonlocal active
                argv = [str(binary)]
                if notebook:
                    argv += ["--notebook", str(notebook)]
                argv += ["--", str(path)]
                app = subprocess.Popen(argv, env=env, stdout=log, stderr=log)
                owned.append(app)
                active = wait(lambda: window(title or path.name), "Notes window")
                command("xdotool", "windowfocus", "--sync", active)
                time.sleep(.25)
                return app

            def close(app):
                key("ctrl+w")
                wait(lambda: app.poll() is not None, "Notes clean close")
                assert app.returncode == 0

            def expect(path, source, label):
                wait(lambda: path.read_bytes() == source, label)

            def open_replace(query, replacement):
                key("ctrl+Home", "ctrl+h", "ctrl+a")
                paste(query)
                key("Tab", "ctrl+a")
                paste(replacement)

            try:
                external = work / "river-research.md"
                source = ("# 河岸声音档案\r\n\r\n"
                          "## 周末收音计划\r\n"
                          "沿着河岸寻找 bird，记录它的叫声与飞行方向。\r\n"
                          "清晨在桥边看见一只 bird，午后又听见一只 bird。\r\n\r\n"
                          "- bird 是本次需要统一替换的英文标签。\r\n"
                          "- Bird 是保留大小写的对照记录。\r\n"
                          "- 保存原始录音，补充时间与地点。\r\n")
                bom = b"\xef\xbb\xbf"
                original = bom + source.encode()
                external.write_bytes(original)
                app = launch(external)
                open_replace("bird", "灰鹡鸰")
                screenshot("replace-chinese-fields")
                assert external.read_bytes() == original, "editing search fields changed source"
                key("Return", "ctrl+s")
                first = bom + source.replace("bird", "灰鹡鸰", 1).encode()
                expect(external, first, "current replace and BOM/CRLF save")
                record("current-replace-bom-crlf")
                key("ctrl+Return", "ctrl+s")
                all_replaced = bom + source.replace("bird", "灰鹡鸰").encode()
                expect(external, all_replaced, "replace all and case-sensitive source")
                screenshot("replace-all-live-document")
                record("replace-all-keyboard")
                key("Escape", "ctrl+z", "ctrl+s")
                expect(external, first, "replace-all undo is one edit")
                key("ctrl+z", "ctrl+s")
                expect(external, original, "current replace undo is one edit")
                key("ctrl+shift+z", "ctrl+shift+z", "ctrl+s")
                expect(external, all_replaced, "redo both replacement transactions")
                record("grouped-undo-redo-and-save")
                key("ctrl+End")
                paste("完成复核")
                key("ctrl+s")
                expect(external, all_replaced + "完成复核".encode(), "source editing after Escape")
                record("escape-restores-document-editing")
                close(app)

                selected = work / "selected.md"
                selected_text = "bird 河岸鸟类观察\r\nbird 保留时间地点\r\nbird 补充录音编号\r\n"
                selected.write_bytes(bom + selected_text.encode())
                app = launch(selected)
                key("ctrl+Home", "shift+Right", "shift+Right", "shift+Right", "shift+Right", "ctrl+h")
                # A seeded query opens with replacement focus. Inspect the query
                # using only the private clipboard, then return through Tab.
                key("shift+Tab", "ctrl+a", "ctrl+c")
                assert command("xclip", "-selection", "clipboard", "-o") == "bird", "selection did not seed Ctrl+H"
                key("Tab", "ctrl+a")
                paste("heron")
                key("Return", "ctrl+s")
                selected_once = bom + selected_text.replace("bird", "heron", 1).encode()
                expect(selected, selected_once, "selected text seed and replacement focus")
                record("selection-seeding-and-tab-focus")
                width = int(re.search(r"WIDTH=(\d+)", command("xdotool", "getwindowgeometry", "--shell", active)).group(1))
                # Pointer activation uses the native find bar's shared geometry.
                command("xdotool", "mousemove", "--window", active, 100, 130, "click", "1")
                key("ctrl+a")
                paste("bird")
                command("xdotool", "mousemove", "--window", active, 100, 178, "click", "1")
                key("ctrl+a")
                paste("鹭鸟")
                command("xdotool", "mousemove", "--window", active, width - 278, 177, "click", "1")
                key("ctrl+s")
                pointer_once = bom + selected_text.replace("bird", "heron", 1).replace("bird", "鹭鸟", 1).encode()
                expect(selected, pointer_once, "pointer field and current action")
                record("pointer-query-replacement-and-current-action")
                command("xdotool", "mousemove", "--window", active, 100, 178, "click", "1")
                key("ctrl+a", "BackSpace")
                command("xdotool", "mousemove", "--window", active, width - 109, 177, "click", "1")
                key("ctrl+s")
                deleted = pointer_once.decode("utf-8-sig").replace("bird", "")
                expect(selected, bom + deleted.encode(), "empty replacement deletes remaining matches")
                key("Escape", "ctrl+z", "ctrl+s")
                expect(selected, pointer_once, "delete-all undo")
                key("ctrl+shift+z", "ctrl+s")
                expect(selected, bom + deleted.encode(), "delete-all redo")
                record("pointer-replace-all-empty-replacement-and-undo")
                close(app)

                modes = work / "search-modes.md"
                mode_source = "# 匹配模式\r\ncat Cat CAT cats concatenate cat_1\r\n"
                mode_original = bom + mode_source.encode()
                modes.write_bytes(mode_original)
                app = launch(modes)
                open_replace("cat", "鹭鸟")
                key("alt+c", "alt+w")
                screenshot("replace-ignore-case-whole-word")
                key("ctrl+Return", "ctrl+s")
                expected_modes = bom + mode_source.replace("cat Cat CAT", "鹭鸟 鹭鸟 鹭鸟").encode()
                expect(modes, expected_modes, "case and whole-word mode replacement")
                key("Escape", "ctrl+z", "ctrl+s")
                expect(modes, mode_original, "mode replacement one-step undo")
                key("ctrl+shift+z", "ctrl+s")
                expect(modes, expected_modes, "mode replacement redo")
                record("case-and-word-shortcuts-replace-undo-redo")
                close(app)

                unicode_path = work / "unicode-modes.md"
                unicode_source = "# Unicode 原文边界\r\nK K k\r\nİ i\u0307 I i\r\n猫猫 猫咪\r\n"
                unicode_original = bom + unicode_source.encode()
                unicode_path.write_bytes(unicode_original)
                app = launch(unicode_path)
                open_replace("k", "X")
                key("alt+c", "ctrl+Return", "ctrl+s")
                expect(unicode_path, bom + unicode_source.replace("K K k", "X X X").encode(),
                       "Unicode case mapping kept original source byte lengths")
                key("Escape", "ctrl+z", "ctrl+s")
                expect(unicode_path, unicode_original, "Unicode case replacement undo")
                # Existing query and replacement fields remain available after
                # closing the bar. Pointer selection explicitly chooses each one.
                key("ctrl+h")
                command("xdotool", "mousemove", "--window", active, 100, 130, "click", "1")
                key("ctrl+a")
                paste("i\u0307")
                command("xdotool", "mousemove", "--window", active, 100, 178, "click", "1")
                key("ctrl+a")
                paste("点")
                key("ctrl+Return", "ctrl+s")
                dotted = bom + unicode_source.replace("İ i\u0307 I i", "点 点 I i").encode()
                expect(unicode_path, dotted, "expanded lowercase match selected complete source scalars")
                key("Escape", "ctrl+z", "ctrl+s")
                expect(unicode_path, unicode_original, "expanded lowercase replacement undo")
                key("ctrl+h")
                command("xdotool", "mousemove", "--window", active, 100, 130, "click", "1")
                key("ctrl+a")
                paste("猫")
                command("xdotool", "mousemove", "--window", active, 100, 178, "click", "1")
                key("ctrl+a")
                paste("鸟")
                key("alt+w", "ctrl+Return", "ctrl+s")
                expect(unicode_path, bom + unicode_source.replace("猫", "鸟").encode(),
                       "Unicode whole-word boundaries kept Chinese source offsets")
                screenshot("replace-unicode-source-ranges")
                key("Escape", "ctrl+z", "ctrl+s")
                expect(unicode_path, unicode_original, "Chinese whole-word replace undo")
                record("unicode-case-expansion-and-chinese-word-ranges")
                close(app)

                notebook = work / "notebook"
                notebook.mkdir(mode=0o700)
                managed = notebook / "managed.md"
                managed_text = "# 湖畔观察\n\nbird 清晨记录\nbird 午后记录\nbird 夜间记录\n"
                managed.write_text(managed_text)
                app = launch(managed, title="湖畔观察", notebook=notebook)
                open_replace("bird", "苍鹭")
                key("Return")
                managed_first = managed_text.replace("bird", "苍鹭", 1).encode()
                expect(managed, managed_first, "managed current replace autosave")
                key("ctrl+Return")
                managed_all = managed_text.replace("bird", "苍鹭").encode()
                expect(managed, managed_all, "managed replace-all autosave")
                screenshot("managed-replace-autosave")
                key("Escape", "ctrl+z")
                expect(managed, managed_first, "managed grouped undo autosave")
                key("ctrl+shift+z")
                expect(managed, managed_all, "managed redo autosave")
                record("managed-autosave-replace-current-all-undo-redo")
                close(app)
                log.flush()
                assert not any(message in (evidence / "apps.log").read_text() for message in ("panicked", "CRITICAL"))
                (evidence / "receipt.json").write_text(json.dumps({"status": "passed", "checks": checks,
                     "backend": "private Xvfb X11", "binary": str(binary), "evidence": str(evidence)}, ensure_ascii=False, indent=2) + "\n")
                print("Evidence", evidence, flush=True)
            except BaseException:
                if active:
                    screenshot("failure")
                log.flush()
                raise
            finally:
                for app in reversed(owned):
                    if app.poll() is None:
                        app.terminate()
                        try:
                            app.wait(timeout=3)
                        except subprocess.TimeoutExpired:
                            app.kill()
                            app.wait(timeout=3)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
