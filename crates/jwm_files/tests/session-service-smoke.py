#!/usr/bin/env python3
"""Verify JWM-session FileManager1 ownership on a private X11 bus."""
import ast
import os
from pathlib import Path
import re
import select
import shutil
import stat
import subprocess
import sys
import tempfile
import time
from xml.sax.saxutils import escape


ROOT = Path(__file__).resolve().parents[1]
NAME = "org.freedesktop.FileManager1"
OBJECT = "/org/freedesktop/FileManager1"
OWNER_SOURCE = r"""
#include <gio/gio.h>
#include <glib-unix.h>
#include <stdio.h>
#include <unistd.h>

static gboolean release_on_input(gint fd, GIOCondition condition, gpointer data)
{
    char value;
    (void)condition;
    if (read(fd, &value, 1) < 0)
        g_printerr("fixture release input could not be read\n");
    g_main_loop_quit(data);
    return G_SOURCE_REMOVE;
}

int main(void)
{
    g_autoptr(GError) error = NULL;
    g_autoptr(GDBusConnection) bus = g_bus_get_sync(G_BUS_TYPE_SESSION, NULL, &error);
    if (!bus) {
        g_printerr("fixture bus unavailable: %s\n", error->message);
        return 1;
    }
    /* DO_NOT_QUEUE without ALLOW_REPLACEMENT makes the existing owner fixed. */
    g_autoptr(GVariant) reply = g_dbus_connection_call_sync(
        bus, "org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus",
        "RequestName", g_variant_new("(su)", "org.freedesktop.FileManager1", 4u),
        G_VARIANT_TYPE("(u)"), G_DBUS_CALL_FLAGS_NONE, 3000, NULL, &error);
    guint result = 0;
    if (reply)
        g_variant_get(reply, "(u)", &result);
    if (!reply || result != 1u) {
        g_printerr("fixture did not acquire FileManager1\n");
        return 1;
    }
    g_autoptr(GMainLoop) loop = g_main_loop_new(NULL, FALSE);
    g_unix_fd_add(STDIN_FILENO, G_IO_IN | G_IO_HUP, release_on_input, loop);
    puts("ready");
    fflush(stdout);
    g_main_loop_run(loop);
    g_dbus_connection_close_sync(bus, NULL, NULL);
    return 0;
}
"""


def run(*args, timeout=8, check=True):
    result = subprocess.run(args, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                            text=True, encoding="utf-8", errors="replace",
                            timeout=timeout, check=False)
    if check and result.returncode:
        raise AssertionError(f"{args}: {result.stdout}\n{result.stderr}")
    return result


def bus(method, *args):
    return run("gdbus", "call", "--session", "--dest", "org.freedesktop.DBus",
               "--object-path", "/org/freedesktop/DBus", "--method",
               "org.freedesktop.DBus." + method, *args).stdout.strip()


def owner():
    result = run("gdbus", "call", "--session", "--dest", "org.freedesktop.DBus",
                 "--object-path", "/org/freedesktop/DBus", "--method",
                 "org.freedesktop.DBus.GetNameOwner", NAME, check=False)
    return ast.literal_eval(result.stdout.strip())[0] if result.returncode == 0 else None


def owner_pid(unique):
    result = bus("GetConnectionUnixProcessID", unique)
    match = re.fullmatch(r"\(uint32 (\d+),\)", result)
    assert match, result
    return int(match[1])


def wait(predicate, reason):
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(0.04)
    raise AssertionError("session FileManager1 timed out: " + reason)


def windows(pid):
    result = run("xdotool", "search", "--onlyvisible", "--pid", str(pid),
                 "--name", "^JWM Files", check=False)
    return result.stdout.splitlines() if result.returncode == 0 else []


def window_title(window):
    return run("xdotool", "getwindowname", window).stdout.rstrip("\n")


def stop(process):
    if process is not None and process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=3)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=3)


def ordinary_first(binary, root):
    folder = root / "ordinary-first folder"
    folder.mkdir(mode=0o700)
    regular = folder / "ordinary marker.txt"
    regular.write_bytes(b"ordinary-first marker\n")
    raw = folder / os.fsdecode(b".ordinary raw%\x83.txt")
    raw.write_bytes(b"ordinary-first exact raw marker\n")
    normal = watched = restarted = None
    with (root / "ordinary-first.log").open("wb") as log:
        try:
            assert owner() is None
            ordinary_env = os.environ.copy()
            ordinary_env.pop("XDG_CURRENT_DESKTOP", None)
            normal = subprocess.Popen([str(binary), "--", str(folder)],
                                      env=ordinary_env, stdin=subprocess.DEVNULL,
                                      stdout=log, stderr=log)
            visible = wait(lambda: windows(normal.pid), "the ordinary-first browser mapped")
            assert len(visible) == 1, visible
            window = visible[0]
            assert window_title(window) == f"JWM Files · {folder}"
            assert owner() is None, "an unattached ordinary browser claimed FileManager1"
            watched = subprocess.Popen(["sleep", "60"], stdin=subprocess.DEVNULL,
                                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

            def attach(session):
                run(str(binary), "--file-manager-service", "--jwm-session", str(session.pid))
                wait(lambda: owner() is not None and owner_pid(owner()) == normal.pid,
                     "the session request attached to the ordinary primary process")
                assert normal.poll() is None
                assert windows(normal.pid) == [window], "attaching a session opened a blank browser"
                assert int(run("xdotool", "getwindowpid", window).stdout.strip()) == normal.pid

            attach(watched)
            original_owner = owner()
            attach(watched)
            attach(watched)
            assert owner() == original_owner
            assert ast.literal_eval(bus("ListQueuedOwners", NAME))[0] == [original_owner]
            for item in (regular, raw):
                run("gdbus", "call", "--session", "--dest", NAME, "--object-path", OBJECT,
                    "--method", NAME + ".ShowItems", repr([item.as_uri()]), "")
                assert windows(normal.pid) == [window]
                assert window_title(window) == f"JWM Files · {folder}"
            watched.terminate()
            watched.wait(timeout=5)
            wait(lambda: owner() is None, "the ordinary primary released its expired session binding")
            assert normal.poll() is None
            assert windows(normal.pid) == [window]

            restarted = subprocess.Popen(["sleep", "60"], stdin=subprocess.DEVNULL,
                                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            attach(restarted)
            run("gdbus", "call", "--session", "--dest", NAME, "--object-path", OBJECT,
                "--method", NAME + ".ShowFolders", repr([folder.as_uri()]), "")
            assert windows(normal.pid) == [window]
            restarted.terminate()
            restarted.wait(timeout=5)
            wait(lambda: owner() is None, "the fresh watched session also released its binding")
            assert normal.poll() is None
            assert windows(normal.pid) == [window]
            assert regular.read_bytes() == b"ordinary-first marker\n"
            assert raw.read_bytes() == b"ordinary-first exact raw marker\n"
            print("JWM shared session browser: ordinary-first attachment reused its PID and XID without a blank window")
            print("JWM shared session browser: duplicate attachments and a fresh session lifetime kept one existing browser")
        finally:
            for process in (normal, watched, restarted):
                stop(process)


def inside(binary, root):
    os.umask(0o022)
    owner_source = root / "existing-owner.c"
    owner_source.write_text(OWNER_SOURCE)
    existing_binary = root / "existing-owner"
    flags = run("pkg-config", "--cflags", "--libs", "gio-2.0").stdout.split()
    run("cc", "-std=c11", "-Wall", "-Wextra", "-Werror", "-O2", str(owner_source),
        "-o", str(existing_binary), *flags)
    target = root / "reveal 资料 %"
    destination = root / "copied"
    target.mkdir(mode=0o700)
    destination.mkdir(mode=0o700)
    raw_name = b".hidden raw%\x80.txt"
    selected = target / os.fsdecode(raw_name)
    selected.write_bytes(b"exact session reveal selection\n")
    regular = target / "zz ordinary % 资料.txt"
    regular.write_bytes(b"ordinary reveal selection\n")
    busy_item = target / "zz busy reveal.txt"
    busy_item.write_bytes(b"busy-window reveal selection\n")
    grouped_regular = target / "zz grouped ordinary.txt"
    grouped_regular.write_bytes(b"same-parent ordinary group\n")
    grouped_raw = target / os.fsdecode(b".grouped raw%\x81.txt")
    grouped_raw.write_bytes(b"same-parent raw group\n")
    cross_item = target / "zz cross-parent requested.txt"
    cross_item.write_bytes(b"first parent cross-group\n")
    other_parent = root / "other reveal parent"
    other_parent.mkdir(mode=0o700)
    other_regular = other_parent / "zz other ordinary.txt"
    other_regular.write_bytes(b"second parent ordinary group\n")
    other_raw = other_parent / os.fsdecode(b".other raw%\x82.txt")
    other_raw.write_bytes(b"second parent raw group\n")
    for index in range(80):
        (target / f"a-decoy-{index:03}.txt").write_bytes(b"unselected decoy\n")
    expected_copy = destination / os.fsdecode(raw_name)

    previous = watched = files = None
    with (root / "files.log").open("wb") as files_log, (root / "existing-owner.log").open("wb") as previous_log:
        try:
            previous = subprocess.Popen([str(existing_binary)], stdin=subprocess.PIPE,
                                        stdout=subprocess.PIPE, stderr=previous_log)
            assert select.select([previous.stdout], [], [], 5)[0], "fixture owner did not become ready"
            assert previous.stdout.readline() == b"ready\n"
            previous_name = owner()
            assert previous_name and owner_pid(previous_name) == previous.pid
            watched = subprocess.Popen(["sleep", "60"], stdin=subprocess.DEVNULL,
                                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            files = subprocess.Popen(
                [str(binary), "--file-manager-service", "--jwm-session", str(watched.pid)],
                stdin=subprocess.DEVNULL, stdout=files_log, stderr=files_log,
            )

            def queued():
                assert previous.poll() is None, "Files terminated the existing file manager"
                assert files.poll() is None, "the session file manager exited while waiting"
                assert owner() == previous_name, "the session service replaced the existing owner"
                queued_names = ast.literal_eval(bus("ListQueuedOwners", NAME))[0]
                return any(name != previous_name and owner_pid(name) == files.pid for name in queued_names)

            wait(queued, "Files joined the existing owner's queue without replacing it")
            assert windows(files.pid) == [], "a session service opened a blank startup window"
            assert previous.poll() is None
            previous.stdin.write(b"release\n")
            previous.stdin.flush()
            assert previous.wait(timeout=5) == 0
            wait(lambda: owner() is not None and owner_pid(owner()) == files.pid,
                 "Files inherited the name after the old connection exited")
            assert windows(files.pid) == [], "ownership handoff opened an unsolicited browser"
            run("gdbus", "introspect", "--session", "--dest", NAME,
                "--object-path", OBJECT)
            def request_uris(method, uris, check=True):
                return run("gdbus", "call", "--session", "--dest", NAME,
                           "--object-path", OBJECT, "--method", NAME + "." + method,
                           repr(uris), "", check=check)

            def request(method, paths, check=True):
                return request_uris(method, [path.as_uri() for path in paths], check)

            def browsers():
                return {window for window in windows(files.pid)
                        if window_title(window).startswith("JWM Files · /")}

            def matching(path):
                return {window for window in browsers()
                        if window_title(window) == f"JWM Files · {path}"}

            def assert_pid(window):
                assert int(run("xdotool", "getwindowpid", window).stdout.strip()) == files.pid
                assert Path(f"/proc/{files.pid}/exe").resolve() == binary

            def properties():
                return {candidate for candidate in windows(files.pid)
                        if window_title(candidate) == "JWM Files · Properties"}

            def open_properties(items):
                before = properties()
                response = request("ShowItemProperties", items)
                assert response.stdout.strip() == "()"
                after = wait(lambda: properties() - before,
                             "one grouped native Properties panel mapped")
                assert len(after) == 1, after
                panel = next(iter(after))
                assert_pid(panel)
                assert properties() == before | {panel}
                assert browsers() == set(), "Properties opened an unsolicited browser"
                return panel

            # This name exists only as its original bytes, so metadata preflight
            # cannot succeed after a lossy UTF-8 conversion.
            open_properties([selected, selected])
            before_properties = properties()
            missing = target / "missing-properties-item.txt"
            for uris, error in (
                    ([], "org.freedesktop.DBus.Error.InvalidArgs"),
                    ([regular.as_uri(), "https://example.invalid/item"],
                     "org.freedesktop.DBus.Error.InvalidArgs"),
                    ([regular.as_uri()] * 9, "org.freedesktop.DBus.Error.InvalidArgs"),
                    ([regular.as_uri(), missing.as_uri()], "org.freedesktop.DBus.Error.Failed")):
                rejected = request_uris("ShowItemProperties", uris, check=False)
                assert rejected.returncode and error in rejected.stderr, rejected.stderr
                assert properties() == before_properties, "failed preflight opened a partial panel"
                assert browsers() == set()

            grouped_properties = [regular, selected]
            for index in range(6):
                item = target / f"properties-group-{index}.txt"
                item.write_bytes(b"grouped Properties fixture\n")
                grouped_properties.append(item)
            open_properties(grouped_properties)
            directory_link = root / "properties-directory-link"
            directory_link.symlink_to(root / "absent-directory-target", target_is_directory=True)
            # A dangling directory link must itself have readable metadata;
            # following its target would instead fail the whole request.
            open_properties([directory_link])
            open_properties([Path("/")])
            assert len(properties()) == 4
            at_property_capacity = properties()
            rejected = request("ShowItemProperties", [regular], check=False)
            assert rejected.returncode and "org.freedesktop.DBus.Error.LimitsExceeded" in rejected.stderr
            assert properties() == at_property_capacity
            assert browsers() == set()
            for panel in sorted(at_property_capacity):
                assert_pid(panel)
                run("xdotool", "windowfocus", "--sync", panel)
                # The app owns this shortcut; sibling controls and the lack
                # of a window manager do not affect how the panel is closed.
                run("xdotool", "key", "--clearmodifiers", "Escape")
                wait(lambda: panel not in properties(), "Escape closed its own Properties panel")
            assert windows(files.pid) == [], "Properties fixture left an unrelated window"
            assert b"GFileInfo created without standard::symlink-target" not in (
                root / "files.log"
            ).read_bytes(), "Properties queried a missing symlink target attribute"
            print("JWM session FileManager1: exact raw and eight-item grouped Properties deduplicated into one panel per request")
            print("JWM session FileManager1: invalid/missing Properties requests opened nothing; symlinks were not followed and four-panel capacity was atomic")

            request("ShowItems", [regular])
            visible = wait(lambda: windows(files.pid), "ShowItems mapped its requested folder")
            assert len(visible) == 1, visible
            window = visible[0]
            assert_pid(window)
            assert window_title(window) == f"JWM Files · {target}"
            run(str(binary), "--", str(destination))
            paste_window = next(iter(wait(lambda: matching(destination), "the separate paste window mapped")))
            assert paste_window != window
            assert_pid(paste_window)
            assert browsers() == {window, paste_window}

            expected_names = set()
            undo_vault = destination / ".jwm-files-copy-undo-v1"

            def assert_copy_outputs():
                # The durable copy path precreates this private Undo directory.
                # Everything else must be one of the exact requested payloads.
                expected = expected_names | {undo_vault.name}
                actual = lambda: {path.name for path in destination.iterdir()}
                wait(lambda: actual() == expected,
                     f"Copy/Paste retired staging and left only {expected!r}; saw {actual()!r}")
                metadata = undo_vault.lstat()
                assert stat.S_ISDIR(metadata.st_mode)
                assert stat.S_IMODE(metadata.st_mode) == 0o700
                assert metadata.st_uid == os.geteuid()
                assert not any(undo_vault.iterdir()), "Undo vault contains an unexpected payload"

            def prove_selection(source_window, *items):
                assert_pid(source_window)
                run("xdotool", "windowfocus", "--sync", source_window)
                run("xdotool", "key", "--clearmodifiers", "ctrl+c")
                run("xdotool", "windowfocus", "--sync", paste_window)
                run("xdotool", "key", "--clearmodifiers", "ctrl+v")
                for item in items:
                    copied = destination / item.name
                    wait(lambda: copied.exists() and copied.read_bytes() == item.read_bytes(),
                         "Copy/Paste proved the exact revealed selection " + repr(item.name))
                expected_names.update(item.name for item in items)
                assert_copy_outputs()
                # Give the ordinary completion receipt and directory refresh
                # time to commit before asking whether this window is idle.
                time.sleep(0.15)

            prove_selection(window, regular)
            inactive_current = root / "inactive-tab-current"
            inactive_current.mkdir(mode=0o700)
            current_marker = inactive_current / "inactive-current-selection.txt"
            current_marker.write_bytes(b"selection from the previously active tab\n")

            def visit_in_new_tab(folder):
                run("xdotool", "windowfocus", "--sync", window)
                run("xdotool", "key", "--clearmodifiers", "ctrl+t", "ctrl+l")
                run("xdotool", "type", "--clearmodifiers", str(folder))
                run("xdotool", "key", "--clearmodifiers", "Return")
                wait(lambda: window_title(window) == f"JWM Files · {folder}",
                     "the same window loaded its new native tab")

            def prove_fresh_tab_selection(item):
                copied = destination / item.name
                if copied.exists():
                    copied.unlink()
                expected_names.discard(item.name)
                prove_selection(window, item)

            visit_in_new_tab(inactive_current)
            run("xdotool", "key", "--clearmodifiers", "ctrl+a")
            prove_fresh_tab_selection(current_marker)
            for item in (selected, regular):
                request("ShowItems", [item])
                assert matching(target) == {window}, "inactive-tab reveal created a browser"
                assert browsers() == {window, paste_window}
                prove_fresh_tab_selection(item)
                run("xdotool", "windowfocus", "--sync", window)
                run("xdotool", "key", "--clearmodifiers", "ctrl+Page_Down")
                wait(lambda: window_title(window) == f"JWM Files · {inactive_current}",
                     "the previously active tab remained usable")
                prove_fresh_tab_selection(current_marker)
            # Leave a different known item on the clipboard. A failed Copy
            # after selection loss must not replay an earlier marker copy.
            request("ShowItems", [regular])
            run("xdotool", "windowfocus", "--sync", window)
            run("xdotool", "key", "--clearmodifiers", "ctrl+c", "ctrl+Page_Down")
            wait(lambda: window_title(window) == f"JWM Files · {inactive_current}",
                 "the active tab was restored before the missing-item request")
            absent_inactive = request("ShowItems", [target / "missing-inactive-item.txt"], check=False)
            assert absent_inactive.returncode and "Failed" in absent_inactive.stderr
            assert window_title(window) == f"JWM Files · {inactive_current}", \
                "a failed inactive reveal changed the active directory"
            assert browsers() == {window, paste_window}
            prove_fresh_tab_selection(current_marker)
            run("xdotool", "windowfocus", "--sync", window)
            run("xdotool", "key", "--clearmodifiers", "ctrl+w")
            wait(lambda: window_title(window) == f"JWM Files · {target}",
                 "closing the test's extra tab returned to the original folder")
            (destination / current_marker.name).unlink()
            expected_names.remove(current_marker.name)
            print("JWM session FileManager1: inactive native tabs reused the original XID while failed reveals preserved the active tab and selection")
            for _ in range(2):
                request("ShowItems", [destination / regular.name])
                assert matching(destination) == {paste_window}
                assert browsers() == {window, paste_window}
            request("ShowItems", [selected])
            assert matching(target) == {window}, "repeated same-folder reveal created another browser"
            assert browsers() == {window, paste_window}, "repeated reveal changed the browser XID set"
            prove_selection(window, selected)
            assert expected_copy.read_bytes() == selected.read_bytes()
            assert expected_names == {regular.name, selected.name}
            assert_copy_outputs()
            absent = request("ShowItems", [target / "missing-item.txt"], check=False)
            assert absent.returncode and "not found" in absent.stderr
            assert matching(target) == {window}, "a missing item opened another browser"
            request("ShowFolders", [destination])
            assert matching(destination) == {paste_window}
            assert browsers() == {window, paste_window}, "repeated folder open created another browser"

            request("ShowItems", [grouped_regular, grouped_raw])
            assert matching(target) == {window}
            assert browsers() == {window, paste_window}
            prove_selection(window, grouped_regular, grouped_raw)
            retained_copies = root / "previous-group-copies"
            retained_copies.mkdir(mode=0o700)
            for item in (grouped_regular, grouped_raw):
                (destination / item.name).rename(retained_copies / item.name)
            absent_group = request("ShowItems", [regular, target / "missing-group-item.txt"], check=False)
            assert absent_group.returncode and "Failed" in absent_group.stderr
            assert matching(target) == {window}
            prove_selection(window, grouped_regular, grouped_raw)

            # Both requested parents are already loaded in this same window.
            # One browser can satisfy only one group in a single request.
            visit_in_new_tab(other_parent)
            visit_in_new_tab(inactive_current)
            assert browsers() == {window, paste_window}
            request("ShowItems", [cross_item, other_regular, other_raw])
            other_window = next(iter(wait(lambda: matching(other_parent),
                                          "one requested window committed the second parent group")))
            assert_pid(other_window)
            assert matching(target) == {window}
            assert browsers() == {window, paste_window, other_window}
            prove_selection(window, cross_item)
            prove_selection(other_window, other_regular, other_raw)

            run("xdotool", "windowfocus", "--sync", window)
            run("xdotool", "key", "--clearmodifiers", "ctrl+shift+n")
            def naming_dialog():
                return next((candidate for candidate in windows(files.pid)
                             if window_title(candidate) == "JWM Files · New Folder"), None)
            modal = wait(naming_dialog, "the original reveal window entered its naming dialog")
            request("ShowItems", [busy_item])
            busy_window = next(iter(wait(lambda: matching(target) - {window},
                                        "a busy reveal window was preserved and another browser opened")))
            assert_pid(busy_window)
            assert busy_window != window
            assert naming_dialog() == modal, "external reveal dismissed the existing naming dialog"
            assert window_title(window) == f"JWM Files · {target}"
            assert browsers() == {window, paste_window, other_window, busy_window}
            run("xdotool", "windowfocus", "--sync", modal)
            run("xdotool", "key", "--clearmodifiers", "Escape")
            wait(lambda: naming_dialog() is None, "the test cancelled its own naming dialog")
            prove_selection(busy_window, busy_item)

            before_invalid = browsers()
            unopened = root / "invalid-request-parent"
            unopened.mkdir(mode=0o700)
            unopened_item = unopened / "would-have-opened.txt"
            unopened_item.write_bytes(b"invalid request must leave this parent unopened\n")
            invalid_requests = (
                [unopened_item.as_uri(), Path("/").as_uri()],
                [unopened_item.as_uri(), "file:///tmp/%GG"],
                [regular.as_uri()] * 129,
            )
            for uris in invalid_requests:
                invalid = request_uris("ShowItems", uris, check=False)
                assert invalid.returncode and "InvalidArgs" in invalid.stderr
                assert browsers() == before_invalid, "an invalid batch partially opened a browser"
                assert not matching(unopened)
            too_many_parents = []
            for index in range(9):
                parent = root / f"parent-limit-{index}"
                parent.mkdir(mode=0o700)
                item = parent / "requested.txt"
                item.write_bytes(b"parent bound sentinel\n")
                too_many_parents.append(item)
            invalid = request("ShowItems", too_many_parents, check=False)
            assert invalid.returncode and "InvalidArgs" in invalid.stderr
            assert browsers() == before_invalid

            for index in range(7 - len(browsers())):
                extra = root / f"window-cap-{index}"
                extra.mkdir(mode=0o700)
                request("ShowFolders", [extra])
                wait(lambda: matching(extra), "another bounded folder request committed")
            before_capacity = browsers()
            assert len(before_capacity) == 7
            capacity_items = []
            for index in range(2):
                parent = root / f"capacity-parent-{index}"
                parent.mkdir(mode=0o700)
                item = parent / "requested.txt"
                item.write_bytes(b"capacity must be checked before either parent opens\n")
                capacity_items.append(item)
            rejected_batch = request("ShowItems", capacity_items, check=False)
            assert rejected_batch.returncode and "LimitsExceeded" in rejected_batch.stderr
            assert browsers() == before_capacity, "capacity rejection opened only part of the parent batch"
            request("ShowFolders", [capacity_items[0].parent])
            wait(lambda: matching(capacity_items[0].parent), "the final available browser slot committed")
            at_capacity = browsers()
            assert len(at_capacity) == 8
            request("ShowFolders", [destination])
            assert browsers() == at_capacity, "an existing folder could not be reused at the window cap"
            request("ShowItems", [selected])
            assert browsers() == at_capacity, "an existing item folder could not be reused at the window cap"
            overflow = root / "window-cap-overflow"
            overflow.mkdir(mode=0o700)
            rejected = request("ShowFolders", [overflow], check=False)
            assert rejected.returncode and "LimitsExceeded" in rejected.stderr
            assert browsers() == at_capacity
            print("JWM session FileManager1: queued behind the existing non-replaceable owner and inherited its released connection")
            print("JWM session FileManager1: regular and hidden raw reveals reused the same PID and XID with exact selection")
            print("JWM shared session browser: an ordinary launch reused the service PID and its window handled repeated reveals")
            print("JWM session FileManager1: same-parent and cross-parent groups selected every exact native item")
            print("JWM session FileManager1: a missing group item restored the prior complete selection without a partial result")
            print("JWM session FileManager1: a busy naming dialog kept its window while another exact reveal opened")
            print("JWM session FileManager1: malformed, parent-bound and capacity failures opened no partial browser groups")
            print("JWM session FileManager1: matching folders reused at eight windows and only a new overflow was refused")

            watched.terminate()
            watched.wait(timeout=5)
            wait(lambda: owner() is None, "ending the watched session released FileManager1")
            assert files.poll() is None, "ending session ownership closed the user's visible Files window"
            assert browsers() == at_capacity
            assert window_title(window) == f"JWM Files · {target}"
            assert expected_copy.read_bytes() == b"exact session reveal selection\n"
            print("JWM session FileManager1: session exit released the bus name while retaining the user's existing windows")
        finally:
            if previous is not None and previous.poll() is None:
                previous.stdin.close()
                try:
                    previous.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    stop(previous)
            for process in (files, watched):
                stop(process)
    ordinary_first(binary, root)


def main():
    if len(sys.argv) == 4 and sys.argv[1] == "--inside":
        inside(Path(sys.argv[2]).resolve(strict=True), Path(sys.argv[3]))
        return
    if len(sys.argv) > 2:
        raise SystemExit("usage: session-service-smoke.py [/absolute/path/to/jwm-files]")
    binary = (Path(sys.argv[1]) if len(sys.argv) == 2 else ROOT / "target/debug/jwm-files").resolve(strict=True)
    for program in ("cc", "pkg-config", "gdbus", "dbus-run-session", "xvfb-run", "xdotool", "sleep"):
        if shutil.which(program) is None:
            raise SystemExit("missing native session-service test dependency " + program)
    with tempfile.TemporaryDirectory(prefix="jwm-files-session-service.") as directory:
        root = Path(directory)
        env = os.environ.copy()
        for key, leaf in (
            ("HOME", "home"), ("XDG_CONFIG_HOME", "config"), ("XDG_DATA_HOME", "data"),
            ("XDG_STATE_HOME", "state"), ("XDG_RUNTIME_DIR", "runtime"), ("XDG_CACHE_HOME", "cache"),
            ("XDG_CONFIG_DIRS", "system-config"), ("XDG_DATA_DIRS", "system-data"),
        ):
            (root / leaf).mkdir(mode=0o700)
            env[key] = str(root / leaf)
        (root / "system-data/mime").symlink_to("/usr/share/mime", target_is_directory=True)
        env.update(XDG_CURRENT_DESKTOP="jwm", DESKTOP_SESSION="jwm", XDG_SESSION_DESKTOP="jwm",
                   GDK_BACKEND="x11", GSK_RENDERER="cairo", GTK_A11Y="none", GTK_THEME="Adwaita",
                   GIO_USE_VFS="local", GIO_USE_VOLUME_MONITOR="unix", LANG="C.UTF-8", LC_ALL="C.UTF-8",
                   GSETTINGS_SCHEMA_DIR="/usr/share/glib-2.0/schemas")
        for key in ("DBUS_SESSION_BUS_ADDRESS", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "DESKTOP_STARTUP_ID"):
            env.pop(key, None)
        session = root / "session.conf"
        session.write_text(
            "<busconfig><type>session</type><listen>unix:tmpdir=/tmp</listen>"
            "<auth>EXTERNAL</auth><policy context='default'><allow own='*'/>"
            "<allow send_destination='*'/><allow receive_sender='*'/></policy>"
            "<servicedir>" + escape(str(root / "data/dbus-1/services")) + "</servicedir></busconfig>"
        )
        try:
            result = subprocess.run(
                ["dbus-run-session", "--config-file", str(session), "--", "xvfb-run", "-a", "-s",
                 "-screen 0 1280x800x24 -nolisten tcp -noreset", sys.executable,
                 str(Path(__file__).resolve()), "--inside", str(binary), str(root)],
                env=env, timeout=45, check=False,
            )
            if result.returncode:
                raise SystemExit(result.returncode)
        finally:
            for name in ("files.log", "existing-owner.log", "ordinary-first.log"):
                path = root / name
                if path.exists() and path.stat().st_size:
                    print(path.read_text(errors="replace")[-12000:], file=sys.stderr)


if __name__ == "__main__":
    main()
