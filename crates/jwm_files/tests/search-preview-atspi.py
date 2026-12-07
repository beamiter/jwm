#!/usr/bin/env python3
"""Independent AT-SPI observer for the private Files search preview fixture."""

import argparse
from collections import deque
import json
import os
import time

import gi


def positive_target():
    gi.require_version("Gtk", "4.0")
    from gi.repository import Gtk

    app = Gtk.Application(application_id="org.jwm.Files.StockTextControl")

    def activate(application):
        window = Gtk.ApplicationWindow(application=application, title="Files AT-SPI stock control")
        view = Gtk.TextView(editable=False)
        view.get_buffer().set_text("stock GtkTextView positive control")
        window.set_child(view)
        window.present()
        view.grab_focus()

    app.connect("activate", activate)
    return app.run([])


def descendants(root, budget=150):
    queue = deque([root])
    while queue and budget:
        current = queue.popleft()
        budget -= 1
        yield current
        for index in range(min(current.get_child_count(), budget)):
            child = current.get_child_at_index(index)
            if child is not None:
                queue.append(child)


def text_geometry(atspi, glib, iface):
    """Report a window-relative AT-SPI Text coordinate round trip."""
    try:
        coords = atspi.CoordType.WINDOW
        char = atspi.Text.get_character_extents(iface, 0, coords)
        span = atspi.Text.get_range_extents(iface, 0, 5, coords)

        def as_box(rect):
            if rect is None:
                return None
            return [rect.x, rect.y, rect.width, rect.height]

        first, five = as_box(char), as_box(span)
        if not (first and five and min(first[2:]) > 0 and min(five[2:]) > 0):
            return {"state": "non_positive_extents", "char": first, "range": five}
        x, y, w, h = first
        offset = atspi.Text.get_offset_at_point(iface, x + min(1, (w - 1) // 2),
                                                y + h // 2, coords)
        return {
            "state": "valid" if offset == 0 else "offset_mismatch",
            "char": first, "range": five, "offset": offset, "coord_type": "window",
        }
    except glib.Error as exc:
        return {"state": "geometry_call_error", "error": str(exc)}


def inspect(atspi, pid, mode, path, line):
    desktop = atspi.get_desktop(0)
    if desktop is None:
        return None
    for index in range(desktop.get_child_count()):
        app = desktop.get_child_at_index(index)
        if app is None or app.get_process_id() != pid:
            continue
        for item in descendants(app):
            if not item.get_state_set().contains(atspi.StateType.FOCUSED):
                continue
            name = item.get_name()
            if mode in ("row_before", "row_after"):
                if name == path and any(
                    node.get_name() == path for node in descendants(item, 10) if node != item
                ):
                    return {"name": name, "focused_row_path": path}
                continue
            text = item.get_text_iface()
            if text is None:
                continue
            # PyGObject returns an Accessible wrapper whose deprecated
            # get_text() shadows the Text interface method of the same name.
            count = atspi.Text.get_character_count(text)
            first = atspi.Text.get_text(text, 0, min(count, 160)).split("\n", 1)[0] if count else ""
            if (mode == "preview_loading" and count != 0) or first != line:
                continue
            description = item.get_description()
            if mode == "control" or (name == f"只读文本预览：{path}" and "Esc" in (description or "")):
                receipt = {"name": name, "description": description, "first_line": first}
                if mode in ("control", "preview") and os.getenv("JWM_FILES_ATSPI_GEOMETRY") == "1":
                    from gi.repository import GLib

                    if count < 5:
                        raise ValueError("geometry fixture requires five visible characters")
                    receipt["geometry"] = text_geometry(atspi, GLib, text)
                return receipt
    return None


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("mode", choices=["target", "control", "preview", "preview_loading", "row_before", "row_after"])
    parser.add_argument("pid", type=int, nargs="?")
    parser.add_argument("path", nargs="?", default="")
    parser.add_argument("line", nargs="?", default="")
    args = parser.parse_args()
    if args.mode == "target":
        return positive_target()
    if args.pid is None or args.pid <= 1:
        parser.error("the exact fixture PID is required")

    gi.require_version("Atspi", "2.0")
    from gi.repository import Atspi, GLib

    if Atspi.init() != 0:
        raise SystemExit("AT-SPI transport could not initialize")
    Atspi.set_timeout(750, 1000)
    deadline = time.monotonic() + 5
    last_error = None
    while time.monotonic() < deadline:
        try:
            result = inspect(Atspi, args.pid, args.mode, args.path, args.line)
            if result is not None:
                print(json.dumps({"mode": args.mode, "pid": args.pid, **result}, ensure_ascii=False))
                return 0
        except GLib.Error as exc:
            last_error = str(exc)
        time.sleep(0.08)
    print(json.dumps({
        "mode": args.mode, "pid": args.pid, "expected_path": args.path,
        "outcome": "no matching focused AT-SPI object", "transport_error": last_error,
    }, ensure_ascii=False))
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
