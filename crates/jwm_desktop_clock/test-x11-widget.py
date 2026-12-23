"""Drive the built GTK widget on a disposable X11 display, not the live desktop."""

import argparse
import os
from pathlib import Path
import re
import subprocess
import tempfile
import time


def capture(*cmd, env, check=True):
    return subprocess.run(cmd, env=env, check=check, capture_output=True, timeout=3)


def until(name, observe, seconds=12):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        got = observe()
        if got:
            return got
        time.sleep(.05)
    raise RuntimeError(f"timed out waiting for {name}")


def run(binary):
    if os.environ.get("JWM_CLOCK_PRIVATE_DISPLAY") != "1" or not os.environ.get("DISPLAY"):
        raise RuntimeError("This test requires an explicit disposable X11 display")
    with tempfile.TemporaryDirectory(prefix="jwm-clock-x11-") as base:
        env = os.environ | {"XDG_CONFIG_HOME": base + "/config", "XDG_CACHE_HOME": base + "/cache",
                            "GDK_BACKEND": "x11", "GDK_SCALE": "1"}
        cwd = Path(base)
        with (cwd / "helper.log").open("w+") as log:
            proc = subprocess.Popen([binary, "--desktop"], env=env, stdout=log, stderr=log)
            try:
                def windows():
                    if proc.poll() is not None:
                        raise RuntimeError(f"helper exited before receipt: {proc.returncode}")
                    result = capture("xdotool", "search", "--onlyvisible", "--pid", str(proc.pid),
                                     "--name", "--all", "^JWM 桌面时钟$", env=env, check=False)
                    if result.returncode not in (0, 1):
                        raise RuntimeError("xdotool search failed")
                    return result.stdout.decode().split()

                def visible():
                    result = windows()
                    if len(result) > 1:
                        raise RuntimeError(f"multiple widget windows for helper {proc.pid}")
                    return result[0] if result else None

                def rendered(window):
                    # Capture the actual GTK window contents; no offscreen preview substitute.
                    from io import BytesIO
                    from PIL import Image
                    result = capture("import", "-window", window, "png:-", env=env, check=False)
                    if result.returncode or not result.stdout:
                        return False
                    with Image.open(BytesIO(result.stdout)) as image:
                        image = image.convert("RGB")
                        assert image.size == (460, 261), image.size
                        # The transparent face uses white digits with a dark
                        # shadow. Check both time positions and the blue timer.
                        def bright_digits(left, right):
                            part = image.crop((left, 65, right, 169))
                            return sum(min(rgb) > 210 for rgb in part.getdata())

                        timer = image.crop((174, 186, 286, 228))
                        blue = sum(b > 100 and b > r + 35 for r, g, b in timer.getdata())
                        painted = min(bright_digits(50, 212), bright_digits(248, 410)) > 1000
                    if not painted or blue <= 1200:
                        return False
                    # Check the settled first frame, not the instant between GTK
                    # mapping and the ensuing no-input hint write.
                    props = capture("xprop", "-id", window, "_NET_WM_WINDOW_TYPE",
                                    "WM_HINTS", "_NET_WM_STRUT", env=env).stdout.decode()
                    assert re.search(r"_NET_WM_WINDOW_TYPE\(ATOM\) = _NET_WM_WINDOW_TYPE_DESKTOP\s*$",
                                     props, re.MULTILINE), props
                    assert "Client accepts input or input focus: False" in props, props
                    assert not re.search(r"^_NET_WM_STRUT\(CARDINAL\) =", props, re.MULTILINE), props
                    return True

                def geometry(window):
                    info = capture("xwininfo", "-id", window, env=env).stdout.decode()
                    def value(label):
                        return int(re.search(label + r"\s*(-?\d+)", info).group(1))
                    return (value("Absolute upper-left X:"), value("Absolute upper-left Y:"),
                            value("Width:"), value("Height:"))

                def drag(window, dx, dy, cancel=False):
                    left, top, _, _ = geometry(window)
                    # The time face is draggable. The controls are near y=207.
                    capture("xdotool", "mousemove", str(left + 130), str(top + 80), env=env)
                    capture("xdotool", "mousedown", "1", env=env)
                    capture("xdotool", "mousemove", str(left + 130 + dx), str(top + 80 + dy), env=env)
                    time.sleep(.2)
                    if cancel:
                        capture("xdotool", "mousedown", "3", env=env)
                        capture("xdotool", "mouseup", "3", env=env)
                    capture("xdotool", "mouseup", "1", env=env)

                cfg = Path(env["XDG_CONFIG_HOME"]) / "jwm/desktop-clock/clock.ini"
                assert not Path(env["XDG_CONFIG_HOME"]).exists()
                first = until("default-on owned clock", visible)
                until("painted desktop clock", lambda: rendered(first))
                initial = geometry(first)
                drag(first, -140, 300)
                moved = until("clock face drag follows pointer", lambda: geometry(first)
                              if geometry(first)[:2] == (initial[0] - 140, initial[1] + 300) else None)
                until("per-output position saved", lambda: cfg.exists()
                      and re.search(r"^Top=376$", cfg.read_text(), re.MULTILINE))
                saved = cfg.read_text()
                assert "[Position:" in saved and "Right=228" in saved, saved
                # A second button cancels while primary remains held. It must
                # neither save the preview nor toggle the background shortcut.
                drag(first, 55, -90, cancel=True)
                until("cancelled clock drag restores exact position", lambda: geometry(first) == moved)
                assert cfg.read_text() == saved, cfg.read_text()
                props = capture("xprop", "-id", first, "WM_CLASS", "WM_HINTS", env=env).stdout.decode()
                assert "jwm-desktop-clock-transparent" in props and "input focus: False" in props, props
                # The timer's existing quick button stays a click target.
                time.sleep(.5)
                capture("xdotool", "mousemove", "--window", first, "199", "207", "click", "1", env=env)
                until("quick timer control remains clickable", lambda: "TimerEndUs=" in cfg.read_text())
                assert geometry(first) == moved, geometry(first)
                capture(binary, "--desktop-disable", env=env)
                until("same helper with no visible widget after disabling", lambda: not windows())
                capture(binary, "--desktop-enable", env=env)
                second = until("restored owned clock", visible)
                until("repainted desktop clock", lambda: rendered(second))
                until("position survives disable and enable", lambda: geometry(second) == moved)
                proc.terminate()
                proc.wait(timeout=5)
                proc = subprocess.Popen([binary, "--desktop"], env=env, stdout=log, stderr=log)
                restarted = until("restarted helper clock", visible)
                until("restarted clock uses saved per-output position", lambda: geometry(restarted) == moved)
                until("restarted clock remains painted and nonfocusable", lambda: rendered(restarted))
                print("PASS native X11 clock drag, cancel, offsets beyond 256, controls, "
                      f"off/on, process restart, no input/strut and visible pixels; helper PID {proc.pid}")
            except Exception:
                log.seek(0)
                print(log.read(), end="")
                raise
            finally:
                proc.terminate()
                proc.wait(timeout=5)


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("binary", type=lambda value: str(Path(value).resolve(strict=True)))
    run(p.parse_args().binary)
