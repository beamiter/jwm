#!/usr/bin/env python3
"""Exercise native Wayland on an isolated QEMU guest with a virtio GPU.

See docs/wayland/virtual-kms.md for dependencies, coverage and limitations.
Only the guest receives input. No installed compositor, host GPU, desktop
socket, disk image, system service or external network is used.
"""
import argparse
import base64
import concurrent.futures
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
import threading
import time

from PIL import Image, ImageChops

ROOT = Path(__file__).resolve().parents[1]
GUEST = ROOT / "scripts/virtual-kms"
BLUE = (32, 32, 239)
BACKGROUND = (25, 38, 64)
PRIMARY = (1024, 768)
SECONDARY = (1280, 768)
HEAD_SUFFIX = ("", "-second", "-third")
REMOTE_CHORDS = {
    "remote_setup": ("ctrl", "j"),
    "remote_approve": ("ctrl", "shift", "f12"),
    "remote_revoke": ("ctrl", "shift", "f12"),
    "remote_release": ("ctrl", "meta_l", "f12"),
    "remote_cycle": ("ctrl", "meta_l", "shift", "f12"),
    "remote_restrict": ("ctrl", "meta_l", "alt", "f12"),
    "remote_next": ("meta_l", "shift", "r"),
    "remote_open": ("meta_l", "r"),
    "remote_close": ("meta_l", "r"),
}
TRIPLE_CURSOR = {
    "initial": (0, 0, 0), "arranged": (0, 0, 0),
    "middle": (1, 360, 312), "right": (2, 412, 380), "left": (0, 230, 320),
    "pair": (0, 230, 320), "pair_right": (2, 412, 380), "pair_left": (0, 230, 320),
    "reattached": (0, 230, 320), "restored": (1, 360, 312),
}


def triple_cards(label):
    # Always index devices by their original card numbers. Removing the
    # middle card changes the list order, not the right display's identity.
    return (0, 2) if label.startswith("pair") else (0, 1, 2)


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def save(path, data):
    path.write_text(json.dumps(data, indent=2, allow_nan=False) + "\n")


def digest(path):
    sha = hashlib.sha256()
    with path.open("rb") as f:
        for block in iter(lambda: f.read(1024 * 1024), b""):
            sha.update(block)
    return sha.hexdigest()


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

    def move(self, x, y, width=None):
        if width is None:
            width = PRIMARY[0] + (SECONDARY[0] if self.dual else 0)
        self.command("input-send-event", events=[
            {"type": "abs", "data": {"axis": "x", "value": round(x * 32767 / width)}},
            {"type": "abs", "data": {"axis": "y", "value": round(y * 32767 / PRIMARY[1])}},
        ])

    @staticmethod
    def key_event(key, down):
        return {"type": "key", "data": {"down": down, "key": {"type": "qcode", "data": key}}}

    def button(self, name, down):
        self.command("input-send-event", events=[
            {"type": "btn", "data": {"down": down, "button": name}}])

    def drag(self, button, start, end):
        # Exactly one motion between the physical press and release. For a
        # move, release Alt first to check that ownership survives that edge.
        self.move(*start)
        time.sleep(.15)
        self.command("input-send-event", events=[self.key_event("alt", True)])
        time.sleep(.12)
        self.button(button, True)
        time.sleep(.15)
        self.move(*end)
        time.sleep(.18)
        if button == "right":
            self.button(button, False)
        self.command("input-send-event", events=[self.key_event("alt", False)])
        if button == "left":
            time.sleep(.12)
            self.button(button, False)
        time.sleep(.3)

    def capture(self, label, head):
        dest = self.out / (label + HEAD_SUFFIX[head] + ".ppm")
        device, index = (("gpu", "aux", "vga")[head], 0) if self.multi_gpu else ("gpu", head)
        # The guest can report a click before the next cursor or popup
        # reaches scanout. Keep the last image even on timeout.
        portrait = label == "remote_portrait_unplugged"
        scaled_click = None
        if label in ("remote_scaled_125_unplugged", "remote_scaled_200_unplugged"):
            key = label.removesuffix("_unplugged")
            scaled_click = desktop_click(
                lambda name: json.loads((self.out / (name + ".json")).read_text()), key, list(PRIMARY))
        overlay = label in ("pair_first", "pair_header", "pair_menu", "pair_menu_cursor",
                            "pair_menu_edge", "pair_menu_back", "pair_dismissed",
                            "pair_zoom_125", "pair_zoom_200")
        wait = portrait or scaled_click is not None or overlay
        until = time.monotonic() + 3
        while True:
            self.command("screendump", filename=str(dest), device=device, head=index)
            with Image.open(dest) as frame:
                if wait and time.monotonic() < until:
                    try:
                        if portrait:
                            validate_portrait_scanout(frame)
                        elif scaled_click is not None:
                            validate_scaled_scanout(frame, key, scaled_click)
                        else:
                            validate_pair_overlay(frame.convert("RGB"), label.removeprefix("pair_"))
                    except RuntimeError:
                        time.sleep(.08)
                        continue
                frame.save(dest.with_suffix(".png"))
            dest.unlink()
            break

    def file_drag(self, label):
        windows = json.loads((self.out / "drop_windows.json").read_text())["data"]
        source = next(w for w in windows if w["name"] == "DragSource")
        viewer = next(w for w in windows if w["class"] == "jwm-remote-desktop")

        def center(w):
            return w["x"] + w["border_w"] + w["w"] // 2, w["y"] + w["border_w"] + w["h"] // 2

        vx, vy = center(viewer)
        if label == "pair_drop_hover":
            # Land inside the last 205 physical columns of a 125% panel.
            # A logical-width hole would send this drop to the panel edge.
            vx -= viewer["w"] // 10
        elif label == "pair_send_hold":
            vx -= viewer["w"] // 4
        if label == "pair_send_hold":
            self.move(vx, vy)
            time.sleep(.3)
            self.button("left", True)
            time.sleep(.35)
            self.move(vx + 16, vy)
            time.sleep(.32)
            self.move(vx + 38, vy)
            time.sleep(.25)
            self.move(*center(source))
            time.sleep(.35)
        elif label in ("drop_hover", "pair_drop_hover"):
            x, y = center(source)
            self.move(x, y)
            time.sleep(.25)
            self.button("left", True)
            time.sleep(.28)
            self.move(x + 16, y)
            time.sleep(.1)
            self.move(vx, vy)
            time.sleep(.3)
            self.move(vx + 1, vy)
            time.sleep(.35)
        elif label == "drop_focus":
            self.move(vx, vy)
            time.sleep(.2)
            self.step("client_click")
        else:
            if label == "drop_bar":
                # A tall tile containing the remote 4:3 root has black bars.
                self.move(vx, viewer["y"] + viewer["h"] - 22)
                time.sleep(.2)
            self.button("left", False)
            time.sleep(.5)

    def step(self, label):
        positions = {"move": (180, 276), "to_second": (1300, 280), "to_lower": (900, 620),
                     "back": (230, 320), "hide": (600, 280), "remote_scaled_row": (512, 124),
                     "remote_menu_edge": (326, 85), "remote_header": (512, 10),
                     "remote_choose_whole": (266, 472), "remote_stop_strip": (844, 626)}
        if label in ("chord_open", "chord_commit"):
            # One QMP request, with no frame or IPC round trip between keys.
            keys = ("f9", "a") if label == "chord_open" else ("ret", "b")
            self.command("input-send-event", events=[
                self.key_event(key, down) for key in keys for down in (True, False)])
            time.sleep(.35)
        elif label == "drag_resize":
            self.drag("right", (220, 200), (358, 284))
        elif label == "drag_move":
            self.drag("left", (460, 338), (367, 273))
        elif label == "remote_menu":
            self.move(512, 10)
            time.sleep(.2)
            self.move(512, 24)
            self.step("client_click")
        elif label in ("pair_send_hold", "drop_hover", "pair_drop_hover", "drop_bar", "drop_up", "drop_focus"):
            self.file_drag(label)
        elif label in ("edge_back", "edge_stay", "edge_deep"):
            # A 16:9 picture in the guest's 1008x752 viewport starts near y=100.
            self.move(180, 52 if label == "edge_deep" else 88)
            if label == "edge_back":
                time.sleep(.15)
                self.move(188, 190)
            time.sleep(.8 if label == "edge_stay" else .15)
        elif label in ("edge_press", "edge_up"):
            self.button("left", label == "edge_press")
            time.sleep(.15)
        elif label in ("edge_hold_shift", "edge_drop_shift"):
            self.command("input-send-event", events=[self.key_event("shift", label == "edge_hold_shift")])
            time.sleep(.15)
        elif label == "client_click":
            self.button("left", True)
            time.sleep(.12)
            self.button("left", False)
            time.sleep(.2)
        elif label == "wheel_down":
            self.button("wheel-down", True)
            self.button("wheel-down", False)
            time.sleep(.4)
        elif label in ("switch_open", "switch_commit", "switch_reverse"):
            # Alt-up commits the selected window, including when a complete
            # reverse switch arrives without a frame between the edges.
            chord = ("alt", "shift", "tab") if label == "switch_reverse" else ("alt", "tab")
            edges = [self.key_event(k, True) for k in chord]
            edges.extend(self.key_event(k, False) for k in reversed(chord))
            if label == "switch_open":
                edges = edges[:-1]
            elif label == "switch_commit":
                edges = edges[-1:]
            self.command("input-send-event", events=edges)
            time.sleep(.55)
        elif label in REMOTE_CHORDS:
            chord = REMOTE_CHORDS[label]
            self.command("send-key", keys=[{"type": "qcode", "data": key} for key in chord],
                         **{"hold-time": 100})
            time.sleep(.5)
        elif label.startswith("key_"):
            chord = ("ctrl", "alt", "tab") if label == "key_overview" else (label[4:],)
            self.command("send-key", keys=[{"type": "qcode", "data": key} for key in chord],
                         **{"hold-time": 60})
            time.sleep(.2 * len(chord))
        elif label in ("layout_right", "layout_left", "layout_down", "layout_ret", "layout_esc"):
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
        elif label == "remote_local_reference":
            # Secondary output is off. Reset first so a stationary pointer
            # still produces a motion event at the reference position.
            self.move(128, 160, width=PRIMARY[0])
            time.sleep(.2)
            self.move(704, 576, width=PRIMARY[0])
            time.sleep(.4)
        elif label in positions:
            self.move(*positions[label])
        else:
            self.capture(label, 0)
            if self.dual and label != "off" and not label.endswith("unplugged"):
                self.capture(label, 1)


class TripleConsole(Console):
    def step(self, label):
        positions = {"to_aux": (1384, 312), "to_vga": (2716, 380), "back": (230, 320)}
        if label in positions:
            self.move(*positions[label], width=3328)
        else:
            require(label in TRIPLE_CURSOR, f"unknown triple step {label}")
            for card in triple_cards(label):
                self.capture(label, card)


def set_connector(env, plugged):
    """Send a virtio GPU connector change on this guest's private bus."""
    width, height = ("1280", "720") if plugged else ("0", "0")
    subprocess.run(["gdbus", "call", "--session", "--dest", "org.qemu",
                    "--object-path", "/org/qemu/Display1/Console_1",
                    "--method", "org.qemu.Display1.Console.SetUIInfo",
                    "300", "200", "1024", "0", width, height],
                   check=True, timeout=5, env=env, stdout=subprocess.DEVNULL)


def collect(proc, work, dual, out, env, multi_gpu=False, triple=False, barriers=None):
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
                    elif key in ("reverse_events", "edge_events"):
                        save(out / (key + ".json"), [row.split() for row in data])
                    elif key in ("composed_events", "dma_events", "recovery_events",
                                  "keyboard_events", "drag_events", "remote_events", "phone_events",
                                  "remote_region_events", "remote_return_events", "pair_events", "drop_events",
                                  "remote_local_125_events", "remote_local_200_events",
                                  "remote_scaled_125_events", "remote_scaled_200_events",
                                  "remote_portrait_events", "remote_mixed_events",
                                  "send_events", "received_events", "x_drop_events", "ssh_events"):
                        events = [line.split()[2:] for line in data]
                        save(out / (key + ".json"), events)
                    elif key == "mixed_frames":
                        rows = [json.loads(line)["wayland_capture"] for line in data]
                        save(out / (key + ".json"), rows)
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
                    console_type = TripleConsole if triple else Console
                    console = console_type(work / "qmp.sock", dual, out, multi_gpu)
                    stack.callback(console.close)
                if barriers and match[1] in barriers:
                    barriers[match[1]].wait(timeout=45)
                elif match[1] in ("plug", "unplug"):
                    require(dual and not multi_gpu, "connector step requires two heads on one GPU")
                    set_connector(env, match[1] == "plug")
                else:
                    console.step(match[1])
                proc.stdin.write(b"go\n")
                proc.stdin.flush()
            elif line == "JWM_EXIT 0":
                success = True
    require(proc.wait(timeout=10) == 0 and success and key is None, f"guest failed, see {out}/serial.log")


def boot(qemu, firmware, kernel, env, work, out, topology, accel, cirrus_rom=None, *, link=None, barriers=None):
    out.mkdir(mode=0o700)
    dual = topology not in ("single", "remote", "remote-resize")
    triple = topology == "triple"
    multi_gpu = topology in ("multi-gpu", "prime", "triple")
    recovery = multi_gpu or topology == "recovery"
    timeout, cpu, cores = ("720s", "max", "2") if accel == "tcg" else ("300s", "host", "4")
    flags = (" jwm_dual" if dual else "") + (" jwm_recovery" if recovery else "")
    if topology in ("remote", "remote-dual", "remote-resize"):
        flags += " jwm_remote"
    if topology == "remote-resize":
        flags += " jwm_remote_resize"
    network = ["-nic", "none"]
    if link is not None:
        flags += " jwm_remote_pair net.ifnames=0"
        address = "52:54:00:42:42:01" if dual else "52:54:00:42:42:02"
        network = ["-netdev", f"socket,id=pair,fd={link.fileno()}",
                   "-device", f"virtio-net-pci,netdev=pair,mac={address},romfile="]
    if multi_gpu:
        flags += " jwm_multi_gpu"
    devices = ["-device", "virtio-gpu-pci,id=gpu,xres=1024,yres=768,max_outputs=2"]
    if multi_gpu:
        devices = ["-device", "virtio-gpu-pci,id=gpu,xres=1024,yres=768,max_outputs=1",
                   "-device", "virtio-gpu-pci,id=aux,xres=1280,yres=720,max_outputs=1"]
        if triple:
            flags += " jwm_triple"
            devices.extend(["-device", "cirrus-vga,id=vga,romfile=" + str(cirrus_rom).replace(",", ",,")])
        elif cirrus_rom:
            flags += " jwm_prime"
            devices[-1] = "cirrus-vga,id=aux,romfile=" + str(cirrus_rom).replace(",", ",,")
    if accel == "tcg":
        flags += " jwm_tcg"
    cmd = ["timeout", "-k", "5s", timeout, qemu, *firmware,
           "-machine", "q35,accel=" + accel, "-cpu", cpu, "-smp", cores, "-m", "2560",
           "-nodefaults", "-no-user-config", *network,
           "-display", "dbus,gl=off" if dual and not multi_gpu else "none", *devices,
           "-device", "virtio-tablet-pci", "-device", "virtio-keyboard-pci", "-monitor", "none",
           "-serial", "stdio", "-qmp", "unix:qmp.sock,server=on,wait=off", "-no-reboot",
           "-kernel", kernel, "-initrd", "initrd.zst",
           "-append", "console=ttyS0 rdinit=/init quiet panic=1" + flags]
    with child(cmd, cwd=work, env=env, stdin=subprocess.PIPE, stderr=subprocess.STDOUT,
               pass_fds=() if link is None else (link.fileno(),)) as proc:
        if dual and not multi_gpu:
            subprocess.run(["gdbus", "wait", "--session", "--timeout", "20", "org.qemu"],
                           check=True, env=env)
            set_connector(env, True)
        collect(proc, work, dual, out, env, multi_gpu, triple, barriers)


def boot_remote_pair(qemu, firmware, kernel, env, work, dest, accel):
    # Only the two guest NICs have access to the socketpair. The host
    # never forwards any packets or opens a listening network socket.
    dest.mkdir(mode=0o700)
    stages = ("pair_listen", "pair_copies", "pair_menu_sync", "pair_switches",
              "pair_drop_listen", "pair_drop_reject", "pair_drop_done",
              "pair_send_ready", "pair_send_hover", "pair_send_release", "pair_send_done")
    barriers = {name: threading.Barrier(2) for name in stages}

    def run(role, topology, link):
        guest = work / role
        guest.mkdir()
        (guest / "initrd.zst").symlink_to(work / "initrd.zst")
        try:
            boot(qemu, firmware, kernel, env, guest, dest / role, topology, accel,
                 link=link, barriers=barriers)
        except BaseException:
            for barrier in barriers.values():
                barrier.abort()
            raise

    left, right = socket.socketpair()
    with left, right, concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
        a = pool.submit(run, "host", "remote-dual", left)
        b = pool.submit(run, "viewer", "remote", right)
        a.result()
        b.result()


PAIR_CURSOR_BOXES = dict(
    first=(177, 270, 201, 288), revealed=(173, 271, 197, 289),
    header=(173, 271, 197, 289), menu_cursor=(173, 271, 197, 289),
    menu_back=(226, 313, 250, 331), dismissed=(226, 313, 250, 331),
    menu_edge=None, covered=None, second=None,
)


def validate_pair_overlay(rgb, label):
    if label in ("zoom_125", "zoom_200"):
        # The guest uses a light menu over black bars and dark or blue
        # desktop pixels. The top accent uses a different color, so bound
        # the full width and the bottom edge of the light body.
        r, g, b = rgb.split()
        light = ImageChops.darker(ImageChops.darker(r, g), b)
        box = light.point(lambda v: 255 if v > 140 else 0).getbbox()
        width, height = (450, 233) if label == "zoom_125" else (720, 372)
        require(box and abs(box[2] - box[0] - width) <= 3
                and abs((box[2] + box[0]) / 2 - PRIMARY[0] / 2) <= 8
                and box[1] <= 16 and abs(box[3] - 5 - height) <= 4,
                f"missing or mis-scaled display menu on {label}: {box}")
        return
    if label in PAIR_CURSOR_BOXES:
        # The local pointer may overlap part of the remote sprite.
        # Check its extent as well as its absence on a different head.
        r, g, b = rgb.split()
        magenta = ImageChops.darker(ImageChops.darker(r, b), ImageChops.invert(g))
        box = magenta.point(lambda v: 255 if v > 185 else 0).getbbox()
        if expected := PAIR_CURSOR_BOXES[label]:
            require(box and all(abs(a - b) <= 3 for a, b in zip(box, expected)),
                    f"native cursor missing or misplaced on {label}: {box}")
        else:
            require(not box, f"stale native cursor on {label}: {box}")
    if label in ("header", "menu", "menu_cursor", "menu_edge", "menu_back", "dismissed"):
        # The chooser must remain open during cursor-only motion.
        # Allow for text and the local pointer.
        area = rgb.crop((355, 16, 660, 38) if label == "header" else (355, 60, 660, 146))
        painted = sum(count for count, color in area.getcolors(area.width * area.height)
                      if max(abs(a - b) for a, b in zip(color, BLUE)) > 40)
        if label == "dismissed":
            require(painted < area.width * area.height * .05, "menu still open after Escape")
        else:
            require(painted > area.width * area.height * .75, "native display menu not drawn")


def validate_remote_audio(dest):
    active = json.loads((dest / "viewer/pair_audio.json").read_text())
    denied = json.loads((dest / "viewer/pair_audio_denied.json").read_text())
    # Allow underruns, but require at least two seconds of sample-exact
    # playback including a block near the end of the authorized session.
    require(active["exact_blocks"] >= 100 and active["since_last_block"] <= 7 * 24000,
            f"missing or interrupted desktop audio: {active}")
    require(active["trailing_silence"] >= 6000, f"audio still playing after revoke: {active}")
    extra = denied["samples"] - active["samples"]
    require(extra >= 24000 and denied["exact_blocks"] == active["exact_blocks"]
            and denied["trailing_silence"] == active["trailing_silence"] + extra,
            f"expected silence in the unapproved session: {active} -> {denied}")
    return {**active, "denied_silent_samples": extra}


def validate_mixed_outputs(status, scale):
    heads = sorted(status["wayland_status"]["outputs"], key=lambda head: head["name"])
    layout = [(h["scale"], h["geometry"]) for h in heads]
    expected = [(scale, dict(x=0, y=0, width=PRIMARY[0], height=PRIMARY[1])),
                (1, dict(x=PRIMARY[0], y=0, width=SECONDARY[0], height=SECONDARY[1]))]
    require(layout == expected, f"expected adjacent outputs at {scale} and 1, got {layout}")
    return heads[0]["scale"]


def validate_remote_pair(dest):
    stats = json.loads((dest / "viewer/pair_viewport.json").read_text())
    frame = stats.get("last_frame") or {}
    require(stats.get("last_presentation_path") == "wayland-shm-viewport"
            and stats.get("drawn", 0) > 0 and stats.get("acked", 0) > 0
            and frame.get("source_dimensions") == list(PRIMARY)
            and frame.get("encoded_dimensions") == [512, 384],
            "missing presented, half-resolution Wayland viewport")
    events = json.loads((dest / "host/pair_events.json").read_text())
    delivery = json.loads((dest / "host/drop_events.json").read_text())
    drops = [row for row in delivery if row[0].startswith("drop_")]
    require([row[0] for row in drops] == ["drop_at", "drop_received", "drop_at", "drop_cancelled"],
            f"native applications must receive one copy and cancel the second drop: {drops}")
    positions = [(int(x), int(y)) for kind, x, y in (drops[0], drops[2])]
    # The pointer is just to the right of 40% of the combined desktop.
    # Both native applications must receive the actual release position
    # in the primary panel's pixels, without applying its scale a second time.
    scale = validate_mixed_outputs(json.loads((dest / "host/drop_outputs.json").read_text()), 1.25)
    require(all(abs(x - (PRIMARY[0] + SECONDARY[0]) * 2 // 5) <= 24 and abs(y - PRIMARY[1] // 2) <= 24
                for x, y in positions), f"wrong drop position on the shared desktop: {positions}")
    sent = json.loads((dest / "host/send_events.json").read_text())
    received = json.loads((dest / "viewer/received_events.json").read_text())
    requests = [row[0] for row in sent if row[0].startswith("drag_")]
    require(requests == ["drag_started", "drag_cancelled"] * 3 +
            ["drag_started", "drag_requested", "drag_cancelled"] +
            ["drag_started", "drag_requested", "drag_finished"],
            f"incorrect request on private, move-only, interrupted or accepted drag: {requests}")
    result = [row for row in received if row[0].startswith("drop_")]
    require(len(result) == 2 and len(result[0]) == 3 and result[0][0] == "drop_at"
            and result[1] == ["drop_received"], f"expected one verified return drop: {result}")
    returned = [int(v) for v in result[0][1:]]
    windows = json.loads((dest / "viewer/drop_windows.json").read_text())["data"]
    tile = next(w for w in windows if w["name"] == "DragSource")
    require(all(abs(a - tile[d] // 2) < 8 for a, d in zip(returned, ("w", "h"))),
            f"incorrect local drop at {returned}")
    require(any(e[0] == "button" and e[3] == "272" for e in events), "native pair missing click")
    for code in ("272", "273"):
        edges = [e[4] for e in events if e[0] == "button" and e[3] == code]
        require(edges == ["Value(Pressed)", "Value(Released)"] * (len(edges) // 2),
                f"unbalanced native pair button {code}")
    for code in ("30", "46"):
        edges = [e[4] for e in events if e[0] == "key" and e[3] == code]
        require(edges == ["Value(Pressed)", "Value(Released)"], f"native pair lost key {code}")
    require(not any(e[0] == "key" and e[3] in ("88", "19", "107", "28", "48", "1") for e in events),
            "display shortcut, local menu or background key forwarded")
    require(not any(e[0] == "motion" and 460 < float(e[1]) < 560 and float(e[2]) < 100 for e in events),
            "local menu pointer forwarded to host")
    require(any(e[0] == "axis" and "Vertical" in e[1] and float(e[2]) > 0 for e in events),
            "native pair lost scroll")
    for label in (*PAIR_CURSOR_BOXES, "whole", "return", "menu_whole", "menu_return", "menu"):
        with Image.open(dest / f"viewer/pair_{label}.png") as raw:
            rgb = raw.convert("RGB")
            validate_pair_overlay(rgb, label)
            for x in (256, 768):
                pixel = rgb.getpixel((x, 420))
                if label == "covered":
                    require(pixel[1] > 200 and max(pixel[0], pixel[2]) < 65, "missing green cover")
                elif label == "second" or (label in ("whole", "menu_whole") and x > 512):
                    require(max(abs(a - b) for a, b in zip(pixel, BACKGROUND)) < 18,
                            f"missing second screen in {label}: {pixel}")
                else:
                    require(pixel[2] > 150 and max(pixel[:2]) < 65, f"missing blue probe in {label}: {pixel}")
    choices = {}
    for percent, output in ((125, 2), (200, 1)):
        label = f"zoom_{percent}"
        with Image.open(dest / f"viewer/pair_{label}.png") as raw:
            validate_pair_overlay(raw.convert("RGB"), label)
        windows = json.loads((dest / f"viewer/pair_{label}_choice.json").read_text())["data"]
        require(len(windows) == 1 and windows[0]["class"] == "jwm-remote-desktop"
                and f"Virtual-{output} ·" in windows[0]["name"] and "Click to control" in windows[0]["name"],
                f"wrong display selected at {percent}%")
        choices[str(percent)] = output
    return dict(keyboard=True, mouse=True, vertical_scroll=True, clipboard_text=True, switches=6,
                viewport_upscale=frame["encoded_dimensions"],
                cursor_restored=True, previous_cursor_removed=True, cursor_menu_overlap_checked=True,
                display_menu=dict(keyboard=True, pointer=True, scaled_choices=choices),
                obscured_resume=True, revoked=True,
                file_drop=positions[0], file_drop_scale=scale, rejected_drop=True, returned_file=returned,
                private_drag_rejected=True, move_only_rejected=True, interrupted_drag_cancelled=True, partial_read_cancelled=True)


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
        require(0 <= flips.get("watchdog_repolls", 0) <= flips["queued"]
                and flips.get("blocking_repaints", 0) == 0,
                f"{label} unexpected recovery counts on {row['output_name']}")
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
    # The guest enabled modesets. Reconnecting the same display must
    # restore its saved timing before wlr-randr makes another request.
    secondary_rates = {head["refresh_mhz"] for label in ("small", "plugged", "reset")
                       for head in snapshots[label]["outputs"] if head["name"] == "Virtual-2"}
    require(len(secondary_rates) == 1, "replug lost the saved secondary refresh")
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


def last_motion(rows, key):
    point = next(((float(e[1]), float(e[2])) for e in reversed(rows) if e[0] == "motion"), None)
    require(point is not None, f"{key} missing pointer motion")
    return point


def desktop_click(read, key, dimensions):
    stats = read(key + "_frame")
    require(stats.get("source_dimensions") == dimensions and stats.get("drawn_acks", 0) > 0,
            f"{key} missing an acknowledged frame of {dimensions}")
    require(max(abs(a - b) for a, b in zip(read(key), BLUE, strict=True)) < 20, f"{key} missing probe")
    events = read(key + "_events")
    clicks = [(i, e[4]) for i, e in enumerate(events) if e[0] == "button" and e[3] == "272"]
    require([edge for _, edge in clicks] == ["Value(Pressed)", "Value(Released)"], f"{key} missing click")

    return last_motion(events[:clicks[0][0]], key)


def validate_remote_prompt(dest, side):
    """A physical consent prompt belongs entirely to the local pointer's head."""
    result = None
    heads = (("left", "", PRIMARY), ("right", "-second", SECONDARY))
    if side == "unplugged":
        heads = (("unplugged", "", PRIMARY),)
    for head, suffix, size in heads:
        with Image.open(dest / f"remote_prompt_{side}{suffix}.png") as frame:
            require(frame.size == size, f"unexpected {head} output size")
            # Both reference cursors are below this strip. The inactive
            # window may be dimmed, so use the local solid background.
            height = 300 if side == "unplugged" else 256
            band = frame.convert("RGB").crop((0, 0, size[0], height))
            base = Image.new("RGB", band.size, band.getpixel((8, height - 1)))
            bounds = ImageChops.difference(band, base).getbbox()
        if side != head:
            require(bounds is None, f"approval leaked onto {head}: {bounds}")
            continue
        require(bounds and 0 < bounds[0] < bounds[2] < size[0] and bounds[3] < band.height
                and abs(bounds[0] + bounds[2] - size[0]) <= 12
                and bounds[2] - bounds[0] >= 240 and bounds[3] - bounds[1] >= 120,
                f"missing or clipped approval on {head}: {bounds}")
        result = list(bounds)
    return result


def validate_mixed_desktop(read, dest):
    # A 2304x768 desktop in a 960x640 window starts at (0,160).
    # The release at (375,440) belongs to the first panel, beyond both
    # its *logical* right edge (819) and its logical bottom (614).
    scale = validate_mixed_outputs(read("remote_mixed_outputs"), 1.25)
    point = desktop_click(read, "remote_mixed", [2304, 768])
    require(max(abs(x - y) for x, y in zip(point, (900, 672))) <= 2,
            f"mixed desktop snapped to another pixel: {point}")
    require(max(abs(x - y) for x, y in zip(read("remote_mixed_right"), BACKGROUND, strict=True)) < 20,
            "second display moved in the mixed desktop")
    with Image.open(dest / "remote_mixed_cursor.png") as frame:
        require(frame.size == PRIMARY, "wrong primary mode")
        validate_cursor(frame.convert("RGB"), "mixed scale", point, background=BLUE)
    with Image.open(dest / "remote_mixed_cursor-second.png") as frame:
        require(frame.size == SECONDARY, "wrong secondary mode")
        validate_cursor(frame.convert("RGB"), "mixed scale secondary", None)
    return dict(source=[2304, 768], scale=scale, remote=point, cursor=True)


def validate_mixed_damage(read):
    for name, expected in (("right_magenta", (239, 32, 239)), ("before", BLUE),
                           ("left_green", (32, 255, 32)), ("right_red", (239, 32, 32)),
                           ("left_blue", BLUE), ("right_restored", BACKGROUND)):
        rgb = read("mixed_" + name)
        require(max(abs(x - y) for x, y in zip(rgb, expected, strict=True)) <= 14,
                f"wrong mixed desktop {name} color {rgb}")
    # An inactive window is dimmed and desaturated.
    r, g, b = read("mixed_right_still")
    require(min(r, b) >= 160 and g < 75, "lost the magenta screen during left playback")
    r, g, b = read("mixed_left_still")
    require(g >= 170 and max(r, b) < 100, "lost the green screen during right repaint")
    rows = read("mixed_frames")
    frames = sum(r["stages"]["readback_ms"]["observations"] for r in rows)
    actual = sum(r["readback_bytes"] for r in rows)
    left, right = (w * h * 4 for w, h in (PRIMARY, SECONDARY))
    full = frames * (left + right)
    require(frames >= 3 and frames * min(left, right) <= actual < full,
            f"no independent output readback: {actual}/{full} in {frames} captures")
    idle, refreshed = (read("mixed_" + key)["data"]["image_copy_fulfilled_total"]
                       for key in ("idle", "periodic"))
    require(refreshed >= idle + 2, "missing periodic refresh of both outputs")
    return dict(captures=frames, readback_bytes=actual, full_bytes=full,
                periodic_copies=refreshed - idle)


def validate_portrait_scanout(frame):
    # Undo the hardware orientation. Check the entire desktop, including
    # pixels near the bottom that an unrotated FBO would leave black.
    require(frame.size == PRIMARY, f"wrong physical scanout size {frame.size}")
    upright = frame.convert("RGB").transpose(getattr(Image, "Transpose", Image).ROTATE_270)
    validate_cursor(upright, "remote_portrait", (640, 896), background=BLUE)


def validate_portrait_desktop(read, dest):
    key = "remote_portrait"
    windows = read(key + "_windows")["data"]
    require(len(windows) == 1 and [windows[0][k] for k in ("x", "y", "w", "h")] == [0, 0, 768, 1024],
            "fullscreen application did not rotate with the shared desktop")
    point = desktop_click(read, key, [768, 1024])
    require(abs(point[0] - 640) <= 1 and abs(point[1] - 896) <= 1, f"misplaced portrait click {point}")
    with Image.open(dest / (key + "_unplugged.png")) as frame:
        validate_portrait_scanout(frame)
    return dict(source=[768, 1024], remote=point, cursor=True)


def validate_scaled_scanout(frame, key, point):
    require(frame.size == PRIMARY, f"wrong {key} scanout size {frame.size}")
    x, y = map(round, point)
    cursor = frame.convert("RGB").crop((x - 80, y - 80, x + 80, y + 80))
    validate_cursor(cursor, key, (80, 80), background=BLUE)


def validate_scaled_desktop(read, dest, ratio):
    key = f"remote_scaled_{ratio}"
    remote = desktop_click(read, key, list(PRIMARY))
    # In a 960x640 viewer, (640,480) on the fitted 4:3 image is the
    # physical point (704,576). Allow a pixel of resampling error.
    local = last_motion(read(f"remote_local_{ratio}_events"), key)
    require(abs(local[0] - 704) < 1 and abs(local[1] - 576) < 1, f"{key} local reference {local}")
    require(max(abs(a - b) for a, b in zip(local, remote)) <= 1.5,
            f"{key} local {local} and remote {remote} point to different pixels")
    with Image.open(dest / (key + "_unplugged.png")) as frame:
        validate_scaled_scanout(frame, key, remote)
    return dict(scale_percent=ratio, source=list(PRIMARY), local=local, remote=remote, cursor=True)


def validate_remote_dual(read, inactive):
    """Verify real X11 viewer pixels, a source round trip and cropped input."""
    scale = validate_mixed_outputs(read("remote_cycle_outputs"), 2)
    colors = {}
    for key in ("first", "second", "whole_left", "whole_right", "return", "region"):
        rgb = read("remote_" + key)
        expected = {"second": BACKGROUND, "whole_right": BACKGROUND,
                    "whole_left": inactive, "return": inactive}.get(key, BLUE)
        require(len(rgb) == 3 and max(abs(a - b) for a, b in zip(rgb, expected)) < 20,
                f"wrong {key} monitor pixels: {rgb}")
        colors[key] = rgb
    for key, x, y in (("remote_return_events", 512, 384), ("remote_region_events", 560, 380)):
        events = read(key)
        buttons = [e[4] for e in events if e[0] == "button" and e[3] == "272"]
        require(buttons == ["Value(Pressed)", "Value(Released)"], f"{key} missing click")
        require(any(e[0] == "motion" and abs(float(e[1]) - x) < 4 and abs(float(e[2]) - y) < 4
                    for e in events), f"{key} missing translated motion at {x},{y}")
    return dict(rgb=colors, sources=3, cycle_scale=scale, region=True, revoked_on_display_change=True)


def validate_portrait_viewer(frame, backend, encoded):
    require(frame.size == PRIMARY, f"wrong {backend} scanout size {frame.size}")
    upright = frame.convert("RGB").transpose(getattr(Image, "Transpose", Image).ROTATE_270)
    # The X11 test window is white. Check both ends of the image and
    # the letterbox, independently of the viewer's presentation stats.
    width, height = encoded
    left = (upright.width - width) // 2
    top = (upright.height - height) // 2
    for x in (left + width // 4, left + width * 3 // 4):
        for y in (top + 32, top + height - 32):
            require(min(upright.getpixel((x, y))) > 220,
                    f"{backend} portrait image missing at {(x, y)}")
        for y in (top - 32, top + height + 32):
            require(max(upright.getpixel((x, y))) < 32,
                    f"{backend} portrait letterbox missing at {(x, y)}")


def validate_live_viewer_control(read, backend):
    # Absolute tablet points from Console.step, expressed as fractions of
    # the 1024x768 physical scanout. The tablet covers the upright desktop.
    stages = [("flat", 1, 180, 276), ("fractional", 1.25, 900, 620),
              ("double", 2, 230, 320), ("upright", 1.25, 600, 280), ("restored", 1, 180, 276)]
    events = read(backend + "_clicks")
    require(len(events) == 2 * len(stages), f"{backend} missing or extra click, including black bar: {events}")
    identity = None
    points = []
    for i, (stage, scale, x, y) in enumerate(stages):
        key = f"{backend}_{stage}"
        outputs = read(key + "_output")["wayland_status"]["outputs"]
        width, height = PRIMARY[::-1] if stage == "upright" else PRIMARY
        require(len(outputs) == 1 and outputs[0]["scale"] == scale and
                [outputs[0]["geometry"][k] for k in ("width", "height")] == [width, height],
                f"{key} output geometry or scale did not change")
        windows = read(key + "_control")["data"]
        require(len(windows) == 1 and "Grabbed" in windows[0]["name"], f"{key} lost control")
        w = windows[0]
        if identity is None:
            identity = w["id"]
        require(identity == w["id"] and (w["w"], w["h"]) == (width - 16, height - 16),
                f"{key} replaced or incorrectly resized the native viewer")
        # Fit the 1280x960 root inside the observed tile. The console and
        # viewer each round to whole pixels at different resolutions.
        zoom = min(w["w"] / 1280, w["h"] / 960)
        left = w["x"] + (w["w"] - 1280 * zoom) / 2
        top = w["y"] + (w["h"] - 960 * zoom) / 2
        expected = ((x * width / PRIMARY[0] - left) / zoom,
                    (y * height / PRIMARY[1] - top) / zoom)
        press, release = events[2 * i:2 * i + 2]
        require(len(press) == 3 and press[0] == 1 and release == [0, *press[1:]]
                and max(abs(a - b) for a, b in zip(expected, press[1:])) <= 2 / zoom,
                f"{key} expected {expected}, received {press} and {release}")
        points.append(press[1:])
    require(points[0] == points[-1], f"{backend} returning to landscape moved the pointer")
    return points


def validate_remote_resize(read):
    result = {}
    for backend in ("x11rb", "xcb"):
        def values(step):
            return read(f"{backend}_{step}")

        def viewer_size(step):
            windows = values(step + "_viewer")["data"]
            require(len(windows) == 1 and "View only" in windows[0]["name"],
                    f"{backend} did not have one read-only native viewer")
            return [windows[0]["w"], windows[0]["h"]]

        observed = {}
        for step, scale in (("auto", 1), ("auto125", 1.25), ("auto200", 2),
                            ("portrait", 1), ("portrait150", 1.5)):
            stats = values(step)
            first = stats.get("first_frame") or {}
            last = stats.get("last_frame") or {}
            width, height = viewer_size(step)
            outputs = values(step + "_output")["wayland_status"]["outputs"]
            scanout = PRIMARY[::-1] if step.startswith("portrait") else PRIMARY
            require(len(outputs) == 1 and outputs[0]["scale"] == scale and
                    [outputs[0]["geometry"][k] for k in ("width", "height")] == list(scanout)
                    and (width, height) == (scanout[0] - 16, scanout[1] - 16),
                    f"{backend} {step} unexpected orientation, scale or viewer dimensions")
            # The test Xvfb root is 1280x960. Fit, preserving aspect ratio.
            expected = [min(width, height * 4 // 3), min(height, width * 3 // 4)]
            require(stats.get("acked", 0) > 0 and first.get("sequence") == 0
                    and first.get("source_dimensions") == [1280, 960]
                    and first.get("encoded_dimensions") == last.get("encoded_dimensions") == expected
                    and first.get("geometry_epoch") == last.get("geometry_epoch"),
                    f"{backend} {step} did not fit the first frame to {width}x{height}: {first}, {last}")
            if scale > 1:
                require(stats.get("last_presentation_path") == "wayland-shm-viewport",
                        f"{backend} {step} did not present directly from the smaller buffer")
            observed["first_frame" if step == "auto" else step + "_frame"] = expected
        require(values("explicit") == [612, 422], f"{backend} one-shot request missed")
        require(values("denied") == values("explicit"), f"{backend} resized without permission")
        for step in ("initial", "resized"):
            viewport = viewer_size(step)
            require(values(step) == viewport, f"{backend} failed to follow {step} viewport {viewport}")
            observed[step] = viewport
        require(observed["initial"] != observed["resized"], f"{backend} drag had no effect")
        result[backend] = dict(explicit=values("explicit"), denied_unchanged=True, **observed)
    return result


def validate_recovery_picture(path, expected):
    with Image.open(path) as frame:
        rgb = frame.convert("RGB")
        for sample in ((220, 315), (700, 200), (435, 455), (750, 580)):
            pixel = rgb.getpixel(sample)
            require(max(abs(a - b) for a, b in zip(pixel, expected)) < 18,
                    f"{path.stem} wrong recovery picture at {sample}: {pixel}")


def validate_control_retry(read, dest):
    require(read("retry_counts") == [2, 1], "expected two connections with exactly one retry")
    identities = []
    for step, color, expected in (("initial", "red", (239, 32, 32)), ("second", "green", (32, 239, 32))):
        windows = read("retry_" + step)["data"]
        require(len(windows) == 1, f"{step} control retry left an extra window or no window")
        window = windows[0]
        title = window["name"]
        require(window["class"] == "jwm-remote-desktop" and "Control" in title
                and "Click to control" in title and "Waiting for frame" not in title,
                f"{step} control session did not wait for a local click")
        identities.append(window["id"])
        validate_recovery_picture(dest / f"retry_{color}.png", expected)
    require(identities[0] != identities[1], "interactive retry retained the old role")
    return dict(new_window=True, fresh_click=True, connections=2, retries=1)


def validate_remote_recovery(read, dest):
    identity = None
    for step in ("initial", "frozen", "resumed", "returned"):
        windows = read("recovery_" + step)["data"]
        require(len(windows) == 1, f"{step} recovery created or lost a window")
        window = windows[0]
        title = window["name"]
        require(window["class"] == "jwm-remote-desktop" and "View only" in title
                and "Clipboard off" in title and "Waiting for frame" not in title,
                f"{step} is not a passive native viewer")
        require(("Disconnected" in title) == (step == "frozen"), f"{step} stale viewer title")
        current = tuple(window[k] for k in ("id", "x", "y", "w", "h"))
        if identity is None:
            identity = current
        require(current == identity, f"{step} viewer identity or geometry changed")
        expected = {"resumed": (32, 239, 32), "returned": BLUE}.get(step, (239, 32, 32))
        validate_recovery_picture(dest / f"remote_{step}.png", expected)
    with Image.open(dest / "remote_away.png") as frame:
        rgb = frame.convert("RGB")
        for sample in ((220, 315), (700, 200), (435, 455), (750, 580)):
            require(rgb.getpixel(sample) == BACKGROUND, f"remote picture still visible at {sample}")
    return dict(same_window=True, fresh_session=True, last_frame=True, close_in_backoff=True,
                off_workspace_resume=True)


def validate_remote_hub(dest):
    """Only sample the empty hub, never a phone pairing or credentials."""
    def pixels(name):
        with Image.open(dest / f"remote_hub{name}.png") as frame:
            return frame.convert("RGB")

    hub, search, closed = pixels(""), pixels("_search"), pixels("_closed")
    box = (128, 132, 896, 640)
    background = Image.new("RGB", closed.crop(box).size, BLUE)
    require(ImageChops.difference(closed.crop(box), background).getbbox() is None,
            "dismissed Remote Control layer is still visible")
    require(ImageChops.difference(hub.crop(box), background).getbbox() == background.getbbox(),
            "missing full native Remote Control dialog")
    changed = ImageChops.difference(hub, search).getbbox()
    require(changed and changed[2] - changed[0] > 400 and changed[3] - changed[1] > 140,
            "typing did not filter the native device list")
    return dict(search=True, focus_restored=True, retired=True, phone_invitation=True)


def validate_desktop_share(prompt, stats):
    """The compositor prompt, shortcuts and the non-modal stop control all fit."""
    require(prompt.size == PRIMARY, "unexpected desktop share output")
    area = ImageChops.difference(prompt.convert("RGB"), Image.new("RGB", PRIMARY, BLUE))
    # Ignore the pointer near the selected row. On this bar-free desktop
    # there should only be the expanded prompt above and strip below.
    top = area.crop((24, 0, 1024, 384)).getbbox()
    stop = area.crop((24, 512, 1024, 768)).getbbox()
    require(top and top[3] < 384 and top[3] - top[1] >= 260 and 520 <= top[2] - top[0] <= 960
            and abs((top[0] + top[2]) / 2 + 24 - 512) < 12,
            f"desktop approval is clipped or covered by the strip: {top}")
    # At scale 2 the 386x62 logical control has 32/80 physical px
    # right/bottom margins. Check its origin as well as its size.
    require(stop == (196, 52, 968, 176), f"stop sharing strip missing or misplaced: {stop}")
    require(stats["input_mode"] == "x11-keyboard-pointer"
            and stats["first_frame"]["source_dimensions"] == list(PRIMARY)
            and 0 < stats["acked"] <= stats["drawn"], "no controlled desktop frame acknowledged")
    return dict(fixed_desktop=True, drag_negotiated=True, frames=stats["acked"],
                pointer_stop=True, scale_percent=200)


def validate_desktop_readback(read):
    """Inspect copies into shared memory, independently of transmitted frames."""
    values = []
    for key in ("before", "after", "pointer", "restored"):
        reply = read("idle_" + key)
        require(reply["success"], "failed to query the compositor capture counters")
        values.append(reply["data"]["image_copy_fulfilled_total"])
    static, pointer, changed = [b - a for a, b in zip(values, values[1:])]
    require(1 <= static <= 4, f"expected only periodic refreshes while idle: {static}")
    require(0 <= pointer <= 5, f"independent cursor triggered desktop copies: {pointer}")
    require(changed >= 2, f"window changes missed: {changed}")
    for label, color in (("green", (32, 239, 32)), ("blue", BLUE)):
        pixel = read("idle_" + label)[-1]
        require(len(pixel) == 3 and max(abs(a - b) for a, b in zip(pixel, color)) < 20,
                f"stale desktop after {label} update: {pixel}")
    return dict(static_readbacks=static, cursor_motion_readbacks=pointer,
                changed_readbacks=changed, updated=True, restored=True)


def validate_host_cursor(read):
    """Wayland cursor-only changes must reach the X11 viewer over a static image."""
    intervals, frames = read("native_cursor_counts")
    require(intervals >= 8 and intervals > frames > 0,
            f"Wayland cursor waited for video: {intervals} intervals, {frames} images")
    for name, magenta in (("start", {0}), ("back", {1}), ("hide", set()),
                          ("to_lower", {3, 5, 7}), ("motion", {4})):
        colors = read(f"view_{name}")
        require(len(colors) == 9, f"missing samples for {name}")
        for i, pixel in enumerate(colors):
            expected = (255, 0, 255) if i in magenta else BLUE
            require(len(pixel) == 3 and max(abs(a - b) for a, b in zip(pixel, expected)) < 20,
                    f"wrong Wayland cursor or stale pixels at {name}[{i}]: {pixel}")
    return dict(cursor_intervals=intervals, video_frames=frames, motion=True,
                application_shape=True, offset=True, hidden=True)


def validate_remote_cursor(dest):
    """Track the visible remote sprite and absence of trails in real KMS output."""
    intervals, video = json.loads((dest / "cursor_counts.json").read_text())
    require(intervals >= 8 and intervals > video > 0,
            f"motion stalled behind one-FPS video: {intervals} cursor intervals, {video} images")
    samples = {"initial": (260, 194), "moved": (761, 570), "after": (620, 354), "shape": (506, 190)}
    for name, expected in {**samples, "hidden": None, "return": samples["initial"]}.items():
        with Image.open(dest / f"cursor_{name}.png") as frame:
            rgb = frame.convert("RGB")
            for point in samples.values():
                x, y = point
                # The controlled guest has a red root. Only the crosshair
                # or the arrow can occupy these areas, away from local UI.
                pixels = rgb.crop((x - 15, y - 15, x + 16, y + 16))
                xs = [u for v in range(pixels.height) for u in range(pixels.width)
                      if max(abs(a - b) for a, b in zip(pixels.getpixel((u, v)), (239, 32, 32))) > 65]
                require(len(xs) >= 8 if point == expected else not xs,
                        f"missing or stale cursor {name} at {point}: {len(xs)}")
                if xs:
                    # The X core font has a 10 px arrow and 16 px crosshair.
                    span = max(xs) - min(xs) + 1
                    require(5 <= span <= 11 if name == "shape" else 12 <= span <= 17,
                            f"unexpected {name} cursor width {span}")
    return dict(cursor_intervals=intervals, video_frames=video, motion=True, shape=True,
                hidden_outside_region=True, resumed=True)


def validate_remote_ssh(read):
    for mode in ("view", "control"):
        rgb = read(f"ssh_{mode}_pixel")
        require(len(rgb) == 3 and max(abs(a - b) for a, b in zip(rgb, BLUE)) < 16,
                f"SSH {mode} did not show the Wayland probe: {rgb}")
    keys = [row[3:] for row in read("ssh_events") if row[0] == "key" and row[3] not in ("29", "42")]
    require(keys == [["30", "Value(Pressed)"], ["30", "Value(Released)"]],
            f"expected a single key pair during approved SSH control: {keys}")
    return dict(withdrawn=True, declined=True, view_only=True, control=True, revoked=True)


def validate_remote(read):
    """Check actual viewer pixels and the receiving native surface's edges."""
    rgb = read("remote_pixel")
    require(len(rgb) == 3 and max(abs(a - b) for a, b in zip(rgb, [32, 32, 239])) < 16,
            f"viewer did not show the blue Wayland probe: {rgb}")
    events = read("remote_events")
    for kind, code in (("key", "30"), ("key", "48"), ("button", "272"), ("button", "273")):
        edges = [e[4] for e in events if len(e) == 5 and e[0] == kind and e[3] == code]
        require(edges == ["Value(Pressed)", "Value(Released)"], f"missing {kind} {code} pair: {edges}")
    positions = [(float(e[1]), float(e[2])) for e in events if e[0] == "motion"]
    for x, y in ((640, 480), (768, 576)):
        require(any(abs(x - a) < 4 and abs(y - b) < 4 for a, b in positions), f"missing motion at {x},{y}")
    axes = [(e[1], float(e[2])) for e in events if e[0] == "axis"]
    require(any("Vertical" in axis and dy > 0 for axis, dy in axes), f"vertical wheel missing: {axes}")
    require(any("Horizontal" in axis and dx < 0 for axis, dx in axes), f"horizontal wheel missing: {axes}")
    require(not any(e[0] == "key" and e[3] == "88" for e in events), "local stop reached the app")
    phone = read("phone_events")
    for kind, code in (("key", "30"), ("button", "272")):
        edges = [e[4] for e in phone if len(e) == 5 and e[0] == kind and e[3] == code]
        require(edges == ["Value(Pressed)", "Value(Released)"], f"phone {kind} {code} pair: {edges}")
    require(phone.count(["phone_text"]) == 1, "missing or duplicate phone Unicode commit")
    reverse = read("reverse_events")
    for kind, code in (("Key", "38"), ("Key", "54"), ("Button", "5"), ("Button", "1")):
        actual = [event for event, detail in reverse if event.startswith(kind) and detail == code]
        expected = [kind + "Press", kind + "Release"] * (2 if code == "1" else 1)
        require(actual == expected, f"Wayland viewer lost {kind} {code}: {actual}")
    require(not any(event.startswith("Key") and code in ("56", "96") for event, code in reverse),
            "viewer sent the local escape or a key typed after release")
    edge = [row for row in read("edge_events") if row[1] not in ("37", "133")]
    click = [["ButtonPress", "1"], ["ButtonRelease", "1"]]
    require(edge == click + [["KeyPress", "38"], ["KeyRelease", "38"]] + click + [
        ["ButtonPress", "1"], ["KeyPress", "40"], ["KeyRelease", "40"], ["ButtonRelease", "1"],
        ["KeyPress", "54"], ["KeyRelease", "54"]],
        f"unexpected click-edge drag order or hover input: {edge}")
    returned = read("x_drop_events")
    require(returned == [["start"], ["target_ready"], ["drop_at", "1120", "412"], ["drop_received"]],
            f"expected one staged Wayland copy at the X11 viewer's physical release: {returned}")
    drop = read("drop_events")
    require(len(drop) == 4 and drop[:2] == [["start"], ["target_ready"]]
            and len(drop[2]) == 3 and drop[2][0] == "drop_at" and drop[3] == ["drop_received"]
            and abs(int(drop[2][1]) - 640) <= 12 and abs(int(drop[2][2]) - 480) <= 12,
            f"expected one verified file copy near the root center: {drop}")
    return dict(rgb=rgb, motion=positions, scroll=axes, keyboard=True, drag=True, clipboard_text=True,
                ssh_wayland_host=validate_remote_ssh(read),
                clipboard_images=True, clipboard_files=True, revoked_on_vt_switch=True,
                x11_viewer_drop=returned[2][1:],
                native_viewer=dict(keyboard=True, mouse=True, clipboard_text=True, escape=True,
                                   clipboard_restrictions=True, edge_drag=True, hover_reentry=True,
                                   file_drop=drop[2][1:]),
                phone=dict(jpeg=True, tap=True, key=True, unicode=True, clipboard_text=True),
                declined=True, revoked_before_admission=True, held_key_released=True)


def validate_keyboard(read):
    """Prove both the WM action and the key stream received by the application."""
    for label, active in (("overview_open", True), ("overview_cancelled", False),
                          ("chord_open", True), ("chord_confirmed", False)):
        response = read(label)
        require(response["success"] and response["data"]["overview"] is active,
                f"{label} missing overview transition")
    events = read("keyboard_events")
    require(not any(e and e[0] == "button" for e in events), "client received a click through the overview")
    require(all(len(e) == 5 and e[0] == "key" for e in events), "invalid keyboard trace")
    keys = [(int(e[3]), e[4]) for e in events]
    # The client gets X before the grab and B after it. Ctrl and Alt are
    # already held when the opening Tab press transfers control to policy.
    def pair(code):
        return [(code, "Value(Pressed)"), (code, "Value(Released)")]

    require(keys[:2] == pair(45) and keys[-2:] == pair(48), "missing before/after client keys")
    middle = keys[2:-2]
    require(len(middle) == 4 and all([row for row in middle if row[0] == code] == pair(code)
                                    for code in (29, 56)),
            f"unbalanced modifiers or leaked overview/chord key: {middle}")
    return {"overview_cancelled": True, "chord_confirmed": True, "client_edges": len(keys)}


def validate_switching(read):
    """Confirm actual focus commits while the pointer is over a client."""
    opened = read("switch_open")
    require(opened["success"] and opened["data"]["window_switcher"] is True,
            "Alt+Tab did not remain open while Alt was held")
    baseline = None
    focused = []
    for label in ("focus_before", "focus_wheel", "focus_alt", "focus_reverse"):
        reply = read(label)
        rows = reply["data"]
        ids = {w["id"] for w in rows}
        selected = [w["id"] for w in rows if w["is_focused"]]
        if baseline is None:
            baseline = ids
        require(reply["success"] and len(rows) == len(ids) == 3 and ids == baseline
                and len(selected) == 1, f"{label} needs three live clients and one focus")
        focused.append(selected[0])
    # The wheel selects another window. Forward returns to the previous
    # focus, then reverse must choose the untouched (oldest) third window.
    require(focused[0] == focused[2] and len(set(focused)) == 3,
            f"wheel, Alt release or reverse switch did not move focus: {focused}")
    return {"focused_windows": focused}


def validate_drag(read):
    """Correlate single-motion grabs with committed policy and client state."""
    def window(label):
        reply = read(label)
        rows = [w for w in reply["data"] if w["name"] == "JwmDrag"]
        require(reply["success"] and len(rows) == 1, f"{label} missing drag target")
        win = rows[0]
        require(win["is_floating"] and win["is_focused"] and not win["is_drag_floating"]
                and all(win[k] == win["float_rect"][k] for k in ("x", "y", "w", "h")),
                f"{label} floating geometry was not committed")
        return win

    before, resized, moved = map(window, ("drag_before", "drag_resized", "drag_moved"))
    require(before["id"] == resized["id"] == moved["id"], "different drag target")
    for origin, size, shrink, shift in (("x", "w", 138, -93), ("y", "h", 84, -65)):
        # Virtio tablet positions are quantized to 15 bits.
        require(abs(resized[origin] - before[origin] - shrink) <= 1
                and resized[origin] + resized[size] == before[origin] + before[size],
                f"resize lost motion or displaced the opposite edge on {origin}")
        require(abs(moved[origin] - resized[origin] - shift) <= 1 and moved[size] == resized[size],
                f"move lost motion or changed the size on {origin}")
    events = read("drag_events")
    buttons = [(int(e[3]), e[4]) for e in events if e[0] == "button"]
    require(buttons == [(272, "Value(Pressed)"), (272, "Value(Released)")],
            f"drag buttons leaked or normal click lost: {buttons}")
    require(["commit", str(resized["w"]), str(resized["h"])] in events,
            "native client did not commit the resized buffer")
    return {"resized": resized["float_rect"], "moved": moved["float_rect"]}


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
    last_flip = {row["output_name"]: row["last_vblank_monotonic_ms"]
                 for row in status["presentation_timing"]["outputs"]}
    for row in delivery:
        last = row["last_success"]
        if row["output_name"] in disabled:
            require(row["participating"] is False and last is None,
                    f"{label} inactive output still reports color delivery")
            continue
        # A previous SDR frame can have the same transfer and signaling.
        # The latest confirmed delivery must be for this head's own flip.
        presented = last.get("presented_at_monotonic_ms") if last else None
        require(row["participating"] is True and last is not None
                and presented is not None and presented > 0 and presented == last_flip[row["output_name"]]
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
                        ("scanout_buffer_path", "scanout_fourcc", "scanout_modifier", "scanout_sync")),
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


def validate_scanout_devices(status, label, rows, disabled=(), cards=(0, 1)):
    """Compare compositor routing with the devices assigned by the guest."""
    refusals = status["color_management"]["session_policy"]["hdr_enable_refusals"]
    require(sorted(r["output"] for r in refusals) == [r["output_name"] for r in rows],
            f"{label} stale HDR outputs")
    for i, row in enumerate(rows):
        name = row["output_name"]
        path = row.get("scanout_buffer_path")
        routes = ("prime", "cpu_copy") if i else ("local",)
        require(row["render_device"] == "/dev/dri/card0" and row["scanout_device"] == f"/dev/dri/card{cards[i]}"
                and (path in routes or (name in disabled and path is None)),
                f"{label} invalid scanout route on {name}")
        # These guests draw the compositor desktop. A direct client's
        # acquire signal cannot account for that framebuffer.
        if name not in disabled:
            allowed = {"local": (None,), "cpu_copy": ("cpu_copy",),
                       "prime": ("render_complete", "in_fence_fd")}
            require(row.get("scanout_sync") in allowed[path],
                    f"{label} invalid scanout synchronization on {name}")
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


def validate_prime(lines, label, size, scanout, slot="0000:00:02.0"):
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
                and buffers[i + 1:i + 3] == ["Attached Devices:", slot]):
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


def validate_head(label, head, mon, identity, rate, pos, size, scale):
    x, y = pos
    w, h = size
    mhz = head["refresh_mhz"]
    require(head["identity"]["connector"] == head["name"]
            and (head["id"], head["identity"]["stable_key"]) == identity
            == (mon["output_id"], mon["connector"]), f"{label} stale identity on {head['name']}")
    require(mhz == rate == mon["refresh_mhz"]
            and head["refresh_rate_hz"] == mhz / 1000,
            f"{label} changed refresh or units on {head['name']}")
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
            x, y, scale = (0, 0, 1.0)
            if i == 1:
                x, y, scale = (1024, 0, 1.0) if label == "initial" else (0, 768, 1.25)
            validate_head(label, head, mon, identities[head["name"]], rates[head["name"]], (x, y),
                          size if i else PRIMARY, scale)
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


def validate_cursor(pixels, name, position, *, background=BACKGROUND):
    expected = Image.new("RGB", pixels.size, background)
    box = ImageChops.difference(pixels, expected).getbbox()
    if position is None:
        require(box is None, f"{name} stale cursor after crossing")
        return
    x, y = position
    require(box and abs(box[0] - x) <= 1 and abs(box[1] - y) <= 1
            and 4 <= box[2] - box[0] <= 48 and 4 <= box[3] - box[1] <= 48,
            f"{name} missing cursor at {x},{y}, non-background bounds {box}")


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
            if label in ("lower", "upper"):
                # QMP normalizes against 2304x768. The vertical desktop
                # spans 1280x1536 with the lower head starting at y=768.
                pos = (500, 472) if suffix else (128, 640)
                validate_cursor(pixels, name, pos if bool(suffix) == (label == "lower") else None)
            elif suffix:
                expected = Image.new("RGB", size, BACKGROUND)
                require(ImageChops.difference(pixels, expected).getbbox() is None,
                        f"{name} secondary did not show the desktop")
            else:
                colors = dict((color, count) for count, color in pixels.getcolors(size[0] * size[1]))
                require(colors.get(BACKGROUND, 0) >= size[0] * size[1] * .99,
                        f"{name} missing primary desktop")


def triple_size(label, card):
    if card == 1:
        return (1280, 720) if label == "initial" else SECONDARY
    return PRIMARY


def validate_triple_pixels(out):
    for label, (target, x, y) in TRIPLE_CURSOR.items():
        for card in triple_cards(label):
            name = label + HEAD_SUFFIX[card]
            with Image.open(out / (name + ".png")) as png:
                require(png.size == triple_size(label, card), f"{name} unexpected display size")
                validate_cursor(png.convert("RGB"), name, (x, y) if card == target else None)


def validate_triple(read):
    """One compositor drives three devices through a modeset and middle-card removal."""
    connectors = read("connectors")
    require(len(connectors) == 3 and connectors[0] == "card0-Virtual-1"
            and re.fullmatch(r"card1-Virtual-[1-9][0-9]*", connectors[1])
            and connectors[2] == "card2-VGA-1", f"unexpected connectors {connectors}")
    names = ["Virtual-1", *connectors[1:]]
    routes = dict(zip(names, ("local", "cpu_copy", "prime")))
    initial = read("initial")["wayland_status"]
    session = initial["presentation_timing"]["session_started_ns"]
    identities = {h["name"]: (h["id"], h["identity"]["stable_key"]) for h in initial["outputs"]}
    require(len({i for i, _ in identities.values()}) == len({k for _, k in identities.values()}) == 3,
            "duplicated desktop output identity")
    generations, completed, imported, repolls = {}, {}, {}, {}
    previous = {}
    previous_target = None
    for label, (target, _, _) in TRIPLE_CURSOR.items():
        status = read(label)["wayland_status"]
        timing = status["presentation_timing"]
        require(timing["mixed_refresh_enabled"] and timing["session_started_ns"] == session,
                f"{label} restarted KMS or disabled mixed refresh")
        cards = triple_cards(label)
        active = [names[i] for i in cards]
        rows = delivered_rows(status, label, active)
        validate_fixed_rate_sdr(status, label, active)
        validate_scanout_devices(status, label, rows, cards=cards)
        response = read("monitors_" + label)
        monitors = sorted(response["data"], key=lambda mon: mon["name"])
        require(response["success"] and [m["name"] for m in monitors] == active, f"{label} stale WM outputs")
        rates = [74993, 74998 if label == "initial" else 59870, 60004]
        heads = sorted(status["outputs"], key=lambda head: head["name"])
        generations[label] = {r["output_name"]: r["output_generation"] for r in rows}
        completed[label] = {r["output_name"]: r["flips"]["completed"] for r in rows}
        repolls[label] = {r["output_name"]: r["flips"].get("watchdog_repolls", 0) for r in rows}
        for i, row, head, mon in zip(cards, rows, heads, monitors):
            name = names[i]
            size = triple_size(label, i)
            validate_head(label, head, mon, identities[name], rates[i], ((0, 1024, 2304)[i], 0), size, 1.0)
            require(row["scanout_buffer_path"] == routes[name], f"{label} wrong buffer path on {name}")
            if i == 2:
                imported[label] = validate_prime(read("prime_" + label), label, size, row, "0000:00:03.0")
            else:
                state = read(f"prime_{i}_{label}")
                require("active=1" in state and "allocated by = jwm" in state
                        and f"size[0]={size[0]}x{size[1]}" in state
                        and [s for s in state if s.startswith("imported=")] == ["imported=no"]
                        and row.get("scanout_fourcc") == "XR24" and row.get("scanout_modifier", 0) == 0
                        and any(s.startswith("format=XR24 ") for s in state) and "modifier=0x0" in state,
                        f"{label} expected local XR24 storage on {name}")
            # The reattached middle card has fresh counters. The left and
            # right cards must keep theirs even when the row indices change.
            if name in previous:
                old = previous[name]
                require(old["output_generation"] == row["output_generation"], f"{label} replaced {name}")
                # Both endpoints are idle. Each intervening submission can
                # account for at most one extra dispatch on its own output.
                extra = repolls[label][name] - old["flips"].get("watchdog_repolls", 0)
                require(0 <= extra <= row["flips"]["queued"] - old["flips"]["queued"],
                        f"{label} inconsistent watchdog dispatches on {name}")
                changed = label == "arranged" and i == 1
                require(row["flips"]["modesets"] == old["flips"]["modesets"] + int(changed),
                        f"{label} unexpected modeset on {name}")
                progressed = changed or (target != previous_target and i in (target, previous_target))
                require(completed[label][name] >= old["flips"]["completed"] + int(progressed),
                        f"{label} missing flip on {name}")
        previous = dict(zip(active, rows))
        previous_target = target
    require(len(set(generations["initial"].values())) == 3
            and generations["reattached"][names[1]] not in generations["initial"].values(),
            "reused output generation")
    return {"session_started_ns": session, "scanout_paths": routes, "generations": generations,
            "completed": completed, "watchdog_repolls": repolls,
            "imported_framebuffers": imported, "passed": True}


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
            ("unplugged", (800, 600), None), ("plugged", (800, 600), SECONDARY),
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
                solid("recovery_" + label + "-second", BACKGROUND, SECONDARY)
    return {"refresh_mhz": refresh, "motion": read("motion")["outputs"],
            "keyboard": validate_keyboard(read), "drag": validate_drag(read),
            "switching": validate_switching(read),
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
    parser.add_argument("--topology", choices=("single", "dual", "both", "recovery", "multi-gpu", "prime", "triple", "remote", "remote-dual", "remote-pair", "remote-resize"),
                        default="both")
    parser.add_argument("--accel", choices=("kvm", "tcg"), default="kvm")
    parser.add_argument("--remote-audio", action="store_true",
                        help="test desktop sound with private PulseAudio null sinks in remote-pair")
    args = parser.parse_args()
    if args.remote_audio and args.topology != "remote-pair":
        parser.error("--remote-audio requires --topology remote-pair")
    prime = args.topology == "prime"
    triple = args.topology == "triple"
    multi_gpu = args.topology == "multi-gpu" or prime or triple
    recovery = args.topology == "recovery" or multi_gpu
    require(platform.machine() == "x86_64", "this test needs an x86-64 host")
    if args.accel == "tcg":
        require(recovery, "TCG supports only recovery, multi-gpu, prime and triple topologies")
    else:
        require(os.access("/dev/kvm", os.R_OK | os.W_OK), "KVM unavailable")
    require(re.fullmatch(r"[a-zA-Z0-9._+-]+", args.kernel_release), "invalid kernel release")
    kernel_root = args.kernel_root.resolve()
    kernel = kernel_root / ("boot/vmlinuz-" + args.kernel_release)
    require(os.access(kernel, os.R_OK), f"select a readable --kernel-release, cannot read {kernel}")
    prefix = args.tools_prefix.resolve()
    qemu = prefix / "usr/bin/qemu-system-x86_64"
    cirrus_rom = None
    if prime or triple:
        cirrus_rom = next((p for p in (prefix / "usr/share/seabios/vgabios-cirrus.bin",
                                       prefix / "usr/share/qemu/vgabios-cirrus.bin") if p.is_file()), None)
        require(cirrus_rom, "the Cirrus fixture needs vgabios-cirrus.bin from SeaBIOS")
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
                        args.topology, *(["--remote-audio"] if args.remote_audio else [])],
                       check=True, cwd=work, env=build_env)
        save(out / "inputs.json", {"kernel": args.kernel_release, "gpu": "virtio-gpu-pci", "accel": args.accel,
             "gpu_count": 3 if triple else 2 if multi_gpu else 1,
             **({"aux_gpu": "cirrus-vga"} if prime else {}),
             **({"aux_gpu": "virtio-gpu-pci", "third_gpu": "cirrus-vga"} if triple else {}),
             "sha256": {p.name: digest(p) for p in (kernel, qemu, GUEST / "build.sh", GUEST / "init",
                        Path(__file__), *[work / "root/bin" / name for name in programs], cirrus_rom,
                        *([GUEST / "remote-audio", GUEST / "remote-audio.c", work / "root/usr/bin/pulseaudio"]
                          if args.remote_audio else []),
                        *([GUEST / "remote", GUEST / "remote-dual", GUEST / "remote-pair", GUEST / "remote-resize", work / "root/usr/bin/jwm-remote"]
                           if args.topology.startswith("remote") else [])) if p}})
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
                print(f"Booting {topology} virtual KMS fixture", flush=True)
                dest = out / topology
                if topology == "remote-pair":
                    boot_remote_pair(qemu, firmware, kernel, env, work, dest, args.accel)
                    summary[topology] = validate_remote_pair(dest)
                    if args.remote_audio:
                        summary[topology]["audio"] = validate_remote_audio(dest)
                    print(f"{topology} virtual KMS passed", flush=True)
                    continue
                boot(qemu, firmware, kernel, env, work, dest, topology, args.accel, cirrus_rom)
                if topology == "remote-dual":
                    # Moving to the second output dims the primary window.
                    # Compare against its actual scanout, away from the cursor.
                    with Image.open(dest / "remote_second_cursor.png") as frame:
                        inactive = frame.convert("RGB").getpixel((200, 380))
                        require(inactive[2] >= 150 and max(inactive[:2]) < 60, "missing primary window")
                    with Image.open(dest / "remote_second_cursor-second.png") as frame:
                        validate_cursor(frame.convert("RGB").crop((560, 304, 720, 464)),
                                        "remote second output", (80, 80))
                    def read_dual(key):
                        return json.loads((dest / (key + ".json")).read_text())
                    summary[topology] = validate_remote_dual(read_dual, inactive)
                    summary[topology]["prompts"] = {
                        side: validate_remote_prompt(dest, side) for side in ("left", "right", "unplugged")}
                    summary[topology]["mixed"] = validate_mixed_desktop(read_dual, dest)
                    summary[topology]["damage"] = validate_mixed_damage(read_dual)
                    summary[topology]["scaled"] = [
                        validate_scaled_desktop(read_dual, dest, 125),
                        validate_scaled_desktop(read_dual, dest, 200)]
                    summary[topology]["portrait"] = validate_portrait_desktop(read_dual, dest)
                elif topology == "remote-resize":
                    def read_resize(key):
                        return json.loads((dest / (key + ".json")).read_text())
                    summary[topology] = validate_remote_resize(read_resize)
                    for backend, sizes in summary[topology].items():
                        sizes["control_clicks"] = validate_live_viewer_control(read_resize, backend)
                        for stage in ("portrait", "portrait150", "controlled"):
                            with Image.open(dest / f"viewer_{backend}_{stage}.png") as frame:
                                validate_portrait_viewer(frame, backend, sizes["portrait_frame"])
                elif topology == "remote":
                    for launch in ("viewer", "profile", "ssh_viewer"):
                        with Image.open(dest / f"remote_{launch}.png") as frame:
                            # The previous grab leaves the local cursor at (180, 276).
                            rgb = frame.convert("RGB")
                            for sample in ((220, 315), (700, 200), (435, 455), (750, 580)):
                                red = rgb.getpixel(sample)
                                require(max(abs(a - b) for a, b in zip(red, [239, 32, 32])) < 18,
                                        f"native {launch} missing X11 root at {sample}: {red}")
                    summary[topology] = validate_remote(lambda key: json.loads((dest / (key + ".json")).read_text()))
                    summary[topology]["hub"] = validate_remote_hub(dest)
                    with Image.open(dest / "sharing_request.png") as prompt:
                        summary[topology]["sharing"] = validate_desktop_share(
                            prompt, json.loads((dest / "sharing_acks.json").read_text()))
                    summary[topology]["cursor"] = validate_remote_cursor(dest)
                    summary[topology]["host_cursor"] = validate_host_cursor(
                        lambda key: json.loads((dest / (key + ".json")).read_text()))
                    summary[topology]["idle"] = validate_desktop_readback(
                        lambda key: json.loads((dest / (key + ".json")).read_text()))
                    summary[topology]["recovery"] = validate_remote_recovery(
                        lambda key: json.loads((dest / (key + ".json")).read_text()), dest)
                    summary[topology]["control_retry"] = validate_control_retry(
                        lambda key: json.loads((dest / (key + ".json")).read_text()), dest)
                    summary[topology]["native_launch"] = dict(profile=True, ssh_loopback_fixture=True)
                elif triple:
                    validate_triple_pixels(dest)
                    summary[topology] = validate_triple(lambda key: json.loads((dest / (key + ".json")).read_text()))
                elif recovery:
                    validate_recovery_pixels(dest, multi_gpu, prime=prime)
                    summary[topology] = validate_recovery(
                        lambda key: json.loads((dest / (key + ".json")).read_text()), multi_gpu, prime=prime)
                else:
                    summary[topology] = validate(dest, topology == "dual")
                print(f"{topology} virtual KMS passed", flush=True)
            save(out / "summary.json", summary)


if __name__ == "__main__":
    main()
