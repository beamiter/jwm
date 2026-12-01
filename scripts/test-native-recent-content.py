#!/usr/bin/env python3
"""Exercise the four real producers and the Files recent dialog on owned X11 and D-Bus."""

import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import wave


def wait(predicate, description):
    deadline = time.monotonic() + 12
    while time.monotonic() < deadline:
        result = predicate()
        if result:
            return result
        time.sleep(.04)
    raise AssertionError(description)


def run(args, root):
    import pyatspi
    from PIL import Image
    from gi.repository import GLib

    if not (os.environ.get("DISPLAY") and os.environ.get("DBUS_SESSION_BUS_ADDRESS")
            and os.environ.get("JWM_RECENT_TEST_OWNED") == "1"):
        raise RuntimeError("This probe requires an owned display, bus and home")

    image = root / "owned recent image.png"
    Image.new("RGB", (480, 300), (209, 46, 31)).save(image)
    note = root / "owned recent note.md"
    note.write_text("# Owned recent note\nA published Markdown document.\n")
    audio = root / "owned recent audio.wav"
    with wave.open(str(audio), "wb") as output:
        output.setparams((1, 2, 48000, 0, "NONE", "not compressed"))
        output.writeframes(bytes(96000 * 4))
    clip = root / "owned recent video.mp4"
    subprocess.run(["ffmpeg", "-v", "error", "-nostdin", "-f", "lavfi", "-i",
                    "color=green:size=160x90:rate=20:duration=4", "-c:v", "libx264",
                    "-pix_fmt", "yuv420p", clip], check=True, timeout=20)
    later = root / "opened after disabling.png"
    Image.new("RGB", (480, 300), (50, 120, 210)).save(later)

    home = Path(os.environ["HOME"])
    apps = home / "data/applications"
    apps.mkdir(parents=True)
    desktop = apps / "org.jwm.ImageViewer.desktop"
    quoted = str(args.viewer).replace("\\", "\\\\").replace('"', '\\"')
    desktop.write_text("[Desktop Entry]\nType=Application\nName=JWM Image Viewer\n"
                       f'Exec="{quoted}" %U\nMimeType=image/png;\n')
    config = home / "config"
    config.mkdir()
    (config / "mimeapps.list").write_text("[Default Applications]\nimage/png=org.jwm.ImageViewer.desktop;\n")
    record = home / "state/jwm-content-recent/recent-v1"

    logs = root / "apps.log"
    processes = []
    with logs.open("wb") as trace:
        def launch(binary, *files):
            app = subprocess.Popen([binary, "--", *files], stdout=trace, stderr=trace)
            processes.append(app)
            return app

        def children(node):
            return [node[i] for i in range(min(node.childCount, 256))]

        def files_nodes():
            pending = [pyatspi.Registry.getDesktop(0)]
            matched = []
            while pending and len(matched) < 1200:
                node = pending.pop()
                if node is None:
                    continue
                try:
                    role = node.getRoleName()
                    if role == "desktop frame":
                        pending.extend(children(node))
                    elif node.get_process_id() == files.pid:
                        matched.append((node, node.name, role))
                        pending.extend(children(node))
                except (GLib.Error, IndexError):
                    pass
            assert files.poll() is None, "Files exited during the native history test"
            return matched

        def in_dialog(node):
            while node is not None:
                if node.getRoleName() == "dialog":
                    return node.name == "JWM Files · 最近打开的内容"
                node = node.parent
            return False

        def named(label, roles=None, dialog_only=False):
            for node, name, role in files_nodes():
                if name not in (label, f"{label} {label}") or (roles is not None and role not in roles):
                    continue
                try:
                    if not dialog_only or in_dialog(node):
                        return node
                except GLib.Error:
                    continue
            return None

        def press(label, roles=None, *, pointer=False):
            def available():
                node = named(label, roles)
                try:
                    return node if node and node.getState().contains(pyatspi.STATE_SENSITIVE) else None
                except GLib.Error:
                    # Menus replace their accessible children during dismissal.
                    return None
            node = wait(available, f"Missing available control {label!r}")
            if not pointer and node.queryAction().nActions:
                assert node.queryAction().doAction(0), label
            else:
                title = "JWM Files · 最近打开的内容" if in_dialog(node) else "^JWM Files"
                window = wait(lambda: viewer_window(title), f"Window not visible for {label!r}")
                rect = node.queryComponent().getExtents(pyatspi.WINDOW_COORDS)
                assert rect.width > 0 and rect.height > 0, label
                subprocess.run(["xdotool", "windowraise", window, "windowfocus", "--sync", window,
                                "mousemove", "--window", window,
                                str(rect.x + rect.width // 2), str(rect.y + rect.height // 2),
                                "click", "1"], check=True, timeout=2)

        def dialog():
            press("操作", {"push button", "toggle button", "menu button"}, pointer=True)
            press("最近打开的内容…")
            wait(lambda: named("记录最近打开的内容"), "Recent content dialog did not open")

        def viewer_window(name):
            result = subprocess.run(["xdotool", "search", "--onlyvisible", "--name", name],
                                    capture_output=True, text=True, timeout=2)
            return result.stdout.splitlines()[0] if result.returncode == 0 else None

        def recorded(file):
            return record.exists() and os.fsencode(file) in record.read_bytes()

        def image_pixel(window):
            pixels = subprocess.check_output(["import", "-window", window, "-gravity", "Center",
                                              "-crop", "1x1+0+0", "-depth", "8", "rgb:-"], timeout=3)
            return len(pixels) == 3 and pixels[0] > 195 and pixels[1] < 60 and pixels[2] < 50

        try:
            files = launch(args.files, root)
            viewer = launch(args.viewer, image)
            wait(lambda: viewer_window(image.name), "Initial Viewer window missing")
            time.sleep(.2)
            assert not record.exists(), "Opening while recording is off created a record"
            viewer.terminate()
            viewer.wait(timeout=5)

            dialog()
            press("记录最近打开的内容", {"check box"})
            wait(record.is_file, "Opt-in did not persist")
            press("关闭", {"push button"})
            wait(lambda: viewer_window("JWM Files · 最近打开的内容") is None, "Dialog failed to close")

            for binary, fixture in ((args.viewer, image), (args.notes, note),
                                    (args.music, audio), (args.video, clip)):
                app = launch(binary, fixture)
                if binary == args.viewer:
                    window = wait(lambda: viewer_window(image.name), "Viewer did not open the history fixture")
                    wait(lambda: image_pixel(window), "Viewer did not display the history fixture")
                    subprocess.run(["xdotool", "windowfocus", "--sync", window, "key", "ctrl+w"],
                                   check=True, timeout=3)
                    app.wait(timeout=5)
                wait(lambda: recorded(fixture), f"Missing history from {binary.name}")

            assert record.stat().st_mode & 0o777 == 0o600
            assert record.parent.stat().st_mode & 0o777 == 0o700
            dialog()
            for fixture in (image, note, audio, clip):
                wait(lambda fixture=fixture: named(fixture.name, dialog_only=True), f"Missing {fixture.name} in Files")

            def select(label):
                node = wait(lambda: named(label, dialog_only=True), f"Missing row label {label}")
                while node.getRoleName() != "list item":
                    node = node.parent
                    assert node is not None, label
                assert node.parent.querySelection().selectChild(node.getIndexInParent()), label

            select(image.name)
            press("打开", {"push button"})
            reopened = wait(lambda: viewer_window(image.name), "Recent image did not open via its default application")
            wait(lambda: image_pixel(reopened), "The reopened image did not display the original pixels")
            wait(lambda: viewer_window("JWM Files · 最近打开的内容") is None, "History dialog did not close after opening")
            subprocess.run(["xdotool", "windowfocus", "--sync", reopened, "key", "ctrl+w"], check=True, timeout=3)
            wait(lambda: viewer_window(image.name) is None, "Reopened viewer did not close")

            replacement = root / "replacement.png"
            Image.new("RGB", (480, 300), (8, 242, 50)).save(replacement)
            replacement.replace(image)
            dialog()
            select(image.name)
            press("打开", {"push button"})
            wait(lambda: named("最近记录已清除、文件已变化或无法打开。请从所在文件夹重新选择。"),
                 "Files allowed a recent path to resolve to different content")
            press("清除记录", {"push button"})
            wait(lambda: not any(recorded(fixture) for fixture in (image, note, audio, clip)), "Clear retained recorded paths")
            press("记录最近打开的内容", {"check box"})
            wait(lambda: named("记录已关闭。开启后仅记录本机原生应用中打开的内容。"), "Opt-out did not complete")
            launch(args.viewer, later)
            wait(lambda: viewer_window(later.name), "Viewer did not present the untracked image")
            time.sleep(.3)
            assert not recorded(later), "Opening after opt-out persisted a path"
            print(json.dumps({"passed": True, "producers": ["image", "notes", "music", "video"],
                              "default_handler_reopen_pixels": True, "replacement_rejected": True,
                              "opt_in_clear_opt_out": True, "display": "owned X11 and D-Bus"}))
        except Exception:
            if "files" in locals() and files.poll() is None:
                print([(role, name) for _, name, role in files_nodes() if name][:55], file=sys.stderr)
            print(logs.read_text(errors="replace"), file=sys.stderr)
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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("files", "viewer", "notes", "music", "video"):
        parser.add_argument(f"--{name}", required=True, type=Path)
    parser.add_argument("--owned-session", type=Path, help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.owned_session:
        run(args, args.owned_session)
        return
    with tempfile.TemporaryDirectory(prefix="jwm-recent-content-") as temporary:
        root = Path(temporary)
        home, runtime = root / "home", root / "runtime"
        home.mkdir(mode=0o700)
        runtime.mkdir(mode=0o700)
        env = {**os.environ, "HOME": str(home), "XDG_STATE_HOME": str(home / "state"),
               "XDG_CONFIG_HOME": str(home / "config"), "XDG_DATA_HOME": str(home / "data"),
               "XDG_CACHE_HOME": str(home / "cache"), "XDG_RUNTIME_DIR": str(runtime),
               "GDK_BACKEND": "x11", "GIO_USE_VFS": "local", "GTK_USE_PORTAL": "0",
               "GST_PLUGIN_FEATURE_RANK": "pulsesink:0,pipewiresink:0,alsasink:0,osssink:0,oss4sink:0,jackaudiosink:0,openalsink:0",
               "GTK_A11Y": "atspi", "NO_AT_BRIDGE": "0", "JWM_RECENT_TEST_OWNED": "1"}
        for key in ("DISPLAY", "XAUTHORITY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET",
                    "DBUS_SESSION_BUS_ADDRESS", "AT_SPI_BUS_ADDRESS", "PULSE_SERVER", "PIPEWIRE_REMOTE"):
            env.pop(key, None)
        args_for_child = [value for name in ("files", "viewer", "notes", "music", "video")
                          for value in (f"--{name}", str(getattr(args, name).resolve(strict=True)))]
        subprocess.run(["xvfb-run", "-a", "-s", "-screen 0 1280x900x24 -nolisten tcp",
                        "dbus-run-session", "--", sys.executable, __file__, *args_for_child,
                        "--owned-session", root], check=True, timeout=120, env=env)


if __name__ == "__main__":
    main()
