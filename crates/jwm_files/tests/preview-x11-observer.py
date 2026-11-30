#!/usr/bin/env python3
"""Record server-side evidence on the pilot's private X11 display, outside its input loop.

Usage: preview-x11-observer.py OUTPUT [READY_FILE]. SIGTERM drains and closes
the context. A ready file means RECORD StartOfData was received. A completed
footer is required for coverage. Device events have no recipient. GTK can use
XI2, so absence of a *core* delivered key or focus event is inconclusive.
"""

import argparse
import json
import runpy
import signal
import struct
import sys
import time
from pathlib import Path


EVENT_NAMES = {
    2: "KeyPress", 3: "KeyRelease", 4: "ButtonPress", 5: "ButtonRelease",
    9: "FocusIn", 10: "FocusOut", 17: "DestroyNotify", 18: "UnmapNotify", 19: "MapNotify",
}
MAX_EVENTS = 65536


def decode(data, from_client, client, swapped):
    """Decode only the selected fixed X11 protocol records, honoring client byte order."""
    native = "<" if sys.byteorder == "little" else ">"
    wire = (">" if native == "<" else "<") if swapped else native
    offset = 0
    while offset < len(data):
        # RECORD timestamp prefixes are always in the observer's byte order.
        server_ms, = struct.unpack_from(native + "I", data, offset)
        offset += 4
        size = 12 if from_client else 32
        if len(data) - offset < size:
            raise ValueError("truncated RECORD element")
        packet = data[offset:offset + size]
        offset += size
        code = packet[0] & 127
        event = {"server_ms": server_ms, "client_base": client}
        if from_client:
            if code != 42 or struct.unpack_from(wire + "H", packet, 2)[0] != 3:
                raise ValueError("unexpected X11 request")
            window, event_ms = struct.unpack_from(wire + "II", packet, 4)
            event.update(event="SetInputFocus", source="request", window=window,
                         event_ms=event_ms, revert_to=packet[1])
        elif code == 1:  # GetInputFocus is the only selected reply.
            window, = struct.unpack_from(wire + "I", packet, 8)
            event.update(event="GetInputFocus", source="reply", window=window, revert_to=packet[1])
        else:
            event.update(event=EVENT_NAMES[code], source="delivered" if client else "device")
            if code in (2, 3, 4, 5):
                event.update(detail=packet[1], event_ms=struct.unpack_from(wire + "I", packet, 4)[0])
                if client:  # Window fields are undefined on a device event.
                    event["window"], = struct.unpack_from(wire + "I", packet, 12)
            elif code in (9, 10):
                event["window"], = struct.unpack_from(wire + "I", packet, 4)
                event.update(detail=packet[1], mode=packet[8])
            else:
                event["event_window"], event["window"] = struct.unpack_from(wire + "II", packet, 4)
        yield event


def record_events(display_name, emit, ready_file):
    from Xlib import display
    from Xlib.ext import record

    control = display.Display(display_name)
    stream = display.Display(display_name)
    try:
        version = control.record_get_version(1, 13)
        template = dict(core_requests=(0, 0), core_replies=(0, 0),
                        ext_requests=(0, 0, 0, 0), ext_replies=(0, 0, 0, 0),
                        delivered_events=(0, 0), device_events=(0, 0), errors=(0, 0),
                        client_started=False, client_died=False)
        ranges = [
            dict(template, core_requests=(42, 42), core_replies=(43, 43),
                 device_events=(2, 5), delivered_events=(2, 5)),
            dict(template, delivered_events=(9, 10)), dict(template, delivered_events=(17, 19)),
        ]
        flags = record.FromServerTime | record.FromClientTime
        context = control.record_create_context(flags, [record.AllClients], ranges)
        control.sync()  # Create before enabling on the separate stream connection.
        active = False
        stopping = False
        disable_sent = False
        ended = False
        total = 0

        def disable():
            nonlocal disable_sent
            if not disable_sent:
                disable_sent = True
                control.record_disable_context(context)
                control.flush()

        def stop(_signal, _frame):
            nonlocal stopping
            if not stopping:
                stopping = True
                if active:
                    disable()

        def receive(reply):
            nonlocal active, ended, total
            if reply.category == record.StartOfData:
                # The helper can be stopped during startup, before StartOfData.
                active = True
                if stopping:
                    disable()
                emit(event="observer", status="ready", protocol=[version.major_version, version.minor_version])
                if ready_file is not None:
                    ready_file.touch(exist_ok=False)
            elif reply.category == record.EndOfData:
                active = False
                ended = True
            elif reply.category in (record.FromServer, record.FromClient):
                mono_ns = time.monotonic_ns()  # Batch arrival, not event generation.
                for event in decode(reply.data, reply.category == record.FromClient,
                                    reply.id_base, reply.client_swapped):
                    total += 1
                    if total <= MAX_EVENTS:
                        emit(mono_ns=mono_ns, seq=total, **event)

        signal.signal(signal.SIGTERM, stop)
        signal.signal(signal.SIGINT, stop)
        stream.record_enable_context(context, receive)
        control.record_free_context(context)
        dropped = max(0, total - MAX_EVENTS)
        complete = ended and stopping and total > 0 and not dropped
        emit(event="observer", status="complete" if complete else "incomplete",
             observed=total, dropped=dropped, end_of_data=ended)
        return 0 if complete else 1
    finally:
        stream.close()
        control.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("ready_file", type=Path, nargs="?")
    args = parser.parse_args()
    with args.output.open("x", encoding="utf-8", buffering=1) as output:
        def emit(**fields):
            fields.setdefault("mono_ns", time.monotonic_ns())
            output.write(json.dumps(fields, separators=(",", ":")) + "\n")

        try:
            # Reuse the same local and loopback ownership rules as the input pilot.
            pilot = runpy.run_path(str(Path(__file__).with_name("preview-x11-pixel-pilot.py")))
            return record_events(pilot["private_display"](), emit, args.ready_file)
        except Exception as error:
            # The missing EndOfData/footer or this reason makes a gap explicit.
            emit(event="observer", status="unavailable", reason=type(error).__name__,
                 detail=str(error))
            return 1


if __name__ == "__main__":
    sys.exit(main())
