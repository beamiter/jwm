#!/usr/bin/env python3
"""Read-only, private-profile text handler used by the native search benchmark.

This program has no manifest/oracle input. Its receipt is derived exclusively
from the path delivered by the file manager (or pasted by the driver).
"""

import argparse
import hashlib
import json
import os
from pathlib import Path
import stat
import time
from urllib.parse import unquote, urlparse


TITLE = "JWM search benchmark viewer"


def local_path(value):
    if value.startswith("file:"):
        parsed = urlparse(value)
        if parsed.netloc not in ("", "localhost"):
            raise ValueError("non-local file URI")
        value = unquote(parsed.path)
    path = Path(value)
    if not path.is_absolute():
        raise ValueError("the selected path must be absolute")
    return path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("path", nargs="?")
    parser.add_argument("--events", type=Path,
                        default=os.environ.get("JWM_SEARCH_VIEWER_EVENTS"))
    parser.add_argument("--allowed-root", type=Path,
                        default=os.environ.get("JWM_SEARCH_CORPUS_PARENT"))
    args = parser.parse_args()
    profile = Path(os.environ["JWM_SEARCH_PROFILE_ROOT"]).resolve()
    output = Path(os.environ["JWM_SEARCH_OUTPUT_ROOT"]).resolve()
    if (os.environ.get("DISPLAY") != os.environ.get("JWM_SEARCH_PRIVATE_DISPLAY")
            or not os.environ.get("DBUS_SESSION_BUS_ADDRESS")
            or not Path(os.environ["HOME"]).resolve().is_relative_to(profile)
            or args.events is None or args.allowed_root is None
            or not args.events.resolve().is_relative_to(output)):
        raise SystemExit("refusing a non-private viewer session")

    import gi
    gi.require_version("Gtk", "3.0")
    gi.require_version("Gdk", "3.0")
    from gi.repository import Gdk, GLib, Gtk

    args.events.parent.mkdir(parents=True, exist_ok=True)
    window = Gtk.Window(title=TITLE)
    window.set_default_size(900, 330)
    column = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=16)
    column.set_border_width(20)
    entry = Gtk.Entry()
    entry.set_placeholder_text("Paste the copied result path and press Enter")
    entry.get_accessible().set_name("Selected result path")
    path_label = Gtk.Label(xalign=0)
    path_label.set_selectable(True)
    path_label.set_line_wrap(True)
    body_label = Gtk.Label(xalign=0, yalign=0)
    body_label.set_selectable(True)
    body_label.set_line_wrap(True)
    body_label.set_vexpand(True)
    column.pack_start(entry, False, False, 0)
    column.pack_start(path_label, False, False, 0)
    column.pack_start(body_label, True, True, 0)
    window.add(column)
    pending = []

    def record(event):
        event.update(pid=os.getpid(), monotonic_ns=time.monotonic_ns())
        with args.events.open("a", encoding="utf-8") as stream:
            stream.write(json.dumps(event, ensure_ascii=False) + "\n")

    def load(value):
        started = time.monotonic_ns()
        try:
            path = local_path(value)
            if not path.resolve().is_relative_to(args.allowed_root.resolve()):
                raise ValueError("selected path is outside the disposable fixture")
            fd = os.open(path, os.O_RDONLY | os.O_CLOEXEC | os.O_NOFOLLOW)
            with os.fdopen(fd, "rb") as stream:
                info = os.fstat(stream.fileno())
                if not stat.S_ISREG(info.st_mode) or info.st_size > 1024 * 1024:
                    raise ValueError("selected item is not a small regular text file")
                payload = stream.read(1024 * 1024 + 1)
            body = payload.decode("utf-8", errors="strict")
            path_label.set_text(str(path))
            body_label.set_text(body)
            entry.set_text(str(path))
            pending.append({"event": "visible-open", "opened_path": str(path),
                            "opened_sha256": hashlib.sha256(payload).hexdigest(),
                            "opened_content": body, "opened_bytes": len(payload),
                            "read_started_ns": started})
            window.queue_draw()
        except (ValueError, OSError, UnicodeError) as error:
            body_label.set_text("Open failed: " + str(error))
            record({"event": "open-failed", "reason": str(error), "requested": value})

    def after_paint(_clock):
        if pending:
            event = pending.pop(0)
            event.update(paint_boundary="gdk-frame-clock-after-paint",
                         after_paint_monotonic_ns=time.monotonic_ns())
            # This native frame-clock signal runs after painting and has no
            # cairo.Context argument or optional Python foreign converter.
            # The driver still independently verifies AT-SPI text and pixels.
            GLib.idle_add(lambda: (record(event), False)[1])

    def connect_frame_clock(widget):
        clock = widget.get_frame_clock()
        if clock is None:
            record({"event": "open-failed", "reason": "realized viewer has no native frame clock"})
            return
        clock.connect_after("after-paint", after_paint)

    def key(_window, event):
        if event.state & Gdk.ModifierType.CONTROL_MASK and event.keyval in (Gdk.KEY_w, Gdk.KEY_q):
            Gtk.main_quit()
            return True
        return False

    entry.connect("activate", lambda field: load(field.get_text()))
    window.connect_after("realize", connect_frame_clock)
    window.connect("key-press-event", key)
    window.connect("destroy", lambda *_: Gtk.main_quit())
    window.show_all()
    if args.path:
        load(args.path)
    else:
        entry.grab_focus()
    Gtk.main()


if __name__ == "__main__":
    main()
