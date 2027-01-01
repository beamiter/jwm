"""Isolated AT-SPI probe for Notes, with generated test notes only."""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time

import saturated_tags
import repeated_tags
import sparse_code_tags
import folded_tags

CONTROL = "JWM A11y positive control"
INITIAL = "JWM A11y A initial"
TARGET = "JWM A11y Z target"
SEARCH = "搜索备忘录"
EDITOR = "备忘录正文"
ACTION_NAMES = {"click", "activate", "press", "open", "do default"}


class ProbeError(Exception):
    pass


def wait(get, seconds):
    end = time.monotonic() + seconds
    while True:
        value = get()
        if value is not None and value is not False:
            return value
        if time.monotonic() >= end:
            return None
        time.sleep(.1)


class TreeTransition(ProbeError):
    """An AT-SPI object disappeared while traversing a changing tree."""


def children(node, fresh=False):
    count = node.get_child_count()
    if fresh and count == -1:
        raise TreeTransition("atspi-node-disappeared")
    if not 0 <= count <= 256:
        raise ProbeError("invalid-node-count")
    for index in range(count):
        child = node.get_child_at_index(index)
        if child is not None:
            yield child


def named_many(root, requested, fresh=False):
    """Inspect all requested controls in one traversal of the live tree."""
    todo = [] if root is None else [root]
    matches = {}
    seen = 0
    while todo:
        node = todo.pop()
        seen += 1
        if seen > 256:
            raise ProbeError("tree-too-large")
        if fresh:
            node.clear_cache()
        role = node.get_role()
        if any(role in roles for roles in requested.values()):
            label = node.get_name()
            if role in requested.get(label, ()):
                if label in matches:
                    raise ProbeError("ambiguous-control")
                matches[label] = node
        todo.extend(children(node, fresh=fresh))
    return matches


def named(root, label, roles, fresh=False):
    return named_many(root, {label: roles}, fresh).get(label)


def activate(node):
    api = node.get_action_iface()
    if api is None:
        return False
    count = api.get_n_actions()
    if not 0 <= count <= 16:
        raise ProbeError("invalid-action-count")
    indexes = [i for i in range(count)
               if api.get_action_name(i).casefold() in ACTION_NAMES]
    return len(indexes) == 1 and api.do_action(indexes[0])


def evaluate(atspi, gtk_pid, notes_pid, receipt, window, seconds, enable_reader=None,
             keyboard=None, initial_title=INITIAL):
    def application(pid):
        desktop = atspi.get_desktop(0)
        if desktop is None:
            raise ProbeError("desktop-unavailable")
        desktop.clear_cache()
        found = [a for a in children(desktop) if a.get_process_id() == pid]
        if len(found) > 1:
            raise ProbeError("ambiguous-application")
        if found:
            found[0].clear_cache()
            return found[0]
        return None

    roles = atspi.Role
    if receipt.exists():
        raise ProbeError("stale-positive-control-receipt")
    gtk = wait(lambda: named(application(gtk_pid), CONTROL, {roles.PUSH_BUTTON}), seconds)
    if gtk is None:
        raise ProbeError("gtk-positive-control-not-found")
    if not activate(gtk):
        raise ProbeError("gtk-positive-control-not-actionable")
    if not wait(lambda: receipt.exists() and receipt.read_text() == "activated\n", seconds):
        raise ProbeError("gtk-positive-control-action-not-observed")
    if enable_reader is not None:
        enable_reader()
    if not window(initial_title):
        raise ProbeError("initial-notes-window-not-ready")

    def current():
        if not window(initial_title):
            raise ProbeError("initial-notes-window-lost")
        return application(notes_pid)

    if wait(current, seconds) is None:
        return "notes-no-atspi-application-for-pid"

    if keyboard is not None:
        return keyboard(atspi, lambda: application(notes_pid), window)

    def controls():
        root = current()
        if root is None:
            raise ProbeError("atspi-application-lost")
        search = named(root, SEARCH, {roles.ENTRY, roles.TEXT})
        row = named(root, TARGET, {roles.PUSH_BUTTON, roles.LIST_ITEM})
        return row if search is not None else None

    row = wait(controls, seconds)
    if row is None:
        return "notes-atspi-controls-missing"
    if not activate(row):
        return "notes-result-not-actionable"

    def focused():
        if not window(TARGET):
            return False
        editor = named(application(notes_pid), EDITOR,
                       {roles.TEXT, roles.ENTRY, roles.DOCUMENT_TEXT})
        if editor is None:
            return False
        editor.clear_cache()
        return editor.get_state_set().contains(atspi.StateType.FOCUSED)

    if not wait(focused, seconds):
        return "notes-result-selection-or-focus-not-observed"
    return "notes-named-controls-action-and-focus-observed"


def gtk_control(receipt):
    import gi
    gi.require_version("Gtk", "3.0")
    from gi.repository import Gtk
    widget = Gtk.Window(title=CONTROL)
    button = Gtk.Button(label=CONTROL)
    button.connect("clicked", lambda _: receipt.write_text("activated\n"))
    widget.connect("destroy", Gtk.main_quit)
    widget.add(button)
    widget.show_all()
    Gtk.main()


def xdo(*args, env, timeout=3):
    return subprocess.run(["xdotool", *args], capture_output=True, text=True,
                          timeout=timeout, env=env)


def keyboard_results(atspi, current, window, send, transport_error):
    """Drive real keys. Use AT-SPI only as an observation channel."""
    roles = atspi.Role
    fields = {roles.ENTRY, roles.TEXT, roles.DOCUMENT_TEXT}
    buttons = {roles.PUSH_BUTTON, roles.LIST_ITEM}

    def result(index):
        return f"JWM Keys target {index:02}"

    def require(predicate, failure):
        if not wait(predicate, 5):
            raise ProbeError(failure)

    def tree(check):
        return conflict_tree_snapshot(current, check, transport_error)

    def focus(label, accepted):
        def sample(root):
            node = named(root, label, accepted, fresh=True)
            return node is not None and node.get_state_set().contains(atspi.StateType.FOCUSED)
        return tree(sample)

    def actionable(node):
        if node is None:
            return False
        api = node.get_action_iface()
        if api is None:
            return False
        count = api.get_n_actions()
        if not 0 <= count <= 16:
            raise ProbeError("invalid-action-count")
        return sum(api.get_action_name(i).casefold() in ACTION_NAMES
                   for i in range(count)) == 1

    require(lambda: focus(EDITOR, fields), "initial-editor-not-focused")
    if named(current(), result(23), buttons) is not None:
        raise ProbeError("last-result-initially-visible")
    send("key", "ctrl+f")
    require(lambda: focus(SEARCH, fields), "keyboard-search-not-focused")
    # Before typing, require the nonmatching result to exist as a Button.
    # The editor title alone and target 00 alone are not evidence that
    # the asynchronous filtered generation has finished publishing.
    require(lambda: tree(lambda root: actionable(named(root, INITIAL, buttons, fresh=True))),
            "keyboard-initial-result-not-actionable")
    send("type", "--", "JWM Keys")
    phase = "预览 · 正在核对…"
    requested = {INITIAL: buttons, result(0): buttons,
                 SEARCH: fields, phase: {roles.LABEL, roles.STATIC}}

    def settled(root):
        hits = named_many(root, requested, fresh=True)
        search = hits.get(SEARCH)
        return (INITIAL not in hits and phase not in hits
                and actionable(hits.get(result(0)))
                and search is not None
                and search.get_state_set().contains(atspi.StateType.FOCUSED))

    require(lambda: tree(settled), "keyboard-filtered-results-not-ready")
    print(json.dumps({"phase": "keyboard-filtered-results-ready",
                      "initial_button_absent": True, "target_00_actionable": True,
                      "search_focused": True, "preview_absent": True}))
    for key, index in (("Down", 0), ("Down", 1), ("Up", 0)):
        send("key", key)
        require(lambda: focus(result(index), buttons), f"keyboard-result-{index:02}-not-focused")
    if named(current(), result(23), buttons) is not None:
        raise ProbeError("last-result-visible-before-up-from-search")
    send("key", "Escape")
    require(lambda: window(INITIAL) and focus(EDITOR, fields), "escape-did-not-restore-editor")
    send("key", "ctrl+f")
    require(lambda: focus(SEARCH, fields), "keyboard-search-not-refocused")
    send("key", "Up")
    require(lambda: focus(result(23), buttons), "offscreen-last-result-not-revealed")
    send("key", "Return")
    require(lambda: window(result(23)) and focus(EDITOR, fields), "keyboard-result-not-opened")
    return "notes-keyboard-down-up-escape-reveal-and-enter-observed"


def clipped_gap(atspi, current, window, send, transport_error):
    """Use real XTEST input and exact note identities, not clipped hit height."""
    buttons = {atspi.Role.PUSH_BUTTON, atspi.Role.LIST_ITEM}
    second = "JWM Keys target 00"

    def bounds(title):
        def sample(root):
            node = named(root, title, buttons, fresh=True)
            if node is None:
                return None
            component = node.get_component_iface()
            if component is None:
                raise ProbeError("clipped-gap-component-unavailable")
            r = component.get_extents(atspi.CoordType.SCREEN)
            return r.x, r.y, r.width, r.height
        return conflict_tree_snapshot(current, sample, transport_error)

    # Winit's X11 XI2 implementation can deliver a line event for both
    # the press and release of a non-emulated wheel button. Observe the
    # settled displacement of an independently un-clipped fourth row.
    # Both 36 and 72 px produce a partial first visible row and a 4 px gap.
    titles = (INITIAL, second, "JWM Keys target 01", "JWM Keys target 02")
    initial = [wait(lambda title=title: bounds(title), 5) for title in titles]
    if any(rect is None for rect in initial):
        raise ProbeError("clipped-gap-initial-rows-missing")
    x, top, width, height = initial[0]
    if (width < 20 or height != 44
            or any(rect != (x, top + i * 48, width, 44)
                   for i, rect in enumerate(initial))):
        raise ProbeError("clipped-gap-unexpected-unscrolled-geometry")
    press_x = x + 10

    def click(y):
        send("mousemove", str(press_x), str(y), "click", "1")

    click(top + 60)
    if not wait(lambda: window(second), 5):
        raise ProbeError("clipped-gap-second-not-opened")
    if not wait(lambda: bounds(titles[3]) == initial[3], 5):
        raise ProbeError("clipped-gap-unscrolled-row-moved")
    send("mousemove", str(press_x), str(top + 60), "click", "5")
    samples = []
    previous = None
    repeated = 0

    def settled_scroll():
        nonlocal previous, repeated
        rect = bounds(titles[3])
        if rect != previous or not samples:
            samples.append(rect)
            del samples[:-8]
        repeated = repeated + 1 if rect == previous else 1
        previous = rect
        if rect is None:
            return None
        displacement = initial[3][1] - rect[1]
        if rect != (x, initial[3][1] - displacement, width, 44):
            return None
        return displacement if displacement in (36, 72) and repeated >= 3 else None

    displacement = wait(settled_scroll, 5)
    print(json.dumps({"phase": "clipped-gap-wheel",
                      "initial_anchor": initial[3], "observed_anchor": samples,
                      "settled_displacement": displacement}), flush=True)
    if displacement is None:
        raise ProbeError("clipped-gap-wheel-not-observed")
    clipped_index = displacement // 48
    visible_bottom = 44 + clipped_index * 48 - displacement
    next_top = 48 + clipped_index * 48 - displacement
    clipped_title, next_title = titles[clipped_index:clipped_index + 2]
    moved_next = (x, top + next_top, width, 44)
    moved_anchor = (x, initial[3][1] - displacement, width, 44)

    def moved_rows():
        # Only assert the clipped row's origin, not its hit height: the old
        # erroneous hit height must be tested by the gap click itself.
        clipped = bounds(clipped_title)
        return (clipped is not None and clipped[:3] == (x, top, width)
                and bounds(next_title) == moved_next
                and bounds(titles[3]) == moved_anchor)

    if not wait(moved_rows, 5):
        raise ProbeError("clipped-gap-partial-row-not-observed")
    click(top + next_top + 8)
    if not wait(lambda: window(next_title), 5) or not wait(moved_rows, 5):
        raise ProbeError("clipped-gap-next-row-not-opened")
    click(top + visible_bottom + 2)
    # Observe the same real focused window repeatedly before positive controls.
    until = time.monotonic() + 0.75
    while time.monotonic() < until:
        if not window(next_title):
            raise ProbeError("clipped-gap-opened-another-note")
        time.sleep(0.02)
    click(top + visible_bottom // 2)
    if not wait(lambda: window(clipped_title), 5):
        raise ProbeError("clipped-gap-visible-first-not-opened")
    if not wait(moved_rows, 5):
        raise ProbeError("clipped-gap-row-moved-after-first-open")
    click(top + next_top + 8)
    if not wait(lambda: window(next_title), 5):
        raise ProbeError("clipped-gap-visible-second-not-opened")
    return "notes-clipped-gap-preserves-editor-and-visible-rows-open"


def provisional_search(atspi, current, window, send, transport_error):
    """Check an actual preview and final keyboard-open, not screen pixels."""
    roles = atspi.Role
    term = "quartzneedle"
    target = "Verified quartz cup"
    decoy = "Prefix only quartz decoy"
    search_roles = {roles.TEXT, roles.ENTRY}
    result_roles = {roles.PUSH_BUTTON, roles.LIST_ITEM}

    def tree(check):
        return conflict_tree_snapshot(current, check, transport_error)

    phase_label = "预览 · 正在核对…"
    requested = {phase_label: {roles.LABEL, roles.STATIC},
                 target: result_roles, decoy: result_roles}

    def sample(root):
        hits = named_many(root, requested, fresh=True)
        phase = hits.get(phase_label)
        if phase is not None:
            iface = phase.get_action_iface()
            if ((iface is not None and iface.get_n_actions() > 0)
                    or target in hits or decoy in hits):
                raise ProbeError("provisional-preview-was-actionable")
            return "preview"
        if target in hits and decoy not in hits:
            return "verified"
        return None

    send("key", "ctrl+f")
    if not wait(lambda: tree(lambda root: (
        (search := named(root, SEARCH, search_roles, fresh=True)) is not None
        and search.get_state_set().contains(atspi.StateType.FOCUSED)
    )), 5):
        raise ProbeError("provisional-search-field-not-focused")

    # A first real search warms and commits the index. The decoy must
    # exist for the prefix but disappear on the one-key exact transition.
    send("type", "--", term[:-1])
    if not wait(lambda: tree(lambda root: named(root, decoy, result_roles, fresh=True)
                             and named(root, target, result_roles, fresh=True)), 12):
        raise ProbeError("warm-prefix-results-not-observed")
    send("key", term[-1])
    # Use one tree traversal for each bounded observation. Never extend
    # the preview by inserting a worker delay or require it to outlive final.
    first = wait_for_preview_sample(lambda: tree(sample))
    if first == "preview" and not window(INITIAL):
        raise ProbeError("initial-notes-window-lost")
    if first != "verified" and not wait(lambda: tree(sample) == "verified", 8):
        raise ProbeError("verified-final-result-not-observed")
    if tree(lambda root: named(root, phase_label, requested[phase_label], fresh=True)):
        raise ProbeError("preview-remained-after-search-settled")
    send("key", "Down", "Return")
    if not wait(lambda: window(target), 5):
        raise ProbeError("verified-result-did-not-open-with-keyboard")
    # Final open is independent evidence, not a substitute for the preview.
    # Return to run_isolated so it still verifies unchanged notebook bytes.
    return ("notes-provisional-nonactionable-then-verified-open" if first == "preview"
            else "notes-verified-open-but-live-preview-not-observed")


EMPTY_FILTER_TERM = "jwmemptylistbodyonlymarker"
EMPTY_BULK_FIRST = "JWM Empty list 0000"
EMPTY_BULK_SECOND = "JWM Empty list 0001"
BROAD_FILTER_TERM = "jwmbroadliteralz"
SHORT_FILTER_TERM = "xy"
SPECIAL_FILTER_TERM = "ki"
CASE_FREE_TERM = "!7"
CASE_FREE_POSITIVES = {"a.txt", "z.txt", "bulk-0000.txt", "bulk-0001.txt"}
BROAD_DECOY = "JWM Broad prefix decoy"
METADATA_TOUCH_COUNT = 128
SINGLE_DECOY = "JWM Broad decoy"
SINGLE_ONLY = "JWM One letter only"


def write_single_letter_fixture(notebook):
    # Same mixed body/ranking for both keystrokes, distinct late witnesses.
    body = "Long notebook paragraph, punctuation, 中文 and repeated words.\n" * 1024
    entries = [("a.txt", INITIAL, "XY", 1700010000),
               ("decoy.txt", SINGLE_DECOY, "!", 1700009800),
               ("only.txt", SINGLE_ONLY, "X!", 1700009600),
               ("z.txt", TARGET, "XY", 1700009000)]
    entries.extend((f"bulk-{i:04}.txt", f"JWM Empty list {i:04}", "XY", 1699000000-i)
                   for i in range(2044))
    for filename, title, marker, timestamp in entries:
        path = notebook / filename
        path.write_text(title + "\n" + (EMPTY_FILTER_TERM + "\n" if filename == "a.txt" else "")
                        + body + marker + "\n", encoding="utf8")
        os.utime(path, (timestamp, timestamp))


def verify_single_letter_fixture(original):
    if len(original) != 2048 or not {"a.txt", "z.txt", "only.txt", "decoy.txt"} <= original.keys():
        raise ProbeError("single-letter-fixture-count")
    for name, raw in original.items():
        suffix = b"!\n" if name == "decoy.txt" else b"X!\n" if name == "only.txt" else b"XY\n"
        if (len(raw) < 1024 or raw[:256].isascii() or not raw.endswith(suffix)
                or "x" in raw[:-len(suffix)].decode("utf8").lower()
                or ("x" in raw.decode("utf8").lower()) != (name != "decoy.txt")
                or ("xy" in raw.decode("utf8").lower()) != (name not in {"decoy.txt", "only.txt"})):
            raise ProbeError("single-letter-fixture-late-witness")



CODE_DENSE_LINE = "Long notebook paragraph `#hidden` and ``#also-hidden``, 中文 repeated words.\n"
CODE_DENSE_ROWS = 1024


def verify_code_dense_fixture(original):
    row = CODE_DENSE_LINE.encode("utf8")
    if len(original) != 2048 or any(body.count(row) != CODE_DENSE_ROWS for body in original.values()):
        raise ProbeError("code-dense-fixture-not-witnessed")


def write_long_notes_fixture(notebook, broad=False, casefold=False, tagged=False, short=False, special_fold=False, ascii_prefix=False, case_free=False, code_dense=False):
    if code_dense and not tagged:
        raise ValueError("code dense requires tagged fixture")
    if ascii_prefix and not special_fold:
        raise ValueError("ASCII prefix requires special fold fixture")
    if special_fold and not short:
        raise ValueError("special fold requires short fixture")
    if (casefold or tagged or short or case_free) and not broad:
        raise ValueError("special fixture requires broad-filter mode")
    if sum((casefold, tagged, short, case_free)) > 1:
        raise ValueError("special fixtures are distinct")
    # Keep the same 2,048 long notes and visible order as the clear-filter
    # experiment. The broad variant replaces the last bulk note with a
    # high-ranked prefix-only decoy, visible in the unfiltered/partial query.
    body = "Long notebook paragraph, punctuation, 中文 and repeated words.\n" * 1024
    if code_dense:
        body = CODE_DENSE_LINE * CODE_DENSE_ROWS
    if ascii_prefix:
        # Keep titles and rank stable; the first mixed byte lies between
        # the old 256-byte and new 1-KiB admission samples.
        body = "ASCII header " * 32 + "\n" + body
    marker = BROAD_FILTER_TERM.upper() if casefold else BROAD_FILTER_TERM
    positive = marker + "\n" if broad and not tagged and not short and not case_free else ""
    (notebook / "a.txt").write_text(INITIAL+"\n"+EMPTY_FILTER_TERM+"\n"+positive+body, encoding="utf8")
    (notebook / "z.txt").write_text(TARGET+"\nunique open target\n"+positive+body, encoding="utf8")
    os.utime(notebook / "a.txt", (1700010000, 1700010000))
    os.utime(notebook / "z.txt", (1700009000, 1700009000))
    for index in range(2045 if broad else 2046):
        path = notebook / f"bulk-{index:04}.txt"
        path.write_text(f"JWM Empty list {index:04}\n{positive}{body}", encoding="utf8")
        timestamp = 1699000000-index
        os.utime(path, (timestamp, timestamp))
    if broad:
        path = notebook / "decoy.txt"
        path.write_text(BROAD_DECOY+"\n"+((SPECIAL_FILTER_TERM if special_fold else SHORT_FILTER_TERM)[0].upper()+"!" if short else marker[:-1]+("Y" if casefold else "y"))+"\n"+body, encoding="utf8")
        os.utime(path, (1700009500, 1700009500))
    if case_free:
        # Four late exact matches, 2,044 long mixed-script misses. All
        # notes match the prefix, so a stale partial query cannot pass.
        # Fullwidth and separated digits remain nonmatches.
        for path in sorted(notebook.glob("*.txt")):
            times = path.stat()
            suffix = CASE_FREE_TERM if path.name in CASE_FREE_POSITIVES else "!７ ! 7"
            with path.open("a", encoding="utf8") as stream:
                stream.write(suffix+"\n")
            os.utime(path, ns=(times.st_atime_ns, times.st_mtime_ns))
    if short:
        # The two-byte literal is deliberately late in mixed-script notes.
        # Decoy has only the first letter. No FTS or bounded-prefix hit.
        for path in sorted(notebook.glob("*.txt")):
            if path.name != "decoy.txt" or special_fold:
                times = path.stat()
                suffix = ("İK" if path.name == "decoy.txt" else "Kİ") if special_fold else SHORT_FILTER_TERM.upper()
                with path.open("a", encoding="utf8") as stream:
                    stream.write(suffix+"\n")
                os.utime(path, ns=(times.st_atime_ns, times.st_mtime_ns))
    if tagged:
        # Keep every original title, byte pattern, rank and warm-index witness.
        # Two accepted metadata spellings alternate at the end of long notes.
        # The decoy has a real different tag and the exact tag only in code;
        # accepting raw text or a tag prefix would make the count incorrect.
        for path in sorted(notebook.glob("*.txt")):
            times = path.stat()
            if path.name == "decoy.txt":
                suffix = (f"<!-- jwm-tags: {marker[:-1]}y -->\n"
                          f"```markdown\n<!-- jwm-tags: {marker} -->\n"
                          f"#{marker}\n```\n"
                          f"`#{marker}`\n")
            elif path.name == "a.txt" or (path.name.startswith("bulk-")
                                           and int(path.stem[5:]) % 2 == 0):
                suffix = f"<!-- jwm-tags: {marker.upper()} -->\n"
            else:
                suffix = f"正文 #{marker}\n"
            with path.open("a", encoding="utf8") as stream:
                stream.write(suffix)
            os.utime(path, ns=(times.st_atime_ns, times.st_mtime_ns))



TAG_LITERAL_QUERY = "tag:" + BROAD_FILTER_TERM + " " + CASE_FREE_TERM
TAG_LITERAL_MISS = "tag:" + BROAD_FILTER_TERM + " !8"
TAG_ONLY_QUERY = "tag:" + BROAD_FILTER_TERM
TAG_LITERAL_DECOY = "JWM Empty list 0002"
TAG_LITERAL_SUCCESS = "notes-tag-literal-actionable-order-and-replacement-observed"
TAG_LETTER_QUERY = "tag:" + BROAD_FILTER_TERM + " v"
TAG_LETTER_MISS = "tag:" + BROAD_FILTER_TERM + " x"
TAG_LETTER_SUCCESS = "notes-tag-letter-actionable-order-and-replacement-observed"


def write_tag_literal_fixture(notebook, letter=False):
    write_long_notes_fixture(notebook, broad=True, tagged=True, code_dense=True)
    for path in sorted(notebook.glob("*.txt")):
        times = path.stat()
        hit, miss = ("V", "Ｖ") if letter else (CASE_FREE_TERM, "!７ ! 7")
        suffix = hit if path.name in CASE_FREE_POSITIVES | {"decoy.txt"} else miss
        with path.open("a", encoding="utf8") as stream:
            stream.write(suffix+"\n")
        # The tagged literal-negative row must be visible alongside the
        # code-only decoy in the tag-only control, not merely offscreen.
        if path.name == "bulk-0002.txt":
            os.utime(path, (1700009700, 1700009700))
        else:
            os.utime(path, ns=(times.st_atime_ns, times.st_mtime_ns))


def verify_tag_literal_fixture(original, letter=False):
    verify_code_dense_fixture(original)
    term = BROAD_FILTER_TERM
    exact = CASE_FREE_POSITIVES | {"decoy.txt"}
    if len(original) != 2048 or not exact <= original.keys() or "bulk-0002.txt" not in original:
        raise ProbeError("tag-literal-fixture-count")
    for name, raw in original.items():
        body = raw.decode("utf8")
        hit, negative = ("V", "Ｖ") if letter else (CASE_FREE_TERM, "!７ ! 7")
        suffix = (hit if name in exact else negative)+"\n"
        # In the new letter fixture, x is present only in the deliberately
        # visible code-only tag decoy's title. All true-tag rows miss x.
        miss_valid = (body.lower().count("x") == (1 if name == "decoy.txt" else 0)
                      if letter else "!8" not in body)
        if (len(raw) < 1024 or raw[:256].isascii()
                or not body.endswith(suffix)
                or body.lower().count(hit.lower()) != (1 if name in exact else 0)
                or not miss_valid or body.count(EMPTY_FILTER_TERM) != (1 if name == "a.txt" else 0)):
            raise ProbeError("tag-literal-fixture-late-witness")
        if name == "decoy.txt":
            witness = (f"<!-- jwm-tags: {term[:-1]}y -->\n"
                       f"```markdown\n<!-- jwm-tags: {term} -->\n"
                       f"#{term}\n```\n`#{term}`\n")
            if not body.endswith(witness+suffix) or term in body[:-len(witness+suffix)].lower():
                raise ProbeError("tag-literal-fixture-code-only-witness")
        else:
            comment = f"<!-- jwm-tags: {term.upper()} -->\n"
            inline = f"正文 #{term}\n"
            if not any(body.endswith(tag+suffix) and term not in body[:-len(tag+suffix)].lower()
                       for tag in (comment, inline)):
                raise ProbeError("tag-literal-fixture-tag-witness")


def verify_case_free_fixture(original):
    needle = CASE_FREE_TERM.encode("ascii")
    if (len(original) != 2048 or not CASE_FREE_POSITIVES <= original.keys()
            or "decoy.txt" not in original
            or any(len(body) < 1024 or body[:256].isascii()
                   or needle in body[:256]
                   or body.decode("utf8").lower().count(CASE_FREE_TERM)
                      != (1 if name in CASE_FREE_POSITIVES else 0)
                   or not body.endswith((CASE_FREE_TERM if name in CASE_FREE_POSITIVES
                                         else "!７ ! 7").encode("utf8")+b"\n")
                   for name, body in original.items())):
        raise ProbeError("case-free-fixture-not-witnessed")


def verify_special_fold_fixture(original, ascii_prefix=False):
    # Both mappings must be needed for the two-byte query, and their order
    # matters: İ emits a combining dot after i, whereas K emits only k.
    positives = [body for name, body in original.items() if name != "decoy.txt"]
    decoy = original.get("decoy.txt", b"")
    needle = SPECIAL_FILTER_TERM
    def valid_admission(body):
        return (len(body) >= 1024
                and (body[:256].isascii() and not body[:1024].isascii()
                     if ascii_prefix else not body[:256].isascii()))
    if (len(original) != 2048 or len(positives) != 2047
            or any(not valid_admission(body)
                   or needle.encode("ascii") in body.lower()
                   or not body.endswith("Kİ\n".encode())
                   or needle in body[:-len("Kİ\n".encode())].decode().lower()
                   or needle not in body.decode().lower() for body in positives)
            or not valid_admission(decoy)
            or not decoy.endswith("İK\n".encode())
            or needle in decoy.decode().lower()):
        raise ProbeError("special-fold-broad-fixture-not-witnessed")

def touch_bulk_metadata(notebook):
    # Change only mtime on non-editor, non-decoy files. Preserve ordering
    # (one-second fixture gaps), size and file identity, and verify bytes later.
    for index in range(METADATA_TOUCH_COUNT):
        path = notebook / f"bulk-{index:04}.txt"
        before = path.stat()
        os.utime(path, ns=(before.st_atime_ns, before.st_mtime_ns + 1_000_000))
        after = path.stat()
        if ((before.st_dev, before.st_ino, before.st_size) !=
                (after.st_dev, after.st_ino, after.st_size)
                or after.st_mtime_ns != before.st_mtime_ns + 1_000_000):
            raise ProbeError("metadata-fixture-touch-not-witnessed")


LONG_PATH_COUNT = 20000
LONG_PATH_TOUCH = 8


def add_long_path_fixture(notebook):
    nested = notebook
    for depth in range(8):
        nested /= f"long-directory-{depth:02}-0123456789abcdef0123456789abcdef"
    nested.mkdir(parents=True)
    for index in range(LONG_PATH_COUNT - 2048):
        path = nested / f"{index:05}-测试.md"
        path.write_text(f"# Background {index}\nordinary body\n", encoding="utf8")
        # Lower rank than every existing broad-query control.
        os.utime(path, (1600000000-index, 1600000000-index))
    return nested


def touch_long_path_metadata(nested, count=LONG_PATH_TOUCH):
    for index in range(count):
        path = nested / f"{index:05}-测试.md"
        before = path.stat()
        os.utime(path, ns=(before.st_atime_ns, before.st_mtime_ns+1000000))
        after = path.stat()
        if ((before.st_dev, before.st_ino, before.st_size) !=
                (after.st_dev, after.st_ino, after.st_size)
                or after.st_mtime_ns != before.st_mtime_ns+1000000):
            raise ProbeError("long-path-touch-not-witnessed")


DEEP_MATCH_NAMES = ("z.txt", "bulk-0000.txt")


def long_path_snapshot(notebook, nested):
    return {path.relative_to(notebook): path.read_bytes()
            for path in nested.iterdir() if path.suffix in {".txt", ".md"}}


def move_deep_matches(notebook, nested):
    for name in DEEP_MATCH_NAMES:
        source, target = notebook / name, nested / name
        source.rename(target)


def change_deep_target(notebook, nested, expected, cycle):
    # The current editor is the independent initial note. Modify the
    # selected source, not its copy, and leave its rank within the fixture.
    target = nested / DEEP_MATCH_NAMES[0]
    rel = target.relative_to(notebook)
    before = target.stat()
    original = expected[rel]
    if target.read_bytes() != original:
        raise ProbeError("deep-target-changed-before-controlled-write")
    payload = original + f"\nDeep target revision {cycle}\n".encode()
    target.write_bytes(payload)
    os.utime(target, ns=(before.st_atime_ns, before.st_mtime_ns + 1000000))
    after = target.stat()
    if ((after.st_dev, after.st_ino) != (before.st_dev, before.st_ino)
            or after.st_size != len(payload) or target.read_bytes() != payload
            or after.st_mtime_ns != before.st_mtime_ns + 1000000):
        raise ProbeError("deep-target-write-not-witnessed")
    expected[rel] = payload
    touch_long_path_metadata(nested, LONG_PATH_TOUCH-1)


def broad_search_records(trace, offset, tagged=False, short=False, metadata=False, case_free=False, expected_matches=None, long_paths=None):
    """Only completed warm full-index snapshots with the expected count qualify."""
    observed = LONG_PATH_COUNT if long_paths else 2048
    read_files = LONG_PATH_TOUCH if long_paths in ("sparse", "deep") else METADATA_TOUCH_COUNT if metadata else 0
    with trace.open("rb") as stream:
        stream.seek(offset)
        lines = stream.read().splitlines()
    for line in lines:
        if not line.startswith(b"JWM_NOTES_SEARCH "):
            continue
        record = json.loads(line.removeprefix(b"JWM_NOTES_SEARCH "))
        if (record.get("matches") == (expected_matches if expected_matches is not None else len(CASE_FREE_POSITIVES) if case_free else 2047) and record.get("observed") == observed
                and record.get("reused") == observed - read_files
                and record.get("read_files") == read_files
                and record.get("fts_used") is (not tagged and not short and not case_free) and "fallback" in record
                and record["fallback"] is None):
            yield record


def broad_search_witness(trace, offset, **kwargs):
    return next(broad_search_records(trace, offset, **kwargs), None) is not None


def single_letter_worker_ms(trace, offset, count, observed_ms):
    # The offset belongs to this keystroke. Require exactly one completed
    # warm snapshot, and do not label the remaining interval as rendering:
    # it also includes input delivery, worker startup, wake and AT-SPI polling.
    records = list(broad_search_records(trace, offset, short=True, expected_matches=count))
    if len(records) != 1:
        raise ProbeError("single-letter-warm-index-count-not-witnessed")
    worker = records[0].get("elapsed_ms")
    if (type(worker) not in (int, float) or not math.isfinite(worker)
            or not 0 < worker <= observed_ms):
        raise ProbeError("single-letter-worker-time-not-witnessed")
    return worker


def empty_filter_benchmark(atspi, current, window, send, transport_error, notebook, samples, clipboard, broad=False, trace=None, tagged=False, short=False, metadata=False, set_clipboard=None, special_fold=False, case_free=False, single_letter=False, tag_literal=False, tag_letter=False, long_paths=None, nested=None, nested_expected=None):
    """Warm-index clear-filter input to exact (actionable) viewport and open.

    Every sample checks the body-only filter first, then the reordered visible
    group and exact opened note. Broad mode additionally excludes a visible
    prefix-only decoy. The separate stale-row negative is not timed.
    """
    roles = atspi.Role
    fields = {roles.ENTRY, roles.TEXT, roles.DOCUMENT_TEXT}
    buttons = {roles.PUSH_BUTTON, roles.LIST_ITEM}
    phase = "预览 · 正在核对…"
    requested = {
        SEARCH: fields, INITIAL: buttons, TARGET: buttons,
        EMPTY_BULK_FIRST: buttons, EMPTY_BULK_SECOND: buttons,
        phase: {roles.LABEL, roles.STATIC},
    }

    if broad:
        if trace is None:
            raise ProbeError("broad-list-missing-search-trace")
        requested[SINGLE_DECOY if single_letter else BROAD_DECOY] = buttons
        if single_letter:
            requested[SINGLE_ONLY] = buttons
        if tag_literal:
            requested[TAG_LITERAL_DECOY] = buttons
            requested["搜索结果"] = {getattr(roles, role) for role in ("PANEL", "SECTION", "GROUPING")
                                     if hasattr(roles, role)}

    def tree(check):
        return conflict_tree_snapshot(current, check, transport_error)

    def require(predicate, message, seconds=10):
        value = wait(predicate, seconds)
        if value is None:
            raise ProbeError(message)
        return value

    def actionable(node):
        if node is None or not node.get_state_set().contains(atspi.StateType.SHOWING):
            return False
        iface = node.get_action_iface()
        if iface is None:
            return False
        count = iface.get_n_actions()
        if not 0 <= count <= 16:
            raise ProbeError("empty-list-invalid-action-count")
        return sum(iface.get_action_name(i).casefold() in ACTION_NAMES for i in range(count)) == 1

    def editor_matches(title):
        if not window(title):
            return False
        node = tree(lambda root: named(root, EDITOR, fields, fresh=True))
        return node is not None and node.get_state_set().contains(atspi.StateType.FOCUSED)

    def verify_editor_bytes(path):
        # AccessKit deliberately does not expose the editor's text interface.
        # Independently prove exact visible editor content with real keyboard
        # Copy in this owned X11 session, outside the measured open interval.
        send("key", "ctrl+a", "ctrl+c")
        expected = path.read_bytes()
        require(lambda: clipboard() == expected, "empty-list-opened-editor-bytes-differ",3)
        send("key", "Right")

    def focused_search(root):
        node = named(root, SEARCH, fields, fresh=True)
        return node is not None and node.get_state_set().contains(atspi.StateType.FOCUSED)

    def filtered(root):
        hits = named_many(root, requested, fresh=True)
        excluded = (TARGET, EMPTY_BULK_FIRST, EMPTY_BULK_SECOND)
        if broad:
            excluded += (BROAD_DECOY,)
        if (phase not in hits and actionable(hits.get(INITIAL))
                and all(label not in hits for label in excluded)):
            return hits[INITIAL]
        return None

    def unfiltered(root):
        hits = named_many(root, requested, fresh=True)
        if (phase in hits or not actionable(hits.get(TARGET))
                or (broad and (BROAD_DECOY in hits or not actionable(hits.get(INITIAL))))):
            return None
        labels = (INITIAL, TARGET, EMPTY_BULK_FIRST, EMPTY_BULK_SECOND)
        if not all(actionable(hits.get(label)) for label in labels):
            return ("first", hits[TARGET])
        positions = []
        for label in labels:
            component = hits[label].get_component_iface()
            if component is None:
                return ("first", hits[TARGET])
            rect = component.get_extents(atspi.CoordType.WINDOW)
            if rect.width <= 0 or rect.height <= 0:
                return ("first", hits[TARGET])
            positions.append(rect.y)
        if not all(left < right for left,right in zip(positions,positions[1:])):
            raise ProbeError("empty-list-visible-order-mismatch")
        return ("final", hits[TARGET])

    if tag_literal:
        hit_query, miss_query = ((TAG_LETTER_QUERY, TAG_LETTER_MISS) if tag_letter
                                 else (TAG_LITERAL_QUERY, TAG_LITERAL_MISS))
        # Distinct full-query paste; intermediate untagged/partial text must
        # not be counted as a completed combined query. Each positive
        # generation has four exact visible rows in source order.
        def combined_rows(root, mode):
            hits = named_many(root, requested, fresh=True)
            if phase in hits:
                return None
            if mode == "miss":
                group = hits.get("搜索结果")
                if group is None or group.get_child_count() != 0 or any(
                        label in hits for label in (INITIAL, TARGET, BROAD_DECOY,
                            TAG_LITERAL_DECOY, EMPTY_BULK_FIRST, EMPTY_BULK_SECOND)):
                    return None
                return True
            labels = [INITIAL]
            if mode == "empty":
                labels += [TAG_LITERAL_DECOY, BROAD_DECOY]
            elif mode == "tag":
                labels += [TAG_LITERAL_DECOY]
            labels += [TARGET, EMPTY_BULK_FIRST, EMPTY_BULK_SECOND]
            if any(label in hits for label in {BROAD_DECOY, TAG_LITERAL_DECOY} - set(labels)):
                return None
            if not all(actionable(hits.get(label)) for label in labels):
                return None
            positions = []
            for label in labels:
                component = hits[label].get_component_iface()
                if component is None:
                    return None
                rect = component.get_extents(atspi.CoordType.WINDOW)
                if rect.width <= 0 or rect.height <= 0:
                    return None
                positions.append(rect.y)
            if not all(left < right for left,right in zip(positions,positions[1:])):
                raise ProbeError("tag-literal-visible-order-mismatch")
            return hits[TARGET]

        def replace_query(query, mode, count):
            send("key", "ctrl+f")
            require(lambda: tree(focused_search), "tag-literal-filter-not-focused")
            set_clipboard(query)
            require(lambda: clipboard() == query.encode("ascii"),
                    "tag-literal-clipboard-not-ready", 3)
            offset = trace.stat().st_size
            started = time.monotonic_ns()
            send("key", "ctrl+a", "ctrl+v")
            deadline = time.monotonic() + 15
            while time.monotonic() < deadline:
                records = list(broad_search_records(trace, offset, tagged=True, expected_matches=count))
                row = tree(lambda root: combined_rows(root, mode))
                if row is not None and len(records) == 1:
                    elapsed = (time.monotonic_ns()-started)/1e6
                    worker = records[0].get("elapsed_ms")
                    if (type(worker) not in (int,float) or not math.isfinite(worker)
                            or not 0 < worker <= elapsed):
                        raise ProbeError("tag-literal-worker-time-not-witnessed")
                    return row, elapsed, worker
                if len(records) > 1:
                    raise ProbeError("tag-literal-duplicate-completed-snapshot")
                time.sleep(.005)
            raise ProbeError("tag-literal-exact-generation-not-settled")

        # Before either decoy's absence counts, prove both were present.
        require(lambda: tree(lambda root: combined_rows(root, "empty")),
                "tag-literal-decoys-not-visible", 25)
        # Populate a warm indexed cache with a real one-hit FTS query.
        send("key", "ctrl+f")
        require(lambda: tree(focused_search), "tag-literal-filter-not-focused")
        send("type", "--delay", "0", "--", EMPTY_FILTER_TERM)
        require(lambda: tree(filtered), "tag-literal-warmup-not-settled", 25)
        for index in range(4):
            replace_query(TAG_ONLY_QUERY, "tag", 2047)
            row, elapsed, worker = replace_query(hit_query, "hit", 4)
            started = time.monotonic_ns()
            if not activate(row):
                raise ProbeError("tag-literal-target-action-rejected")
            require(lambda: editor_matches(TARGET), "tag-literal-target-not-open")
            opened = (time.monotonic_ns()-started)/1e6
            verify_editor_bytes(notebook/"z.txt")
            _, miss, miss_worker = replace_query(miss_query, "miss", 0)
            if index:
                samples.append(dict(hit_to_exact_actionable_ms=elapsed, hit_worker_ms=worker,
                                    miss_to_empty_ms=miss, miss_worker_ms=miss_worker,
                                    activate_to_focused_editor_ms=opened,
                                    hit_verified_matches=4, miss_verified_matches=0))
        # Restore a fresh exact hit before exercising the existing stale
        # inode replacement negative. No stale-result action during no-hit.
        replace_query(hit_query, "hit", 4)
    elif single_letter:
        # Keep this branch separate from legacy replacement timing. Each
        # measured sample begins with a verified empty filter and then waits
        # for the exact x generation before injecting y.
        def single_rows(root, query):
            hits = named_many(root, requested, fresh=True)
            labels = [INITIAL]
            if query == "":
                labels.append(SINGLE_DECOY)
            if query != "xy":
                labels.append(SINGLE_ONLY)
            labels += [TARGET, EMPTY_BULK_FIRST, EMPTY_BULK_SECOND]
            excluded = {SINGLE_DECOY, SINGLE_ONLY} - set(labels)
            if phase in hits or any(label in hits for label in excluded):
                return None
            if not all(actionable(hits.get(label)) for label in labels):
                return None
            positions = []
            for label in labels:
                component = hits[label].get_component_iface()
                if component is None:
                    return None
                rect = component.get_extents(atspi.CoordType.WINDOW)
                if rect.width <= 0 or rect.height <= 0:
                    return None
                positions.append(rect.y)
            if not all(left < right for left, right in zip(positions, positions[1:])):
                raise ProbeError("single-letter-visible-order-mismatch")
            return hits[TARGET]

        def clear():
            send("key", "ctrl+f")
            require(lambda: tree(focused_search), "single-letter-filter-not-focused")
            send("key", "ctrl+a", "BackSpace")
            require(lambda: tree(lambda root: single_rows(root, "")),
                    "single-letter-empty-filter-not-settled", 25)

        def query_and_wait(query, key):
            offset = trace.stat().st_size
            started = time.monotonic_ns()
            send("type", "--delay", "0", "--", key)
            deadline = time.monotonic() + 15
            row = None
            while time.monotonic() < deadline:
                row = tree(lambda root: single_rows(root, query))
                if row is not None:
                    break
                time.sleep(.005)
            if row is None:
                raise ProbeError("single-letter-query-not-settled")
            elapsed = (time.monotonic_ns() - started) / 1e6
            count = 2047 if query == "x" else 2046
            worker = single_letter_worker_ms(trace, offset, count, elapsed)
            return row, elapsed, worker

        # Warm the actual search index before the first measured x. Empty
        # filter enumeration alone need not populate the full-text index.
        clear()
        send("type", "--delay", "0", "--", EMPTY_FILTER_TERM)

        def warm_control(root):
            hits = named_many(root, requested, fresh=True)
            return (phase not in hits and actionable(hits.get(INITIAL))
                    and all(label not in hits for label in (TARGET, SINGLE_DECOY, SINGLE_ONLY,
                                                            EMPTY_BULK_FIRST, EMPTY_BULK_SECOND)))

        require(lambda: tree(warm_control), "single-letter-index-warmup-not-settled", 25)
        for index in range(4):
            clear()
            _, first, first_worker = query_and_wait("x", "x")
            row, second, second_worker = query_and_wait("xy", "y")
            started = time.monotonic_ns()
            if not activate(row):
                raise ProbeError("single-letter-target-action-rejected")
            require(lambda: editor_matches(TARGET), "single-letter-target-not-open")
            opened = (time.monotonic_ns() - started) / 1e6
            verify_editor_bytes(notebook/"z.txt")
            if index:
                samples.append({"x_to_exact_actionable_ms": first,
                                "y_to_exact_actionable_ms": second,
                                "x_worker_ms": first_worker,
                                "y_worker_ms": second_worker,
                                "activate_to_focused_editor_ms": opened,
                                "x_verified_matches": 2047, "xy_verified_matches": 2046})
        # Untimed rapid x→xy. The x-only control must disappear and the final
        # snapshot must be warm and exact before the stale-row negative.
        clear()
        query_and_wait("xy", "xy")
    elif broad:
        # Prove the decoy really is visible/actionable in the same viewport
        # before relying on its absence as the result-generation witness.
        def decoy_control(root):
            hits = named_many(root, requested, fresh=True)
            return (phase not in hits and all(actionable(hits.get(label))
                    for label in (INITIAL, BROAD_DECOY, TARGET)))
        require(lambda: tree(decoy_control), "broad-list-prefix-decoy-not-visible", 25)

    # One untimed warm-up plus three measured cycles in this fresh binary/session.
    for index in range(0 if single_letter or tag_literal else 4):
        send("key", "ctrl+f")
        require(lambda: tree(focused_search), "empty-list-filter-not-focused")
        send("key", "ctrl+a", "BackSpace")
        send("type", "--", EMPTY_FILTER_TERM)
        row = require(lambda: tree(filtered), "empty-list-body-only-filter-not-settled", 25)
        if not window(INITIAL):
            if not activate(row):
                raise ProbeError("empty-list-initial-result-no-action")
            require(lambda: editor_matches(INITIAL), "empty-list-initial-note-not-open")
            verify_editor_bytes(notebook/"a.txt")
            send("key", "ctrl+f")
            require(lambda: tree(focused_search), "empty-list-filter-refocus-failed")
        require(lambda: tree(filtered), "empty-list-filter-changed-before-clear")
        if metadata or long_paths:
            # Paste the full query in one real Ctrl+V event, rather than
            # letting intermediate prefixes consume edited metadata.
            set_clipboard(BROAD_FILTER_TERM)
            require(lambda: clipboard() == BROAD_FILTER_TERM.encode("ascii"),
                    "metadata-fixture-clipboard-not-ready", 3)
            if metadata:
                touch_bulk_metadata(notebook)
            elif long_paths == "sparse":
                touch_long_path_metadata(nested)
            elif long_paths == "deep":
                change_deep_target(notebook, nested, nested_expected, index)
        trace_offset = trace.stat().st_size if broad else None
        started = time.monotonic_ns()
        if metadata or long_paths:
            send("key", "ctrl+a", "ctrl+v")
        elif broad:
            send("key", "ctrl+a")
            send("type", "--delay", "0", "--",
                 CASE_FREE_TERM if case_free else "tag:" + BROAD_FILTER_TERM if tagged else (SPECIAL_FILTER_TERM if special_fold else SHORT_FILTER_TERM) if short else BROAD_FILTER_TERM)
        else:
            send("key", "ctrl+a", "BackSpace")
        first = None
        deadline = time.monotonic() + 15
        settled = None
        while time.monotonic() < deadline:
            observed = tree(unfiltered)
            now = time.monotonic_ns()
            if observed is not None:
                if first is None:
                    first = now
                if observed[0] == "final":
                    settled = (now, observed[1])
                    break
            time.sleep(.005)
        if settled is None or first is None:
            raise ProbeError("empty-list-final-actionable-ordered-rows-not-observed")
        record = None
        if long_paths:
            records = list(broad_search_records(trace, trace_offset, long_paths=long_paths))
            if len(records) != 1:
                raise ProbeError("long-path-unique-warm-index-not-witnessed")
            record = records[0]
        elif broad and not broad_search_witness(trace, trace_offset, tagged=tagged, short=short, metadata=metadata, case_free=case_free):
            raise ProbeError("broad-list-warm-full-index-count-not-witnessed")
        open_started = time.monotonic_ns()
        if not activate(settled[1]):
            raise ProbeError("empty-list-target-action-rejected")
        require(lambda: editor_matches(TARGET), "empty-list-target-not-open")
        opened = time.monotonic_ns()
        verify_editor_bytes((nested if long_paths == "deep" else notebook)/"z.txt")
        if index:
            prefix = "broad" if broad else "clear"
            samples.append({f"{prefix}_to_first_actionable_ms":(first-started)/1e6,
                            f"{prefix}_to_final_visible_ms":(settled[0]-started)/1e6,
                            "activate_to_focused_editor_ms":(opened-open_started)/1e6})
            if broad:
                samples[-1]["verified_matches"] = len(CASE_FREE_POSITIVES) if case_free else 2047
                if metadata:
                    samples[-1]["metadata_touched"] = METADATA_TOUCH_COUNT
                if long_paths:
                    samples[-1]["observed"] = record["observed"]
                    samples[-1]["reused"] = record["reused"]
                    samples[-1]["read_files"] = record["read_files"]
                    samples[-1]["worker_ms"] = record["elapsed_ms"]
                    if long_paths == "deep":
                        samples[-1]["opened_source_sha256"] = hashlib.sha256(
                            nested_expected[(nested / "z.txt").relative_to(notebook)]
                        ).hexdigest()
    # A same-byte, same-name replacement must not be opened through the old
    # row. Capture the actionable node first, then replace its original inode.
    stale_title = EMPTY_BULK_FIRST if long_paths == "deep" else INITIAL
    stale = require(lambda: tree(lambda root: (
        node if actionable(node := named(root, stale_title, buttons, fresh=True)) else None
    )), "empty-list-stale-control-not-observed")
    source = nested / DEEP_MATCH_NAMES[1] if long_paths == "deep" else notebook / "a.txt"
    old = notebook.parent.parent / "held-original-a.txt"
    original = source.read_bytes()
    source.rename(old)
    source.write_bytes(original)
    if source.stat().st_ino == old.stat().st_ino:
        raise ProbeError("empty-list-replacement-control-did-not-change-inode")
    rejected = False
    try:
        rejected = not activate(stale)
    except transport_error as error:
        if not retired_atspi_node(error):
            raise
        rejected = True
    if not rejected:
        # The exact product returns an error dialog for a replaced indexed row.
        # It may also retire the action after a concurrent refresh; require
        # explicit evidence rather than counting a silent lack of activation.
        require(lambda: tree(lambda root: named(root,"备忘录对话框",{roles.DIALOG},fresh=True)),
                "empty-list-stale-action-not-explicitly-rejected",5)
    if not window(TARGET) or source.read_bytes() != original or old.read_bytes() != original:
        raise ProbeError("empty-list-stale-activation-changed-editor-or-source")
    if tag_literal:
        return TAG_LETTER_SUCCESS if tag_letter else TAG_LITERAL_SUCCESS
    if single_letter:
        return "notes-single-letter-actionable-order-and-replacement-observed"
    return ("notes-broad-filter-actionable-order-and-replacement-observed" if broad
            else "notes-empty-filter-actionable-order-and-replacement-observed")


def wait_for_preview_sample(get):
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        if value := get():
            return value
        time.sleep(.005)
    return None


def retired_atspi_node(error):
    if getattr(error, "domain", None) != "atspi_error" or getattr(error, "code", None) != 1:
        return False
    message = getattr(error, "message", "")
    path = r"/org/a11y/atspi/accessible/[0-9]+/[0-9]+"
    # AccessKit can return the path for a node already retired from the
    # model; zbus can report the same missing object after unregistering it.
    return (re.fullmatch(path, message) is not None
            or re.fullmatch(rf"Unknown object '{path}'", message) is not None)


def conflict_tree_snapshot(current, check, transport_error):
    try:
        return check(current())
    except TreeTransition:
        return None
    except transport_error as error:
        # libatspi can report the retired object's path instead of returning
        # a -1 child count after the dialog is replaced. Discard that sample
        # only; the outer deadline still requires a fresh, focused editor.
        if retired_atspi_node(error):
            return None
        raise


def conflict_controls(atspi, current, window, send, source):
    from gi.repository import GLib
    roles = atspi.Role
    fields = {roles.ENTRY, roles.TEXT, roles.DOCUMENT_TEXT}
    sibling = source.with_name(source.stem + " (恢复副本)" + source.suffix)
    expected = b"original local draft"
    replacement = source.with_name("outside")
    replacement.write_bytes(b"outside edit")
    replacement.replace(source)
    send("key", "ctrl+End")
    send("type", "--", " local draft")

    def snapshot(check):
        # When the dialog replaces the editor tree (and vice versa), libatspi
        # can still return an old object with a -1 child count. Discard that
        # entire observation; never treat an old tree as proof of absence.
        return conflict_tree_snapshot(current, check, GLib.Error)

    def modal(root):
        dialog = named(root, "原文件已被修改", {roles.DIALOG}, fresh=True)
        if dialog is None:
            return None
        if named(root, EDITOR, fields, fresh=True) is not None:
            raise ProbeError("conflict-modal-leaked-underlying-editor")
        buttons = [named(dialog, label, {roles.PUSH_BUTTON}, fresh=True)
                   for label in ("取消", "另存为", "保留两份")]
        return buttons if all(buttons) else None

    def editor(root):
        node = named(root, EDITOR, fields, fresh=True)
        return node is not None and node.get_state_set().contains(atspi.StateType.FOCUSED)

    send("key", "ctrl+s")
    buttons = wait(lambda: snapshot(modal), 5)
    if buttons is None or not activate(buttons[0]):
        raise ProbeError("conflict-cancel-not-actionable")
    if not wait(lambda: snapshot(editor), 5) or sibling.exists():
        raise ProbeError("conflict-cancel-did-not-restore-editor-without-writing")

    send("key", "ctrl+s")
    buttons = wait(lambda: snapshot(modal), 5)
    if buttons is None or not activate(buttons[2]):
        raise ProbeError("conflict-keep-both-not-actionable")

    if not wait(lambda: window(sibling.name) and snapshot(editor), 5):
        raise ProbeError("conflict-copy-did-not-reopen-focused")
    if source.read_bytes() != b"outside edit" or sibling.read_bytes() != expected:
        raise ProbeError("conflict-keep-both-content-mismatch")
    return "notes-conflict-actions-and-recovered-copy-observed"


def run_isolated(notes_path, atspi, set_reader, keyboard=False, conflict=False,
                 provisional_error=None, gap_error=None, empty_error=None, samples=None, broad=False, casefold=False, tagged=False, short=False, metadata=False, special_fold=False, ascii_prefix=False, case_free=False, code_dense=False, single_letter=False, tag_literal=False, tag_letter=False, saturated=False, repeated=False, sparse_control=False, sparse_code=False, dense_code_control=False, folded_case=False, normalized_control=False, long_paths=None):
    env = dict(os.environ)
    launched = []
    code_fixture = (folded_tags if folded_case or normalized_control
                    else sparse_code_tags if sparse_code or dense_code_control else None)
    code_control = dense_code_control or normalized_control
    with tempfile.TemporaryDirectory(prefix="jwm-notes-atspi-") as t:
        temp = Path(t)
        data = temp / "data"
        n = data / "jwm" / "notes"
        n.mkdir(parents=True)
        (n / "a.txt").write_text(INITIAL + "\n")
        (n / "z.txt").write_text(TARGET + "\n")
        os.utime(n / "a.txt", (1700010000, 1700010000))
        os.utime(n / "z.txt", (1700000000, 1700000000))
        if keyboard or gap_error is not None:
            for index in range(24):
                path = n / f"key-{index:02}.txt"
                path.write_text(f"JWM Keys target {index:02}\n", encoding="utf8")
                timestamp = 1700009000 - 100 * index
                os.utime(path, (timestamp, timestamp))
        if provisional_error is not None:
            (n / "target.txt").write_text("Verified quartz cup\nquartzneedle\n", encoding="utf8")
            (n / "decoy.txt").write_text("Prefix only quartz decoy\nquartzneedl no match\n", encoding="utf8")
            os.utime(n / "target.txt", (1700008000, 1700008000))
            os.utime(n / "decoy.txt", (1700007000, 1700007000))
            for index in range(12000):
                path = n / f"bulk-{index:05}.txt"
                path.write_text(f"Owned background note {index}\n", encoding="utf8")
                os.utime(path, (1699000000, 1699000000))
        if code_fixture:
            code_fixture.write_fixture(sys.modules[__name__], n, code_control)
        elif repeated or sparse_control:
            repeated_tags.write_fixture(sys.modules[__name__], n, sparse_control)
        elif saturated:
            saturated_tags.write_fixture(sys.modules[__name__], n)
        elif tag_literal:
            write_tag_literal_fixture(n, letter=tag_letter)
        elif single_letter:
            write_single_letter_fixture(n)
        elif empty_error is not None:
            write_long_notes_fixture(n, broad=broad, casefold=casefold, tagged=tagged, short=short, special_fold=special_fold, ascii_prefix=ascii_prefix, case_free=case_free, code_dense=code_dense)
        nested = add_long_path_fixture(n) if long_paths else None
        nested_original = long_path_snapshot(n, nested) if nested else {}
        if nested and (len(nested_original) != LONG_PATH_COUNT-2048 or
                       any(BROAD_FILTER_TERM.encode() in body or EMPTY_FILTER_TERM.encode() in body
                           for body in nested_original.values())):
            raise ProbeError("long-path-fixture-content")
        if long_paths == "deep":
            move_deep_matches(n, nested)
            nested_original = long_path_snapshot(n, nested)
            positives = {path.name for path, body in nested_original.items()
                         if BROAD_FILTER_TERM.encode() in body}
            if (len(nested_original) != LONG_PATH_COUNT-2046 or positives != set(DEEP_MATCH_NAMES)
                    or any((n / name).exists() for name in DEEP_MATCH_NAMES)):
                raise ProbeError("deep-match-fixture-not-witnessed")
        original = {path.name: path.read_bytes() for path in n.glob("*.txt")}
        if code_fixture:
            code_fixture.verify_fixture(sys.modules[__name__], original, code_control)
        elif repeated or sparse_control:
            repeated_tags.verify_fixture(sys.modules[__name__], original, sparse_control)
        elif saturated:
            saturated_tags.verify_fixture(sys.modules[__name__], original)
        elif tag_literal:
            verify_tag_literal_fixture(original, letter=tag_letter)
        if single_letter:
            verify_single_letter_fixture(original)
        if code_dense:
            verify_code_dense_fixture(original)
        if case_free:
            verify_case_free_fixture(original)
        if special_fold:
            verify_special_fold_fixture(original, ascii_prefix=ascii_prefix)
        elif short:
            # Verify actual long mixed bodies and late casefold-only hits.
            upper, lower = SHORT_FILTER_TERM.upper().encode("ascii"), SHORT_FILTER_TERM.encode("ascii")
            positives = [body for name,body in original.items() if name != "decoy.txt"]
            decoy = original.get("decoy.txt", b"")
            if (len(original) != 2048 or len(positives) != 2047 or not decoy
                    or any(len(body) < 1024 or body[:256].isascii() or upper in body[:256]
                           or lower in body or not body.endswith(upper+b"\n")
                           for body in positives)
                    or lower in decoy or upper in decoy or b"X!" not in decoy):
                raise ProbeError("short-broad-fixture-not-witnessed")
        if casefold:
            # Evidence that the new path is exercised, not a lowercase
            # literal accidentally accepted by the previous fast path.
            upper = BROAD_FILTER_TERM.upper().encode("ascii")
            lower = BROAD_FILTER_TERM.encode("ascii")
            positives = [body for name, body in original.items() if name != "decoy.txt"]
            if ("decoy.txt" not in original or len(original) != 2048
                    or len(positives) != 2047 or any(
                    upper not in body[:256] or body[:256].isascii()
                    or lower in body or len(body) < 1024 for body in positives)
                    or upper in original.get("decoy.txt", b"")
                    or lower in original.get("decoy.txt", b"")):
                raise ProbeError("casefold-broad-fixture-not-witnessed")

        for name in ("home", "config", "cache", "state", "run"):
            (temp / name).mkdir(mode=0o700)
        env.update(HOME=str(temp / "home"), XDG_DATA_HOME=str(data),
                   XDG_CONFIG_HOME=str(temp / "config"), XDG_CACHE_HOME=str(temp / "cache"),
                   XDG_STATE_HOME=str(temp / "state"), XDG_RUNTIME_DIR=str(temp / "run"),
                   LANG="C.UTF-8", LC_ALL="C.UTF-8", WINIT_UNIX_BACKEND="x11",
                   GDK_BACKEND="x11", GSETTINGS_BACKEND="memory", XDG_SESSION_TYPE="x11")
        for name in ("WAYLAND_DISPLAY", "WAYLAND_SOCKET", "NO_AT_BRIDGE",
                     "AT_SPI_BUS_ADDRESS", "GTK_MODULES", "GTK_A11Y"):
            env.pop(name, None)
        receipt = temp / "gtk-action"
        source = temp / f"{INITIAL}.md"
        initial_title = source.name if conflict else INITIAL
        if conflict:
            source.write_bytes(b"original")
        # AccessKit listens for the actual ScreenReaderEnabled property.
        # Exercise both transitions only in this owned, disposable bus.
        set_reader(False)
        try:
            control = subprocess.Popen([sys.executable, __file__, "--gtk", str(receipt)], env=env)
            launched.append(control)
            files = ["--", str(source)] if conflict else []
            trace = None
            if broad:
                trace = temp / "notes-search.log"
                # Only generated fixture metadata is emitted. No note bodies
                # or paths are in successful JWM_NOTES_SEARCH metrics.
                env["JWM_NOTES_SEARCH_TRACE"] = "1"
                with trace.open("wb") as output:
                    notes = subprocess.Popen([str(notes_path), *files], env=env, stderr=output)
            else:
                notes = subprocess.Popen([str(notes_path), *files], env=env)
            launched.append(notes)

            def ready():
                if notes.poll() is not None:
                    raise ProbeError("notes-process-exited")
                listing = xdo("search", "--all", "--onlyvisible", "--pid", str(notes.pid),
                              "--name", "^" + re.escape(initial_title) + " ", env=env)
                ids = listing.stdout.splitlines()
                return ids[0] if listing.returncode == 0 and len(ids) == 1 else None

            wid = wait(ready, 12)
            if wid is None:
                raise ProbeError("notes-x11-window-never-mapped")
            refocused = False

            def window(title):
                nonlocal refocused
                if notes.poll() is not None:
                    return False
                actual = xdo("getwindowname", wid, env=env)
                if actual.returncode or actual.stdout.rstrip("\n") != title + " — JWM 备忘录":
                    return False
                if not refocused and title == initial_title:
                    if empty_error is not None and xdo("windowraise", wid, env=env).returncode:
                        raise ProbeError("empty-list-foreground-raise-failed")
                    if xdo("windowfocus", "--sync", wid, env=env).returncode:
                        raise ProbeError("x11-focus-request-failed")
                    refocused = True
                focus = xdo("getwindowfocus", "-f", env=env)
                return focus.returncode == 0 and focus.stdout.strip() == wid

            def send(*argv):
                # Without --window, xdotool uses real XTEST input to the focused
                # window, rather than XSendEvent. Never inject to a foreign window.
                focused = xdo("getwindowfocus", "-f", env=env)
                if focused.returncode or focused.stdout.strip() != wid:
                    raise ProbeError("notes-not-focused-before-key")
                if xdo(*argv, env=env).returncode:
                    raise ProbeError("x11-key-injection-failed")

            check = None
            if keyboard:
                from gi.repository import GLib
                check = lambda *a: keyboard_results(*a, send, GLib.Error)
            elif gap_error is not None:
                check = lambda *a: clipped_gap(*a, send, gap_error)
            elif conflict:
                check = lambda *a: conflict_controls(*a, send, source)
            elif provisional_error is not None:
                check = lambda *a: provisional_search(*a, send, provisional_error)
            elif empty_error is not None:
                def clipboard():
                    result = subprocess.run(["xclip","-selection","clipboard","-o"],
                                            capture_output=True,timeout=3,env=env)
                    return result.stdout if result.returncode == 0 else None
                def set_clipboard(value):
                    subprocess.run(["xclip", "-selection", "clipboard", "-i"],
                                   input=value.encode("utf8"), stdout=subprocess.DEVNULL,
                                   stderr=subprocess.DEVNULL, timeout=3, env=env, check=True)
                if code_fixture:
                    check = lambda *a: saturated_tags.check(sys.modules[__name__], *a, send, empty_error, n, samples, clipboard, trace, set_clipboard, fixture=code_fixture.fixture(code_control))
                elif repeated or sparse_control:
                    check = lambda *a: saturated_tags.check(sys.modules[__name__], *a, send, empty_error, n, samples, clipboard, trace, set_clipboard, fixture=repeated_tags.fixture(sparse_control))
                elif saturated:
                    check = lambda *a: saturated_tags.check(sys.modules[__name__], *a, send, empty_error, n, samples, clipboard, trace, set_clipboard)
                else:
                    check = lambda *a: empty_filter_benchmark(*a, send, empty_error, n, samples, clipboard, broad=broad, trace=trace, tagged=tagged, short=short, metadata=metadata, set_clipboard=set_clipboard, special_fold=special_fold, case_free=case_free, single_letter=single_letter, tag_literal=tag_literal, tag_letter=tag_letter, long_paths=long_paths, nested=nested, nested_expected=nested_original)
            outcome = evaluate(atspi, control.pid, notes.pid, receipt, window, 7,
                               enable_reader=lambda: set_reader(True), keyboard=check,
                               initial_title=initial_title)
            if (keyboard or gap_error is not None or provisional_error is not None or empty_error is not None) and {path.name: path.read_bytes() for path in n.glob("*.txt")} != original:
                raise ProbeError("keyboard-navigation-modified-notebook")
            if nested and long_path_snapshot(n, nested) != nested_original:
                raise ProbeError("long-path-navigation-modified-notebook")
            return outcome
        finally:
            for child in reversed(launched):
                if child.poll() is None:
                    child.kill()
                child.wait(timeout=3)


def failure_payload(exc):
    if isinstance(exc, ProbeError):
        return {"outcome": str(exc)}
    # Keep the stable failure classification. A traceback location and code
    # help distinguish fixture, bus and toolkit failures without logging
    # exception messages, environment values or temporary absolute paths.
    frames = []
    trace = exc.__traceback__
    while trace is not None:
        frame = trace.tb_frame
        if frame.f_globals.get("__name__") == __name__:
            frames.append(f"{frame.f_code.co_name}:{trace.tb_lineno}")
        trace = trace.tb_next
    payload = {
        "outcome": "probe-transport-or-fixture-error",
        "error_type": type(exc).__name__,
        "probe_stack": frames[-4:],
    }
    code = getattr(exc, "code", None)
    if not isinstance(code, int):
        code = getattr(exc, "errno", None)
    if isinstance(code, int):
        payload["error_code"] = code
    if getattr(exc, "domain", None) == "atspi_error":
        payload["error_domain"] = "atspi_error"
        payload["retired_accessible_object"] = retired_atspi_node(exc)
    return payload


def main():
    args = argparse.ArgumentParser(description=__doc__)
    args.add_argument("--gtk", type=Path, help=argparse.SUPPRESS)
    args.add_argument("--notes", type=Path)
    args.add_argument("--expect", choices=("baseline", "working", "keyboard", "conflict", "provisional", "clipped-gap", "empty-filter", "broad-filter"))
    args.add_argument("--benchmark-label", choices=("baseline","candidate"))
    special = args.add_mutually_exclusive_group()
    special.add_argument("--casefold-broad", action="store_true")
    special.add_argument("--tagged-broad", action="store_true")
    special.add_argument("--short-broad", action="store_true")
    special.add_argument("--single-letter-broad", action="store_true")
    special.add_argument("--special-fold-broad", action="store_true")
    special.add_argument("--metadata-broad", action="store_true")
    special.add_argument("--observed-id-broad", choices=("warm", "sparse", "deep"))
    special.add_argument("--case-free-broad", action="store_true")
    special.add_argument("--tag-literal-broad", action="store_true")
    special.add_argument("--tag-letter-broad", action="store_true")
    special.add_argument("--saturated-tags", action="store_true")
    special.add_argument("--repeated-tags", action="store_true")
    special.add_argument("--sparse-tags-control", action="store_true")
    special.add_argument("--sparse-code-tags", action="store_true")
    special.add_argument("--dense-code-control", action="store_true")
    special.add_argument("--folded-tags", action="store_true")
    special.add_argument("--normalized-tags-control", action="store_true")
    args.add_argument("--receipt-json", type=Path)
    args.add_argument("--ascii-prefix", action="store_true")
    args.add_argument("--code-dense", action="store_true")
    opt = args.parse_args()
    receipt_fixture = opt.saturated_tags or opt.repeated_tags or opt.sparse_tags_control or opt.sparse_code_tags or opt.dense_code_control or opt.folded_tags or opt.normalized_tags_control
    if receipt_fixture != (opt.receipt_json is not None):
        args.error("tag receipt fixture and --receipt-json must be used together")
    if opt.code_dense and not opt.tagged_broad:
        args.error("--code-dense requires --tagged-broad")
    if opt.ascii_prefix and not opt.special_fold_broad:
        args.error("--ascii-prefix requires --special-fold-broad")
    if (os.getenv("JWM_ATSPI_ISOLATED") != "1" or not os.getenv("DISPLAY")
            or not os.getenv("DBUS_SESSION_BUS_ADDRESS") or os.getenv("AT_SPI_BUS_ADDRESS")):
        args.error("use a fresh private D-Bus session and Xvfb test display")
    if opt.gtk:
        gtk_control(opt.gtk)
        return 0
    if not opt.notes or not opt.expect:
        args.error("--notes and --expect are required")
    if (opt.expect in ("empty-filter", "broad-filter")) != (opt.benchmark_label is not None):
        args.error("filter benchmark requires an explicit baseline/candidate label")
    if (opt.casefold_broad or opt.tagged_broad or opt.short_broad or opt.special_fold_broad or opt.metadata_broad or opt.case_free_broad or opt.single_letter_broad or opt.tag_literal_broad or opt.tag_letter_broad or opt.observed_id_broad or receipt_fixture) and opt.expect != "broad-filter":
        args.error("special fixture requires broad-filter")
    import gi
    gi.require_version("Atspi", "2.0")
    from gi.repository import Atspi, Gio, GLib

    def set_reader(enabled):
        conn = Gio.bus_get_sync(Gio.BusType.SESSION, None)
        address = ("org.a11y.Bus", "/org/a11y/bus", "org.freedesktop.DBus.Properties")
        status = "org.a11y.Status"
        prop = "ScreenReaderEnabled"
        conn.call_sync(*address, "Set",
                       GLib.Variant("(ssv)", (status, prop, GLib.Variant("b", enabled))),
                       None, Gio.DBusCallFlags.NONE, 3000, None)
        value = conn.call_sync(*address, "Get", GLib.Variant("(ss)", (status, prop)),
                               GLib.VariantType("(v)"), Gio.DBusCallFlags.NONE, 3000, None)
        if value.get_child_value(0).get_variant().get_boolean() != enabled:
            raise ProbeError("screen-reader-state-not-confirmed")

    samples = []
    try:
        if Atspi.init() != 0:
            raise ProbeError("atspi-init-failed")
        Atspi.set_timeout(1500, 3000)
        outcome = run_isolated(opt.notes.resolve(), Atspi, set_reader,
                               keyboard=opt.expect == "keyboard", conflict=opt.expect == "conflict",
                               provisional_error=GLib.Error if opt.expect == "provisional" else None,
                               gap_error=GLib.Error if opt.expect == "clipped-gap" else None,
                               empty_error=GLib.Error if opt.expect in ("empty-filter", "broad-filter") else None,
                               samples=samples, broad=opt.expect == "broad-filter",
                               casefold=opt.casefold_broad, tagged=opt.tagged_broad, short=opt.short_broad or opt.special_fold_broad, metadata=opt.metadata_broad, special_fold=opt.special_fold_broad, ascii_prefix=opt.ascii_prefix, case_free=opt.case_free_broad, code_dense=opt.code_dense, single_letter=opt.single_letter_broad, tag_literal=opt.tag_literal_broad or opt.tag_letter_broad, tag_letter=opt.tag_letter_broad, saturated=opt.saturated_tags, repeated=opt.repeated_tags, sparse_control=opt.sparse_tags_control, sparse_code=opt.sparse_code_tags, dense_code_control=opt.dense_code_control, folded_case=opt.folded_tags, normalized_control=opt.normalized_tags_control, long_paths=opt.observed_id_broad)
    except (ProbeError, GLib.Error, OSError, AttributeError, TypeError,
            subprocess.SubprocessError) as exc:
        print(json.dumps(failure_payload(exc)))
        return 2
    result = {"backend": "x11", "outcome": outcome,
              "gtk_positive_control": "action-observed", "screen_reader_enabled": True,
              "speech": "not-tested"}
    if opt.expect in ("empty-filter", "broad-filter"):
        result.update(variant=opt.benchmark_label, notes=2048, warm_index=True, samples=samples)
    if opt.folded_tags or opt.normalized_tags_control:
        result.update(notes=128, **{folded_tags.fixture(opt.normalized_tags_control).FIXTURE_KEY: True})
    elif opt.sparse_code_tags or opt.dense_code_control:
        result.update(notes=128, **{sparse_code_tags.fixture(opt.dense_code_control).FIXTURE_KEY: True})
    elif opt.repeated_tags or opt.sparse_tags_control:
        result.update(notes=128, **{repeated_tags.fixture(opt.sparse_tags_control).FIXTURE_KEY: True})
    elif opt.saturated_tags:
        result.update(notes=128, saturated_tags_fixture=True)
    elif opt.tag_literal_broad or opt.tag_letter_broad:
        result.update(tag_literal_fixture=True, hit_query=TAG_LETTER_QUERY if opt.tag_letter_broad else TAG_LITERAL_QUERY,
                      miss_query=TAG_LETTER_MISS if opt.tag_letter_broad else TAG_LITERAL_MISS,
                      tag_only_query=TAG_ONLY_QUERY, tag_only_verified_matches=2047,
                      code_decoy_excluded=True, literal_decoy_excluded=True, late_literal_witness=True)
        if opt.tag_letter_broad:
            result.update(tag_letter_fixture=True, ascii_uppercase_hit_witness=True,
                          fullwidth_letter_negative=True, miss_only_on_code_decoy=True)
    elif opt.single_letter_broad:
        result.update(single_letter_fixture=True, x_query="x", xy_query="xy",
                      x_verified_matches=2047, xy_verified_matches=2046, rapid_xy_verified=True)
    elif opt.expect == "broad-filter":
        result.update(expected_matches=len(CASE_FREE_POSITIVES) if opt.case_free_broad else 2047, prefix_decoy_excluded=True,
                      casefold_fixture=opt.casefold_broad)
        if opt.case_free_broad:
            result.update(case_free_fixture=True, case_free_misses=2044, late_literal_witness=True)
        if opt.short_broad or opt.special_fold_broad:
            result.update(short_fixture=True, late_casefold_witness=True)
        if opt.special_fold_broad:
            result.update(special_fold_fixture=True, cross_mapping_witness=True)
            if opt.ascii_prefix:
                result.update(ascii_prefix_fixture=True, admission_boundary_witness=True)
        if opt.tagged_broad:
            result.update(tagged_fixture=True, code_decoy_excluded=True)
            if opt.code_dense:
                result.update(code_dense_fixture=True, code_dense_rows=CODE_DENSE_ROWS)
        if opt.metadata_broad:
            result.update(metadata_fixture=True, metadata_touched=METADATA_TOUCH_COUNT)
    if opt.observed_id_broad:
        result.update(notes=LONG_PATH_COUNT, long_paths=opt.observed_id_broad,
                      long_path_metadata_touched=(LONG_PATH_TOUCH if opt.observed_id_broad == "sparse"
                                                  else LONG_PATH_TOUCH-1 if opt.observed_id_broad == "deep" else 0))
        if opt.observed_id_broad == "deep" and outcome == "notes-broad-filter-actionable-order-and-replacement-observed":
            result.update(deep_matching_source_versions=4, deep_stale_replacement_rejected=True)
    print(json.dumps(result))
    expected = {
        "baseline": "notes-no-atspi-application-for-pid",
        "working": "notes-named-controls-action-and-focus-observed",
        "keyboard": "notes-keyboard-down-up-escape-reveal-and-enter-observed",
        "conflict": "notes-conflict-actions-and-recovered-copy-observed",
        "provisional": "notes-provisional-nonactionable-then-verified-open",
        "clipped-gap": "notes-clipped-gap-preserves-editor-and-visible-rows-open",
        "empty-filter": "notes-empty-filter-actionable-order-and-replacement-observed",
        "broad-filter": "notes-broad-filter-actionable-order-and-replacement-observed",
    }[opt.expect]
    if opt.folded_tags or opt.normalized_tags_control:
        expected = folded_tags.fixture(opt.normalized_tags_control).SUCCESS
    elif opt.sparse_code_tags or opt.dense_code_control:
        expected = sparse_code_tags.fixture(opt.dense_code_control).SUCCESS
    elif opt.repeated_tags or opt.sparse_tags_control:
        expected = repeated_tags.fixture(opt.sparse_tags_control).SUCCESS
    elif opt.saturated_tags:
        expected = saturated_tags.SUCCESS
    elif opt.tag_letter_broad:
        expected = TAG_LETTER_SUCCESS
    elif opt.tag_literal_broad:
        expected = TAG_LITERAL_SUCCESS
    elif opt.single_letter_broad:
        expected = "notes-single-letter-actionable-order-and-replacement-observed"
    if receipt_fixture and outcome == expected:
        saturated_tags.write_receipt(opt.receipt_json, result, expected)
    return 0 if outcome == expected else 1


if __name__ == "__main__":
    raise SystemExit(main())
