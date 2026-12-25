#!/usr/bin/env python3
"""Exercise native Wayland on an isolated QEMU guest with a virtio GPU.

See docs/wayland/virtual-kms.md for dependencies, coverage and limitations.
Only the guest receives input. No installed compositor, host GPU, desktop
socket, disk image, system service or external network is used.
"""
import argparse
import base64
import contextlib
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import re
import socket
import subprocess
import tempfile
import time

from PIL import Image, ImageChops

ROOT = Path(__file__).resolve().parents[1]
GUEST = ROOT / "scripts/virtual-kms"
BLUE = (32, 32, 239)
BACKGROUND = (25, 38, 64)
PRIMARY = (1024, 768)
SECONDARY = (1280, 768)


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def save(path, data):
    path.write_text(json.dumps(data, indent=2, allow_nan=False) + "\n")


def digest(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


@contextlib.contextmanager
def child(cmd, **kwargs):
    proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, **kwargs)
    try:
        yield proc
    finally:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()


class Console:
    """QMP access to just the VM started in this run's private directory."""

    def __init__(self, path, dual, out, multi_gpu=False):
        self.socket = socket.socket(socket.AF_UNIX)
        self.socket.settimeout(8)
        self.socket.connect(str(path))
        self.stream = self.socket.makefile("rb")
        self.dual = dual
        self.multi_gpu = multi_gpu
        self.out = out
        require("QMP" in json.loads(self.stream.readline()), "bad QMP handshake")
        self.command("qmp_capabilities")

    def close(self):
        self.stream.close()
        self.socket.close()

    def command(self, name, **args):
        self.socket.sendall(json.dumps({"execute": name, "arguments": args}).encode() + b"\n")
        while True:
            result = json.loads(self.stream.readline())
            if "error" in result:
                raise RuntimeError(f"{name} failed: {result}")
            if "return" in result:
                return result["return"]

    def move(self, x, y):
        width = PRIMARY[0] + (SECONDARY[0] if self.dual else 0)
        self.command("input-send-event", events=[
            {"type": "abs", "data": {"axis": "x", "value": round(x * 32767 / width)}},
            {"type": "abs", "data": {"axis": "y", "value": round(y * 32767 / PRIMARY[1])}},
        ])

    def capture(self, label, head):
        dest = self.out / (label + ("-second" if head else "") + ".ppm")
        device, index = ("aux", 0) if self.multi_gpu and head else ("gpu", head)
        self.command("screendump", filename=str(dest), device=device, head=index)
        with Image.open(dest) as frame:
            frame.save(dest.with_suffix(".png"))
        dest.unlink()

    def step(self, label):
        positions = {"move": (180, 276), "to_second": (1300, 280), "to_lower": (900, 620),
                     "back": (230, 320), "hide": (600, 280)}
        if label in ("layout_right", "layout_left", "layout_down", "layout_ret", "layout_esc"):
            key = label.removeprefix("layout_")
            self.command("send-key", keys=[{"type": "qcode", "data": key}], **{"hold-time": 60})
            time.sleep(.2)
        elif label == "switch_vt":
            keys = [{"type": "qcode", "data": key} for key in ("ctrl", "alt", "f2")]
            self.command("send-key", keys=keys, **{"hold-time": 150})
        elif label == "motion":
            for i in range(75):
                self.move(100 + 3 * i, 300 - i)
                time.sleep(.025)
        elif label in positions:
            self.move(*positions[label])
        else:
            self.capture(label, 0)
            if self.dual and label != "off" and not label.endswith("unplugged"):
                self.capture(label, 1)


def set_connector(env, plugged):
    """Send a virtio GPU connector change on this guest's private bus."""
    width, height = ("1280", "720") if plugged else ("0", "0")
    subprocess.run(["gdbus", "call", "--session", "--dest", "org.qemu",
                    "--object-path", "/org/qemu/Display1/Console_1",
                    "--method", "org.qemu.Display1.Console.SetUIInfo",
                    "300", "200", "1024", "0", width, height],
                   check=True, timeout=5, env=env, stdout=subprocess.DEVNULL)


def collect(proc, work, dual, out, env, multi_gpu=False):
    """The guest sends JSON, captures, client events and synchronous input barriers."""
    data, key, success = [], None, False
    console = None
    with (out / "serial.log").open("wb") as log, contextlib.ExitStack() as stack:
        for raw in proc.stdout:
            log.write(raw)
            line = raw.decode(errors="replace").strip()
            if key is not None:
                if line == "JWM_END":
                    if key in ("png", "dma_png"):
                        dest = "compositor.png" if key == "png" else "dma_compositor.png"
                        (out / dest).write_bytes(base64.b64decode("".join(data), validate=True))
                    elif key in ("composed_events", "dma_events", "recovery_events"):
                        events = [line.split()[2:] for line in data]
                        save(out / (key + ".json"), events)
                    elif key.startswith("prime_"):
                        # Preserve the guest kernel's own DRM and DMA-BUF records.
                        save(out / (key + ".json"), data)
                    else:
                        save(out / (key + ".json"), json.loads("\n".join(data)))
                    data, key = [], None
                else:
                    data.append(line)
            elif match := re.fullmatch(r"JWM_BEGIN ([a-z0-9_]+)", line):
                key = match[1]
            elif match := re.fullmatch(r"JWM_STEP ([a-z0-9_]+)", line):
                if console is None:
                    console = Console(work / "qmp.sock", dual, out, multi_gpu)
                    stack.callback(console.close)
                if match[1] in ("plug", "unplug"):
                    require(dual and not multi_gpu, "connector step requires two heads on one GPU")
                    set_connector(env, match[1] == "plug")
                else:
                    console.step(match[1])
                proc.stdin.write(b"go\n")
                proc.stdin.flush()
            elif line == "JWM_EXIT 0":
                success = True
    require(proc.wait(timeout=10) == 0 and success and key is None, f"guest failed, see {out}/serial.log")


def boot(qemu, firmware, kernel, env, work, out, dual, accel, recovery, multi_gpu=False, cirrus_rom=None):
    out.mkdir(mode=0o700)
    timeout, cpu, cores = ("720s", "max", "2") if accel == "tcg" else ("300s", "host", "4")
    flags = (" jwm_dual" if dual else "") + (" jwm_recovery" if recovery else "")
    if multi_gpu:
        flags += " jwm_multi_gpu"
    devices = ["-device", "virtio-gpu-pci,id=gpu,xres=1024,yres=768,max_outputs=2"]
    if multi_gpu:
        devices = ["-device", "virtio-gpu-pci,id=gpu,xres=1024,yres=768,max_outputs=1",
                   "-device", "virtio-gpu-pci,id=aux,xres=1280,yres=720,max_outputs=1"]
        if cirrus_rom:
            flags += " jwm_prime"
            devices[-1] = "cirrus-vga,id=aux,romfile=" + str(cirrus_rom).replace(",", ",,")
    if accel == "tcg":
        flags += " jwm_tcg"
    cmd = ["timeout", "-k", "5s", timeout, qemu, *firmware,
           "-machine", "q35,accel=" + accel, "-cpu", cpu, "-smp", cores, "-m", "2560",
           "-nodefaults", "-no-user-config", "-nic", "none",
           "-display", "dbus,gl=off" if dual and not multi_gpu else "none", *devices,
           "-device", "virtio-tablet-pci", "-device", "virtio-keyboard-pci", "-monitor", "none",
           "-serial", "stdio", "-qmp", "unix:qmp.sock,server=on,wait=off", "-no-reboot",
           "-kernel", kernel, "-initrd", "initrd.zst",
           "-append", "console=ttyS0 rdinit=/init quiet panic=1" + flags]
    with child(cmd, cwd=work, env=env, stdin=subprocess.PIPE, stderr=subprocess.STDOUT) as proc:
        if dual and not multi_gpu:
            subprocess.run(["gdbus", "wait", "--session", "--timeout", "20", "org.qemu"],
                           check=True, env=env)
            set_connector(env, True)
        collect(proc, work, dual, out, env, multi_gpu)


def delivered_rows(status, label, names, disabled_rates=None):
    # A disabled connector leaves the WM but retains its KMS lifetime and
    # cumulative counters. Check its clock against the last visible mode.
    disabled_rates = disabled_rates or {}
    heads = status["outputs"]
    rows = sorted(status["presentation_timing"]["outputs"], key=lambda row: row["output_name"])
    require(sorted(head["name"] for head in heads) == [name for name in names if name not in disabled_rates]
            and [row["output_name"] for row in rows] == names,
            f"{label} policy and presentation heads disagree")
    rates = {head["name"]: head["refresh_mhz"] for head in heads} | disabled_rates
    for row in rows:
        require(abs(row["refresh_interval_ms"] - 1e6 / rates[row["output_name"]]) < .001,
                f"{label} mismatched mode timing")
        flips = row["flips"]
        require(row["output_generation"] > 0 and flips["completed"] > 0 and not row["frame_pending"]
                and flips["queued"] == flips["completed"]
                and not any(flips[k] for k in ("cancelled", "stale_events", "queue_failures", "unmeasured")),
                f"{label} incomplete frame delivery on {row['output_name']}")
    return rows


def validate_hotplug(snapshots):
    """Compare actual presentation lifetimes, independent of policy geometry."""
    generations = {}
    completions = []
    session = snapshots["small"]["presentation_timing"]["session_started_ns"]
    for label in ("small", "unplugged", "plugged", "reset"):
        status = snapshots[label]
        timing = status["presentation_timing"]
        require(timing["session_started_ns"] == session, f"{label} restarted KMS")
        names = ["Virtual-1"] if label == "unplugged" else ["Virtual-1", "Virtual-2"]
        rows = delivered_rows(status, label, names)
        generations[label] = [row["output_generation"] for row in rows]
        completions.append(rows[0]["flips"]["completed"])
    require(len({ids[0] for ids in generations.values()}) == 1, "primary was replaced")
    require(generations["small"][1] != generations["plugged"][1], "reused a retired output")
    require(generations["plugged"][1] == generations["reset"][1], "reset reopened the secondary")
    require(all(b > a for a, b in zip(completions, completions[1:])), "primary stopped presenting")
    return {"generations": generations, "primary_completed": completions}


def validate_vt(snapshots, dual, secondary="Virtual-2"):
    names = ["Virtual-1", secondary] if dual else ["Virtual-1"]
    rows = {k: delivered_rows(snapshots[k], k, names) for k in ("pre_vt", "post_vt", "final_vt")}
    sessions = [snapshots[k]["presentation_timing"]["session_started_ns"] for k in rows]
    require(0 < sessions[0] < sessions[1] == sessions[2], "VT session clock did not restart exactly once")
    for before, after, final in zip(*rows.values()):
        require(before["output_generation"] != after["output_generation"] == final["output_generation"],
                "VT retained an obsolete generation or restarted again")
    completions = [rows[k][0]["flips"]["completed"] for k in ("post_vt", "final_vt")]
    require(completions[1] > completions[0], "no new frame after VT return")
    return {"session_started_ns": sessions, "primary_completed_after_resume": completions}


def validate_vt_inputs(read):
    def runtime(name):
        response = read(name)
        require(response["success"], f"{name}: input query failed")
        return response["data"]["runtime"]

    before = runtime("before_vt_inputs")
    paused = runtime("paused_gesture")
    after = runtime("after_vt_inputs")
    require(paused["provider"] == "libinput" and paused["state"] == "suspended"
            and paused["session_active"] is False and paused["operational"] is False,
            "inactive VT did not report suspended input")
    require(before["active"] and after["active"], "input session did not resume")
    devices = sorted(d["identifier"] for d in before["devices"])
    require(devices and devices == sorted(d["identifier"] for d in after["devices"]),
            "input devices missing before first physical event")
    return len(devices)


def dma_feedback(events, count, direct, warmup):
    """Correlate every committed buffer with exactly one terminal callback."""
    require(0 < warmup < count, "empty DMA-BUF warmup or measurement")
    commits, feedback = {}, {}
    paused = False
    for event in events:
        if event and event[0] == "paused":
            require(not paused and len(commits) == warmup and event == ["paused", str(warmup)],
                    "misplaced or repeated DMA-BUF warmup barrier")
            paused = True
            continue
        if not event or not event[0].startswith("dma_"):
            continue
        kind, seq, *fields = event
        seq = int(seq)
        if kind == "dma_commit":
            width, height, slot = map(int, fields)
            require(seq == len(commits) + 1
                    and (slot == 3 if seq == count else slot in range(3)), "invalid DMA-BUF sequence")
            # The first xdg configure may not yet prescribe the fullscreen size.
            require(seq == 1 or (width, height) == PRIMARY, "wrong DMA-BUF geometry")
            commits[seq] = slot
        else:
            require(seq in commits and seq not in feedback, "unmatched presentation feedback")
            require((kind == "dma_discarded" and not fields)
                    or (kind == "dma_presented" and fields in (["0"], ["8"])),
                    "unexpected presentation flags")
            feedback[seq] = int(fields[0]) if fields else None
    require(paused, "missing DMA-BUF warmup barrier")
    require(len(commits) == count and feedback.keys() == commits.keys(), "missing DMA-BUF feedback")
    require(set(commits.values()) == {0, 1, 2, 3}, "missing DMA-BUF rotation")
    # Allow initial resize/discard and pointer focus transitions. Every frame
    # following the barrier must be presented on the expected route.
    expected = 8 if direct else 0
    for i in range(warmup + 1, count + 1):
        require(feedback[i] == expected,
                f"wrong settled presentation route at commit {i}: expected {expected}, got {feedback[i]}")
    zero_copy = sum(value == 8 for value in feedback.values())
    require(direct or not zero_copy, "false zero-copy feedback while compositing")
    return dict(committed=count, zero_copy=zero_copy, last_slot=commits[count],
                composed=sum(value == 0 for value in feedback.values()),
                discarded=sum(value is None for value in feedback.values()))


def steady_repaints(start, end, count):
    """A fixed number of confirmed replacements, isolated from launch animation."""
    deltas = []
    for before, after in zip(start, end, strict=True):
        require(before["output_generation"] == after["output_generation"],
                "steady interval crossed a KMS generation")
        delta = {key: after["flips"][key] - before["flips"][key]
                 for key in ("queued", "completed", "direct_completed")}
        delta["direct_repaints"] = after["direct_repaints"] - before["direct_repaints"]
        deltas.append(delta)
    require(len(deltas) == 2 and all(value == count for value in deltas[0].values()),
            f"missing steady direct repaints {deltas}")
    require(not any(deltas[1].values()), f"idle head changed during direct repaints {deltas}")
    return deltas


def dma_stream(read, phase, count):
    events = read(phase + "_events")
    warmup = 24
    result = dma_feedback(events, warmup + count, phase != "composed", warmup)
    initial_slot = next(int(row[-1]) for row in events if row[:2] == ["dma_commit", str(warmup)])
    return result, initial_slot


def validate_dma(read):
    """Confirm real plane assignment, client-visible flags and teardown."""
    composed_count = 24
    fallback, _ = dma_stream(read, "composed", composed_count)
    direct, initial_slot = dma_stream(read, "dma", 120)
    names = ["Virtual-1", "Virtual-2"]
    snapshots = {}
    rows_by_phase = {}
    generations = set()
    for label, active in (("released", False), ("composed_ready", False), ("composed", False),
                          ("dma_ready", True), ("dma", True),
                          ("dma_unfocused", False), ("dma_restored", True), ("dma_released", False)):
        status = read(label)["wayland_status"]
        rows = delivered_rows(status, label, names)
        rows_by_phase[label] = rows
        timing = status["presentation_timing"]
        generations.add((timing["session_started_ns"], *(row["output_generation"] for row in rows)))
        require(status["capture"]["dmabuf_advertised"] and status["capture"]["dmabuf_format_count"] > 0,
                "DMA-BUF import unavailable")
        route = status["direct_scanout"]
        heads = sorted(route["kms_outputs"], key=lambda row: row["output_name"])
        require([row["output_name"] for row in heads] == names and route["active"] is active
                and heads[0]["active"] is active and heads[1]["active"] is False,
                f"{label} incorrect direct scanout")
        if active:
            require(heads[0]["eligible"] and heads[0]["scanout_count"] > 0
                    and route["compositor_reason"] == "eligible" and not heads[0].get("fallback_reason")
                    and heads[1]["reason"] == "no mapped fullscreen window covers output"
                    and (label == "dma_ready" or heads[0]["bypass_time_ms"] > 0)
                    and heads[0]["current_window"] == route["current_window"] is not None,
                    f"{label} missing scanout evidence")
        hints = status["tearing"]
        require(all(not row["tearing"] for row in hints["outputs"]), f"{label} unexpected async flip")
        if label == "dma":
            asked = [row for row in hints["outputs"] if row["client_asked_to_tear"]]
            require(len(asked) == 1 and asked[0]["output"] == names[0]
                    and asked[0]["blocker"] == "driver_cannot_flip_async", "incorrect driver fallback")
        if label == "dma_released":
            require(hints["active_surface_count"] == 0, "client hint retained after exit")
        require(rows[1]["flips"]["direct_completed"] == 0, "unrelated head recorded direct scanout")
        snapshots[label] = rows[0]["flips"]["direct_completed"]
    require(len(generations) == 1, "DMA-BUF measurement crossed a KMS generation")
    composed_flips = (rows_by_phase["composed"][0]["flips"]["completed"]
                      - rows_by_phase["composed_ready"][0]["flips"]["completed"])
    require(composed_flips >= composed_count, "missing primary completions for composited DMA-BUFs")
    actual = snapshots["dma"] - snapshots["composed"]
    require(snapshots["composed"] == snapshots["composed_ready"] == snapshots["released"] == 0
            and actual >= direct["zero_copy"] and snapshots["dma_restored"] > actual,
            "direct completions disagree with client feedback")
    sample = read("dma_timing")
    measured = sorted(sample["outputs"], key=lambda row: row["output_name"])
    require(sample["async_flip_enabled"] and not sample["async_observed"] and sample["direct_observed"]
            and [row["output_name"] for row in measured] == names
            and 0 < measured[0]["direct_queued_and_completed_min"] <= measured[0]["direct_completed"] <= actual
            and measured[0]["direct_repaints"] > 0 and measured[1]["queued"] == 0
            and measured[1]["direct_completed"] == 0, "invalid DMA-BUF timing")
    for row in measured:
        require(not any(row[k] for k in ("async_accepted", "async_completed", "async_timeouts",
                                          "cancelled", "stale_events", "queue_failures", "unmeasured")),
                "DMA-BUF flip failure")
    steady = steady_repaints(rows_by_phase["dma_ready"], rows_by_phase["dma"], 120)
    return dict(fallback=fallback, composed_flips=composed_flips, direct=direct,
                direct_completed=snapshots, timing=measured, warmup_slot=initial_slot, steady=steady)


def validate_dma_recovery(read):
    """Keep the original buffer through a VT handoff and a connector cycle."""
    direct, initial_slot = dma_stream(read, "recovery", 60)
    names = ["Virtual-1", "Virtual-2"]
    sessions, generations, rows = {}, {}, {}
    for label in ("ready", "vt", "unplugged", "plugged", "reset", "restored", "final", "released"):
        key = "recovery" if label == "final" else "recovery_" + label
        state = read(key)["wayland_status"]
        rows[label] = delivered_rows(state, key, names[:1] if label == "unplugged" else names)
        sessions[label] = state["presentation_timing"]["session_started_ns"]
        generations[label] = [row["output_generation"] for row in rows[label]]
        active = label != "released"
        require(state["direct_scanout"]["active"] is active
                and (rows[label][0]["flips"]["direct_completed"] > 0)
                and all(row["flips"]["direct_completed"] == 0 for row in rows[label][1:]),
                f"{key} lost the live client or assigned it to a different head")
    require(sessions["ready"] < sessions["vt"]
            and all(s == sessions["vt"] for k, s in sessions.items() if k != "ready"),
            "wrong session clock across retained-buffer handoff")
    require(all(a != b for a, b in zip(generations["ready"], generations["vt"]))
            and all(ids[0] == generations["vt"][0] for k, ids in generations.items() if k != "ready"),
            "wrong primary generation across retained-buffer handoff")
    require(generations["vt"][1] != generations["plugged"][1]
            and all(generations[k] == generations["plugged"] for k in ("reset", "restored", "final", "released")),
            "wrong secondary generation across retained-buffer handoff")
    steady = steady_repaints(rows["restored"], rows["final"], 60)
    return dict(direct=direct, warmup_slot=initial_slot, sessions=sessions,
                generations=generations, steady=steady)


def validate_pointer_timing(before, after):
    """Check a real guest input sample, without assuming one render per motion."""
    for sample in (before, after):
        require(sample.get("input_latency_measurement") == "wayland_pointer_to_render_end",
                "missing Wayland pointer timing boundary")
    count = after["input_latency_samples"]
    require(0 <= before["input_latency_samples"] < count <= 300,
            "pointer input did not produce a fresh compositor sample")
    times = [after[f"input_latency_{name}_ms"] for name in ("p50", "p95", "p99")]
    require(all(math.isfinite(t) for t in times) and 0 <= times[0] <= times[1] <= times[2],
            f"invalid pointer percentiles {times}")
    return {"samples": count, "p95_ms": times[1]}


def validate_panel_layout(read, refresh):
    """Match both WM and KMS geometry after each keyboard operation."""
    vertical = [(0, SECONDARY[1]), (0, 0)]
    positions = {
        "swapped": [(SECONDARY[0], 0), (0, 0)],
        "restored": [(0, 0), (PRIMARY[0], 0)],
        "vertical": vertical,
        "cancelled": vertical,
    }
    for action, origins in positions.items():
        status = read("panel_" + action)["wayland_status"]
        heads = sorted(status["outputs"], key=lambda head: head["name"])
        monitors = sorted(read("monitors_" + action)["data"], key=lambda mon: mon["name"])
        require(len(heads) == len(monitors) == 2, f"{action} lost an output")
        for i, ((x, y), (w, h)) in enumerate(zip(origins, [PRIMARY, SECONDARY])):
            head, monitor = heads[i], monitors[i]
            require(head["name"] == monitor["name"] == f"Virtual-{i + 1}"
                    and head["refresh_mhz"] == refresh[i] and head["scale"] == 1.0,
                    f"{action} changed connector, scale or mode")
            require(head["geometry"] == dict(x=x, y=y, width=w, height=h)
                    and [monitor[k] for k in ("x", "y", "w", "h")] == [x, y, w, h],
                    f"{action} inconsistent geometry on {head['name']}")
    return positions


def validate_fixed_rate_sdr(status, label, names, disabled=()):
    """Compare the public capabilities, aggregate decisions and actual deliveries."""
    vrr = status["render_decisions"]["vrr"]
    require(vrr["active"] is False and status["metrics"]["vrr_active"] is False
            and sorted(row["output"] for row in vrr["outputs"]) == names
            and all(row["enabled"] is False for row in vrr["outputs"]),
            f"{label} inconsistent fixed-rate VRR state")
    delivery = status["color_delivery"]["outputs"]
    require(status["hdr"]["capable_output_count"] == 0
            and sorted(row["output_name"] for row in delivery) == names,
            f"{label} missing SDR heads or unexpected HDR capability")
    for row in delivery:
        last = row["last_success"]
        if row["output_name"] in disabled:
            require(row["participating"] is False and last is None,
                    f"{label} inactive output still reports color delivery")
            continue
        require(row["participating"] is True and last is not None
                and last["hdr_metadata_active"] is False
                and last["colorspace_signal"] == "default_sdr"
                and last["target_transfer_function"] == "srgb",
                f"{label} unconfirmed SDR delivery on {row['output_name']}")


def validate_power_cycle(snapshots, generations, secondary="Virtual-2"):
    """Power changes renew presentation identities but keep the DRM device."""
    labels = ["final_vt", "blanked", "awakened"]
    if "dark_motion" in snapshots:
        labels.insert(2, "dark_motion")
    completed, transactions = [], []
    session = snapshots["final_vt"]["presentation_timing"]["session_started_ns"]
    for label in labels:
        status = snapshots[label]
        timing = status["presentation_timing"]
        require(timing["session_started_ns"] == session, f"{label} restarted the DRM session")
        rows = sorted(timing["outputs"], key=lambda row: row["output_name"])
        completed.append([row["flips"]["completed"] for row in rows])
        management = status["output_management"]
        tx = management["last_transaction"]
        disabled = label in ("blanked", "dark_motion")
        if disabled:
            require(all(rows[1].get(key) is None for key in
                        ("scanout_buffer_path", "scanout_fourcc", "scanout_modifier")),
                    f"{label} dark secondary still reports a scanout framebuffer")
        require(tx and tx["success"] and not tx["failed_outputs"] and not tx["rollback_attempted"]
                and management["soft_disabled_outputs"] == ([secondary] if disabled else [])
                and sorted((head["name"], head["enabled"]) for head in tx["outputs_after"])
                == [("Virtual-1", True), (secondary, not disabled)],
                f"{label} inconsistent power transaction")
        transactions.append(tx["id"])
    require(transactions[0] < transactions[1] < transactions[-1], "reused power transaction")
    if "dark_motion" in snapshots:
        require(transactions[1] == transactions[2] and generations["blanked"] == generations["dark_motion"]
                and completed[2][0] > completed[1][0], "primary did not advance independently")
    require(len({generations[label][0] for label in labels}) == 1, "power change replaced primary")
    require(len({generations[label][1] for label in labels}) == 3, "stale secondary power generation")
    require(all(a[0] <= b[0] for a, b in zip(completed, completed[1:])), "primary counters reset")
    require(all(row[1] == completed[0][1] for row in completed[:-1])
            and completed[0][1] < completed[-1][1],
            "secondary presented while dark or failed to resume")
    return dict(transactions=transactions, completed=completed)


def validate_scanout_devices(status, label, rows, disabled=()):
    """Compare compositor routing with the two devices assigned by the guest."""
    primary, auxiliary = "/dev/dri/card0", "/dev/dri/card1"
    refusals = status["color_management"]["session_policy"]["hdr_enable_refusals"]
    require(sorted(r["output"] for r in refusals) == [r["output_name"] for r in rows],
            f"{label} stale HDR outputs")
    for i, row in enumerate(rows):
        name = row["output_name"]
        path = row.get("scanout_buffer_path")
        routes = ("prime", "cpu_copy") if i else ("local",)
        require(row["render_device"] == primary and row["scanout_device"] == (auxiliary if i else primary)
                and (path in routes or (name in disabled and path is None)),
                f"{label} invalid scanout route on {name}")
        reason = next(r["refusal"] for r in refusals if r["output"] == name)
        require((reason == "scanout_chain_cross_device") == bool(i),
                f"{label} incorrect cross-device HDR refusal on {name}")


def validate_card_cycle(snapshots, generations):
    labels = ("awakened", "detached", "detached_motion", "reattached")
    timing = [snapshots[label]["presentation_timing"] for label in labels]
    require(len({sample["session_started_ns"] for sample in timing}) == 1
            and len({generations[label][0] for label in labels}) == 1, "card removal replaced primary")
    previous = {value for phase, ids in generations.items()
                if phase not in ("reattached", "lower", "upper") for value in ids}
    require(generations["reattached"][1] not in previous, "reused secondary generation after removal")
    completed = [next(row["flips"]["completed"] for row in sample["outputs"]
                      if row["output_name"] == "Virtual-1") for sample in timing]
    require(completed[0] <= completed[1] < completed[2] <= completed[3],
            "primary stopped presenting during secondary removal")
    return dict(zip(labels, completed))


def validate_prime(lines, label, size, scanout):
    """Check the active Cirrus plane and a matching virtio DMA-BUF attachment."""
    width, height = size
    require("Dma-buf Objects:" in lines, f"{label} missing DMA-BUF records")
    split = lines.index("Dma-buf Objects:")
    state, buffers = lines[:split], lines[split:]
    # Cirrus exposes one plane, CRTC and connector. A cached import in the
    # framebuffer list cannot prove which buffer is being scanned out.
    framebuffers = [s[3:] for s in state if s.startswith("fb=")]
    require(len(framebuffers) == 1 and re.fullmatch("[1-9][0-9]*", framebuffers[0])
            and "allocated by = jwm" in state and "active=1" in state
            and [s for s in state if s.startswith("imported=")] == ["imported=yes"]
            and f"size[0]={width}x{height}" in state
            and f"pitch[0]={width * 4}" in state and state.count("crtc=crtc-0") == 2
            and any(re.fullmatch(r"connector\[\d+\]: VGA-1", row) for row in state),
            f"{label} expected a live imported Cirrus framebuffer")
    # Implicit modifiers are omitted from IPC. The Cirrus framebuffer is
    # linear in both cases and DRM reports a zero modifier.
    require(scanout.get("scanout_fourcc") == "XR24" and scanout.get("scanout_modifier", 0) == 0
            and any(s.startswith("format=XR24 ") for s in state) and "modifier=0x0" in state,
            f"{label} scanout format does not match linear XR24")
    for i, line in enumerate(buffers):
        fields = line.split()
        if (len(fields) >= 6 and fields[4] == "virtio_gpu" and fields[0].isdigit()
                and int(fields[0]) == width * height * 4
                and buffers[i + 1:i + 3] == ["Attached Devices:", "0000:00:02.0"]):
            return int(framebuffers[0])
    raise RuntimeError(f"{label} no matching virtio DMA-BUF attached to Cirrus")


def validate_prime_motion(snapshots, generations):
    """Both cards must repaint on each crossing to remove and draw the cursor."""
    labels = ("reattached", "lower", "upper")
    timing = [snapshots[label]["presentation_timing"] for label in labels]
    require(len({sample["session_started_ns"] for sample in timing}) == 1
            and all(generations[k] == generations["reattached"] for k in labels),
            "cursor crossing restarted an output")
    counts = [[row["flips"]["completed"] for row in sorted(s["outputs"], key=lambda r: r["output_name"])]
              for s in timing]
    require(all(a < b < c for a, b, c in zip(*counts)), "missing frame on PRIME cursor crossing")
    return dict(zip(labels, counts))


def validate_recovery(read, multi_gpu=False, *, prime=False):
    """Check both the desktop geometry and the lifetime of each scanout."""
    multi_gpu = multi_gpu or prime
    preferred = ["initial", "arranged"]
    mixed = ["pre_vt", "post_vt", "final_vt", "blanked", "awakened"]
    secondary = "Virtual-2"
    if multi_gpu:
        connectors = read("connectors")
        auxiliary = r"card1-VGA-1" if prime else r"card1-Virtual-[1-9][0-9]*"
        require(len(connectors) == 2 and connectors[0] == "card0-Virtual-1"
                and re.fullmatch(auxiliary, connectors[1]),
                f"expected one connector per card, got {connectors}")
        secondary = connectors[1]
        mixed.insert(-1, "dark_motion")
        mixed.extend(("detached", "detached_motion", "reattached"))
        if prime:
            mixed.extend(("lower", "upper"))
    else:
        preferred.extend(("unplugged", "replugged"))

    def vrr_refusal(key, name):
        rejected = read(key)
        require(rejected["success"] is False and rejected["error"].startswith(f"set_vrr: {name}:")
                and "VRR is unsupported on this output" in rejected["error"], f"missing VRR refusal on {name}")
        return rejected["error"]

    rejection = vrr_refusal("rejected_vrr", "Virtual-1")
    snapshots = {key: read(key)["wayland_status"] for key in preferred + mixed}
    generations, completions = {}, []
    identities = {h["name"]: (h["id"], h["identity"]["stable_key"]) for h in snapshots["initial"]["outputs"]}
    require(len({ident for ident, _ in identities.values()}) == 2
            and len({key for _, key in identities.values()}) == 2, "duplicated desktop output identity")
    session = snapshots["initial"]["presentation_timing"]["session_started_ns"]
    initial, refresh = ({head["name"]: head["refresh_mhz"] for head in snapshots[label]["outputs"]}
                        for label in ("initial", "pre_vt"))
    require(set(initial) == set(refresh) == {"Virtual-1", secondary}
            and initial["Virtual-1"] == refresh["Virtual-1"]
            and 74000 <= initial["Virtual-1"] <= 76000
            and (initial[secondary] == 60004 if prime else 74000 <= initial[secondary] <= 76000)
            and 59000 <= refresh[secondary] <= 61000, f"expected 75/60 Hz, got {initial} then {refresh}")
    if prime:
        require(refresh[secondary] == 59870, "wrong 1280x768 Cirrus mode")
    before_mode = preferred[-1]
    secondary_flips = {}
    scanout_paths = {}
    imported = {}
    preferred_size = PRIMARY if prime else (1280, 720)
    transaction = snapshots["arranged"]["output_management"]["last_transaction"]
    require(transaction and transaction["success"] and not transaction["failed_outputs"]
            and not transaction["rollback_attempted"], "layout transaction failed")
    for label, status in snapshots.items():
        absent = label in ("unplugged", "detached", "detached_motion")
        names = ["Virtual-1"] if absent else ["Virtual-1", secondary]
        dark = {secondary: refresh[secondary]} if label in ("blanked", "dark_motion") else {}
        rows = delivered_rows(status, label, names, dark)
        if multi_gpu:
            validate_scanout_devices(status, label, rows, dark)
            scanout_paths[label] = {row["output_name"]: row.get("scanout_buffer_path") for row in rows}
        generations[label] = [row["output_generation"] for row in rows]
        require(len(set(generations[label])) == len(names), f"{label} duplicated output generation")
        validate_fixed_rate_sdr(status, label, names, dark)
        require(status["presentation_timing"]["mixed_refresh_enabled"] is True,
                f"{label} mixed refresh disabled")
        if label in (before_mode, "pre_vt"):
            secondary_flips[label] = rows[1]["flips"]
        if label in preferred or label == "pre_vt":
            require(status["presentation_timing"]["session_started_ns"] == session,
                    f"{label} restarted the DRM session")
            completions.append(rows[0]["flips"]["completed"])
        heads = sorted(status["outputs"], key=lambda head: head["name"])
        response = read("monitors_" + label)
        require(response["success"] is True, f"{label} monitor query failed")
        monitors = sorted(response["data"], key=lambda mon: mon["name"])
        require([mon["name"] for mon in monitors] == [head["name"] for head in heads],
                f"{label} stale WM outputs")
        rates = initial if label in preferred else refresh
        size = preferred_size if label in preferred else SECONDARY
        if prime and not absent and not dark:
            require(scanout_paths[label][secondary] == "prime", f"{label} secondary fell back from PRIME")
            imported[label] = validate_prime(read("prime_" + label), label, size, rows[1])
        for i, (head, mon) in enumerate(zip(heads, monitors)):
            mhz = head["refresh_mhz"]
            require(head["identity"]["connector"] == head["name"]
                    and (head["id"], head["identity"]["stable_key"]) == identities[head["name"]]
                    == (mon["output_id"], mon["connector"]), f"{label} stale identity on {head['name']}")
            require(mhz == rates[head["name"]] == mon["refresh_mhz"]
                    and head["refresh_rate_hz"] == mhz / 1000,
                    f"{label} changed refresh or units on {head['name']}")
            x, y, scale = (0, 0, 1.0)
            if i == 1:
                x, y, scale = (1024, 0, 1.0) if label == "initial" else (0, 768, 1.25)
            w, h = size if i else PRIMARY
            require(head["geometry"] == dict(x=x, y=y, width=w, height=h)
                    and head["scale"] == scale == mon["scale"]
                    and [mon[k] for k in ("x", "y", "w", "h")] == [x, y, w, h],
                    f"{label} lost layout on {head['name']}")
            require(head["hdr_capable"] is False and head["hdr_metadata"] is None
                    and head["color_management"]["selected_transfer_function"] == "srgb"
                    and head["vrr"]["supported"] is False and head["vrr"]["current_enabled"] is False,
                    f"{label} incorrectly advertised HDR or VRR on {head['name']}")
            require(head["vrr"]["control"] == dict(mode="auto", state="unsupported", target_enabled=None),
                    f"{label} retained a VRR override on {head['name']}")
    require(generations["initial"] == generations["arranged"]
            and len({generations[k][0] for k in preferred}) == 1,
            "hotplug replaced a live head")
    if not multi_gpu:
        require(generations["arranged"][1] != generations["pre_vt"][1], "retired secondary reused")
    require(generations[before_mode] == generations["pre_vt"]
            and all(secondary_flips["pre_vt"][key] > secondary_flips[before_mode][key]
                    for key in ("modesets", "completed")), "secondary did not present the new mode")
    old_generations = set(generations["initial"] + generations["pre_vt"])
    require(old_generations.isdisjoint(generations["post_vt"]), "VT recycled a prior generation")
    require(all(b > a for a, b in zip(completions, completions[1:])), "primary stopped presenting")
    pointer = validate_pointer_timing(snapshots["post_vt"]["metrics"], snapshots["final_vt"]["metrics"])
    result = {"generations": generations, "primary_completed": completions,
              "initial_refresh_mhz": initial, "refresh_mhz": refresh,
              "vt": validate_vt(snapshots, True, secondary), "input_devices": validate_vt_inputs(read),
              "pointer_timing": pointer, "power": validate_power_cycle(snapshots, generations, secondary),
              "vrr_refusal": rejection, "passed": True}
    if multi_gpu:
        result["scanout_paths"] = scanout_paths
        result["primary_completed_during_card_cycle"] = validate_card_cycle(snapshots, generations)
    if prime:
        result["aux_vrr_refusal"] = vrr_refusal("rejected_aux_vrr", secondary)
        result["imported_framebuffers"] = imported
        result["cursor_crossings"] = validate_prime_motion(snapshots, generations)
    return result


def validate_recovery_pixels(out, multi_gpu=False, *, prime=False):
    """Inspect the virtual display, independent of JWM's scanout reports."""
    labels = ["arranged", "pre_vt", "post_vt", "awakened"]
    if multi_gpu or prime:
        labels.insert(0, "initial")
        labels.append("reattached")
    if prime:
        labels.extend(("lower", "upper"))
    preferred_size = PRIMARY if prime else (1280, 720)
    for label in labels:
        secondary = preferred_size if label in ("initial", "arranged") else SECONDARY
        for suffix, size in (("", PRIMARY), ("-second", secondary)):
            name = label + suffix
            with Image.open(out / (name + ".png")) as png:
                require(png.size == size, f"{name} size {png.size} != {size}")
                pixels = png.convert("RGB")
            expected = Image.new("RGB", size, BACKGROUND)
            if label in ("lower", "upper"):
                # QMP normalizes against 2304x768. The vertical desktop
                # spans 1280x1536 with the lower head starting at y=768.
                box = ImageChops.difference(pixels, expected).getbbox()
                if bool(suffix) == (label == "lower"):
                    x, y = (500, 472) if suffix else (128, 640)
                    require(box and abs(box[0] - x) <= 1 and abs(box[1] - y) <= 1
                            and 4 <= box[2] - box[0] <= 48 and 4 <= box[3] - box[1] <= 48,
                            f"{name} missing cursor at {x},{y}")
                else:
                    require(box is None, f"{name} stale cursor after crossing")
            elif suffix:
                require(ImageChops.difference(pixels, expected).getbbox() is None,
                        f"{name} secondary did not show the desktop")
            else:
                colors = dict((color, count) for count, color in pixels.getcolors(size[0] * size[1]))
                require(colors.get(BACKGROUND, 0) >= size[0] * size[1] * .99,
                        f"{name} missing primary desktop")


def validate(out, dual):
    """Check pixels independently of what the compositor says it drew."""
    def read(label):
        return json.loads((out / (label + ".json")).read_text())

    def image(label, size):
        with Image.open(out / (label + ".png")) as png:
            require(png.size == size, f"{label} size {png.size} != {size}")
            return png.convert("RGB")

    def solid(label, color, size=PRIMARY, cursor=None):
        expected = Image.new("RGB", size, color)
        if cursor:
            x, y = cursor
            expected.paste((255, 0, 255), (x - 7, y - 5, x + 17, y + 13))
        diff = ImageChops.difference(image(label, size), expected).getbbox()
        require(diff is None, f"unexpected pixels in {label} at {diff}")

    def layout(label, primary=PRIMARY, secondary=SECONDARY):
        status = read(label)["wayland_status"]
        sizes = [primary] + ([secondary] if dual and secondary else [])
        heads = sorted(status["outputs"], key=lambda head: head["name"])
        require(len(heads) == len(sizes), f"{label} head count")
        for idx, (head, (w, h)) in enumerate(zip(heads, sizes)):
            geometry = dict(x=primary[0] if idx else 0, y=0, width=w, height=h)
            require(head["name"] == f"Virtual-{idx + 1}" and head["geometry"] == geometry,
                    f"{label} head {idx} geometry {head['geometry']}")
            mhz = head["refresh_mhz"]
            require(50000 <= mhz <= 80000 and head["refresh_rate_hz"] == mhz / 1000,
                    f"{label} invalid refresh units")
        if dual:
            tx = status["output_management"]["last_transaction"]
            require(tx["success"] and not tx["failed_outputs"] and not tx["rollback_attempted"],
                    f"{label} failed layout transaction")
        return [head["refresh_mhz"] for head in heads]

    refresh = layout("before")
    require(layout("after") == refresh, "refresh not restored")
    require(not dual or refresh[0] > refresh[1] * 1.05, "fixture lacks mixed refresh")
    for label, active in (("before", False), ("mapped", True), ("released", False)):
        hints = read(label)["wayland_status"]["tearing"]
        require(hints["active_surface_count"] == int(active), f"{label} hint lifetime")
        requested = [h["output"] for h in hints["outputs"] if h["client_asked_to_tear"]]
        require(requested == (["Virtual-1"] if active else []), f"{label} hint routing")
        require(all(not h["tearing"] and h["blocker"] for h in hints["outputs"]),
                f"{label} missing synchronous fallback reason")
    require(read("away")["success"] and read("return")["success"], "tag change failed")
    pointer = validate_pointer_timing(read("pointer_before")["data"], read("pointer_after")["data"])
    solid("visible", BLUE, cursor=(180, 276))
    solid("empty", BACKGROUND)
    for name in ("hidden", "restored", "compositor"):
        solid(name, BLUE)
    hotplug = None
    if dual:
        # Unfocused clients may be dimmed on a monitor crossing. The previous
        # cursor must be erased, the other head must now own the WM pointer.
        left = image("second", PRIMARY)
        r, g, b = left.getpixel((0, 0))
        require(b > max(r, g) and left.getcolors(1) is not None, "old head retained cursor")
        delta = ImageChops.difference(image("second-second", SECONDARY),
                                      Image.new("RGB", SECONDARY, BACKGROUND)).getbbox()
        require(delta and 244 <= delta[0] < 309 and 248 <= delta[1] < 313, "missing second cursor")
        solid("primary", BLUE, cursor=(230, 320))
        solid("primary-second", BACKGROUND, SECONDARY)
        for label, first, second in (
            ("800x600", PRIMARY, (800, 600)), ("1360x768", PRIMARY, (1360, 768)),
            ("1280x768", PRIMARY, SECONDARY), ("small", (800, 600), SECONDARY),
            ("off", PRIMARY, None), ("on", PRIMARY, SECONDARY),
            ("unplugged", (800, 600), None), ("plugged", (800, 600), (1280, 720)),
            ("reset", PRIMARY, SECONDARY),
        ):
            layout(label, first, second)
            solid(label, BLUE, first)
            if second:
                solid(label + "-second", BACKGROUND, second)
        counters = []
        for label in ("mapped", "800x600", "1360x768", "1280x768"):
            rows = delivered_rows(read(label)["wayland_status"], label, ["Virtual-1", "Virtual-2"])
            counters.append([row["flips"]["modesets"] for row in rows])
        require(all(a[0] == b[0] and a[1] < b[1] for a, b in zip(counters, counters[1:])),
                f"mode changes attributed to wrong output: {counters}")
        hotplug = validate_hotplug({label: read(label)["wayland_status"]
                                   for label in ("small", "unplugged", "plugged", "reset")})

    for label in ("pre_vt", "post_vt", "final_vt"):
        require(layout(label) == refresh, f"{label} lost a mode on VT switch")
    vt = validate_vt({label: read(label)["wayland_status"]
                      for label in ("pre_vt", "post_vt", "final_vt")}, dual)
    vt["resumed_input_devices"] = validate_vt_inputs(read)
    require(read("away_vt")["success"] and read("return_vt")["success"], "VT tag change failed")
    for label in ("vt", "dark_vt", "blue_vt"):
        solid(label, BACKGROUND if label == "dark_vt" else BLUE)
        if dual:
            solid(label + "-second", BACKGROUND, SECONDARY)
    log = (out / "serial.log").read_text(errors="replace")
    for error in ("KMS re-init failed", "connector refresh failed", "Failed to drop drm master"):
        require(error not in log, f"DRM error at handoff: {error}")

    for label in ("empty", "idle", "motion"):
        run = read(label)
        require(run["async_flip_enabled"] == dual and run["mixed_refresh_enabled"] == dual,
                f"{label} wrong test policy")
        require(not run["async_observed"], f"{label} spurious async confirmation")
        require(not run["direct_observed"], f"{label} spurious direct confirmation")
        outputs = sorted(run["outputs"], key=lambda row: row["output_name"])
        require(len(outputs) == len(refresh), f"{label} head count")
        for idx, row in enumerate(outputs):
            require(row["output_name"] == f"Virtual-{idx + 1}", f"{label} output identity")
            require(abs(row["refresh_interval_ms"] - 1e6 / refresh[idx]) < .001,
                    f"{label} KMS and Wayland disagree on refresh")
            require(not any(row[k] for k in ("async_accepted", "async_completed", "async_timeouts",
                                             "cancelled", "stale_events", "queue_failures",
                                             "unmeasured", "pending_start", "pending_end")),
                    f"{label} incomplete KMS evidence {row}")
            require(row["completed"] == row["queued"], f"{label} missing flip")
            if label == "motion" and idx == 0:
                require(row["completed"] > 0 and row["cursor_reuses"] >= row["completed"],
                        f"{label} cursor path unused {row}")
            else:
                require(row["queued"] == row["cursor_reuses"] == 0, f"{label} idle work {row}")
    dma = recovery = None
    if dual:
        dma = validate_dma(read)
        solid("dma_first", (BLUE[0], BLUE[1] ^ (dma["warmup_slot"] * 32), BLUE[2]))
        solid("dma_first-second", BACKGROUND, SECONDARY)
        slot = dma["direct"]["last_slot"]
        color = (BLUE[0], BLUE[1] ^ (slot * 32), BLUE[2])
        for label in ("dma_visible", "dma_again", "dma_compositor"):
            solid(label, color)
            if label != "dma_compositor":
                solid(label + "-second", BACKGROUND, SECONDARY)
        recovery = validate_dma_recovery(read)
        for label in ("first", "vt", "unplugged", "plugged", "reset", "restored", "final"):
            slot = recovery["direct"]["last_slot"] if label == "final" else recovery["warmup_slot"]
            solid("recovery_" + label, (BLUE[0], BLUE[1] ^ (slot * 32), BLUE[2]))
            if label != "unplugged":
                size = (1280, 720) if label == "plugged" else SECONDARY
                solid("recovery_" + label + "-second", BACKGROUND, size)
    return {"refresh_mhz": refresh, "motion": read("motion")["outputs"],
            "pointer_timing": pointer, "panel_layout": validate_panel_layout(read, refresh) if dual else None,
            "hotplug": hotplug, "vt": vt, "dmabuf": dma, "retained_buffer": recovery, "passed": True}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--evidence-dir", required=True, type=Path)
    parser.add_argument("--kernel-release", default=platform.release())
    parser.add_argument("--bin-dir", default=ROOT / "target/release", type=Path)
    parser.add_argument("--client", default=ROOT / "crates/jwm_shell/target/debug/examples/native_shell_client",
                        type=Path)
    parser.add_argument("--tools-prefix", default=Path("/"), type=Path,
                        help="optional extracted QEMU, SeaBIOS, seatd and wlr-randr packages")
    parser.add_argument("--kernel-root", type=Path, default=Path("/"),
                        help="root of an extracted kernel and its matching modules")
    parser.add_argument("--topology", choices=("single", "dual", "both", "recovery", "multi-gpu", "prime"),
                        default="both")
    parser.add_argument("--accel", choices=("kvm", "tcg"), default="kvm")
    args = parser.parse_args()
    prime = args.topology == "prime"
    multi_gpu = args.topology == "multi-gpu" or prime
    recovery = args.topology == "recovery" or multi_gpu
    require(platform.machine() == "x86_64", "this test needs an x86-64 host")
    if args.accel == "tcg":
        require(recovery, "TCG supports only --topology recovery, multi-gpu or prime, without performance tests")
    else:
        require(os.access("/dev/kvm", os.R_OK | os.W_OK), "KVM unavailable")
    require(re.fullmatch(r"[a-zA-Z0-9._+-]+", args.kernel_release), "invalid kernel release")
    kernel_root = args.kernel_root.resolve()
    kernel = kernel_root / ("boot/vmlinuz-" + args.kernel_release)
    require(os.access(kernel, os.R_OK), f"select a readable --kernel-release, cannot read {kernel}")
    prefix = args.tools_prefix.resolve()
    qemu = prefix / "usr/bin/qemu-system-x86_64"
    cirrus_rom = None
    if prime:
        cirrus_rom = next((p for p in (prefix / "usr/share/seabios/vgabios-cirrus.bin",
                                       prefix / "usr/share/qemu/vgabios-cirrus.bin") if p.is_file()), None)
        require(cirrus_rom, "the prime fixture needs vgabios-cirrus.bin from SeaBIOS")
    binaries = args.bin_dir.resolve()
    client = "-" if recovery else args.client.resolve()
    programs = ("jwm", "jwm-tool") if recovery else ("jwm", "jwm-tool", "native_shell_client")
    out = args.evidence_dir.resolve()
    out.mkdir(mode=0o700, parents=True, exist_ok=False)
    with tempfile.TemporaryDirectory(prefix="jwm-vm-") as tmp:
        work = Path(tmp)
        env = dict(PATH="/usr/sbin:/usr/bin:/sbin:/bin", HOME=tmp, XDG_RUNTIME_DIR=tmp, LC_ALL="C")
        build_env = env.copy()
        if prefix != Path("/"):
            build_env["PATH"] = f"{prefix}/usr/sbin:{prefix}/usr/bin:" + env["PATH"]
            build_env["LD_LIBRARY_PATH"] = str(prefix / "usr/lib/x86_64-linux-gnu")
        subprocess.run(["bash", GUEST / "build.sh", args.kernel_release, binaries, client, prefix, kernel_root,
                        args.topology],
                       check=True, cwd=work, env=build_env)
        save(out / "inputs.json", {"kernel": args.kernel_release, "gpu": "virtio-gpu-pci", "accel": args.accel,
             "gpu_count": 2 if multi_gpu else 1,
             **({"aux_gpu": "cirrus-vga"} if prime else {}),
             "sha256": {p.name: digest(p) for p in (kernel, qemu, GUEST / "build.sh", GUEST / "init",
                        Path(__file__), *[work / "root/bin" / name for name in programs], cirrus_rom) if p}})
        with child(["dbus-daemon", "--session", "--nofork", "--print-address=1"], env=env) as bus:
            address = bus.stdout.readline().decode().strip()
            require(address.startswith("unix:"), "missing private D-Bus")
            env["DBUS_SESSION_BUS_ADDRESS"] = address
            firmware = []
            if prefix != Path("/"):
                env["LD_LIBRARY_PATH"] = str(prefix / "usr/lib/x86_64-linux-gnu")
                env["QEMU_MODULE_DIR"] = str(prefix / "usr/lib/x86_64-linux-gnu/qemu")
                firmware = ["-L", prefix / "usr/share/qemu",
                            "-bios", prefix / "usr/share/seabios/bios-256k.bin"]
            summary = {}
            for topology in (("single", "dual") if args.topology == "both" else (args.topology,)):
                (work / "qmp.sock").unlink(missing_ok=True)
                dual = topology != "single"
                print(f"Booting {topology} virtual KMS fixture", flush=True)
                dest = out / topology
                boot(qemu, firmware, kernel, env, work, dest, dual, args.accel, recovery, multi_gpu, cirrus_rom)
                if recovery:
                    validate_recovery_pixels(dest, multi_gpu, prime=prime)
                    summary[topology] = validate_recovery(
                        lambda key: json.loads((dest / (key + ".json")).read_text()), multi_gpu, prime=prime)
                else:
                    summary[topology] = validate(dest, dual)
                print(f"{topology} virtual KMS passed", flush=True)
            save(out / "summary.json", summary)


if __name__ == "__main__":
    main()
