#!/usr/bin/python3
"""Same-run, instrumented exact revision comparison on private X11/AT-SPI.

No artificial query holds. Time from latest editable-text input to the correct
selected, showing and sensitive result. Reject any trial without real SQLite
overlap; do not silently retry or discard it.
"""
import argparse
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import tempfile
import time

from query_pair_receipt import parse_trace, summarize, validate_overlap
from unchanged_scan_pressure import catalog_digest, invoke, seed


def seed_catalog(binary, candidate, work):
    work.mkdir()
    _, database, target = seed(binary, work, 100_000)
    with sqlite3.connect(database) as connection:
        connection.execute("UPDATE tracks SET title=title||' catalog' WHERE path<>?", (str(target),))
        first = connection.execute("SELECT id,identity FROM tracks WHERE path<>? ORDER BY id LIMIT 1",
                                   (str(target),)).fetchone()
        connection.execute("INSERT INTO queue_items(track_id,identity) VALUES (?,?)", first)
    broad = invoke(binary, database, "search", "Fixture")
    rare = invoke(binary, database, "search", "Pressure Target")
    assert len(broad) == 50 and len(rare) == 1 and rare[0]["path"] == str(target)
    assert invoke(candidate, database, "search", "Fixture") == broad
    assert invoke(candidate, database, "search", "Pressure Target") == rare
    pressure = invoke(binary, database, "search", "catalog")
    assert len(pressure) == 50 and invoke(candidate, database, "search", "catalog") == pressure
    assert len({row["title"] for row in broad}) == 50
    (work / "oracle.json").write_text(json.dumps({
        "normal_titles": [row["title"] for row in broad],
        "rare_title": rare[0]["title"], "rare_path": rare[0]["path"],
        "digest": catalog_digest(database),
    }))


def trial(binary, fixture, variant, receipt):
    import pyatspi
    from gi.repository import Gio, GLib

    oracle = json.loads((fixture / "oracle.json").read_text())
    with tempfile.TemporaryDirectory(prefix="jwm-query-pair-") as temporary:
        work = Path(temporary)
        directory = work / "state/jwm/music"
        directory.mkdir(mode=0o700, parents=True)
        database = directory / "library.sqlite3"
        with sqlite3.connect(fixture / "library.sqlite3") as source, sqlite3.connect(database) as dest:
            source.backup(dest)
        assert catalog_digest(database) == oracle["digest"]
        runtime = work / "runtime"
        runtime.mkdir(mode=0o700)
        env = {**os.environ, "XDG_STATE_HOME": str(work / "state"),
               "XDG_RUNTIME_DIR": str(runtime), "XDG_CONFIG_HOME": str(work / "config"),
               "XDG_CACHE_HOME": str(work / "cache"), "GIO_USE_VFS": "local",
               "GTK_USE_PORTAL": "0", "GDK_BACKEND": "x11", "GTK_A11Y": "atspi",
               "GSK_RENDERER": "cairo", "NO_AT_BRIDGE": "0",
               "GST_PLUGIN_FEATURE_RANK": "pulsesink:0,alsasink:0,osssink:0,oss4sink:0,jackaudiosink:0,openalsink:0,decklinkaudiosink:0"}
        for key in ("PULSE_SERVER", "PIPEWIRE_REMOTE", "WAYLAND_DISPLAY", "WAYLAND_SOCKET"):
            env.pop(key, None)
        logpath = receipt.with_suffix(".log")
        with logpath.open("x") as log:
            process = subprocess.Popen([str(binary)], env=env, stdout=log, stderr=log)

            def records():
                raw = logpath.read_text(errors="replace")
                return parse_trace(raw.split("\n")[:-1])

            def nodes():
                desktop = pyatspi.Registry.getDesktop(0)
                todo = []
                for index in range(desktop.childCount):
                    app = desktop[index]
                    if app.get_process_id() == process.pid:
                        todo.append(app)
                found = []
                while todo and len(found) < 1000:
                    node = todo.pop()
                    found.append(node)
                    todo.extend(node[i] for i in range(min(node.childCount, 100)))
                return found

            def wait(predicate, seconds=12, sleep=.005):
                until = time.monotonic() + seconds
                while time.monotonic() < until:
                    assert process.poll() is None, "Music exited"
                    try:
                        value = predicate()
                        if value:
                            return value
                    except (GLib.Error, AttributeError, IndexError, sqlite3.OperationalError):
                        pass
                    time.sleep(sleep)
                raise AssertionError("expected native state not reached; inspect " + str(logpath))

            def entry():
                return next((n for n in nodes() if n.getRoleName() == "entry"
                             and n.name == "Search music"), None)

            def library():
                return next((n for n in nodes() if n.getRoleName() == "list"
                             and n.name == "Library"), None)

            def actionable(expected):
                listing = library()
                if (listing is None or not listing.getState().contains(pyatspi.STATE_SENSITIVE)
                        or listing.childCount != len(expected)):
                    return False
                if not listing[0].getState().contains(pyatspi.STATE_SELECTED):
                    return False
                if not listing[0][0].getState().contains(pyatspi.STATE_SHOWING):
                    return False
                return all(listing[i].childCount == 1
                           and listing[i][0].name.split("\n", 1)[0] == title
                           for i, title in enumerate(expected))

            def queue():
                with sqlite3.connect(database, timeout=.05) as connection:
                    connection.execute("BEGIN")
                    return (connection.execute(
                        "SELECT q.id,t.path,q.identity=t.identity FROM queue_items q "
                        "JOIN tracks t ON t.id=q.track_id ORDER BY q.id").fetchall(),
                            connection.execute("SELECT cursor FROM queue_state").fetchone())

            def edit(value):
                start = time.monotonic_ns()
                assert search.queryEditableText().setTextContents(value)
                text = search.queryText()
                assert text.getText(0, text.characterCount) == value
                return start

            def latest_requested():
                return next((generation for kind, generation in reversed(records())
                             if kind == "requested"), None)

            bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
            try:
                search = wait(entry)
                rare = [oracle["rare_title"]]
                edit("Pressure Target")
                wait(lambda: actionable(rare))
                initial_queue = queue()
                assert len(initial_queue[0]) == 1 and initial_queue[0][0][2] == 1
                # Normal cold broad query is a separate control. The pressure
                # query uses a different FTS term, avoiding cached results.
                start = edit("Fixture")
                wait(lambda: actionable(oracle["normal_titles"]))
                normal_ms = (time.monotonic_ns() - start) / 1e6
                edit("NoMatchingUniqueMusicQuery")
                wait(lambda: (listing := library()) is not None and listing.childCount == 0
                     and listing.getState().contains(pyatspi.STATE_SENSITIVE))
                edit("catalog")
                broad = latest_requested()
                assert broad is not None
                wait(lambda: ("vm", broad) in records(), sleep=.001)
                assert latest_requested() == broad, "unexpected generation before latest input"
                assert ("finish", broad) not in records(), "broad query completed before latest input"
                latest_input = edit("Pressure Target")
                latest = latest_requested()
                assert latest is not None and latest > broad
                wait(lambda: actionable(rare))
                superseded_ms = (time.monotonic_ns() - latest_input) / 1e6
                wait(lambda: ("rendered", latest) in records())
                events = records()
                validate_overlap(events, broad, latest)
                assert queue() == initial_queue
                # Real X11 keyboard action must enqueue exactly that latest row.
                windows = subprocess.check_output(["xdotool", "search", "--onlyvisible", "--all", "--pid",
                                                   str(process.pid), "--name", "^JWM Music$"],
                                                  text=True, timeout=5).splitlines()
                assert len(windows) == 1
                subprocess.run(["xdotool", "windowfocus", "--sync", windows[0], "key",
                                "--clearmodifiers", "ctrl+Return"], check=True, timeout=5)
                def added():
                    rows, cursor = queue()
                    return (len(rows) == 2 and rows[:1] == initial_queue[0]
                            and rows[-1][1:] == (oracle["rare_path"], 1)
                            and cursor == initial_queue[1])
                wait(added)
                assert catalog_digest(database) == oracle["digest"]
                bus.call_sync("org.mpris.MediaPlayer2.jwm_music", "/org/mpris/MediaPlayer2",
                              "org.mpris.MediaPlayer2", "Quit", None, None,
                              Gio.DBusCallFlags.NONE, 3000, None)
                assert process.wait(timeout=8) == 0
                assert added() and catalog_digest(database) == oracle["digest"]
                result = dict(variant=variant, tracks=100_000, normal_ms=normal_ms,
                              superseded_ms=superseded_ms, broad=broad, latest=latest,
                              queue_exact=True, catalog_exact=True,
                              catalog_sha256=oracle["digest"], normal_rows=50, latest_rows=1,
                              initial_queue_id=initial_queue[0][0][0], added_queue_id=queue()[0][-1][0],
                              cursor=initial_queue[1][0], events=events)
                with receipt.open("x") as output:
                    output.write(json.dumps(result, indent=2) + "\n")
                print(json.dumps({k: v for k, v in result.items() if k != "events"}), flush=True)
            finally:
                if process.poll() is None:
                    process.terminate()
                    try:
                        process.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        process.kill()
                        process.wait(timeout=5)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="action", required=True)
    setup = sub.add_parser("seed")
    setup.add_argument("binary", type=Path)
    setup.add_argument("candidate", type=Path)
    setup.add_argument("fixture", type=Path)
    run = sub.add_parser("trial")
    run.add_argument("binary", type=Path)
    run.add_argument("fixture", type=Path)
    run.add_argument("variant", choices=("baseline", "candidate"))
    run.add_argument("receipt", type=Path)
    summary = sub.add_parser("summary")
    summary.add_argument("receipts", nargs="+", type=Path)
    args = parser.parse_args()
    if args.action == "seed":
        seed_catalog(args.binary, args.candidate, args.fixture)
    elif args.action == "trial":
        trial(args.binary, args.fixture, args.variant, args.receipt)
    else:
        print(json.dumps(summarize([json.loads(p.read_text()) for p in args.receipts]), indent=2))
