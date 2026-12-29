#!/usr/bin/python3
"""Run in private dbus-run-session + Xvfb. See --help for the fixture scope.

Use the GTK Remove folder action, an independent WAL writer and an actual
queued WAV. AT-SPI receipts end at a showing, selected, actionable result.
MPRIS samples are transport observations, not PCM or display measurements.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import wave

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "crates/jwm_music/tests"))
from restart_receipt import snapshot
from unchanged_scan_pressure import identity, invoke

SERVICE = "org.mpris.MediaPlayer2.jwm_music"
PLAYER = "org.mpris.MediaPlayer2.Player"
NOW = time.monotonic_ns


class MissedOverlap(Exception):
    """Keep the receipt and reject this trial. Do not retry silently."""


def seed(binary, work, database, count, survivors):
    removed, kept = work / "a-remove", work / "z-keep"
    for root in (removed, kept):
        root.mkdir()
        invoke(binary, database, "add-root", root)
    assert invoke(binary, database, "roots") == [str(removed), str(kept)]
    target = kept / "source.wav"
    with wave.open(str(target), "wb") as audio:
        audio.setparams((1, 2, 8000, 0, "NONE", "not compressed"))
        audio.writeframes(bytes(8000 * 2 * 180))
    # Only the queued source is played. Other rows simulate prior observations
    # of missing files. Never change the product's per-scan entry budget.
    with closing(sqlite3.connect(database)) as db, db:
        assert db.execute("PRAGMA journal_mode").fetchone() == ("wal",)
        db.execute("PRAGMA foreign_keys=ON")
        drop, keep = [r[0] for r in db.execute("SELECT id FROM roots ORDER BY path")]
        insert = "INSERT INTO tracks(root_id,path,identity,title,duration,artist,album) VALUES(?,?,?,?,?,'','')"
        db.executemany(insert, (
            (drop, f"{removed}/{i}.wav", str(i), "Vanishingneedle" if not i else f"Bulk {i}", 1.)
            for i in range(count)
        ))
        db.executemany(insert, (
            (keep, f"{kept}/{i}.wav", str(i), f"Retained {i}", 1.)
            for i in range(survivors)
        ))
        db.execute(insert, (keep, str(target), identity(target), "Stabletone", 180.))
        db.execute(insert, (keep, str(kept / "observer.wav"), "synthetic", "Observerrow", 1.))
        db.executemany("INSERT INTO queue_items(track_id,identity) "
                       "SELECT id,identity FROM tracks WHERE path=?", [(str(target),)] * 512)
        assert db.execute("SELECT count(*) FROM tracks").fetchone() == (count + survivors + 2,)
    return removed, target


def queue(db):
    return db.execute("SELECT q.id,q.track_id,q.identity,t.path,t.identity FROM queue_items q "
                      "JOIN tracks t ON q.track_id=t.id ORDER BY q.id").fetchall()


def writer(database, removed, busy, events):
    # Probe only after dispatch. Record failed admission separately from the
    # timeout-backed wait, which includes SQLite's busy-handler backoff.
    with closing(sqlite3.connect(database, timeout=.015)) as db:
        db.execute("PRAGMA foreign_keys=ON")
        deadline = NOW() + 8_000_000_000
        while NOW() < deadline:
            try:
                db.execute("BEGIN IMMEDIATE")
            except sqlite3.OperationalError as exc:
                if exc.sqlite_errorcode != sqlite3.SQLITE_BUSY:
                    raise
                events["busy_ns"] = NOW()
                break
            db.rollback()
            time.sleep(.005)
        else:
            raise MissedOverlap("no observed writer contention")
        db.execute("PRAGMA busy_timeout=60000")
        events["request_ns"] = NOW()
        busy.set()
        db.execute("BEGIN IMMEDIATE")
        events["admitted_ns"] = NOW()
        if db.execute("SELECT 1 FROM roots WHERE path=?", (str(removed),)).fetchone():
            raise MissedOverlap("writer admitted before removal committed")
        assert db.execute("UPDATE tracks SET duration=2 WHERE title='Observerrow'").rowcount == 1
        db.commit()
        events["committed_ns"] = NOW()


def run(binaries, count, survivors, work, log, report):
    import pyatspi
    from gi.repository import Gio, GLib
    from gtk_controls import activate_button

    runtime = work / "runtime"
    runtime.mkdir(mode=0o700)
    database = work / "state/jwm/music/library.sqlite3"
    database.parent.mkdir(mode=0o700, parents=True)
    removed, target = seed(binaries / "jwm-music-library", work, database, count, survivors)
    env = {**os.environ, "XDG_RUNTIME_DIR": str(runtime), "XDG_STATE_HOME": str(work / "state"),
           "XDG_CONFIG_HOME": str(work / "config"), "XDG_CACHE_HOME": str(work / "cache"),
           "GIO_USE_VFS": "local", "GTK_USE_PORTAL": "0", "GDK_BACKEND": "x11",
           "GTK_A11Y": "atspi", "NO_AT_BRIDGE": "0", "GSK_RENDERER": "cairo",
           "GST_PLUGIN_FEATURE_RANK": "pulsesink:0,alsasink:0,osssink:0,oss4sink:0,jackaudiosink:0,openalsink:0,decklinkaudiosink:0"}
    for name in ("PULSE_SERVER", "PIPEWIRE_REMOTE", "WAYLAND_DISPLAY", "WAYLAND_SOCKET"):
        env.pop(name, None)
    bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)

    def launch():
        return subprocess.Popen([str(binaries / "jwm-music")], env=env, stdout=log, stderr=log)

    def owned_service():
        pid = bus.call_sync("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus",
                            "GetConnectionUnixProcessID", GLib.Variant("(s)", (SERVICE,)), None,
                            Gio.DBusCallFlags.NONE, 3000, None).unpack()[0]
        assert pid == process.pid, "use a private session bus"
        return True

    def call(interface, method, parameters=None):
        return bus.call_sync(SERVICE, "/org/mpris/MediaPlayer2", interface, method, parameters,
                             None, Gio.DBusCallFlags.NONE, 3000, None)

    def prop(name):
        return call("org.freedesktop.DBus.Properties", "Get",
                    GLib.Variant("(ss)", (PLAYER, name))).get_child_value(0).get_variant().unpack()

    def nodes():
        desktop = pyatspi.Registry.getDesktop(0)
        pending = [desktop[i] for i in range(desktop.childCount)
                   if desktop[i].get_process_id() == process.pid]
        while pending:
            node = pending.pop()
            yield node
            # Never walk 512 queue labels when searching for controls.
            if node.getRoleName() != "list":
                pending.extend(node[i] for i in range(node.childCount))

    def wait(check, seconds=12):
        deadline = NOW() + seconds * 10**9
        while NOW() < deadline:
            assert process.poll() is None, "Music exited"
            try:
                value = check()
                if value:
                    return value
            except (GLib.Error, AttributeError, IndexError):
                pass
            time.sleep(.005)
        raise AssertionError("native state not observed, see application log")

    def playing():
        return (prop("PlaybackStatus") == "Playing" and prop("Position") > 50_000
                and prop("Metadata").get("xesam:url") == target.as_uri())

    def edit(title):
        assert search.queryEditableText().setTextContents(title)
        text = search.queryText()
        assert text.getText(0, text.characterCount) == title

    def ready(title):
        if not listing.getState().contains(pyatspi.STATE_SENSITIVE):
            return False
        if not title:
            return listing.childCount == 0
        return (listing.childCount == 1 and listing[0].childCount == 1
                and listing[0].getState().contains(pyatspi.STATE_SELECTED)
                and listing[0][0].getState().contains(pyatspi.STATE_SHOWING)
                and listing[0][0].name.startswith(title + "\n"))

    def marked_queue():
        return any(n.getRoleName() == "list" and n.childCount == 512
                   and n[0].getState().contains(pyatspi.STATE_SELECTED)
                   and n[0][0].getState().contains(pyatspi.STATE_SHOWING)
                   and n[0][0].name == "▶ Stabletone" for n in nodes())

    def check_saved(saved, state):
        assert saved["available"] and saved["count"] == 512
        assert saved["cursor"] == saved["checkpoint_id"] == initial[0][0]
        assert saved["epoch"] == saved["checkpoint_epoch"] == before["epoch"] > 0
        assert saved["state"] == state and saved["position_us"] > 0

    def sample():
        started = NOW()
        meta = prop("Metadata")
        assert meta["xesam:url"] == target.as_uri() and meta["mpris:trackid"] == track
        assert prop("PlaybackStatus") == "Playing"
        position = prop("Position")
        samples.append(dict(start_ns=started, end_ns=NOW(), position_us=position))
        assert position > 0 and (len(samples) == 1 or position >= samples[-2]["position_us"])

    def quit_music():
        call("org.mpris.MediaPlayer2", "Quit")
        assert process.wait(timeout=8) == 0

    with closing(sqlite3.connect(database, timeout=.05)) as db:
        initial = queue(db)
        assert len(initial) == 512 and all(row[2:] == (identity(target), str(target), identity(target))
                                          for row in initial)
        process = launch()
        try:
            wait(owned_service)
            search = wait(lambda: next((n for n in nodes() if n.getRoleName() == "entry"
                                        and n.name == "Search music"), None))
            listing = wait(lambda: next((n for n in nodes() if n.getRoleName() == "list"
                                         and n.name == "Library"), None))
            edit("Stabletone")
            wait(lambda: ready("Stabletone"))
            wait(lambda: any(n.getRoleName() == "list" and n.childCount == 512 for n in nodes()))
            activate_button("Play queue", nodes, wait, process.pid)
            wait(playing)
            wait(marked_queue)
            track = prop("Metadata")["mpris:trackid"]
            wait(lambda: snapshot(database, target).get("state") == "Playing")
            before = report["before"] = snapshot(database, target)
            check_saved(before, "Playing")
            samples = report["mpris"] = []
            events = report["writer"] = {}
            busy = threading.Event()
            with ThreadPoolExecutor(max_workers=1) as pool:
                sample()
                report["remove_input_ns"] = NOW()
                activate_button("Remove folder", nodes, wait, process.pid)
                future = pool.submit(writer, database, removed, busy, events)
                wait(lambda: busy.is_set() or future.done())
                if future.done():
                    future.result()
                    raise MissedOverlap("writer already finished before input")

                def still_removing():
                    if future.done():
                        future.result()
                        raise MissedOverlap("writer finished during observation")
                    if not db.execute("SELECT 1 FROM roots WHERE path=?", (str(removed),)).fetchone():
                        raise MissedOverlap("root already removed during observation")
                    return True

                sample()
                start = report["edit_ns"] = NOW()
                edit("Vanishingneedle")
                wait(lambda: still_removing() and ready("Vanishingneedle"))
                report["actionable_ms"] = (NOW() - start) / 1e6

                def advancing():
                    sample()
                    return still_removing() and samples[-1]["position_us"] > samples[1]["position_us"]

                wait(advancing)
                while not future.done():
                    time.sleep(.025)
                    sample()
                future.result()
                report["writer_wait_ms"] = (events["admitted_ns"] - events["request_ns"]) / 1e6
            wait(lambda: ready(None))
            report["empty_observed_ns"] = NOW()
            sample()
            edit("Stabletone")
            wait(lambda: ready("Stabletone"))
            wait(marked_queue)
            assert queue(db) == initial
            assert db.execute("SELECT count(*) FROM tracks").fetchone() == (survivors + 2,)
            assert db.execute("SELECT duration FROM tracks WHERE path=?",
                              (str(target.with_name("observer.wav")),)).fetchone() == (2.,)
            assert db.execute("SELECT count(*) FROM search WHERE search MATCH 'title:Retained'").fetchone() == (survivors,)
            assert not db.execute("SELECT rowid FROM search WHERE search MATCH 'Vanishingneedle'").fetchall()
            assert not db.execute("PRAGMA foreign_key_check").fetchall()
            wait(lambda: (snapshot(database, target).get("position_us") or 0) > samples[-1]["position_us"])
            sample()
            quit_music()
            closed = report["closed"] = snapshot(database, target)
            check_saved(closed, "Playing")
            assert closed["position_us"] >= samples[-1]["position_us"] and queue(db) == initial
            process = launch()
            wait(owned_service)
            wait(lambda: prop("PlaybackStatus") == "Paused"
                 and prop("Metadata").get("xesam:url") == target.as_uri()
                 and abs(prop("Position") - closed["position_us"]) < 300_000)
            wait(lambda: snapshot(database, target).get("state") == "Paused")
            wait(marked_queue)
            quit_music()
            reopened = report["reopened"] = snapshot(database, target)
            check_saved(reopened, "Paused")
            assert queue(db) == initial and abs(reopened["position_us"] - closed["position_us"]) < 300_000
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
    parser.add_argument("--bin-dir", type=Path, required=True)
    parser.add_argument("--tracks", type=int, choices=(100_000, 1_000_000), default=100_000,
                        help="total catalog rows. Million-row DB stress only")
    parser.add_argument("--layout", choices=("near-empty", "balanced"), default="near-empty",
                        help="retain two tracks or half the catalog")
    parser.add_argument("--receipt", type=Path, required=True, help="new JSON path, with companion .log")
    args = parser.parse_args()
    if not __debug__:
        parser.error("assertions must be enabled")
    retained = args.tracks // 2 if args.layout == "balanced" else 2
    removed = args.tracks - retained
    report = {"tracks": args.tracks, "layout": args.layout, "removed_fixture_rows": removed,
              "retained_rows": retained, "passed": False}
    with args.receipt.open("x") as out, args.receipt.with_suffix(".log").open("x") as log:
        try:
            with tempfile.TemporaryDirectory(prefix="jwm-catalog-gtk-") as temp:
                run(args.bin_dir.resolve(strict=True), removed, retained - 2, Path(temp).resolve(), log, report)
            report["passed"] = True
        except MissedOverlap as exc:
            report["invalid_overlap"] = str(exc)
            raise
        finally:
            json.dump(report, out, indent=2)
            out.write("\n")
