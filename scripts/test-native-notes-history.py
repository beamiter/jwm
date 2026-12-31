#!/usr/bin/env python3
"""Compare exact snapshot history behavior and visible X11 modal latency."""
import argparse
from contextlib import contextmanager
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

from PIL import Image

ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location(
    "preview_pixels", ROOT / "crates/jwm_files/tests/preview-x11-pixel-pilot.py"
)
# Import the existing capture implementation only for the real display run.
SIZE = (960, 680)
PANEL = (17, 20, 23)
SELECT = (52, 78, 118)
# Actual History dialog: centered 640x480, four 30px rows spaced by 32px.
BOX = (170, 110, 790, 570)
PREVIEW = (184, 332, 776, 490)
CURRENT = b"\xef\xbb\xbfCurrent history fixture\r\nOriginal body\r\n"
REPLACEMENT = b"External replacement must survive\n"


def digest(data):
    return hashlib.sha256(data).hexdigest()


def create_fixture(root, groups, count):
    root.mkdir(mode=0o700)
    path = root / "target.txt"
    path.write_bytes(CURRENT)
    history = root / ".jwm-history"
    history.mkdir(mode=0o700)
    key = "p-" + digest(b"target.txt")
    expected = []
    for i in range(groups):
        group = history / (key if i == 0 else f"d-{i:064x}")
        group.mkdir(mode=0o700)
        for j in range(count):
            body = (f"\ufeffSnapshot group {i:04d} version {j:04d}\r\n"
                    + ("EARLIER text" if j % 2 == 0 else "LATER DIFFERENT content")
                    + "\r\n").encode("utf8")
            stamp = 1_700_000_000_000_000_000 + (i * count + j) * 1_000_000_000
            pending = ".pending-" if i > 0 and j == 0 else ""
            name = f"{pending}{stamp:020}-save-{digest(body)}.v"
            entry = group / name
            entry.write_bytes(body)
            entry.chmod(0o600)
            if i == 0:
                expected.append(body)
    return path, list(reversed(expected))


def inventory(root):
    return {str(p.relative_to(root)): digest(p.read_bytes())
            for p in (root / ".jwm-history").glob("*/*.v")}


def row_matches(samples, selected):
    """Use non-text, interior points across all four rows; no single-color match."""
    if len(samples) != 4 or not 0 <= selected < 4:
        return False
    return all(len(row) == 3 and all(
        len(rgb) == 3 and max(abs(a-b) for a,b in zip(
            rgb, SELECT if index == selected else PANEL)) <= 1
        for rgb in row) for index, row in enumerate(samples))


def samples(exposure, window, y):
    lib, display = exposure
    image = lib.XGetImage(display, window, 680, y, 81, 97, 0xFFFFFF, 2)
    if not image:
        return None
    try:
        return [[tuple((lib.XGetPixel(image, x, 32*i) >> s) & 255
                       for s in (16, 8, 0)) for x in (0, 40, 80)]
                for i in range(4)]
    finally:
        lib.XDestroyImage(image)


def run_capture(window, evidence):
    subprocess.run(["import", "-window", str(window), str(evidence)],
                   check=True, timeout=5)
    with Image.open(evidence) as image:
        result = image.convert("RGB")
    assert result.size == SIZE, result.size
    return result


def check_modal(image, selected):
    assert row_matches([[image.getpixel((x, 203+i*32)) for x in (680,720,760)]
                        for i in range(4)], selected)
    preview = image.crop(PREVIEW)
    # The opened modal must contain painted text in its preview, not an empty
    # or still-loading history shell. Exact restore below witnesses its bytes.
    assert sum(1 for r,g,b in zip(*[iter(preview.tobytes())]*3) if min(r,g,b) >= 180) >= 100
    return digest(image.crop(BOX).tobytes()), digest(preview.tobytes())


@contextmanager
def running(helper, binary, root, path, log):
    base = root.parent / (root.name + "-xdg")
    base.mkdir(mode=0o700)
    env = dict(os.environ, WINIT_X11_SCALE_FACTOR="1", WINIT_UNIX_BACKEND="x11",
               GDK_BACKEND="x11", GIO_USE_VFS="local", JWM_APP_THEME="standalone",
               LANG="C.UTF-8", LC_ALL="C.UTF-8", TZ="UTC")
    for name in ("HOME", "XDG_RUNTIME_DIR", "XDG_DATA_HOME", "XDG_STATE_HOME",
                 "XDG_CONFIG_HOME", "XDG_CACHE_HOME"):
        directory = base / name
        directory.mkdir(mode=0o700)
        env[name] = str(directory)
    for name in ("WAYLAND_DISPLAY", "WAYLAND_SOCKET", "JWM_IPC_SOCKET", "AT_SPI_BUS_ADDRESS", "JWM_APP_FONT"):
        env.pop(name, None)
    with log.open("wb") as stream:
        app = subprocess.Popen([binary, "--notebook", root, "--", path],
                               env=env, stdout=stream, stderr=stream)
        try:
            def window():
                assert app.poll() is None, "Notes exited before window"
                try:
                    ids = helper.xdo("search", "--all", "--onlyvisible", "--pid",
                                     str(app.pid), "--class", "^org.jwm.Notes$").splitlines()
                except subprocess.CalledProcessError as error:
                    if error.returncode == 1:
                        return None
                    raise
                assert len(ids) == 1
                return int(ids[0])
            wid = helper.poll(window, "owned Notes window", 12)
            helper.xdo("windowsize", "--sync", str(wid), *map(str, SIZE))
            helper.xdo("windowfocus", "--sync", str(wid))
            def focus():
                assert app.poll() is None
                assert helper.xdo("getwindowpid", str(wid)) == str(app.pid)
                assert helper.xdo("getwindowfocus", "-f") == str(wid)
            focus()
            # Startup is outside the measurement; wait for the initial window
            # to have rendered before issuing the first history command.
            with helper.capture() as initial:
                def painted():
                    assert app.poll() is None
                    if helper.window_size(initial, wid) != SIZE:
                        return None
                    values = helper.colors(initial, wid)
                    return True if any(max(rgb) > 0 for rgb in values) else None
                helper.poll(painted, "initial Notes frame")
            time.sleep(.25)
            yield app, wid, focus
        finally:
            if app.poll() is None:
                app.terminate()
                try:
                    app.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    app.kill()
                    app.wait(timeout=3)


def open_history(helper, exposure, app, wid, focus, evidence, label):
    focus()
    assert helper.window_size(exposure, wid) == SIZE
    def selected(index):
        assert app.poll() is None
        result = samples(exposure, wid, 203)
        return time.monotonic_ns() if result and row_matches(result, index) else None
    # Require no initial history modal, then measure XTEST to the first
    # matching row-color frame (includes command and polling overhead).
    assert selected(0) is None
    start = time.monotonic_ns()
    helper.key("ctrl+shift+h")
    ended = helper.poll(lambda: selected(0), "painted history selection")
    first = run_capture(wid, evidence / f"{label}-open.png")
    modal, preview = check_modal(first, 0)
    focus()
    helper.key("Down")
    helper.poll(lambda: selected(1), "second history version painted")
    second = run_capture(wid, evidence / f"{label}-second.png")
    second_modal, second_preview = check_modal(second, 1)
    assert preview != second_preview, "selection did not change preview pixels"
    return {"label": label, "input_to_row_pixels_ns": ended-start,
            "first_modal": modal, "first_preview": preview,
            "second_modal": second_modal, "second_preview": second_preview}


def close_history(helper, exposure, app, wid, focus):
    focus()
    helper.key("Escape")
    def closed():
        assert app.poll() is None
        result = samples(exposure, wid, 203)
        return True if result and not any(row_matches(result,i) for i in range(4)) else None
    helper.poll(closed, "history dismissed")


def run(args):
    os.environ["JWM_FILE_PREVIEW_PRIVATE_DISPLAY"] = os.environ["DISPLAY"]
    helper = importlib.util.module_from_spec(SPEC)
    SPEC.loader.exec_module(helper)
    helper.private_display()
    args.output_dir.mkdir(parents=True, exist_ok=True)
    rows, controls = [], []
    with tempfile.TemporaryDirectory(prefix="jwm-notes-history-native-") as tmp:
        temp = Path(tmp)
        runtime = temp / "runtime"
        runtime.mkdir(mode=0o700)
        os.environ["XDG_RUNTIME_DIR"] = str(runtime)
        with helper.capture() as exposure:
            # ABBA at process level, repeat 4 opens within each mapped process.
            for i, arm in enumerate("ABBA"):
                root = temp / f"timing-{i}"
                path, expected = create_fixture(root, 128, 16)
                original = inventory(root)
                assert len(original) == 2048 and len(expected) == 16
                binary = args.baseline if arm == "A" else args.candidate
                with running(helper, binary, root, path, args.output_dir/f"timing-{i}.log") as (app,wid,focus):
                    for j in range(4):
                        receipt = open_history(helper, exposure, app, wid, focus, args.output_dir, f"{arm}-{i}-{j}")
                        receipt.update(arm=arm, process=i, trial=j)
                        rows.append(receipt)
                        close_history(helper, exposure, app, wid, focus)
                    assert path.read_bytes() == CURRENT and inventory(root) == original
            # Entire interior modal and preview must be identical between arms.
            for field in ("first_modal", "first_preview", "second_modal", "second_preview"):
                assert len({r[field] for r in rows}) == 1, field
            for arm, binary in (("A", args.baseline), ("B", args.candidate)):
                for stale in (False, True):
                    root = temp / f"control-{arm}-{stale}"
                    path, expected = create_fixture(root, 1, 16)
                    original = inventory(root)
                    label = f"{arm}-{'stale' if stale else 'restore'}"
                    with running(helper,binary,root,path,args.output_dir/f"{label}.log") as (app,wid,focus):
                        receipt = open_history(helper,exposure,app,wid,focus,args.output_dir,label)
                        if stale:
                            staged = root / "replacement"
                            staged.write_bytes(REPLACEMENT)
                            staged.replace(path)
                        focus()
                        helper.key("Return")
                        if stale:
                            # A smaller, centered conflict/error modal replaces
                            # the history rows. Its upper-right panel patch and
                            # absent history selection reject silent no-op.
                            def rejected():
                                assert app.poll() is None
                                data = samples(exposure,wid,203)
                                return True if data and all(
                                    max(abs(a-b) for a,b in zip(rgb,PANEL)) <= 1
                                    for rgb in data[0]) and not any(
                                    row_matches(data,k) for k in range(4)) else None
                            helper.poll(rejected,"replacement refusal dialog")
                            image = run_capture(wid,args.output_dir/f"{label}-result.png")
                            # Smaller dialog starts at y=190, so prior panel
                            # above it must no longer be visible.
                            assert image.getpixel((760,120)) != PANEL
                            assert path.read_bytes() == REPLACEMENT and inventory(root) == original
                        else:
                            def restored():
                                return True if path.read_bytes() == expected[1] else None
                            helper.poll(restored, "exact second snapshot restore")
                            now = inventory(root)
                            assert all(now.get(k) == v for k,v in original.items())
                            saved = [k for k,v in now.items() if "-restore-" in k and v == digest(CURRENT)]
                            assert len(saved) == 1 and len(now) == len(original)+1
                            run_capture(wid,args.output_dir/f"{label}-result.png")
                        receipt.update(arm=arm, stale=stale, resulting_sha256=digest(path.read_bytes()))
                        controls.append(receipt)
    for field in ("resulting_sha256", "first_modal", "second_modal"):
        for stale in (False, True):
            assert len({c[field] for c in controls if c["stale"] == stale}) == 1, field
    (args.output_dir/"report.json").write_text(json.dumps(
        {"status":"passed","backend":"private X11","timings":rows,"controls":controls},indent=2)+"\n")
    print("PASS exact Notes history pixels, restore, stale source refusal and ABBA timing")


def main():
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline",type=Path,required=True)
    parser.add_argument("--candidate",type=Path,required=True)
    parser.add_argument("--output-dir",type=Path,required=True)
    parser.add_argument("--private-child",action="store_true",help=argparse.SUPPRESS)
    args=parser.parse_args()
    args.baseline=args.baseline.resolve(strict=True)
    args.candidate=args.candidate.resolve(strict=True)
    args.output_dir=args.output_dir.resolve()
    assert digest(args.baseline.read_bytes()) != digest(args.candidate.read_bytes()), "same binary"
    if args.private_child:
        run(args)
        return
    env=os.environ.copy()
    for name in ("DISPLAY","XAUTHORITY","DBUS_SESSION_BUS_ADDRESS","AT_SPI_BUS_ADDRESS",
                 "WAYLAND_DISPLAY","WAYLAND_SOCKET"):
        env.pop(name,None)
    subprocess.run(["xvfb-run","-a","-s","-screen 0 1280x900x24 -nolisten tcp",
                    "dbus-run-session","--",sys.executable,__file__,*sys.argv[1:],"--private-child"],
                   env=env,check=True,timeout=360)


if __name__ == "__main__":
    main()
