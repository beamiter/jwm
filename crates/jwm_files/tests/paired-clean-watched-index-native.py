#!/usr/bin/env python3
"""Pair pristine master against the clean optional catalogue in native X11."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
import time

from search_benchmark_native import Native, OPEN_FLOW, SEARCH_TITLE, TITLE, private_session


def schedule(pairs):
    for i in range(pairs):
        # Each four-pair block has AB and BA for both alpha and beta.
        target = ("alpha", "beta")[i % 2]
        order = ("staged", "hint") if (i % 4) in (0, 3) else ("hint", "staged")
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


def jwm_visual_trial(native, target, number, audit, variant, binary):
    row = {"app": "jwm-files", "variant": variant, "pair": number, "expected_target": target, "outcome": "failed"}
    root = native.Gdk.get_default_root_window()
    captures, observer_ns = 0, 0
    native.stop_app()
    native.trace = {}
    snapshots = []
    try:
        native.config["binary"] = str(binary)
        # Each arm uses its independently built executable. Corpus and profile stay paired.
        os.environ["JWM_FILES_WATCHED_SEARCH"] = "1" if variant == "hint" else "0"
        os.environ["JWM_FILES_WATCHED_TRACE"] = "1"
        native.start_app()
        observed = Path(f"/proc/{native.process.pid}/exe").resolve(strict=True)
        if observed != binary.resolve(strict=True):
            raise RuntimeError("wrong JWM executable")
        row["executable"] = str(observed)
        [ready] = [e for e in native.trace["events"] if e["event"] == "application-ready"]
        row["application_ready"] = ready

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

        panel = None
        phases = []
        other = next(k for k in native.manifest["target_paths"] if k != target)
        last_paint = 0
        for phase, chosen, query in (("fresh", target, native.query),
                                     ("repeat", other, native.query + ".txt")):
            native.deadline = time.monotonic() + 30
            if phase == "repeat":
                native.close_viewers()
                native.wait(lambda: not native.windows(TITLE), "first viewer did not close")
                # Identical user think time, outside either phase clock.
                time.sleep(0.8)
                if not any(w == panel for w, _ in native.windows(SEARCH_TITLE)):
                    raise RuntimeError("original search panel did not survive first open")
                native.focus(panel)
            native.actions = 0
            captures = observer_ns = 0
            trace_offset = len(native.trace["events"])
            start = time.monotonic_ns()
            if phase == "fresh":
                native.key("ctrl+shift+f", "invoke scoped JWM filename search")
                panel = native.wait(lambda: next((w for w, _ in native.windows(SEARCH_TITLE)), None),
                                    "JWM search panel did not map")
                size = native.run("xdotool", "getwindowgeometry", "--shell", panel).stdout
                props = dict(line.split("=", 1) for line in size.splitlines() if "=" in line)
                if [props.get(k) for k in ("X", "Y", "WIDTH", "HEIGHT")] != ["0", "0", "865", "390"]:
                    raise RuntimeError("wrong pinned search panel geometry")
                native.focus(panel)
            else:
                native.key("ctrl+f", "select query in the original search panel")
            native.clipboard.set_text(query, -1)
            native.pump()
            native.key("ctrl+v", "paste filename query")
            # Switching to a different query must invalidate the previous visible rows.
            native.wait(lambda: not both(), "results were visible before explicit submit")
            native.key("Return", "submit filename query")
            native.wait(both, "JWM did not render both candidate rows")
            before = grab(0, 0, 865, 390)
            y = 127 if chosen.split("/")[1] == "alpha" else 161
            baseline = background(y)
            native.action("select result row", "mousemove", "204", str(y), "click", "1")

            def selected():
                color = background(y)
                return color and baseline and sum(abs(a - b) for a, b in zip(color, baseline, strict=True)) > 70

            native.wait(selected, "selected row background did not change")
            marked = grab(0, 0, 865, 390)
            off = native.viewer_events.stat().st_size
            native.key("Return", "open selected result through the controlled text handler")
            opened = native.wait(lambda: native.opened_receipt(off), "no controlled viewer painted receipt")
            expected = native.manifest["target_paths"][chosen]
            open_ms = elapsed(start, opened, native.scope, chosen, expected["sha256"])
            if native.actions != 5 or opened.get("opened_content") != expected["content"] or start <= last_paint:
                raise ValueError("painted body, action count or ordering differs")
            last_paint = opened["after_paint_monotonic_ns"]
            entry = {"phase": phase, "query": query, "target": chosen, "panel": panel,
                     "before_submit_rows_blank": True, "start_monotonic_ns": start, "open_ms": open_ms,
                     "viewer_receipt": opened, "actions": native.actions,
                     "events": native.trace["events"][trace_offset:],
                     "observer_captures": captures, "observer_ms": observer_ns/1e6}
            phases.append(entry)
            snapshots.append((entry, before, marked))
        row["phases"] = phases
        app_log = native.output / ready["log"]
        observed_backends = [
            line.split("=", 1)[1] for line in app_log.read_text(errors="replace").splitlines()
            if line.startswith("[watched-name-search] page backend=")
        ]
        row["observed_backends"] = observed_backends
        expected_backends = ["hint", "hint"] if variant == "hint" else []
        if observed_backends != expected_backends:
            raise RuntimeError("the candidate must prove its route; pristine must not emit its marker")
        for entry, before, marked in snapshots:
            stem = native.output / f"jwm-{variant}-{number:03d}-{entry['phase']}"
            preopen = stem.with_name(stem.name + "-results.png")
            selected_frame = stem.with_name(stem.name + "-selected.png")
            before.savev(str(preopen), "png", [], [])
            marked.savev(str(selected_frame), "png", [], [])
            entry["preopen_results"] = audit(preopen)
            entry["selected_frame_sha256"] = hashlib.sha256(selected_frame.read_bytes()).hexdigest()
            if not entry["preopen_results"]["both_parents"]:
                raise RuntimeError("pre-open frame did not independently expose both parent paths")
        row["outcome"] = "observed"
    except (OSError, RuntimeError, ValueError, TimeoutError, subprocess.SubprocessError) as error:
        row["reason"] = str(error)
        row["phases"] = locals().get("phases", [])
        row["failure_trace"] = native.trace
    finally:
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
    binaries = { "staged": Path(config["baseline"]), "hint": Path(config["binary"]) }
    binary_hashes = {arm: hashlib.sha256(binary.read_bytes()).hexdigest() for arm, binary in binaries.items()}
    if len(set(binary_hashes.values())) != 2:
        raise ValueError("pristine and candidate must be separately built executables")
    native = Native(config)
    targets = {p.split("/")[1]: p for p in native.targets}
    rows = []
    for pair, name, order in schedule(args.pairs):
        for variant in order:
            native.stop_app()
            row = jwm_visual_trial(native, targets[name], pair, audit_jwm, variant, binaries[variant])
            row["mode_order"] = list(order)
            row["binary_sha256"] = binary_hashes[variant]
            rows.append(row)
            with (output / "paired-trials.jsonl").open("a", encoding="utf-8") as stream:
                stream.write(json.dumps(row, ensure_ascii=False, allow_nan=False) + "\n")
    observed = sum(row["outcome"] == "observed" for row in rows)
    complete_pairs = sum(a["outcome"] == b["outcome"] == "observed"
                         for a, b in zip(rows[::2], rows[1::2], strict=True))
    (output / "paired-gate.json").write_text(json.dumps({
        "planned": 2 * args.pairs, "observed": observed,
        "scope": "warm corpus, pristine master vs opt-in release candidate, fresh plus repeat in original panel, X11 pixel readiness",
        "complete_pairs": complete_pairs, "minimum_complete_pairs": 32,
        "binary_sha256_by_arm": binary_hashes,
        "pilot_only": False, "phases_per_trial": 2, "paint_endpoint": "gdk-frame-clock-after-paint",
        "observer_cost_reported_separately": True,
    }) + "\n")
    return int(complete_pairs != args.pairs)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for key in ("output", "manifest", "jwm", "baseline", "config"):
        parser.add_argument("--" + key, type=Path)
    parser.add_argument("--pairs", default=32, type=int)
    args = parser.parse_args()
    if args.pairs != 32:
        parser.error("the formal comparison uses exactly 32 pairs per corpus")
    if args.config:
        return worker(args)
    if not all(p and p.is_absolute() for p in (args.output, args.manifest, args.jwm, args.baseline)):
        parser.error("absolute output, manifest and JWM paths required")
    args.output.mkdir(mode=0o700)
    r = runpy.run_path(str(Path(__file__).with_name("run-search-benchmark.py")))
    profile, bus, env = r["private_profile"](args.output)
    assert r["runtime_socket_budget"](profile)["available"]
    config = {"app": "jwm-files", "binary": str(args.jwm), "baseline": str(args.baseline),
              "manifest": str(args.manifest),
              "output_dir": str(args.output), "surface": "fresh", "timeout_ms": 30000,
              "post_validation_timeout_ms": 30000, "metadata": {"open_flow": OPEN_FLOW,
                "surface": "fresh", "build": "release", "app": "JWM Files"}}
    control = args.output / "paired-config.json"
    control.write_text(json.dumps(config))
    subprocess.run(["xvfb-run", "-a", "-s", "-screen 0 1600x1000x24 -nolisten tcp -noreset",
                    "dbus-run-session", "--config-file=" + str(bus), "--", sys.executable,
                    __file__, "--config", str(control),
                    "--pairs", str(args.pairs)], env=env, check=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
