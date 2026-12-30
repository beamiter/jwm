#!/usr/bin/env python3
"""Exercise native app input and pixels with no X server on private headless Sway.

Requires sway, wtype, grim, dbus-run-session and Pillow. All configuration,
clipboard and app data belong to the private compositor and session bus.
"""
import argparse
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
    parser.add_argument("--bin-dir", type=Path, default=ROOT / "target/native-apps/debug")
    parser.add_argument("--evidence-dir", type=Path)
    parser.add_argument("--mermaid-only", action="store_true")
    parser.add_argument("--scale", type=int, choices=(1, 2), default=1)
    parser.add_argument("--under-bus", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    if not args.under_bus:
        return subprocess.call(["dbus-run-session", "--", sys.executable, __file__,
                                *sys.argv[1:], "--under-bus"])
    from PIL import Image, ImageChops

    for tool in ("sway", "swaymsg", "wtype", "grim"):
        if not shutil.which(tool):
            raise SystemExit(f"Required tool unavailable: {tool}")
    with tempfile.TemporaryDirectory(prefix="jwm-native-wayland-") as temporary:
        work = Path(temporary)
        runtime = work / "runtime"
        runtime.mkdir(mode=0o700)
        evidence = args.evidence_dir or work / "evidence"
        evidence.mkdir(parents=True, exist_ok=True)
        env = dict(os.environ, HOME=str(work), XDG_RUNTIME_DIR=str(runtime),
                   XDG_DATA_HOME=str(work / "data"), XDG_CONFIG_HOME=str(work / "config"),
                   XDG_CACHE_HOME=str(work / "cache"), XDG_STATE_HOME=str(work / "state"), GIO_USE_VFS="local",
                   WLR_BACKENDS="headless", WLR_RENDERER="pixman", WLR_LIBINPUT_NO_DEVICES="1")
        for name in ("DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "SWAYSOCK"):
            env.pop(name, None)
        config = work / "sway.conf"
        config.write_text("xwayland disable\n"
                          f"output HEADLESS-1 resolution {1280 * args.scale}x{900 * args.scale} scale {args.scale}\n"
                          "default_border none\nfocus_follows_mouse no\n")
        processes = []
        with (evidence / f"wayland-{args.scale}x.log").open("w+") as log:
            def launch(*argv):
                process = subprocess.Popen(list(map(str, argv)), env=env, stdout=log, stderr=log)
                processes.append(process)
                return process

            def run(*argv):
                return subprocess.check_output(list(map(str, argv)), env=env, text=True,
                                               stderr=subprocess.STDOUT, timeout=10)

            def wait(predicate, label):
                deadline = time.monotonic() + 10
                while time.monotonic() < deadline:
                    try:
                        value = predicate()
                        if value:
                            return value
                    except (OSError, subprocess.CalledProcessError):
                        pass
                    time.sleep(.05)
                log.flush()
                raise AssertionError(label + "\n" + log.name + "\n" + Path(log.name).read_text())

            def nodes(node):
                yield node
                for child in node.get("nodes", []) + node.get("floating_nodes", []):
                    yield from nodes(child)

            def window(app):
                tree = json.loads(run("swaymsg", "-t", "get_tree", "-r"))
                return next((node for node in nodes(tree) if node.get("app_id") == app), None)

            def type_keys(*argv):
                # A headless seat has no physical keyboard. Prime its keyboard
                # capability and allow winit to bind before the first real key.
                run("wtype", "-k", "Shift_L", "-s", "250", *argv)

            def capture(name):
                path = evidence / f"wayland-{args.scale}x-{name}.png"
                run("grim", "-o", "HEADLESS-1", path)
                return path

            def image_bounds(name, output_size=None):
                with Image.open(capture(name)) as frame:
                    if output_size is not None and frame.size != output_size:
                        return None
                    image = frame.convert("RGB")
                red, green, _ = image.split()
                mask = ImageChops.multiply(red.point(lambda p: 255 if p > 180 else 0),
                                          green.point(lambda p: 255 if p < 80 else 0))
                bounds = mask.getbbox()
                return (bounds[2] - bounds[0], bounds[3] - bounds[1]) if bounds else None

            def image_ratio(name, numerator, denominator):
                bounds = image_bounds(name)
                # Fit-mode extents can round by up to two physical pixels
                # per dimension. Exact actual-size assertions still follow.
                return bounds and abs(bounds[0] * denominator - bounds[1] * numerator) <= (
                    2 * (numerator + denominator)
                )

            try:
                launch("sway", "--unsupported-gpu", "-c", config)
                env["SWAYSOCK"] = str(wait(lambda: next(runtime.glob("sway-ipc.*.sock"), None), "Sway socket"))
                env["WAYLAND_DISPLAY"] = wait(lambda: next((p.name for p in runtime.glob("wayland-*")
                                                                           if p.is_socket()), None), "Wayland socket")
                if args.mermaid_only:
                    source=work/"mermaid.md"
                    fixture="# Mermaid chapter\n\n```mermaid\nflowchart LR\n A[开始 Start] --> B{Decision}\n B -->|Yes| C[OK]\n B -->|No| D[Cancel]\n```\n\nBetween diagrams.\n\n```mermaid\nsequenceDiagram\n Alice->>Bob: Hello\n Bob-->>Alice: Reply\n```\n\n"+("Paragraph after diagram.\n\n"*35)+"# Final chapter\n"
                    source.write_text(fixture)
                    notes=launch(args.bin_dir/"jwm-notes","--",source)
                    wait(lambda:window("org.jwm.Notes"),"Mermaid Notes app_id")
                    run("swaymsg",'[app_id="org.jwm.Notes"] focus')
                    type_keys("-M","ctrl","-M","shift","-k","p","-m","shift","-m","ctrl")
                    def white_rows(name):
                        image=Image.open(capture(name)).convert("RGB");s=args.scale
                        crop=image.crop((image.width//2+24*s,110*s,image.width-24*s,image.height-40*s))
                        return sum(1 for y in range(crop.height) if sum(1 for x in range(crop.width) if min(crop.getpixel((x,y)))>235)>crop.width*.7)
                    wait(lambda:white_rows("mermaid-render")>350*args.scale,"Wayland Mermaid pixels")
                    assert source.read_text()==fixture
                    capture("mermaid-composed")
                    type_keys("-k","F6","-k","End")
                    wait(lambda:white_rows("mermaid-end")<5,"Wayland mixed preview scroll end")
                    type_keys("-k","Home")
                    wait(lambda:white_rows("mermaid-home")>50*args.scale,"Wayland cached diagram scroll home")
                    type_keys("-k","F6")
                    replacement="# Replaced chapter\n\nNo Mermaid remains."
                    source.write_text(replacement)
                    type_keys("-k","F5")
                    wait(lambda:white_rows("mermaid-reset")<5,"Wayland revision discarded stale raster")
                    assert source.read_text()==replacement
                    type_keys("-M","ctrl","-k","w","-m","ctrl")
                    wait(lambda:notes.poll() is not None,"Wayland Mermaid Notes close")
                    print(f"Wayland {args.scale}x actual Mermaid pixels, mixed scroll, cache and revision reset: PASS",flush=True)
                    return 0
                notes = launch(args.bin_dir / "jwm-notes")
                wait(lambda: window("org.jwm.Notes"), "Native notes app_id")
                run("swaymsg", '[app_id="org.jwm.Notes"] focus')
                type_keys("-d", "10", "原生 Wayland")
                directory = work / "data/jwm/notes"
                wait(lambda: any(path.read_text() == "原生 Wayland" for path in directory.glob("*.md")),
                     "Wayland Unicode input and autosave")
                type_keys("-M", "ctrl", "-k", "a", "-k", "c", "-m", "ctrl", "-k", "End",
                          "-k", "Return", "-M", "ctrl", "-k", "v", "-m", "ctrl")
                wait(lambda: any(path.read_text() == "原生 Wayland\n原生 Wayland" for path in directory.glob("*.md")),
                     "Wayland clipboard")
                capture("notes")
                type_keys("-M", "ctrl", "-k", "k", "-m", "ctrl")
                type_keys("new blank")
                type_keys("-k", "Return")
                wait(lambda: len(list(directory.glob("*.md"))) == 2, "Create note through command palette")
                type_keys("palette-created note")
                wait(lambda: sorted(path.read_text() for path in directory.glob("*.md"))
                     == sorted(["palette-created note", "原生 Wayland\n原生 Wayland"]),
                     "Independent note saved after palette dispatch")
                print(f"Wayland {args.scale}x Notes palette creates an independent note: PASS", flush=True)
                type_keys("-M", "ctrl", "-k", "w", "-m", "ctrl")
                wait(lambda: notes.poll() is not None, "Native notebook close")
                print(f"Wayland {args.scale}x Unicode input, clipboard, autosave and close: PASS", flush=True)

                path = work / "red image.png"
                Image.new("RGB", (400, 200), (240, 20, 20)).save(path)
                last = work / "last red image.jpg"
                exif = Image.Exif()
                exif[274] = 6
                exif[271] = "JWM Fixture"
                exif[272] = "Wayland Orchid"
                Image.new("RGB", (80, 120), (240, 20, 20)).save(last, quality=95, exif=exif)
                viewer = launch(args.bin_dir / "jwm-image-viewer", "--", path, last)
                wait(lambda: window("org.jwm.ImageViewer"), "Native viewer app_id")
                # Wait for decoded pixels, then change the view through real keys.
                wait(lambda: image_bounds("viewer"), "Decoded image pixels")
                type_keys("1")
                wait(lambda: image_bounds("viewer") == (400, 200), "Actual size (one backing pixel per image pixel)")
                type_keys("-M", "ctrl", "-k", "k", "-m", "ctrl")
                type_keys("rotate")
                type_keys("-k", "Return")
                wait(lambda: image_bounds("rotated") == (200, 400), "Image rotation through command palette")
                print(f"Wayland {args.scale}x Viewer palette rotates actual image pixels: PASS", flush=True)
                type_keys("-k", "End")
                wait(lambda: window("org.jwm.ImageViewer")["name"].startswith(last.name), "End selected last image")
                wait(lambda: image_ratio("last-decoded", 3, 2), "End decoded new image")
                type_keys("1")
                wait(lambda: image_bounds("last") == (120, 80), "End JPEG pixels at EXIF-oriented actual size")
                type_keys("-k", "Home")
                wait(lambda: window("org.jwm.ImageViewer")["name"].startswith(path.name), "Home selected first image")
                wait(lambda: image_ratio("first-decoded", 2, 1), "Home decoded new image")
                type_keys("1")
                wait(lambda: image_bounds("first") == (400, 200), "Home image pixels")

                type_keys("-M", "ctrl", "-k", "f", "-m", "ctrl")
                type_keys("camera:orchid")

                def open_search_result():
                    if (window("org.jwm.ImageViewer") or {}).get("name", "").startswith(last.name):
                        return True
                    type_keys("-k", "Return")
                    return False

                wait(open_search_result, "Photo search opens the EXIF camera match")
                wait(lambda: image_ratio("search-decoded", 3, 2), "Photo search decoded the target")
                type_keys("1")
                wait(lambda: image_bounds("search-target") == (120, 80),
                     "Metadata search exact target pixels")
                print(f"Wayland {args.scale}x Viewer metadata search opens actual matching pixels: PASS", flush=True)
                type_keys("-k", "Home")
                wait(lambda: window("org.jwm.ImageViewer")["name"].startswith(path.name), "Restore first image after search")
                wait(lambda: image_ratio("after-search-first", 2, 1), "Restore first decoded image")
                type_keys("1")
                wait(lambda: image_bounds("after-search-first") == (400, 200), "Restore first image pixels")
                if args.scale == 1:
                    # Keep the same window and zoom selection through both
                    # scale changes. Grim captures at the current output's
                    # native resolution. A compositor-stretched old frame
                    # alone would not keep the same physical image bounds.
                    initial_id = window("org.jwm.ImageViewer")["id"]
                    for density in (2, 1):
                        size = (1280 * density, 900 * density)
                        run("swaymsg", "output", "HEADLESS-1", "mode", f"{size[0]}x{size[1]}",
                            "scale", density)
                        wait(lambda: image_bounds(f"live-{density}x", size) == (400, 200)
                             and (window("org.jwm.ImageViewer") or {}).get("id") == initial_id,
                             f"Actual-size pixels after live scale change to {density}x")
                        # Rotate without resetting zoom: prove the same
                        # surface processes input and renders a fresh frame.
                        type_keys("r")
                        wait(lambda: image_bounds(f"live-{density}x-rotated", size) == (200, 400),
                             f"Fresh rotated frame at {density}x")
                        type_keys("r")
                        wait(lambda: image_bounds(f"live-{density}x-settled", size) == (400, 200),
                             f"Restored landscape pixels at {density}x")
                    print("Wayland live 1x -> 2x -> 1x: same window, exact image pixels: PASS", flush=True)
                type_keys("-k", "F11")
                wait(lambda: window("org.jwm.ImageViewer")["fullscreen_mode"] == 1, "Native fullscreen")
                type_keys("-k", "Escape")
                wait(lambda: window("org.jwm.ImageViewer")["fullscreen_mode"] == 0, "Leave fullscreen")
                before_crop = path.read_bytes()
                type_keys("c")
                type_keys("-k", "Right", "-k", "Down", "-M", "shift", "-k", "Right", "-m", "shift")
                type_keys("-k", "Return")
                type_keys("-k", "Return")
                exported = work / "red image-crop.png"
                wait(exported.is_file, "Keyboard crop export")
                with Image.open(exported) as crop:
                    assert crop.size == (201, 100) and crop.mode == "RGBA"
                    assert crop.getextrema() == ((240, 240), (20, 20), (20, 20), (255, 255))
                assert path.read_bytes() == before_crop
                print(f"Wayland {args.scale}x keyboard crop and exact RGBA PNG pixels: PASS", flush=True)
                type_keys("-M", "ctrl", "-k", "w", "-m", "ctrl")
                wait(lambda: viewer.poll() is not None, "Native viewer close")
                print(f"Wayland {args.scale}x image pixels, rotation, actual size, Home/End and fullscreen: PASS", flush=True)

                from picture_orientation_fixture import matches, write_fixtures

                for orientation, path in write_fixtures(work / "exif-quadrants").items():
                    picture = launch(args.bin_dir / "jwm-image-viewer", "--", path)
                    app = "org.jwm.ImageViewer"
                    wait(lambda: (window(app) or {}).get("name", "").startswith(path.name),
                         f"EXIF {orientation} Viewer title")
                    run("swaymsg", '[app_id="org.jwm.ImageViewer"] focus')

                    def frame_matches(mode, actual_size):
                        with Image.open(capture(f"exif-{orientation}-{mode}")) as frame:
                            return frame.size == (1280 * args.scale, 900 * args.scale) and matches(
                                frame, orientation, actual_size=actual_size)

                    wait(lambda: frame_matches("fit", False),
                         f"EXIF {orientation} did not paint the correct Fit quadrants")
                    assert window(app)["focused"]
                    type_keys("1")
                    wait(lambda: frame_matches("actual", True),
                         f"EXIF {orientation} actual-size quadrants and extent")
                    type_keys("-M", "ctrl", "-k", "w", "-m", "ctrl")
                    wait(lambda: picture.poll() is not None, f"EXIF {orientation} Viewer did not close")
                    assert picture.returncode == 0
                    print(f"Wayland {args.scale}x Picture EXIF {orientation} actual-size quadrants and extent: PASS",
                          flush=True)
            finally:
                for process in reversed(processes):
                    if process.poll() is None:
                        process.terminate()
                        try:
                            process.wait(3)
                        except subprocess.TimeoutExpired:
                            process.kill()
                            process.wait(3)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
