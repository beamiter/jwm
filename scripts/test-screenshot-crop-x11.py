#!/usr/bin/env python3
"""Exercise the actual X11 screenshot editor and inspect its exported pixels.

Build jwm, then run with Xvfb, cc, X11/Xext headers, xdotool, dbus-run-session
and Pillow (XCB). All input, captures, configuration and D-Bus traffic are
confined to the temporary session. No login display is needed.
"""

import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time

from PIL import Image, ImageGrab

from private_x11_glx import FIXTURE, ROOT, private_desktop


def wait_for(label, predicate):
    until = time.monotonic() + 30
    while time.monotonic() < until:
        result = predicate()
        if result:
            return result
        time.sleep(.10)
    raise AssertionError(f"timed out waiting for {label}")


def run_case(args, backend, work, children):
    env, ipc, power = private_desktop(work, children)
    pictures = work / "Pictures"
    pictures.mkdir()
    env["XDG_PICTURES_DIR"] = str(pictures)
    env["LP_NUM_THREADS"] = "3"
    (work / "XDG_DATA_HOME/jwm").mkdir()
    (work / "XDG_DATA_HOME/jwm/astronomy").symlink_to(ROOT / "assets/astronomy")
    jwm = [args.jwm.resolve(), "--backend", backend]
    subprocess.run([*jwm, "--gen-config"], env=env, check=True, timeout=15)
    config = work / "XDG_CONFIG_HOME/jwm/config_x11.toml"
    text = FIXTURE.disable_desktop_shell(config.read_text())
    for section, key, value in [
        ("status_bar", "show_bar", False),
        ("behavior", "compositor_api", "glx"),
        ("behavior", "wallpaper_effect", "astronomy"),
        ("behavior", "wallpaper_astronomy_scene", "saturn"),
        ("behavior", "wallpaper_colors", False),
        ("behavior", "snap_preview", False),
    ]:
        text = FIXTURE.edit_setting(text, section, key, json.dumps(value))
    config.write_text(text)
    wm = children.spawn(["dbus-run-session", "--", "env", f"LD_PRELOAD={power}", *jwm],
                        env, work / "jwm.log")
    evidence = args.evidence_dir and args.evidence_dir / backend
    if evidence:
        evidence.mkdir(parents=True, exist_ok=True)

    def state(name="get_effect_status"):
        if wm.poll() is not None:
            raise AssertionError(f"jwm exited {wm.returncode}")
        if ipc.is_socket():
            try:
                return FIXTURE.query(ipc, name)
            except (ConnectionRefusedError, TimeoutError):
                pass
        return {}

    def send(*arguments):
        subprocess.run(["xdotool", *map(str, arguments)], env=env, check=True, timeout=10)

    def drag(x, y, x2, y2, cancel=False):
        events = ["mousemove", x, y, "mousedown", 1, "sleep", .06,
                  "mousemove", (x+x2)//2, (y+y2)//2, "sleep", .06,
                  "mousemove", x2, y2, "sleep", .06]
        if cancel:
            events += ["key", "Escape", "sleep", .06]
        send(*events, "mouseup", 1)

    def frame():
        return ImageGrab.grab(xdisplay=env["DISPLAY"]).convert("RGB")

    def snapshot(label, test):
        def sample():
            image = frame()
            return image if test(image) else None
        image = wait_for(label, sample)
        if evidence:
            image.save(evidence / f"{label}.png")
        print(f"{backend} {label}", flush=True)

    def red(image, x, y):
        r, g, b = image.getpixel((x, y))
        return r > 210 and g < 125 and b < 125

    try:
        wait_for("the private compositor", lambda: state().get("compositor_active"))
        # A cold Mesa shader compilation can stall a query even after IPC
        # begins listening. Wait for a rendered planet before sending keys.
        wait_for("the first Saturn frame", lambda: frame().getpixel((650, 400))[0] > 120)
        if wait_for("backend identity", lambda: state("get_version"))["backend"] != backend:
            raise AssertionError(f"expected backend {backend}")
        send("mousemove", 250, 140, "key", "alt+s")
        wait_for("screenshot selection", lambda: state().get("selecting_screenshot"))
        drag(300, 160, 920, 540)
        wait_for("committed crop", lambda: state().get("selecting_screenshot") is False)
        send("key", "b")
        drag(345, 275, 555, 365)
        snapshot("01-ink", lambda im: red(im, 370, 320) and red(im, 535, 320))
        if backend == "x11rb":
            # Hit the 620×380 chip below the committed selection.
            send("mousemove", 619, 572, "click", 1)
        else:
            send("key", "v")
        drag(300, 160, 444, 193)
        snapshot("02-trim", lambda im: not red(im, 370, 320) and red(im, 535, 320))
        drag(444, 193, 300, 160)
        snapshot("03-recover", lambda im: red(im, 370, 320) and red(im, 535, 320))
        drag(300, 160, 444, 193)
        drag(920, 540, 985, 586)
        drag(710, 395, 755, 422)
        snapshot("04-move", lambda im: not red(im, 465, 320) and red(im, 580, 380))
        drag(1030, 400, 800, 400, cancel=True)
        send("key", "alt+shift+Left", "ctrl+alt+Down")
        send("key", "ctrl+z")
        snapshot("05-undo", lambda im: not red(im, 580, 380))
        send("key", "ctrl+y")
        snapshot("06-redo", lambda im: red(im, 580, 380))
        send("key", "Return")

        def exported():
            # Inspect the first complete PNG. A folder watcher must never
            # see an unmarked capture while a second encode is in flight.
            for path in pictures.glob("screenshot-*.png"):
                try:
                    with path.open("rb") as stream, Image.open(stream) as image:
                        return path, os.fstat(stream.fileno()), image.convert("RGB")
                except OSError:
                    pass
            return None

        path, first, image = wait_for("completed screenshot", exported)
        if evidence:
            image.save(evidence / "07-export.png")
        # Crop (489,221)–(1020,613). Mark (390,302)–(600,392).
        if image.size != (531, 392):
            raise AssertionError(f"expected 531×392, received {image.size}")
        for x, y, expected in [(0, 81, True), (110, 170, True), (111, 121, False),
                               (32, 80, False), (32, 171, False)]:
            if red(image, x, y) != expected:
                raise AssertionError(f"wrong annotation at {x},{y}: {image.getpixel((x, y))}")
        if len(list(pictures.glob("screenshot-*.png"))) != 1:
            raise AssertionError("an edit triggered an extra capture")
        FIXTURE.command(ipc, "quit", {})
        if wm.wait(timeout=10) != 0 or config.read_text() != text:
            raise AssertionError("WM did not quit cleanly or rewrote the configuration")
        final = path.stat()
        if not os.path.samestat(first, final) or first.st_mtime_ns != final.st_mtime_ns:
            raise AssertionError("the published screenshot was rewritten")
    except Exception:
        if evidence and wm.poll() is None:
            frame().save(evidence / "failed.png")
        raise


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--jwm", type=Path, default=ROOT / "target/debug/jwm")
    parser.add_argument("--backend", choices=("x11rb", "xcb", "both"), default="both")
    parser.add_argument("--evidence-dir", type=Path)
    args = parser.parse_args()
    for backend in ("x11rb", "xcb") if args.backend == "both" else (args.backend,):
        with tempfile.TemporaryDirectory(prefix="jwm-crop-") as directory:
            work = Path(directory)
            children = FIXTURE.Children()
            try:
                run_case(args, backend, work, children)
                print(f"PASS {backend} screenshot crop", flush=True)
            except Exception:
                log = work / "jwm.log"
                if log.exists():
                    print(log.read_text(errors="replace")[-3000:])
                raise
            finally:
                children.close()


if __name__ == "__main__":
    main()
