#!/usr/bin/env python3
"""Interleave paired fresh JWM/Folio opens with a common painted-viewer endpoint."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
import time

from search_benchmark_native import Native, OPEN_FLOW, SEARCH_TITLE, private_session


def schedule(pairs):
    for i in range(pairs):
        # Each four-pair block has AB and BA for both alpha and beta.
        target = ("alpha", "beta")[i % 2]
        order = ("jwm-files", "folio") if (i % 4) in (0, 3) else ("folio", "jwm-files")
        yield i + 1, target, order


def elapsed(start, receipt, root, relative, digest):
    finish = receipt.get("after_paint_monotonic_ns")
    if (receipt.get("event") != "visible-open"
            or receipt.get("paint_boundary") != "gdk-frame-clock-after-paint"
            or receipt.get("opened_path") != str(root / relative)
            or receipt.get("opened_sha256") != digest
            or not isinstance(start, int) or not isinstance(finish, int) or finish <= start):
        raise ValueError("exact painted receipt or monotonic order failed")
    return (finish - start) / 1e6


def pixel_count(frame, x, y, width, height, yellow=False):
    data = frame.get_pixels()
    stride, channels = frame.get_rowstride(), frame.get_n_channels()
    total = 0
    for row in range(y, y + height):
        offset = row * stride + x * channels
        for _ in range(width):
            r, g, b = data[offset:offset + 3]
            total += (r > 170 and g > 130 and b < 80) if yellow else (r > 110 and g > 110 and b > 100)
            offset += channels
    return total


def folio_trial(native, binary, target, number, audit):
    native.actions = 0
    native.trace = {}
    row = {"app": "folio", "pair": number, "expected_target": target, "outcome": "failed"}
    log = native.output / f"folio-{number:03d}.log"
    frame_path = native.output / f"folio-{number:03d}-selected.png"
    root = native.Gdk.get_default_root_window()
    if root.get_width() != 1600 or root.get_height() != 1000:
        raise RuntimeError("Folio pixel readiness requires the pinned 1600x1000 X11 framebuffer")
    preview = None
    captures = 0
    observer_ns = 0

    def grab(x, y, width, height):
        nonlocal captures, observer_ns
        started = time.monotonic_ns()
        result = native.Gdk.pixbuf_get_from_window(root, x, y, width, height)
        observer_ns += time.monotonic_ns() - started
        captures += 1
        return result

    def icon_pair():
        pix = grab(1025, 69, 18, 44)
        return pix is not None and min(pixel_count(pix, 0, y, 18, 18) for y in (0, 26)) >= 30

    def selected():
        pic = grab(0, 0, 1540, 940)
        if pic is None:
            return None
        selected_y, other_y = (66, 93) if target.split("/")[1] == "alpha" else (93, 66)
        highlighted = pixel_count(pic, 1017, selected_y, 201, 21, yellow=True)
        other = pixel_count(pic, 1017, other_y, 201, 21, yellow=True)
        return pic if (highlighted > 100 and other < 60
                       and pixel_count(pic, 1260, 104, 100, 16) > 100
                       and pixel_count(pic, 1249, 306, 269, 22) > 500) else None

    try:
        with log.open("w") as stream:
            env = dict(os.environ, QT_QPA_PLATFORM="xcb", QT_QUICK_BACKEND="software")
            native.process = subprocess.Popen([str(binary), str(native.scope)],
                env=env, stdout=stream, stderr=subprocess.STDOUT)
            exe = Path(f"/proc/{native.process.pid}/exe").resolve(strict=True)
            if exe != binary.resolve(strict=True):
                raise RuntimeError("wrong Folio executable")
            row["executable"] = str(exe)
            native.deadline = time.monotonic() + 20
            window = native.wait(native.app_window, "Folio did not map its native X11 window")
            native.run("xdotool", "windowsize", window, "1540", "940")
            native.run("xdotool", "windowmove", window, "0", "0")
            native.focus(window)
            # Fresh app setup is excluded, as in the existing JWM adapter.
            native.wait(lambda: native.run("xdotool", "getwindowname", window).stdout.strip()
                        == native.scope.name, "starting native search scope not visible")
            captures = observer_ns = 0
            start = time.monotonic_ns()
            row["search_start_monotonic_ns"] = start
            native.deadline = time.monotonic() + 30
            native.key("slash", "invoke scoped Folio search")
            native.clipboard.set_text(native.query, -1)
            native.pump()
            native.key("ctrl+v", "paste filename query")
            native.wait(icon_pair, "both candidate rows did not render in the pinned Folio columns")
            x, y = (1110, 78 if target.split("/")[1] == "alpha" else 104)
            native.action("select result row", "mousemove", str(x), str(y), "click", "1")
            preview = native.wait(selected, "the selected visual Folio details did not render")
            offset = native.viewer_events.stat().st_size
            native.key("Return", "open selected result through the controlled text handler")
            opened = native.wait(lambda: native.opened_receipt(offset), "no controlled viewer painted receipt")
            row["open_ms"] = elapsed(start, opened, native.scope, target,
                                      native.manifest["target_paths"][target]["sha256"])
            row["viewer_receipt"] = opened
            # Audit the immutable pre-open frame only after the measured paint.
            preview.savev(str(frame_path), "png", [], [])
            proof = audit(frame_path, target.split("/")[1])
            row["preopen_selection"] = proof
            if not proof["matches_expected_selection"]:
                raise RuntimeError("opening was not preceded by an independently identified selection")
            row["outcome"] = "observed"
    except (RuntimeError, ValueError, TimeoutError, subprocess.SubprocessError) as error:
        row["reason"] = str(error)
    finally:
        row.update(actions=native.actions, visual_observer_captures=captures,
                   visual_observer_ms=observer_ns / 1e6, actions_trace=native.trace)
        native.stop_app()
    return row


def jwm_visual_trial(native, target, number, audit):
    native.actions = 0
    native.trace = {}
    row = {"app": "jwm-files", "pair": number, "expected_target": target, "outcome": "failed"}
    root = native.Gdk.get_default_root_window()
    captures, observer_ns = 0, 0
    native.stop_app()
    try:
        # Prove the opt-in route on the actual executable, not just the env.
        os.environ["JWM_FILES_WATCHED_SEARCH"] = "1"
        os.environ["JWM_FILES_WATCHED_TRACE"] = "1"
        try:
            native.start_app()
        finally:
            os.environ.pop("JWM_FILES_WATCHED_SEARCH", None)
            os.environ.pop("JWM_FILES_WATCHED_TRACE", None)
        exe = Path(f"/proc/{native.process.pid}/exe").resolve(strict=True)
        if exe != Path(native.config["binary"]).resolve(strict=True):
            raise RuntimeError("wrong JWM executable")
        row["executable"] = str(exe)
        [ready] = [e for e in native.trace["events"] if e["event"] == "application-ready"]
        try_log = native.output / ready["log"]
        native.actions = 0
        captures = observer_ns = 0

        def grab(x, y, width, height):
            nonlocal captures, observer_ns
            started = time.monotonic_ns()
            result = native.Gdk.pixbuf_get_from_window(root, x, y, width, height)
            observer_ns += time.monotonic_ns() - started
            captures += 1
            return result

        def both():
            pix = grab(16, 113, 320, 65)
            if pix is None:
                return None
            data = pix.get_pixels()
            stride, channels = pix.get_rowstride(), pix.get_n_channels()
            dark = []
            for y in (2, 36):
                count = 0
                for line in range(y, y + 24):
                    offset = stride * line
                    for _ in range(300):
                        count += max(data[offset:offset + 3]) < 120
                        offset += channels
                dark.append(count)
            return min(dark) > 180

        def background(y):
            pix = grab(620, y, 1, 1)
            return tuple(pix.get_pixels()[:3]) if pix is not None else ()

        start = time.monotonic_ns()
        row["search_start_monotonic_ns"] = start
        native.deadline = time.monotonic() + 30
        native.key("ctrl+shift+f", "invoke scoped JWM filename search")
        panel = native.wait(lambda: next((w for w, _ in native.windows(SEARCH_TITLE)), None),
                            "JWM search panel did not map")
        size = native.run("xdotool", "getwindowgeometry", "--shell", panel).stdout
        props = dict(line.split("=", 1) for line in size.splitlines() if "=" in line)
        if [props.get(k) for k in ("X", "Y", "WIDTH", "HEIGHT")] != ["0", "0", "865", "390"]:
            raise RuntimeError("JWM search panel geometry differs from the pinned visual profile")
        native.focus(panel)
        native.clipboard.set_text(native.query, -1)
        native.pump()
        native.key("ctrl+v", "paste filename query")
        native.key("Return", "submit filename query")
        native.wait(both, "JWM did not render both candidate rows in the pinned search panel")
        before = grab(0, 0, 865, 390)
        y = 127 if target.split("/")[1] == "alpha" else 161
        baseline = background(y)
        native.action("select result row", "mousemove", "204", str(y), "click", "1")

        def selected():
            color = background(y)
            return color and baseline and sum(abs(a - b) for a, b in zip(color, baseline, strict=True)) > 70

        native.wait(selected, "JWM selected row background did not change")
        highlighted = grab(0, 0, 865, 390)
        offset = native.viewer_events.stat().st_size
        native.key("Return", "open selected result through the controlled text handler")
        opened = native.wait(lambda: native.opened_receipt(offset), "no controlled viewer painted receipt")
        row["open_ms"] = elapsed(start, opened, native.scope, target,
                                  native.manifest["target_paths"][target]["sha256"])
        row["viewer_receipt"] = opened

        routes = [line.split("=", 1)[1] for line in try_log.read_text(errors="replace").splitlines()
                  if line.startswith("[watched-name-search] page backend=")]
        row["observed_jwm_routes"] = routes
        if routes != ["hint"]:
            raise RuntimeError("JWM result was not displayed through the opt-in backend")
        # Save and OCR only after the timed interval, just as for the other app.
        preopen = native.output / f"jwm-visual-{number:03d}-results.png"
        selected_frame = native.output / f"jwm-visual-{number:03d}-selected.png"
        before.savev(str(preopen), "png", [], [])
        highlighted.savev(str(selected_frame), "png", [], [])
        proof = audit(preopen)
        row["preopen_results"] = proof
        row["selected_frame_sha256"] = hashlib.sha256(selected_frame.read_bytes()).hexdigest()
        if not proof["both_parents"]:
            raise RuntimeError("JWM pre-open frame did not independently expose both parent paths")
        row["outcome"] = "observed"
    except (RuntimeError, ValueError, TimeoutError, subprocess.SubprocessError) as error:
        row["reason"] = str(error)
    finally:
        row.update(actions=native.actions, visual_observer_captures=captures,
                   visual_observer_ms=observer_ns / 1e6, actions_trace=native.trace)
        native.stop_app()
    return row

def audit_jwm(frame):
    data = frame.read_bytes()
    crop = subprocess.run(
        ["convert", "png:-", "-crop", "360x62+16+114", "+repage", "-resize", "250%",
         "-colorspace", "Gray", "png:-"], input=data, capture_output=True, check=True, timeout=12).stdout
    ocr = subprocess.run(["tesseract", "stdin", "stdout", "--psm", "6", "-l", "eng"],
                         input=crop, capture_output=True, check=True, timeout=12).stdout.decode()
    strings = ["".join(line.lower().split()) for line in ocr.splitlines()]
    parents = all(sum(f"projects/{target}/records/" in line for line in strings) == 1
                  for target in ("alpha", "beta"))
    return {"both_parents": parents, "ocr": ocr, "frame_sha256": hashlib.sha256(data).hexdigest()}


def worker(args):
    config = json.loads(args.config.read_text())
    output = Path(config["output_dir"])
    profile = output / "profile"
    os.environ.update(JWM_SEARCH_PRIVATE_DISPLAY=os.environ["DISPLAY"],
                      JWM_SEARCH_PROFILE_ROOT=str(profile), JWM_SEARCH_OUTPUT_ROOT=str(output),
                      JWM_SEARCH_CORPUS_PARENT=str(Path(config["manifest"]).parent))
    private_session(config)
    audit = runpy.run_path(str(Path(__file__).with_name("folio-visual-preflight.py")))["audit"]
    native = Native(config)
    targets = {p.split("/")[1]: p for p in native.targets}
    rows = []
    for pair, name, order in schedule(args.pairs):
        for app in order:
            native.stop_app()
            target = targets[name]
            if app == "jwm-files":
                row = jwm_visual_trial(native, target, pair, audit_jwm)
            else:
                row = folio_trial(native, args.folio, target, pair, audit)
            row["app_order"] = list(order)
            rows.append(row)
            with (output / "paired-trials.jsonl").open("a", encoding="utf-8") as stream:
                stream.write(json.dumps(row, ensure_ascii=False, allow_nan=False) + "\n")
    observed = sum(row["outcome"] == "observed" for row in rows)
    counts = {
        app: {name: sum(r["app"] == app and r["expected_target"] == target
                        and r["outcome"] == "observed" for r in rows)
              for name, target in sorted(targets.items())}
        for app in ("jwm-files", "folio")
    }
    formal = args.pairs == 32
    complete = len(rows) == 2 * args.pairs
    sufficient = complete and (all(n >= 15 for c in counts.values() for n in c.values())
                               if formal else observed == 2 * args.pairs)
    (output / "paired-gate.json").write_text(json.dumps(
        {"planned": 2 * args.pairs, "observed": observed, "complete": complete,
         "valid_by_app_and_target": counts, "comparison_eligible": sufficient and formal,
         "scope": "warm corpus; fresh processes; shared display, common after-paint endpoint",
         "formal": formal, "observer_cost_reported_separately": True,
         "observers": "in-memory X11 pixel readiness for both; offline OCR and viewer hash",
         "negative_or_timeouts_retained": True}) + "\n")
    return int(not sufficient)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for key in ("output", "manifest", "jwm", "folio", "config"):
        parser.add_argument("--" + key, type=Path)
    parser.add_argument("--pairs", default=4, type=int)
    args = parser.parse_args()
    if args.pairs not in (4, 32) or not args.folio or not args.folio.is_absolute():
        parser.error("require a bounded pair count and the absolute Folio binary")
    if args.config:
        return worker(args)
    if not all(p and p.is_absolute() for p in (args.output, args.manifest, args.jwm)):
        parser.error("absolute output, manifest and JWM paths required")
    args.output.mkdir(mode=0o700)
    r = runpy.run_path(str(Path(__file__).with_name("run-search-benchmark.py")))
    profile, bus, env = r["private_profile"](args.output)
    assert r["runtime_socket_budget"](profile)["available"]
    config = {"app": "jwm-files", "binary": str(args.jwm), "manifest": str(args.manifest),
              "output_dir": str(args.output), "surface": "fresh", "timeout_ms": 30000,
              "post_validation_timeout_ms": 30000, "metadata": {"open_flow": OPEN_FLOW,
                "surface": "fresh", "build": "release", "app": "JWM Files"}}
    control = args.output / "paired-config.json"
    control.write_text(json.dumps(config))
    subprocess.run(["xvfb-run", "-a", "-s", "-screen 0 1600x1000x24 -nolisten tcp -noreset",
                    "dbus-run-session", "--config-file=" + str(bus), "--", sys.executable,
                    __file__, "--config", str(control), "--folio", str(args.folio),
                    "--pairs", str(args.pairs)], env=env, check=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
