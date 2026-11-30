"""Opt-in, private-Xvfb flight recorders for the Quick Preview regression pilot."""
import json
import mmap
import os
from pathlib import Path
import struct
import subprocess
import sys
import time
from contextlib import contextmanager


class RecorderError(RuntimeError):
    """Collection failed separately from the pilot's original oracle."""


# All Rust slots have a publish-last, one-based sequence and five unsigned arguments.
GTK = {
    1: ("window_key", "window keyval keycode modifiers event_time_ms"),
    2: ("primary_key", "keyval keycode modifiers"),
    3: ("window_focus", "window role active focus_kind"),
    4: ("selection", "epoch changed_start changed_len selected_mask_first_six model_item_count"),
    5: ("items", "position removed added total"),
    6: ("action", "committed pending entries selected_row selection_epoch"),
    7: ("cursor", "row device inode"),
    8: ("present", "window generation_before_request"),
    9: ("requested", "generation original device inode"),
    10: ("close_request", "window generation"),
    11: ("destroy", "window generation"),
    12: ("reset", "generation"),
    13: ("worker_start", "generation"),
    14: ("worker_end", "generation status"),
    15: ("stale", "generation current_or_zero"),
    16: ("accepted", "generation"),
    17: ("image_bound", "generation width height"),
    18: ("popup_key", "window keyval keycode modifiers generation"),
    19: ("dismiss", "window generation"),
    20: ("window_lifecycle", "window role mapped"),
    21: ("key_release", "window keyval keycode modifiers event_time_ms"),
    22: ("parent_gone", ""),
    23: ("request_cause", "generation previous_active_or_zero cause"),
}
WORDS = struct.Struct("=8Q")


def decode_gtk(path):
    raw = path.read_bytes()
    if len(raw) < WORDS.size or raw[:8] != b"JWMRACE1":
        raise ValueError("missing GTK race recorder header")
    _, version, size, capacity, dropped, reserved, _, _ = WORDS.unpack_from(raw)
    if (version != 1 or size != WORDS.size or capacity != 4096
            or len(raw) != (capacity + 1) * size):
        raise ValueError("invalid GTK race recorder layout")
    events, holes, last = [], [], 0
    for index, (seq, ns, code, *args) in enumerate(WORDS.iter_unpack(raw[size:]), 1):
        if not seq:
            continue
        if seq != index:
            raise ValueError(f"invalid GTK record sequence {seq} in slot {index}")
        holes.extend(range(last + 1, seq))
        last = seq
        name, fields = GTK[code]
        events.append(dict(source="gtk", event=name, mono_ns=ns, seq=seq,
                           **dict(zip(fields.split(), args))))
    holes.extend(range(last + 1, min(reserved, capacity) + 1))
    counts_match = last <= reserved and dropped == max(0, reserved - capacity)
    return events, {"committed": len(events), "reserved": reserved, "dropped": dropped,
                    "counts_match": counts_match, "holes": holes}


# These commands already run in the pilot. In particular, a keyboard gesture has
# no target XID: the server decides where it is delivered. Never query focus here.
KEYS = {key: i for i, key in enumerate(("space", "Escape", "Down", "ctrl+Page_Up",
                                        "ctrl+Page_Down"), 1)}
OPS = {**{code: key for key, code in KEYS.items()},
       6: "windowfocus --sync", 7: "row anchor click", 8: "getwindowpid"}
DRIVER = struct.Struct("=6Q")  # begin, end, op, operand XID, return value, completed OK
DRIVER_SLOTS = 1024


class RecordedInputs:
    def __init__(self, pixels, mapping):
        self.pixels = pixels
        self.mapping = mapping
        self.used = 0

    def call(self, op, window, function, args):
        slot = self.used
        self.used += 1
        if slot >= DRIVER_SLOTS:
            return function(*args)
        offset = slot * DRIVER.size
        start = time.monotonic_ns()
        DRIVER.pack_into(self.mapping, offset, start, 0, op, window, 0, 0)
        try:
            result = function(*args)
        except Exception:
            DRIVER.pack_into(self.mapping, offset, start, time.monotonic_ns(), op, window, 0, 0)
            raise
        DRIVER.pack_into(self.mapping, offset, start, time.monotonic_ns(), op, window,
                         int(result) if op == 8 else 0, 1)
        return result

    def key(self, name):
        return self.call(KEYS[name], 0, self.pixels.key, (name,))

    def xdo(self, *args):
        if args[0] == "getwindowpid":
            op, window = 8, int(args[1])
        elif args[0] == "windowfocus":
            op, window = 6, int(args[-1])
        elif args[0] == "mousemove":
            op, window = 7, int(args[2])
        else:
            return self.pixels.xdo(*args)
        return self.call(op, window, self.pixels.xdo, args)


def write_json(path, data):
    path.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")


def dump_records(report, name, used=None):
    # Preserve independent evidence even if a hard kill interrupted one writer.
    events, stats, errors = [], {}, []
    try:
        events, stats = decode_gtk(report / f"{name}.gtk.bin")
    except (OSError, ValueError, KeyError, struct.error) as error:
        errors.append(f"GTK: {error!r}")
    raw = (report / f"{name}.driver.bin").read_bytes()
    driver_count = 0
    for seq, (start, end, op, window, result, ok) in enumerate(DRIVER.iter_unpack(raw), 1):
        if not start:
            continue
        driver_count += 1
        fields = dict(source="driver", event=OPS[op], seq=seq, operand_xid=window)
        events.append(dict(**fields, mono_ns=start, phase="begin"))
        if end:
            events.append(dict(**fields, mono_ns=end, phase="end", result=result, ok=bool(ok)))
    failure = report / f"{name}.failure.json"
    if failure.exists():
        try:
            snapshot = json.loads(failure.read_text())
            events.append({"source": "driver", "event": "failure_snapshot",
                           "mono_ns": snapshot["snapshot_monotonic_ns"], "error": snapshot["error"]})
        except (OSError, ValueError, KeyError) as error:
            errors.append(f"failure snapshot: {error!r}")
    last = None
    try:
        with (report / f"{name}.x11.jsonl").open(encoding="utf-8") as x11:
            for line in x11:
                last = json.loads(line)
                events.append({"source": "observer", **last})
    except (OSError, ValueError) as error:
        errors.append(f"X11: {error!r}")
    if not last or last.get("status") != "complete":
        errors.append("X11: missing complete footer")
    with (report / f"{name}.timeline.jsonl").open("w", encoding="utf-8") as output:
        for event in sorted(events, key=lambda row: row["mono_ns"]):
            print(json.dumps(event), file=output)
    # After a hard kill, a full driver buffer has an unknown number of lost records.
    dropped = (None if driver_count == DRIVER_SLOTS else 0) if used is None else max(0, used - DRIVER_SLOTS)
    stats.update(driver_records=driver_count, driver_dropped=dropped)
    if not driver_count or not stats.get("committed") or stats.get("dropped") or stats.get("holes") or not stats.get("counts_match") or dropped != 0:
        errors.append("check recorder counts for missing records")
    write_json(report / f"{name}.counts.json", {**stats, "errors": errors})
    if errors:
        raise ValueError(f"incomplete race record for {name}: {errors}")


def failure_snapshot(report, name, pid, error):
    """Runs inside the failed GTK session before its normal termination."""
    stamp = time.monotonic_ns()
    data = {"error": repr(error), "snapshot_monotonic_ns": stamp, "pid": pid}
    for label, args in (("focus", ["xdotool", "getwindowfocus", "-f"]),
                        ("windows", ["xwininfo", "-root", "-tree"])):
        try:
            result = subprocess.run(args, capture_output=True, timeout=2)
            data[label] = {"rc": result.returncode, "stdout": os.fsdecode(result.stdout[:32768]),
                           "stderr": os.fsdecode(result.stderr[:2048])}
        except (OSError, subprocess.TimeoutExpired) as detail:
            data[label] = {"error": repr(detail)}
    try:
        with (report / f"{name}.xwd").open("xb") as shot:
            result = subprocess.run(["xwd", "-root", "-silent"], stdout=shot,
                                    stderr=subprocess.PIPE, timeout=3)
        data["xwd"] = {"rc": result.returncode, "stderr": os.fsdecode(result.stderr[:2048])}
    except (OSError, subprocess.TimeoutExpired) as detail:
        data["xwd"] = {"error": repr(detail)}
    write_json(report / f"{name}.failure.json", data)


@contextmanager
def recorder(pixels, report, name):
    if os.environ.get("JWM_PREVIEW_RACE_TRACE") != "1":
        yield pixels, {}
        return
    report = report.resolve()
    ready = report / f"{name}.observer-ready"
    observer = Path(__file__).with_name("preview-x11-observer.py")
    errors = []
    with (report / f"{name}.driver.bin").open("x+b") as stream:
        stream.truncate(DRIVER_SLOTS * DRIVER.size)
        with mmap.mmap(stream.fileno(), 0) as mapping:
            inputs = RecordedInputs(pixels, mapping)
            with (report / f"{name}.observer.stderr").open("xb") as log:
                proc = subprocess.Popen([sys.executable, observer, report / f"{name}.x11.jsonl", ready],
                                        stderr=log)
                try:
                    deadline = time.monotonic() + 5
                    while not ready.exists():
                        if proc.poll() is not None or time.monotonic() >= deadline:
                            raise RecorderError("X11 recorder did not start before app launch")
                        time.sleep(0.02)
                    yield inputs, {"JWM_FILE_PREVIEW_RACE_FILE": str(report / f"{name}.gtk.bin")}
                finally:
                    # Context exits after pixels.running has reaped GTK. Preserve
                    # the original assertion/traceback if diagnostics also fail.
                    failed = sys.exc_info()[0] is not None
                    if proc.poll() is None:
                        proc.terminate()
                    try:
                        proc.wait(timeout=4)
                    except subprocess.TimeoutExpired:
                        proc.kill()
                        proc.wait()
                        errors.append("X11 recorder did not drain")
                    if proc.returncode:
                        errors.append(f"X11 recorder exit {proc.returncode}")
                    try:
                        dump_records(report, name, inputs.used)
                    except (OSError, ValueError, KeyError, struct.error) as error:
                        errors.append(repr(error))
                    if errors:
                        write_json(report / f"{name}.recorder-errors.json", errors)
                        if not failed:
                            raise RecorderError("; ".join(errors))


if __name__ == "__main__":
    import argparse

    parser = argparse.ArgumentParser(description="Decode a stopped GTK/driver capture, including partial runs")
    parser.add_argument("report", type=Path)
    parser.add_argument("scenario", help="session name, e.g. close-read_end-1")
    args = parser.parse_args()
    dump_records(args.report, args.scenario)
