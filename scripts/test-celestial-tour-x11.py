#!/usr/bin/env python3
"""Exercise JWM's celestial tour with XTEST and read back the composited Xvfb screen.

Requires a built jwm, Xvfb/GLX, Mesa, xdotool, xmessage, dbus-run-session,
Pillow with XCB, cc and X11/Xext headers. Only the monitor's power report is
stubbed, since Xvfb lacks DPMS. JWM manages a cyan X11 test bar in place of
a separately built frontend. No login display, session bus or config is used.
"""
import argparse
from functools import lru_cache
import json
import math
import os
from pathlib import Path
import runpy
import subprocess
import tempfile
import time

from PIL import Image, ImageChops, ImageGrab, ImageStat

from private_x11_glx import FIXTURE, ROOT, private_desktop

ASSETS = ROOT / "assets/astronomy"


@lru_cache(maxsize=1)
def field_credits():
    """Keep only the expected lettering, sharing a single atlas decode across backends."""
    pack = runpy.run_path(str(ROOT / "scripts/prepare-astronomy-nebulae.py"))

    def encoded(value):
        # Match cosmic_nebula_credit and the final display transfer.
        v = value / 255
        linear = v * (v * (.305306011 * v + .682171111) + .012522878)
        return round(255 * (.65 * linear) ** (1 / 2.2))

    lut = list(map(encoded, range(256))) * 3
    fields = {}
    with Image.open(ASSETS / "deep-sky-atlas.jpg") as atlas:
        for target in json.loads((ASSETS / "deep-sky-catalog.json").read_text()):
            name = target["id"]
            entry = pack["geometry"](target)
            (title, main, tail, _), _ = pack["credit_layout"](atlas, entry)
            # At the fixture's native 1280x800 every line fits without reflow.
            widths = [title, main] + ([tail] if tail else [])
            if name in fields or max(widths) > 1280 - 32:
                raise AssertionError(f"duplicate or oversized tour credit: {name}")
            x, y = [round(a * n) for a, n in zip(entry["credit_rect"], atlas.size)]
            left = (1280 - max(widths)) // 2
            top = 800 - 20 - 17 * len(widths)
            rows = fields[name] = []
            for i, width in enumerate(widths):
                a, b = x + 6, y + 8 + 17 * i
                row = atlas.crop((a, b, a + width, b + 17)).convert("RGB")
                box = left, top + i * 17, left + width, top + (i + 1) * 17
                rows.append((box, row.point(lut)))
    if not fields:
        raise AssertionError("empty telescope field catalogue")
    return fields


def check_field_credit(frame, name):
    for i, (box, expected) in enumerate(field_credits()[name], 1):
        delta = ImageChops.difference(frame.crop(box), expected)
        peak = max(high for _, high in delta.getextrema())
        # The JPEG decoders and compositor rounding differ by a few levels.
        if peak > 7:
            raise AssertionError(f"{name}: missing or altered credit row {i} at {box}, peak error {peak}")


def difference(a, b):
    return sum(ImageStat.Stat(ImageChops.difference(a, b)).mean) / 3


def bright_area(image):
    # The self-luminous Sun is independent of the test host's date and timezone.
    return sum(image.getchannel("R").histogram()[160:])


def check_surface_anchor(before, after, x, ticks):
    """Track a patch of the fixed Mercury map across a real wheel burst."""
    scale = math.exp(.15 * ticks)
    cx, cy = (v // 2 for v in before.size)

    def patch(frame, at, radius):
        tile = frame.crop((at - radius, cy - radius, at + radius, cy + radius))
        return tile.resize((32, 32), Image.Resampling.LANCZOS)

    original = patch(before, x, 16)
    radius = round(16 * scale)
    # Perspective changes a small patch a little. It should nevertheless match
    # the cursor position better than a magnification about the disc centre.
    cursor_error = difference(original, patch(after, x, radius))
    drift_x = round(cx + (x - cx) * scale)
    centre_error = difference(original, patch(after, drift_x, radius))
    if cursor_error >= centre_error:
        raise AssertionError(f"lost surface detail under pointer ({cursor_error:.2f} vs {centre_error:.2f})")


def run_case(args, backend, work, children):
    env, ipc, power = private_desktop(work, children)
    (work / "XDG_DATA_HOME/jwm").mkdir()
    (work / "XDG_DATA_HOME/jwm/astronomy").symlink_to(ASSETS)
    bar = work / "tour-test-bar"
    bar.write_text('#!/bin/sh\nunset LD_PRELOAD\nexec xmessage -name tour-test-bar '
                   '-title tour-test-bar -geometry 1280x42+0+0 -background cyan -buttons "" "JWM"\n')
    bar.chmod(0o700)
    env["PATH"] = str(work) + os.pathsep + env["PATH"]
    jwm = [args.jwm.resolve(), "--backend", backend]
    subprocess.run([*jwm, "--gen-config"], env=env, check=True, timeout=10)
    config = work / "XDG_CONFIG_HOME/jwm/config_x11.toml"
    text = FIXTURE.disable_desktop_shell(config.read_text())
    for section, key, value in [
        ("status_bar", "name", bar.name),
        ("status_bar", "show_bar", True),
        ("behavior", "compositor_api", "glx"),
        ("behavior", "wallpaper_effect", "astronomy"),
        ("behavior", "wallpaper_astronomy_scene", "sun"),
        ("behavior", "wallpaper_colors", False),
    ]:
        text = FIXTURE.edit_setting(text, section, key, json.dumps(value))
    config.write_text(text)
    wm = children.spawn(["dbus-run-session", "--", "env", f"LD_PRELOAD={power}", *jwm],
                        env, work / "jwm.log")
    evidence = args.evidence_dir and args.evidence_dir / backend
    if evidence:
        evidence.mkdir(parents=True, exist_ok=True)

    def click(x, button):
        subprocess.run(["xdotool", "mousemove", str(x), "400", "click", str(button)],
                       env=env, check=True, timeout=10)

    def has_caption(frame, field):
        # The short gold rule precedes the title, independent of host fonts.
        # A field reserves the bottom of the display for its image credits.
        center = 582 if field else 608
        region = frame.crop((66, center - 8, 114, center + 8))
        return sum(1 for r, g, b in region.getdata()
                   if r > 210 and r > g + 25 and g > b + 40) > 30

    def preview(frame):
        return frame.crop((240, 80, 1040, 720)).resize((160, 128), Image.Resampling.BOX)

    def sample(label, matches, bar_visible=False, delay=0, caption=None, full=False, field=None,
               clear_rule=None):
        # Exclude the bar, edges and corners from scene comparisons. Require
        # several settled samples so a fade cannot count as a second scene.
        time.sleep(delay)
        previous = None
        stable = 0
        deadline = time.monotonic() + 40
        while time.monotonic() < deadline and wm.poll() is None:
            frame = ImageGrab.grab(xdisplay=env["DISPLAY"]).convert("RGB")
            red, green, blue = ImageStat.Stat(frame.crop((250, 16, 1030, 35))).mean
            cyan = min(green, blue) > red + 90
            image = preview(frame)
            settled = previous is not None and difference(image, previous) < 1.0
            previous = image
            identified = caption is None or has_caption(frame, field) == caption
            if clear_rule is not None:
                # The bright-gold detector goes negative early in the fade.
                # A click then hides titles for the tour instead of replaying.
                identified = identified and difference(frame.crop(sun_rule), clear_rule) < 2
            stable = stable + 1 if cyan == bar_visible and settled and identified and matches(image) else 0
            if stable >= 3 and ipc.is_socket():
                try:
                    state = FIXTURE.query(ipc, "get_show_bar")
                except (ConnectionRefusedError, TimeoutError):
                    continue
                if state["bar_visible"] == bar_visible and state["show_bar"]:
                    if evidence:
                        frame.save(evidence / f"{label}.png")
                    if field is not None:
                        check_field_credit(frame, field)
                    print(f"{backend} {label}  bright={bright_area(image)}  bar={cyan}", flush=True)
                    return frame if full else image
            time.sleep(.16)
        raise AssertionError(f"{backend} failed to display {label} with bar={bar_visible}")

    sun_rule = (71, 607, 108, 609)
    initial = sample("00-start", lambda image: bright_area(image) > 8000, True, full=True)
    sun = preview(initial)
    if FIXTURE.query(ipc, "get_version")["backend"] != backend:
        raise AssertionError("unexpected backend")
    click(640, 2)
    sample("01-immersive", lambda image: difference(sun, image) < 5, caption=True)
    if args.all:
        sample("01-clean", lambda image: difference(sun, image) < 5, caption=False,
               clear_rule=initial.crop(sun_rule))
        click(640, 1)
        sample("01-replay", lambda image: difference(sun, image) < 5, caption=True)
        click(100, 1)
        sample("01-dismiss", lambda image: difference(sun, image) < 5, caption=False)
    click(640, 4)
    sample("02-zoom", lambda image: bright_area(image) > bright_area(sun) * 1.12)
    click(640, 5)
    sample("03-unzoom", lambda image: difference(sun, image) < 5)
    click(1270, 4)
    mercury = sample("04-forward", lambda image: difference(sun, image) > 50
                     and ImageStat.Stat(image.convert("L")).stddev[0] > 4,
                     caption=False if args.all else None)
    if args.all:
        click(640, 1)
        sample("04-restore", lambda image: difference(mercury, image) < 5, caption=True)
        before = ImageGrab.grab(xdisplay=env["DISPLAY"]).convert("RGB")
        x, ticks = 782, 3
        for _ in range(ticks):
            click(x, 4)
        after = sample("mercury-in", lambda image: difference(mercury, image) > 5,
                       delay=.45, full=True)
        check_surface_anchor(before, after, x, ticks)
        for _ in range(ticks):
            click(x, 5)
        sample("mercury-back", lambda image: difference(mercury, image) < 2, delay=.45)
    click(10, 5)
    sample("05-back", lambda image: difference(sun, image) < 5)

    if args.all:
        # Start at Sun, walk the remaining catalogue and verify the wrap.
        fields = field_credits()
        names = ["mercury", "venus", "mars", "jupiter", "saturn", "uranus", "neptune",
                 "galaxy", *fields, "earth", "solar-system", "moon", "sun"]
        previous = sun
        for index, name in enumerate(names, 1):
            click(1270, 4)
            field = name if name in fields else None
            shot = sample(f"tour-{index:02}-{name}",
                          lambda image: difference(previous, image) > 2.0,
                          delay=1.6 if field else .55, caption=True, full=True, field=field)
            current = preview(shot)
            if (name == "sun") != (difference(sun, current) < 5):
                raise AssertionError(f"unexpected wrap at {name}")
            if name == "orion":
                # The identification, including its backdrop, must not tint
                # even a single pixel of the plate credit on a settled view.
                credit = (0, 705, 1280, 800)
                shown = shot.crop(credit)
                click(640, 1)
                hidden = sample("orion-dismiss", lambda image: difference(current, image) < 5,
                                caption=False, full=True, field=field).crop(credit)
                if sum(shown.convert("L").histogram()[96:]) < 200:
                    raise AssertionError("no readable plate credit on the focused Orion field")
                if shown.tobytes() != hidden.tobytes():
                    raise AssertionError("tour title changed the plate credit")
                click(640, 1)
                sample("orion-replay", lambda image: difference(current, image) < 5,
                       caption=True, field=field)
            if name == "solar-system":
                # The default camera points at the Sun. Approach the body
                # under that pixel, then back out to the original system.
                click(640, 4)
                # A crossfade or a cut does not progressively expand the disc.
                # Capture a genuine intermediate view with a resolved limb.
                deadline = time.monotonic() + 4
                while time.monotonic() < deadline:
                    frame = ImageGrab.grab(xdisplay=env["DISPLAY"]).convert("RGB")
                    red = frame.getchannel("R")
                    if red.getpixel((740, 400)) > 170 and red.getpixel((890, 400)) < 60:
                        if evidence:
                            frame.save(evidence / "solar-approach.png")
                        break
                    time.sleep(.025)
                else:
                    raise AssertionError("no intermediate solar approach")
                focus = sample("solar-focus", lambda image: difference(current, image) > 6, caption=True)
                click(640, 1)
                sample("solar-dismiss", lambda image: difference(focus, image) < 5, caption=False)
                click(640, 1)
                sample("solar-replay", lambda image: difference(focus, image) < 5, caption=True)
                click(640, 5)
                sample("solar-return", lambda image: difference(current, image) < 5, delay=1.4, caption=True)
            previous = current

    # Leave from a different scene. This checks restoration independent of
    # the backward wheel action and exercises a mouse side button too.
    click(640, 9)
    sample("06-side-button", lambda image: difference(mercury, image) < 5)
    click(640, 2)
    sample("07-restored", lambda image: difference(sun, image) < 5, True, caption=False)
    FIXTURE.command(ipc, "quit", {})
    if wm.wait(timeout=10) != 0 or config.read_text() != text:
        raise AssertionError("WM did not quit cleanly or rewrote the configuration")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--jwm", type=Path, default=ROOT / "target/debug/jwm")
    parser.add_argument("--backend", choices=("x11rb", "xcb", "both"), default="both")
    parser.add_argument("--all", action="store_true", help="walk the complete scene and deep-sky catalogue")
    parser.add_argument("--evidence-dir", type=Path, help="save full Xvfb frames by backend")
    args = parser.parse_args()
    for backend in ("x11rb", "xcb") if args.backend == "both" else (args.backend,):
        with tempfile.TemporaryDirectory(prefix="jwm-tour-") as directory:
            work = Path(directory)
            children = FIXTURE.Children()
            try:
                run_case(args, backend, work, children)
                print(f"PASS {backend} celestial tour", flush=True)
            except Exception:
                log = work / "jwm.log"
                if log.exists():
                    print(log.read_text(errors="replace")[-3000:])
                raise
            finally:
                children.close()


if __name__ == "__main__":
    main()
