#!/usr/bin/env python3
"""Compare X11 accessibility effects enabled alone at startup and on reload.

Run scripts/test-accessibility-startup-x11.py --jwm target/debug/jwm after
building JWM. Requires Xvfb with GLX, cc, X11/Xext headers, xmessage,
xdotool, dbus-run-session and Pillow with XCB. Each case owns its display.
"""

import argparse
import json
from pathlib import Path
import subprocess
import tempfile
import time

from PIL import ImageGrab

from private_x11_glx import FIXTURE, ROOT, private_desktop


PLATE = (212, 42, 18)
CORRECTED = {
    "deuteranopia": (212, 65, 102),
    "protanopia": (212, 112, 117),
    "tritanopia": (212, 43, 0),
}
CASES = (*CORRECTED, "magnifier", "reload-magnifier")


def wait_for(label, predicate):
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        if predicate():
            return
        time.sleep(.1)
    raise AssertionError(f"timed out waiting for {label}")


def run_case(jwm, backend, case, work, children):
    env, ipc, power = private_desktop(work, children)
    env["LP_NUM_THREADS"] = "2"
    command = [jwm, "--backend", backend]
    subprocess.run([*command, "--gen-config"], env=env, check=True, timeout=20,
                   stdout=subprocess.DEVNULL)
    config = work / "XDG_CONFIG_HOME/jwm/config_x11.toml"
    base = FIXTURE.disable_desktop_shell(config.read_text())
    base = FIXTURE.edit_setting(base, "status_bar", "show_bar", "false")

    def configure(mode, reload=True):
        settings = {
            "wallpaper_effect": "off", "do_not_disturb": True,
            "colorblind_mode": mode if mode in CORRECTED else "",
            "magnifier_enabled": mode == "magnifier", "magnifier_radius": 120.0,
        }
        text = base
        for key, value in settings.items():
            text = FIXTURE.edit_setting(text, "behavior", key, json.dumps(value))
        stage = config.with_suffix(".stage")
        stage.write_text(text)
        stage.replace(config)
        if reload:
            FIXTURE.command(ipc, "reload_config", {})

    first = "" if case == "reload-magnifier" else case
    configure(first, reload=False)
    wm = children.spawn(["dbus-run-session", "--", "env", f"LD_PRELOAD={power}", *command],
                        env, work / "jwm.log")

    def ready():
        if wm.poll() is not None:
            raise AssertionError(f"JWM exited with status {wm.returncode}")
        try:
            return ipc.is_socket() and FIXTURE.query(ipc, "get_effect_status")["compositor_active"]
        except (ConnectionRefusedError, TimeoutError):
            return False

    wait_for("software compositor", ready)
    if FIXTURE.query(ipc, "get_version")["backend"] != backend:
        raise AssertionError(f"unexpected backend, requested {backend}")
    client = children.spawn(["xmessage", "-geometry", "720x480+280+160", "-xrm",
                             "*background: #%02x%02x%02x" % PLATE, "Color plate"],
                            env, work / "plate.log")

    def check(mode):
        # A uniform, focused client makes the lens rim the only visible
        # difference. Move the pointer after enabling the magnifier.
        subprocess.run(["xdotool", "mousemove", "600", "400", "mousemove", "640", "400"],
                       env=env, check=True, timeout=10)
        expected = CORRECTED.get(mode, PLATE)
        lens = mode == "magnifier"

        observed = {}

        def matches():
            if wm.poll() is not None or client.poll() is not None:
                raise AssertionError("compositor or color plate exited")
            image = ImageGrab.grab(xdisplay=env["DISPLAY"]).convert("RGB")

            observed["center"] = image.getpixel((640, 400))

            def distance(x, y):
                rgb = image.getpixel((640 + x, 400 + y))
                return max(abs(a - b) for a, b in zip(rgb, expected))

            for dx, dy in ((0, 1), (0, -1), (1, 0), (-1, 0)):
                if any(distance(dx * r, dy * r) > 2 for r in (60, 110, 130)):
                    return False
                rim = max(distance(dx * r, dy * r) for r in range(118, 123))
                observed["rim delta"] = rim
                if (lens and rim <= 80) or (not lens and rim > 2):
                    return False
            return True

        try:
            wait_for(f"{mode or 'unfiltered'} pixels {expected}, lens={lens}", matches)
        except AssertionError as error:
            raise AssertionError(f"{backend} {case} observed {observed}") from error

    check(first)
    if first:
        configure("")
        check("")
    mode = first or "magnifier"
    configure(mode)
    check(mode)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--jwm", type=Path, default=ROOT / "target/debug/jwm")
    parser.add_argument("--backend", choices=("x11rb", "xcb", "both"), default="both")
    parser.add_argument("--case", choices=CASES)
    args = parser.parse_args()
    for backend in ("x11rb", "xcb") if args.backend == "both" else (args.backend,):
        for case in (args.case,) if args.case else CASES:
            with tempfile.TemporaryDirectory(prefix="jwm-filters-") as directory:
                children = FIXTURE.Children()
                try:
                    run_case(args.jwm.resolve(), backend, case, Path(directory), children)
                    print(f"PASS {backend} {case}", flush=True)
                finally:
                    children.close()


if __name__ == "__main__":
    main()
