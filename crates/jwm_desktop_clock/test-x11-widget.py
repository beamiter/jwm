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

                assert not Path(env["XDG_CONFIG_HOME"]).exists()
                first = until("default-on owned clock", visible)
                until("painted desktop clock", lambda: rendered(first))
                capture(binary, "--desktop-disable", env=env)
                until("same helper with no visible widget after disabling", lambda: not windows())
                capture(binary, "--desktop-enable", env=env)
                second = until("restored owned clock", visible)
                until("repainted desktop clock", lambda: rendered(second))
                print(f"PASS native X11 window default-on, desktop role, no input/strut, off/on and visible pixels; helper PID {proc.pid}")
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
