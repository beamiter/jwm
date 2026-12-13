#!/usr/bin/env python3
"""Drive only a self-created mouse inside the disposable test runner."""
import os
from pathlib import Path
import re
import select
import socket
import struct
import sys
import time
from evdev import UInput, ecodes as E

control, ready, uid, gid = sys.argv[1:]
uid, gid = int(uid), int(gid)
assert os.geteuid() == 0 and os.environ.get("RUNNER_ENVIRONMENT") == "github-hosted"
assert os.environ["JWM_DIAGNOSTIC_HOST_MNT"] != os.readlink("/proc/self/ns/mnt")
assert uid > 0 and gid > 0
with UInput({E.EV_KEY: [E.BTN_LEFT], E.EV_REL: [E.REL_X, E.REL_Y, E.REL_WHEEL, E.REL_WHEEL_HI_RES]},
            name=f"JWM-private-glass-mouse-{os.getpid()}", bustype=E.BUS_USB) as device:
    assert device.device, "uinput did not acquire its event node"
    node = device.device.path
    assert re.fullmatch(r"/dev/input/event\d+", node), node
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as listener:
        listener.bind(control)
        os.chown(control, 0, gid)
        os.chmod(control, 0o660)
        listener.listen(1)
        Path(ready).write_text(node + "\n")
        while True:
            peer, _ = listener.accept()
            with peer:
                _pid, caller, _gid = struct.unpack("3i", peer.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
                if caller != uid:
                    continue
                peer.settimeout(3)
                with peer.makefile("rb") as stream:
                    request = stream.readline(80).decode("ascii").split()
                if len(request) == 3 and request[0] == "move":
                    x, y = map(int, request[1:])
                    assert abs(x) <= 240 and abs(y) <= 240
                    device.write(E.EV_REL, E.REL_X, x)
                    device.write(E.EV_REL, E.REL_Y, y)
                    device.syn()
                elif request in (["wheel", "1"], ["wheel", "-1"]):
                    ev = device.device
                    while ev.read_one() is not None:
                        pass
                    units = int(request[1])
                    device.write(E.EV_REL, E.REL_WHEEL, units)
                    device.write(E.EV_REL, E.REL_WHEEL_HI_RES, units * 120)
                    device.syn()
                    received = {}
                    deadline = time.monotonic() + 1.0
                    while time.monotonic() < deadline and len(received) < 2:
                        readable, _, _ = select.select([ev], [], [], max(0, deadline-time.monotonic()))
                        if not readable:
                            continue
                        for event in ev.read():
                            if event.type == E.EV_REL and event.code in (E.REL_WHEEL, E.REL_WHEEL_HI_RES):
                                received[event.code] = event.value
                    assert received == {E.REL_WHEEL: units, E.REL_WHEEL_HI_RES: units*120}, received
                    print(f"owned-wheel-event discrete={units} hires={units*120}", flush=True)
                elif request in (["press"], ["release"]):
                    value = int(request == ["press"])
                    device.write(E.EV_KEY, E.BTN_LEFT, value)
                    device.syn()
                    print(f"owned-left-event value={value}", flush=True)
                elif request == ["click"]:
                    for value in (1, 0):
                        device.write(E.EV_KEY, E.BTN_LEFT, value)
                        device.syn()
                        time.sleep(.05)
                else:
                    raise ValueError(f"not a supported fixture input: {request!r}")
                peer.sendall(b"ok\n")
