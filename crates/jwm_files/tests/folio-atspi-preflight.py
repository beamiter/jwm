#!/usr/bin/env python3
"""Collect only pinned Folio's accessible state in a private X11 smoke."""
import argparse
import json
from pathlib import Path
import time

import gi

gi.require_version("Atspi", "2.0")
from gi.repository import Atspi, GLib  # noqa: E402


def try_read(read, default=None):
    try:
        return read()
    except GLib.Error:
        return default


def collect(app):
    seen = [0]

    def walk(node, ancestry=()):
        if node is None or seen[0] >= 2200 or len(ancestry) >= 26:
            return
        seen[0] += 1
        role = try_read(node.get_role_name, "")
        state = try_read(node.get_state_set)
        flags = ([name for kind, name in (
            (Atspi.StateType.VISIBLE, "visible"),
            (Atspi.StateType.SHOWING, "showing"),
            (Atspi.StateType.FOCUSED, "focused"),
            (Atspi.StateType.SELECTED, "selected"),
        ) if state.contains(kind)] if state is not None else [])
        name = try_read(node.get_name, "") or ""
        description = try_read(node.get_description, "") or ""
        yield {"ancestry": ancestry, "role": role, "name": name[:512],
               "description": description[:512], "flags": flags}
        for index in range(min(2200, try_read(node.get_child_count, 0))):
            child = try_read(lambda: node.get_child_at_index(index))
            yield from walk(child, ancestry + (index,))

    return list(walk(app)), seen[0] >= 2200


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("pid", type=int)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    Atspi.init()
    since = time.monotonic()
    app = None
    while app is None and time.monotonic() - since < 5:
        desktop = Atspi.get_desktop(0)
        if desktop:
            for index in range(try_read(desktop.get_child_count, 0)):
                candidate = try_read(lambda: desktop.get_child_at_index(index))
                if candidate and try_read(candidate.get_process_id) == args.pid:
                    app = candidate
                    break
        if app is None:
            time.sleep(.10)
    rows, truncated = collect(app) if app is not None else ([], False)
    result = {"schema": "folio-atspi-preflight-1", "expected_pid": args.pid,
              "app_found_by_pid": app is not None, "truncated": truncated, "nodes": rows}
    with args.output.open("x", encoding="utf-8") as stream:
        json.dump(result, stream, ensure_ascii=False, indent=2)
        stream.write("\n")
    print(f"Folio AT-SPI app_found={app is not None} nodes={len(rows)} truncated={truncated}")


if __name__ == "__main__":
    main()
