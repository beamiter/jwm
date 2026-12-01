#!/usr/bin/env python3
"""Observe error, close/reopen and reverse-navigation pixels on private Xvfb.

This is a correctness pilot, separate from the paced latency benchmark. Sampled
X11 backing pixels cannot exclude a frame between samples. Closing at a recorded
read/decode phase does not guarantee that the worker is still running when GTK
handles Escape; the receipt reports the actual trace ordering instead.
"""
import argparse
import hashlib
import importlib.util
import json
import os
import re
import shutil
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path

import preview_race


spec = importlib.util.spec_from_file_location(
    "preview_pixels", Path(__file__).with_name("preview-x11-pixel-pilot.py")
)
pixels = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pixels)
TRACE = re.compile(rb"JWM preview trace id=(\d+) phase=(\w+) elapsed_us=(\d+)(.*)")
# Cyan is reached only by the last gesture. An earlier yellow frame must never
# satisfy the final pixel oracle while a later input is still being processed.
REVERSE_STEPS = (1, 1, 1, -1, -1, 1, 1, 1, 1)
# Both points select the first list row. A fast reopen must not turn the
# second selection into a GTK double-click that launches the image handler.
FIRST_ROW_OPEN = (350, 72)
FIRST_ROW_REOPEN = (390, 72)


def click_first_row(inputs, listing, point):
    x, y = point
    inputs.xdo("mousemove", "--window", str(listing), str(x), str(y), "click", "1")


def trace_events(path):
    raw = path.read_bytes()
    # Do not interpret a partially written final line as an acknowledgment.
    lines = raw.split(b"\n")[:-1]
    events = []
    for line in lines:
        match = TRACE.fullmatch(line)
        if match:
            events.append({"id": int(match[1]), "phase": match[2].decode("ascii"),
                           "elapsed_us": int(match[3]),
                           "details": match[4].decode("utf-8", errors="replace").strip()})
    return events


def latest_phase(events, offset, phase, minimum=1):
    queued = [event["id"] for event in events[offset:] if event["phase"] == "queued"]
    if len(queued) < minimum:
        return None
    request = queued[-1]
    return request if any(event["id"] == request and event["phase"] == phase
                          for event in events[offset:]) else None


def painted_request(events, offset, minimum=1):
    request = latest_phase(events, offset, "bound", minimum)
    if request is None:
        return None
    phases = [event["phase"] for event in events[offset:] if event["id"] == request]
    if "after_paint" not in phases or phases.index("after_paint") < phases.index("bound"):
        return None
    return request


def sampled_request(before, frame, after, entries, expected, offset=0, minimum=1):
    request = painted_request(before, offset, minimum)
    if request is None or marker(frame, entries) != expected:
        return None
    return request if painted_request(after, offset, minimum) == request else None


def assert_error(events, request):
    phases = {event["phase"] for event in events if event["id"] == request}
    if "error" not in phases or "bound" in phases:
        raise RuntimeError(f"Failed request {request} did not remain unbound: {sorted(phases)}")


def gesture_close_request(events, offset, gate_request):
    # A viewport reflow can queue a new request for the same image after
    # the gesture's read/decode witness but before GTK handles Escape.
    queued = [event["id"] for event in events[offset:] if event["phase"] == "queued"]
    if gate_request not in queued:
        return None
    return latest_phase(events, offset, "closed")


def closed_receipt(events, request, retired=()):
    closed = next((index for index, event in enumerate(events)
                   if event["id"] == request and event["phase"] == "closed"), None)
    if closed is None:
        raise RuntimeError(f"No close receipt for request {request}")
    retired = set(retired) | {request}
    for event in events[closed + 1:]:
        if event["id"] in retired and event["phase"] == "bound":
            raise RuntimeError(f"Retired request {event['id']} bound an image after closing")
    return {
        "worker_finished_before_close": any(event["id"] == request
                                            and event["phase"] == "worker_end"
                                            for event in events[:closed]),
        "bound_before_close": any(event["id"] == request and event["phase"] == "bound"
                                  for event in events[:closed]),
        "stale_result_after_close": any(event["id"] == request and event["phase"] == "stale"
                                        for event in events[closed + 1:]),
    }


def near(pixel, color):
    return max(abs(a - b) for a, b in zip(pixel, color)) <= 12


def marker(frame, entries):
    return next((index for index, item in enumerate(entries)
                 if all(near(pixel, item["center_rgb"]) for pixel in frame)), None)


def cleared(frame, entries):
    # Even one retained center probe is a failure, not only a complete old frame.
    return not any(near(pixel, item["center_rgb"]) for pixel in frame for item in entries)


def retained(frame, entries, expected):
    if expected is None:
        if not cleared(frame, entries):
            raise RuntimeError("An image marker reappeared after the error surface cleared")
    else:
        for index, item in enumerate(entries):
            if index != expected and any(near(pixel, item["center_rgb"]) for pixel in frame):
                raise RuntimeError(f"Old image {item['name']} appeared after the final image")


def observe(exposure, window, entries, expected, seconds=0.35):
    start = time.monotonic_ns()
    transitions, count = [], 0
    while True:
        frame = pixels.colors(exposure, window)
        stamp = time.monotonic_ns()
        retained(frame, entries, expected)
        current = marker(frame, entries)
        if not transitions or transitions[-1][1] != current:
            transitions.append([(stamp - start) / 1e6, current])
        count += 1
        if stamp - start >= seconds * 1e9:
            if expected is not None and current != expected:
                raise RuntimeError("The final sampled image was not retained")
            return {"samples": count, "duration_ms": (stamp - start) / 1e6,
                    "transitions": transitions}
        time.sleep(0.004)


def wait_bound(exposure, window, entries, index, trace, offset, minimum=1):
    def ready():
        before = trace_events(trace)
        if painted_request(before, offset, minimum) is None:
            return None
        frame = pixels.colors(exposure, window)
        after = trace_events(trace)
        return sampled_request(before, frame, after, entries, index, offset, minimum)
    return pixels.poll(ready, f"latest bound request and pixels for {entries[index]['name']}")


def check_owner(window, pid, inputs):
    if int(inputs.xdo("getwindowpid", str(window))) != pid:
        raise RuntimeError("The regression window belongs to a different process")
    return window


def initial_listing(process, inputs):
    def find():
        status = process.poll()
        if status is not None:
            raise RuntimeError(f"Files process {process.pid} exited with status {status} before mapping its listing")
        return pixels.find_window(r"^JWM Files · .*/images$")

    try:
        window = pixels.poll(find, "first owned Files listing", time_limit=30)
    except RuntimeError as error:
        proc = Path("/proc") / str(process.pid)
        try:
            details = [line.strip() for line in (proc / "status").read_text().splitlines()
                       if line.startswith(("State:", "Threads:", "VmRSS:"))]
            details.append(f"wchan: {(proc / 'wchan').read_text().strip()}")
        except OSError as missing:
            details = [f"process details unavailable ({missing})"]
        raise RuntimeError(f"{error}; pid={process.pid}, returncode={process.poll()}, {', '.join(details)}") from error
    return check_owner(window, process.pid, inputs)


def owned_window(pattern, pid, inputs):
    window = pixels.poll(lambda: pixels.find_window(pattern), "owned native window")
    return check_owner(window, pid, inputs)


def rss(pid):
    try:
        text = (Path("/proc") / str(pid) / "status").read_text()
    except FileNotFoundError:
        return None
    return {key: int(value) for key, value in re.findall(r"^(VmRSS|VmHWM):\s+(\d+) kB$", text, re.M)}


@contextmanager
def session(binary, images, report, name, emit, prefetch="1"):
    trace = report / f"{name}.stderr"
    with preview_race.recorder(pixels, report, name) as (inputs, race_env), trace.open("xb") as stderr, pixels.running(
        binary, images, stderr,
        extra_env={"JWM_FILE_PREVIEW_TRACE": "1", "JWM_FILE_PREVIEW_PREFETCH": prefetch, **race_env},
    ) as process:
        pid = process.pid
        try:
            emit("process", scenario=name, pid=pid, prefetch=prefetch, trace=trace.name, rss_kib=rss(pid))
            listing = initial_listing(process, inputs)
            inputs.xdo("windowfocus", "--sync", str(listing))
            time.sleep(0.25)
            click_first_row(inputs, listing, FIRST_ROW_OPEN)
            inputs.key("space")
            preview = owned_window(r"^JWM Files · Preview$", pid, inputs)
            inputs.xdo("windowfocus", "--sync", str(preview))
            yield pid, listing, preview, trace, inputs
        except Exception as error:
            try:
                preview_race.failure_snapshot(report, name, pid, error)
            except Exception as secondary:
                error.add_note(f"Failure snapshot incomplete: {secondary!r}")
            raise


def error_frames(binary, source, entries, report, trial, emit, exposure):
    name = f"errors-{trial}"
    with tempfile.TemporaryDirectory(prefix="jwm-preview-errors-") as temporary:
        images = shutil.copytree(source, Path(temporary) / "images")
        corruptions = []
        # The original verified corpus is never edited. Remove only the JPEG EOI
        # or PNG IEND from two disposable copies, preserving recognizable headers.
        for index, tail in [(1, 2), (3, 12)]:
            item = entries[index]
            path = images / item["name"]
            body = path.read_bytes()[:-tail]
            path.write_bytes(body)
            corruptions.append({"name": item["name"], "source_sha256": item["sha256"],
                                "removed_tail_bytes": tail, "bytes": len(body),
                                "sha256": hashlib.sha256(body).hexdigest()})
        (report / f"{name}-mutations.json").write_text(
            json.dumps(corruptions, indent=2) + "\n", encoding="utf-8"
        )
        with session(binary, images, report, name, emit) as (_, _, preview, trace, inputs):
            wait_bound(exposure, preview, entries, 0, trace, 0)
            for invalid, recovery in [(1, 2), (3, 4)]:
                offset = len(trace_events(trace))
                emit("gesture", scenario=name, body=entries[invalid]["name"], action="next-to-error")
                inputs.key("ctrl+Page_Down")
                request = pixels.poll(
                    lambda: latest_phase(trace_events(trace), offset, "error"), "image error receipt"
                )
                assert_error(trace_events(trace), request)
                pixels.poll(lambda: True if cleared(pixels.colors(exposure, preview), entries)
                            else None, "old image cleared from the error surface")
                observation = observe(exposure, preview, entries, None)
                assert_error(trace_events(trace), request)
                emit("error_cleared", scenario=name, request_id=request,
                     body=entries[invalid]["name"], **observation)
                offset = len(trace_events(trace))
                inputs.key("ctrl+Page_Down")
                request = wait_bound(exposure, preview, entries, recovery, trace, offset)
                if recovery == 2:
                    pixels.check_window_bars(exposure, preview, entries[recovery])
                observation = observe(exposure, preview, entries, recovery)
                emit("recovered_pixels", scenario=name, request_id=request,
                     body=entries[recovery]["name"], **observation)


def reverse_navigation(binary, images, entries, report, trial, loops, emit, exposure):
    name = f"reverse-{trial}"
    with session(binary, images, report, name, emit) as (pid, _, preview, trace, inputs):
        wait_bound(exposure, preview, entries, 0, trace, 0)
        initial = rss(pid)
        directions = REVERSE_STEPS
        for loop in range(loops):
            if loop:
                offset = len(trace_events(trace))
                for _ in range(5):
                    inputs.key("ctrl+Page_Up")
                wait_bound(exposure, preview, entries, 0, trace, offset, 5)
            offset = len(trace_events(trace))
            origin = time.monotonic_ns()
            dispatch, frames, position = [], [], 0
            for step, direction in enumerate(directions):
                due = origin + step * 12_000_000
                while time.monotonic_ns() < due:
                    frame = marker(pixels.colors(exposure, preview), entries)
                    stamp = (time.monotonic_ns() - origin) / 1e6
                    if not frames or frames[-1][1] != frame:
                        frames.append([stamp, frame])
                    time.sleep(0.002)
                position += direction
                dispatch.append([(time.monotonic_ns() - origin) / 1e6, position])
                inputs.key("ctrl+Page_Down" if direction > 0 else "ctrl+Page_Up")
            # Viewport upgrades can add requests, so the count is only a lower
            # bound, not a correspondence between request IDs and gestures.
            # A unique final color and the same painted generation before and
            # after XGetImage prevent a prior intermediate frame from passing.
            request = wait_bound(exposure, preview, entries, position, trace, offset, len(directions))
            observation = observe(exposure, preview, entries, position)
            emit("reverse_final_pixels", scenario=name, loop=loop + 1, request_id=request,
                 body=entries[position]["name"], intended_cadence_ms=12,
                 dispatch_ms=dispatch, during_dispatch_samples=frames,
                 rss_initial_kib=initial, rss_kib=rss(pid), **observation)
        # RSS is observational; deterministic cache and reference ownership tests
        # enforce memory bounds without depending on the allocator returning pages.


def close_reopen(binary, images, entries, report, trial, gate, emit, exposure):
    name = f"close-{gate}-{trial}"
    with session(binary, images, report, name, emit, prefetch="0") as (pid, listing, preview, trace, inputs):
        wait_bound(exposure, preview, entries, 0, trace, 0)
        offset = len(trace_events(trace))
        inputs.key("ctrl+Page_Down")
        wait_bound(exposure, preview, entries, 1, trace, offset)
        offset = len(trace_events(trace))
        inputs.key("ctrl+Page_Down")
        gate_request = pixels.poll(lambda: latest_phase(trace_events(trace), offset, gate),
                                   f"large JPEG {gate}")
        emit("close_gesture", scenario=name, request_id=gate_request, observed_gate=gate,
             dispatch_monotonic_ns=time.monotonic_ns())
        inputs.key("Escape")
        request = pixels.poll(lambda: gesture_close_request(trace_events(trace), offset, gate_request),
                              "closed request receipt")
        ended_window = trace_events(trace)[offset:]
        retired = {event["id"] for event in ended_window
                   if event["phase"] == "queued" and event["id"] <= request}
        started = {event["id"] for event in ended_window
                   if event["phase"] == "worker_start" and event["id"] in retired}
        started.add(gate_request)
        pixels.poll(lambda: True if pixels.find_window(r"^JWM Files · Preview$") is None else None,
                    "preview window disappeared")
        # Programmatic selection during preview does not move GTK's keyboard
        # focus row. Re-establish the same first-row anchor used by the latency
        # pilot, then select yellow explicitly in the listing before reopening.
        # A late blue completion must not bind into this new window.
        inputs.xdo("windowfocus", "--sync", str(listing))
        click_first_row(inputs, listing, FIRST_ROW_REOPEN)
        for _ in range(3):
            inputs.key("Down")
        offset = len(trace_events(trace))
        inputs.key("space")
        reopened = owned_window(r"^JWM Files · Preview$", pid, inputs)
        new_request = wait_bound(exposure, reopened, entries, 3, trace, offset)
        if new_request <= request:
            raise RuntimeError("Reopening did not advance the preview request generation")
        pixels.poll(lambda: True if started <= {event["id"] for event in trace_events(trace)
                                                if event["phase"] == "worker_end"} else None,
                    "retired workers completed")
        observation = observe(exposure, reopened, entries, 3)
        receipt = closed_receipt(trace_events(trace), request, retired)
        emit("reopened_pixels", scenario=name, old_request_id=request, request_id=new_request,
             gate_request_id=gate_request, body=entries[3]["name"], **receipt, **observation)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("fixture", type=Path)
    parser.add_argument("--report", type=Path, required=True)
    parser.add_argument("--trials", type=int, choices=range(1, 6), default=2)
    parser.add_argument("--loops", type=int, choices=range(1, 21), default=4)
    parser.add_argument("--scenario", choices=["all", "errors", "reverse", "close"], default="all")
    args = parser.parse_args()
    args.report.mkdir(parents=True, mode=0o700, exist_ok=False)
    with (args.report / "events.jsonl").open("x", encoding="utf-8") as log:
        def emit(event, **fields):
            print(json.dumps({"event": event, **fields}, ensure_ascii=False), file=log, flush=True)

        try:
            pixels.private_display()
            binary = args.binary.resolve(strict=True)
            fixture = args.fixture.resolve(strict=True)
            images, entries = pixels.verified_fixture(fixture)
            (args.report / "manifest.json").write_bytes((fixture / "manifest.json").read_bytes())
            with binary.open("rb") as executable:
                digest = hashlib.file_digest(executable, "sha256").hexdigest()
            emit("run", schema="jwm-preview-regression-1", binary=str(binary),
                 binary_sha256=digest, git_sha=os.environ.get("GITHUB_SHA"),
                 renderer="cairo", backend="x11", geometry=pixels.xdo("getdisplaygeometry"),
                 trials=args.trials, loops=args.loops, scenario=args.scenario,
                 first_row_open_xy=FIRST_ROW_OPEN, first_row_reopen_xy=FIRST_ROW_REOPEN,
                 sampled_center_points=5, physical_presentation=False,
                 race_recording=os.environ.get("JWM_PREVIEW_RACE_TRACE") == "1")
            with pixels.capture() as exposure:
                for trial in range(1, args.trials + 1):
                    if args.scenario in ("all", "errors"):
                        error_frames(binary, images, entries, args.report, trial, emit, exposure)
                    if args.scenario in ("all", "reverse"):
                        reverse_navigation(binary, images, entries, args.report, trial,
                                           args.loops, emit, exposure)
                    if args.scenario in ("all", "close"):
                        for gate in ("read_end", "decode_end"):
                            close_reopen(binary, images, entries, args.report, trial, gate, emit, exposure)
        except Exception as error:
            kind = "recorder" if isinstance(error, preview_race.RecorderError) else "pilot"
            emit("status", status="failed", kind=kind, error=str(error))
            raise
        emit("status", status="passed")
    print(f"JWM Files preview regression: {args.scenario} passed; receipts={args.report}")


if __name__ == "__main__":
    main()
