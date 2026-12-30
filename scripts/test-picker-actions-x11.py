#!/usr/bin/env python3
"""Drive real picker actions on disposable X11RB and XCB desktops.

Build jwm first. Requires Xvfb with GLX, dbus-run-session, xdotool and xclip.
With xmodmap installed, also check Unicode input on the private X server.
Playback stops at a private argv recorder. The fixture never starts a real
player or uses the caller's display, clipboard, media library or IPC socket.
"""
import argparse
import importlib.util
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location("private_desktop", ROOT / "eva/tests/desktop-ipc.py")
FIXTURE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(FIXTURE)


def run_case(binary, backend, work, children):
    env = FIXTURE.isolated_environment()
    for var in ("HOME", "XDG_CONFIG_HOME", "XDG_RUNTIME_DIR", "XDG_CACHE_HOME",
                "XDG_STATE_HOME", "XDG_DATA_HOME"):
        (work / var).mkdir(mode=0o700)
        env[var] = str(work / var)
    # Keep an installed GTK clock from launching portal and GVFS helpers
    # whose mounts can outlive the private D-Bus session at shutdown.
    env.update(LIBGL_ALWAYS_SOFTWARE="1", JWM_COMPOSITOR_API="glx", JWM_DESKTOP_CLOCK="0",
               DBUS_SYSTEM_BUS_ADDRESS="unix:path=" + str(work / "no-system-bus"))
    env["DISPLAY"] = children.display("Xvfb", env, work)
    ipc = work / "XDG_RUNTIME_DIR/jwm-ipc.sock"

    # JWM prefers a sibling player. Give the test its own executable directory
    # even when the developer has also built the production player.
    local = work / "bin"
    local.mkdir()
    shutil.copy2(binary, local / "jwm")
    env["PATH"] = str(local) + os.pathsep + env["PATH"]
    (local / "mpv").symlink_to("/bin/false")
    probe = local / "jwm-player"
    probe.write_text("""#!/bin/sh
printf '%s\\n' "$@" > "$HOME/args.tmp"
mv "$HOME/args.tmp" "$HOME/args"
""")
    probe.chmod(0o700)
    home = work / "HOME"
    tracks = [home / "Music" / artist / "Album/Concert 01.M4B" for artist in ("Orchid", "Plum")]
    for track in tracks:
        track.parent.mkdir(parents=True)
        track.touch()
    for index in range(513):
        (home / f"Music/{index:04}.mp3").touch()

    def run(*args):
        return subprocess.check_output(args, env=env, timeout=10)

    # Assign spare keycodes before the WM reads its XKB map. xdotool type
    # temporarily remaps keys during input, which can hide decoding errors.
    clusters = ("e\u0301", "🇨🇳", "👩🏽‍💻", "葛\U000e0100", "字")
    if shutil.which("xmodmap", path=env["PATH"]):
        codes = {ch: str(225 + i) for i, ch in enumerate(dict.fromkeys("".join(clusters)))}
        mappings = []
        for ch, code in codes.items():
            mappings.extend(("-e", f"keycode {code} = U{ord(ch):04X}"))
        run("xmodmap", *mappings)
    else:
        print(f"SKIP {backend} Unicode input (xmodmap unavailable)")
        clusters = ()

    run(local / "jwm", "--backend", backend, "--gen-config")
    config = work / "XDG_CONFIG_HOME/jwm/config_x11.toml"
    text = FIXTURE.disable_desktop_shell(config.read_text())
    text = FIXTURE.edit_setting(text, "status_bar", "show_bar", "false")
    text = FIXTURE.edit_setting(text, "behavior", "wallpaper_effect", '"off"', False)
    config.write_text(text)
    wm = children.spawn(["dbus-run-session", "--", local / "jwm", "--backend", backend],
                        env, work / "jwm.log")

    def wait(predicate, label):
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline and wm.poll() is None:
            if predicate():
                return
            time.sleep(.05)
        raise RuntimeError(f"{backend} did not reach {label}")

    def key(chord):
        run("xdotool", "key", "--clearmodifiers", chord)

    def type_text(value):
        run("xdotool", "type", "--clearmodifiers", "--delay", "40", value)

    def panel():
        return FIXTURE.query(ipc, "get_system_ui")["kind"]

    # The socket may exist before the listener is ready. The first software
    # render can also outlast one IPC read. Only repeat read-only probes.
    def ready(query, field, expected):
        if not ipc.is_socket():
            return False
        try:
            return FIXTURE.query(ipc, query)[field] == expected
        except (ConnectionRefusedError, TimeoutError):
            return False

    wait(lambda: ready("get_version", "backend", backend), "IPC backend")
    original = "Project\n    notes\t123"
    for text in (original, "Other text"):
        FIXTURE.command(ipc, "clipboard_record", {"text": text})
    key("ctrl+alt+v")
    wait(lambda: ready("get_system_ui", "kind", "clipboard_picker"), "clipboard")
    type_text("project notes")
    key("ctrl+p")

    def copies():
        return FIXTURE.query(ipc, "get_clipboard")["entries"]

    # The pin changes picker order without changing the active clipboard.
    # A newer matching copy must not steal the highlighted item's Enter.
    wait(lambda: copies()[1]["pinned"], "pin filtered copy")
    assert copies()[0]["preview"] == "Other text"
    FIXTURE.command(ipc, "clipboard_record", {"text": "Project notes from another window"})
    wait(lambda: len(copies()) == 3 and copies()[2]["pinned"], "new matching copy")
    key("Return")
    wait(lambda: not panel(), "clipboard selection")

    def selection_owned(expected):
        # The panel closes when the offer is queued. The clipboard worker
        # still needs to claim the X selection before xclip can read it.
        result = subprocess.run(["xclip", "-selection", "clipboard", "-out"],
                                env=env, capture_output=True, timeout=5)
        return result.returncode == 0 and result.stdout == expected.encode()

    wait(lambda: selection_owned(original), "clipboard ownership")
    wait(lambda: copies()[0]["pinned"], "pin survived copy")
    key("ctrl+alt+v")
    wait(lambda: panel() == "clipboard_picker", "reopened clipboard")
    # Restrict by state and kind, then remove the highlighted row from
    # the filter. Neither action key may target the remaining visible row.
    type_text("is:unpinned type:text")
    key("ctrl+p")
    wait(lambda: copies()[1]["pinned"], "pin first unpinned text")
    key("Delete")
    key("Return")
    assert panel() == "clipboard_picker" and len(copies()) == 3
    key("ctrl+u")
    type_text("type:text is:pinned another window")
    key("ctrl+p")
    wait(lambda: not copies()[1]["pinned"], "unpin filtered copy")
    assert copies()[0]["pinned"]
    key("ctrl+u")
    # A filtered cleanup must still drop *all* unpinned entries, keeping
    # the hidden pin, the current clipboard and the open panel intact.
    type_text("other text")
    key("ctrl+shift+Delete")
    key("Escape")
    assert panel() == "clipboard_picker"
    assert len(copies()) == 3
    key("ctrl+shift+Delete")
    key("Return")
    wait(lambda: len(copies()) == 1 and copies()[0]["pinned"], "clear unpinned")
    assert panel() == "clipboard_picker"
    assert run("xclip", "-selection", "clipboard", "-out") == original.encode()
    key("ctrl+u")
    key("ctrl+p")
    wait(lambda: not copies()[0]["pinned"], "unpin")
    # The guide appears beyond the link's IPC preview. Newer prose
    # mentioning the same word must not receive the pin.
    link = "https://example.test/" + "x" * 90 + "/Guide"
    FIXTURE.command(ipc, "clipboard_record", {"text": link})
    FIXTURE.command(ipc, "clipboard_record", {"text": "Guide notes"})
    # Switch categories without rewriting the phrase. The clipboard stays
    # untouched as the filter passes through an empty list and back.
    type_text("guide")
    key("ctrl+Tab")  # pinned
    key("ctrl+Tab")  # links
    key("ctrl+p")
    wait(lambda: copies()[1]["pinned"], "pin link via filter cycling")
    assert not copies()[0]["pinned"] and selection_owned(original)
    key("ctrl+shift+Tab")  # pinned
    key("ctrl+p")
    wait(lambda: not copies()[1]["pinned"], "unpin via reverse filter cycling")
    assert panel() == "clipboard_picker" and selection_owned(original)
    key("ctrl+u")
    type_text("type:link guide")
    key("ctrl+p")
    wait(lambda: len(copies()) == 3 and copies()[1]["pinned"], "pin matching web link")
    assert "Guide" not in copies()[1]["preview"] and not copies()[0]["pinned"]
    assert run("xclip", "-selection", "clipboard", "-out") == original.encode()
    key("Escape")
    wait(lambda: not panel(), "close clipboard")

    # Hours and miles are incompatible. Completing the unit as minutes
    # previews a value, and only the next Enter may replace the clipboard.
    history = [entry["preview"] for entry in copies()]
    key("alt+r")
    wait(lambda: panel() == "launcher", "conversion launcher")
    type_text("=2 h to mi")
    key("ctrl+a")
    type_text("=7+6")
    key("ctrl+z")
    key("Return")
    assert panel() == "launcher" and selection_owned(original)
    type_text("n")
    assert selection_owned(original)
    assert [entry["preview"] for entry in copies()] == history
    key("Return")
    wait(lambda: not panel(), "accepted conversion")
    wait(lambda: selection_owned("120"), "numeric conversion without the unit")
    assert copies()[0]["preview"] == "120"

    # A slash belongs to the speed unit here. In the volume query the
    # first exponent belongs to the number and the second to the unit.
    previous = "120"
    for query, expected in [
        ("sqrt(3^2 + 4^2)", "5"),
        ("abs(-5)+round(2.5)", "8"),
        ("sqrt(81) m to cm", "900"),
        ("max(2^3,min(10,6),-2)", "8"),
        ("avg(10,20,30) min to s", "1200"),
        ("sum(1e16,1,-1e16)", "1"),
        ("15% off (200+40)", "204"),
        ("base: 0o755 to dec", "493"),
        ("base: 9007199254740993 to hex", "0x20000000000001"),
        ("base: 0xffff_ffff_ffff_ffff to bin", "0b" + "1" * 64),
        ("25% of 2 h to min", "30"),
        ("1h30min + 45min to min", "135"),
        ("1 GiB - 256 MiB to MiB", "768"),
        ("1 ft - 12 in to mi", "0"),
        ("pct(30,200)", "15"),
        ("change(100,80)", "-20"),
        ("adjust(240,15)", "276"),
        ("7%4", "3"),
        ("100 Mbps to MB/s", "12.5"),
        ("1 GiB at avg(80,120) Mbps to s", "85.89934592"),
        ("8 Mbps for 1min30s to MB", "90"),
        ("1 GB over 80s to Mbps", "100"),
        ("1e308 B/s for 1e3 ms to B", "1e308"),
        ("1e-300 TB at 1e24 bps to ms", "8e-309"),
        ("2*pi m to cm", "628.31853071796"),
        ("90 km/h to m/s", "25"),
        ("150 km at 60 km/h to min", "150"),
        ("90 km/h for 1h30min to km", "135"),
        ("5 km over 25min to km/h", "12"),
        ("2^3 ft^3 to L", "226.534772736"),
        ("1h30min to s", "5400"),
        ("1 m3 2 L to L", "1002"),
        ("5 ft 10 in to cm", "177.8"),
        ("1 GiB 512 MiB to MiB", "1536"),
    ]:
        key("alt+r")
        wait(lambda: panel() == "launcher", f"open launcher for {query}")
        type_text(query)
        assert panel() == "launcher" and selection_owned(previous), query
        key("Return")
        wait(lambda: not panel(), f"close launcher after {query}")
        wait(lambda: selection_owned(expected), f"copy numeric result of {query}")
        assert copies()[0]["preview"] == expected, query
        previous = expected

    key("alt+r")
    wait(lambda: panel() == "launcher", "invalid calculations")
    for query in (
        "=1h30cm to s", "=sqrt(-1)^0", "=abs(42", "=avg(1,)",
        "=9e307 kg - 9e307 kg to lb",
        "=1h - 2m to min", "=1h + 2 to min", "=25 C + 1 C to F",
        "base: 0b102 to dec", "base: 18446744073709551616 to hex",
        "=15% of", "=101% off 20", "=pct(1,0)", "=change(0,2)",
        "=1 GB at 0 Mbps to s", "=1e-325 GB at 1 Mbps to s",
        "=1 km at 0 mph to min", "=1 km over 0s to mph", "=1 MB at 3 m/s to s",
    ):
        key("ctrl+u")
        type_text(query)
        key("Return")
        assert panel() == "launcher" and selection_owned(previous), query
    key("Escape")
    wait(lambda: not panel(), "dismiss invalid conversion")

    # Match the parsed host even when a newer link mentions it in its path.
    # An unfinished exclusion must not enable destructive or copy actions.
    for url in [
        "https://docs.example.test/help?topic=copy&utm_source=receipt#keys",
        "https://example.test/help?utm_source=receipt",
        "https://notexample.test/docs.example.test?utm_source=receipt",
        "https://cdn.example.test/manual",
    ]:
        FIXTURE.command(ipc, "clipboard_record", {"text": url})
    key("ctrl+alt+v")
    wait(lambda: panel() == "clipboard_picker", "site filter")
    type_text("domain:example.test is:cleanable -host:")
    before = copies()
    key("Delete")
    key("F1")
    key("Return")
    assert panel() == "clipboard_picker" and selection_owned(previous)
    assert copies() == before
    type_text("example.test")
    key("F1")
    previous = "https://docs.example.test/help?topic=copy#keys"
    wait(lambda: not panel() and selection_owned(previous), "clean matching subdomain only")

    # The preview collapses whitespace. Check the actual X selection
    # to distinguish literal tabs and newlines from JSON escapes.
    for chord, left, right, expected in [
        ("F4", "Sheet4 North", "Sheet4 South", "Sheet4 North\tSheet4 South"),
        ("F5", 'Sheet5 "A",B', "Sheet5\nC", '"Sheet5 ""A"",B","Sheet5\nC"'),
        ("F6", 'Sheet6 "A",B', "Sheet6\nC", json.dumps(['Sheet6 "A",B', "Sheet6\nC"], separators=(",", ":"))),
    ]:
        for entry in (right, left):
            FIXTURE.command(ipc, "clipboard_record", {"text": entry})
        key("ctrl+alt+v")
        wait(lambda: panel() == "clipboard_picker", "marked copies")
        type_text("age:<5m " + left.split()[0])
        key("ctrl+a")
        key(chord)
        assert panel() == "clipboard_picker" and selection_owned(previous)
        key("Return")
        wait(lambda: not panel() and selection_owned(expected), f"copy format {chord}")
        previous = expected

    # Retrieve the F6 result despite two newer copies containing the same
    # word. The trailing comma disqualifies the newest array.
    array = previous
    obj = '{ "Sheet6": [1, 2] }'
    for entry in (obj, '["Sheet6",]'):
        FIXTURE.command(ipc, "clipboard_record", {"text": entry})
    for query, expected in [("is:object Sheet6", obj), ("is:array Sheet6", array)]:
        key("ctrl+alt+v")
        wait(lambda: panel() == "clipboard_picker", "reopen JSON history")
        type_text(query)
        key("Return")
        wait(lambda: not panel() and selection_owned(expected), query)
        previous = expected

    # Reflow one object without changing duplicate keys, escapes or numbers.
    raw_json = r'{ "Layout42":1.20e+03, "Layout42" : ["a  b\u0020",{}] }'
    pretty = (
        '{\n  "Layout42": 1.20e+03,\n  "Layout42": [\n'
        '    "a  b\\u0020",\n    {}\n  ]\n}'
    )
    compact = r'{"Layout42":1.20e+03,"Layout42":["a  b\u0020",{}]}'
    for chord, expected in [("F4", pretty), ("F5", compact), ("Return", raw_json)]:
        FIXTURE.command(ipc, "clipboard_record", {"text": raw_json})
        key("ctrl+alt+v")
        wait(lambda: panel() == "clipboard_picker", "single JSON copy")
        type_text("is:object Layout42")
        key(chord)
        wait(lambda: not panel() and selection_owned(expected), f"single JSON {chord}")
        previous = expected

    # The newer entry has the same prefix but only one word. Check the
    # Unicode whitespace in the actual selection, including the full-width space.
    phrase = "WordProbe\t  上海桌面\u3000review"
    for entry in (phrase, "WordProbe"):
        FIXTURE.command(ipc, "clipboard_record", {"text": entry})
    key("ctrl+alt+v")
    wait(lambda: panel() == "clipboard_picker", "word count filter")
    type_text("WordProbe -words:1-")
    before = copies()
    key("Delete")
    key("Return")
    assert panel() == "clipboard_picker" and selection_owned(previous) and copies() == before
    type_text("2 words:3..4")
    key("Return")
    wait(lambda: not panel() and selection_owned(phrase), "copy by word count")
    previous = phrase

    # Read the selection byte for byte, including CRLF and the absence
    # of a trailing newline when the last duplicate is removed.
    for raw, expected in [
        ("Red\r\nBlue\r\nRed\r\n", "Red\r\nBlue\r\n"),
        ("  Red\nred\nRed\r\nred", "  Red\nred\nRed"),
    ]:
        FIXTURE.command(ipc, "clipboard_record", {"text": raw})
        key("ctrl+alt+v")
        wait(lambda: panel() == "clipboard_picker", "repeated lines")
        # A partial exclusion must not target an unrelated copy, even
        # briefly. The completed range includes both boundary counts.
        type_text("is:duplicates red -lines:5-")
        key("F3")
        key("Return")
        assert panel() == "clipboard_picker" and selection_owned(previous)
        key("ctrl+u")
        type_text("is:duplicates lines:3-4 pos:1..2 red")
        key("F3")
        wait(lambda: not panel(), "copy unique lines")
        wait(lambda: selection_owned(expected), "distinct lines in original order")
        previous = expected

    # Check the actual X selection. IPC previews collapse whitespace, so they
    # cannot distinguish a dedented copy from the original.
    paragraph = "  桌面\r\n    体验\n  Project notes\n"
    for chord, expected in [
        ("F1", "桌面体验 Project notes"),
        ("F2", "桌面\r\n  体验\nProject notes\n"),
        ("Return", paragraph),
    ]:
        FIXTURE.command(ipc, "clipboard_record", {"text": paragraph})
        key("ctrl+alt+v")
        wait(lambda: panel() == "clipboard_picker", "multiline clipboard")
        type_text("is:multiline")
        key(chord)
        wait(lambda: not panel(), f"close clipboard after {chord}")
        wait(lambda: selection_owned(expected), f"multiline clipboard {chord}")

    # Both copies match the phrase. Colors must skip the newer note and
    # convert the standalone value without replacing either original.
    color, note = "#F0a", "border: #F0a"
    for text in (color, note):
        FIXTURE.command(ipc, "clipboard_record", {"text": text})
    key("ctrl+alt+v")
    wait(lambda: panel() == "clipboard_picker", "color clipboard")
    type_text("type:color f0a")
    assert selection_owned(paragraph)
    key("F2")
    wait(lambda: not panel(), "copy color as RGB")
    rgb = "rgb(255, 0, 170)"
    wait(lambda: selection_owned(rgb), "RGB selection")
    assert [entry["preview"] for entry in copies()[:3]] == [rgb, note, color]

    # Keep the first mark even when the next filter hides it. Repeating
    # Ctrl+A must neither toggle marks off nor publish a partial selection.
    for text in ("Batch Alpha", "Batch Beta", "Heading", "Unrelated"):
        FIXTURE.command(ipc, "clipboard_record", {"text": text})
    key("ctrl+alt+v")
    wait(lambda: panel() == "clipboard_picker", "combine filtered text")
    type_text("heading")
    key("ctrl+space")
    key("ctrl+u")
    type_text("batch")
    key("ctrl+a")
    key("ctrl+a")
    key("F3")
    # Wait for the picker to process the keys. Moving Alpha to the top of
    # the list must not change the order in which the copies were marked.
    key("Down")
    key("ctrl+p")
    wait(lambda: any(entry["preview"] == "Batch Alpha" and entry["pinned"]
                     for entry in copies()), "pin the last marked copy")
    assert copies()[0]["preview"] == "Unrelated"
    assert panel() == "clipboard_picker" and selection_owned(rgb)
    key("Return")
    wait(lambda: not panel(), "copy all matching text")
    combined = "Heading, Batch Beta, Batch Alpha"
    wait(lambda: selection_owned(combined), "filtered copies in selection order")
    assert copies()[0]["preview"] == combined

    # Reverse a filtered batch without publishing intermediate text. A
    # matching URL and multiline note must both stay out of the join.
    for text in ("Sprint one", "Sprint two", "https://example.org/sprint", "Sprint\nnotes"):
        FIXTURE.command(ipc, "clipboard_record", {"text": text})
    key("ctrl+alt+v")
    wait(lambda: panel() == "clipboard_picker", "exclude fields")
    type_text("sprint -type:link -is:multiline")
    key("ctrl+Tab")  # custom filters are never rewritten
    key("ctrl+a")
    key("F3")
    key("ctrl+r")
    key("ctrl+p")
    wait(lambda: any(entry["preview"] == "Sprint two" and entry["pinned"]
                     for entry in copies()), "reverse and pin highlighted entry")
    assert panel() == "clipboard_picker" and selection_owned(combined)
    key("Return")
    wait(lambda: not panel(), "copy in reverse order")
    wait(lambda: selection_owned("Sprint one, Sprint two"), "oldest matching text first")

    # Undo the repeated deletion as a single edit. Enter on the restored
    # no-match filter must leave both the panel and X selection untouched.
    FIXTURE.command(ipc, "clipboard_record", {"text": "Draft for review"})
    key("ctrl+alt+v")
    wait(lambda: panel() == "clipboard_picker", "clipboard query edits")
    type_text("review")
    for symbol in ("x", "BackSpace"):
        run("xdotool", "key", "--clearmodifiers", "--repeat", "3", "--delay", "45", symbol)
    key("ctrl+z")
    key("Return")
    assert panel() == "clipboard_picker" and selection_owned("Sprint one, Sprint two")
    key("ctrl+shift+z")
    key("Return")
    wait(lambda: not panel(), "reapply repeated deletion")
    wait(lambda: selection_owned("Draft for review"), "copy the restored match")

    if clusters:
        original_spelling = "Café\n\t字"
        FIXTURE.command(ipc, "clipboard_record", {"text": original_spelling})
        # A newer copy lacks the accent. An incomplete key sequence must
        # not make the test pass by matching a prefix of either entry.
        FIXTURE.command(ipc, "clipboard_record", {"text": "Cafe 字"})
        key("ctrl+alt+v")
        wait(lambda: panel() == "clipboard_picker", "Unicode clipboard search")
        type_text("caf")
        for ch in "e\u0301":
            key(codes[ch])
        key("space")
        key(codes["字"])
        key("Return")
        wait(lambda: not panel(), "match equivalent Unicode spellings")
        wait(lambda: selection_owned(original_spelling), "copy original spelling and whitespace")

    with socket.socket(socket.AF_UNIX) as client:
        client.settimeout(5)
        client.connect(str(ipc))
        client.sendall(b'{"subscribe":["notification"]}\n')
        with client.makefile("rb") as events:
            assert json.loads(events.readline())["success"]
            notice = FIXTURE.command(ipc, "notify", {
                "app": "Build", "title": "Update", "body": "CD 1",
                "actions": ["later", "Later", "restart", "Restart"]
            })["data"]["id"]
            newer = FIXTURE.command(ipc, "notify", {
                "app": "Chat", "title": "Other update", "body": "CD 1"
            })["data"]["id"]
            key("alt+F11")
            wait(lambda: panel() == "notification_center", "notification center")
            key("slash")
            # Search text includes legacy command keys. None may invoke a
            # chip, dismiss a row or clear history while editing the filter.
            type_text("cd 1 build update")
            wait(lambda: FIXTURE.query(ipc, "get_notifications")["selected_id"] == notice,
                 "match sender, body and title")
            for cluster in clusters:
                for ch in cluster:
                    key(codes[ch])
                wait(lambda: FIXTURE.query(ipc, "get_notifications")["selected_id"] is None,
                     f"no match after typing {cluster!r}")
                key("BackSpace")
                wait(lambda: FIXTURE.query(ipc, "get_notifications")["selected_id"] == notice,
                     f"delete {cluster!r} in one edit")
                key("ctrl+z")
                wait(lambda: FIXTURE.query(ipc, "get_notifications")["selected_id"] is None,
                     f"undo deletion of {cluster!r}")
                key("ctrl+y")
                wait(lambda: FIXTURE.query(ipc, "get_notifications")["selected_id"] == notice,
                     f"redo deletion of {cluster!r}")
            key("ctrl+u")
            type_text("app:build title:update body:cd 1 age:0-15m")
            wait(lambda: FIXTURE.query(ipc, "get_notifications")["selected_id"] == notice,
                 "match recent notification by sender, title and body")
            type_text(" -age:1h-")
            wait(lambda: FIXTURE.query(ipc, "get_notifications")["selected_id"] is None,
                 "unfinished age exclusion")
            key("Delete")
            key("Return")
            type_text("2d")
            wait(lambda: FIXTURE.query(ipc, "get_notifications")["selected_id"] == notice,
                 "age range completed without invoking a button")
            # Both rows contain the phrase. An unfinished exclusion must not
            # leave a live action or dismiss a row. Completing it skips Chat.
            key("ctrl+u")
            type_text('title:update body:"cd 1"')
            key("Home")
            wait(lambda: FIXTURE.query(ipc, "get_notifications")["selected_id"] == newer,
                 "newest matching phrase")
            type_text(' -title:"other')
            wait(lambda: FIXTURE.query(ipc, "get_notifications")["selected_id"] is None,
                 "unfinished quoted exclusion")
            key("Delete")
            key("Return")
            type_text('"')
            wait(lambda: FIXTURE.query(ipc, "get_notifications")["selected_id"] == notice,
                 "completed quoted exclusion")
            assert any(row["id"] == newer
                       for row in FIXTURE.query(ipc, "get_notifications")["notifications"])
            # A replacement leaves the search. The other result must not
            # inherit Delete or Enter, even when it is now the only row.
            other = FIXTURE.command(ipc, "notify", {
                "app": "Build", "title": "Update", "body": "CD 1"
            })["data"]["id"]
            FIXTURE.command(ipc, "notify", {
                "app": "Build", "title": "Wait", "body": "CD 1", "replaces_id": notice,
                "actions": ["later", "Later", "restart", "Restart"]
            })
            wait(lambda: FIXTURE.query(ipc, "get_notifications")["selected_id"] is None,
                 "neutral selection after replacement")
            key("Delete")
            key("Return")
            key("ctrl+u")
            type_text("app:build has:actions")
            wait(lambda: FIXTURE.query(ipc, "get_notifications")["selected_id"] == notice,
                 "choose a notification with actions")
            assert any(row["id"] == other
                       for row in FIXTURE.query(ipc, "get_notifications")["notifications"])
            FIXTURE.command(ipc, "notify", {
                "app": "Build", "title": "Updated", "body": "CD 1", "replaces_id": notice,
                "actions": ["restart", "Restart", "later", "Remind tomorrow"]
            })
            key("Return")
            for _ in range(12):
                event = json.loads(events.readline())
                if event["event"] == "notification/action":
                    assert event["payload"] == {"id": notice, "action": "later"}, event
                    break
            else:
                raise AssertionError("missing notification action")
            # The second button becomes the first visible choice. Enter
            # must send its original key even when the default was hidden.
            choice = FIXTURE.command(ipc, "notify", {
                "app": "Build", "title": "Failed", "body": "Job 2",
                "actions": ["default", "Open logs", "retry-job", "Retry"]
            })["data"]["id"]
            key("ctrl+u")
            type_text("action:retry has:body -is:low,")
            wait(lambda: FIXTURE.query(ipc, "get_notifications")["selected_id"] is None,
                 "unfinished group cannot invoke a button")
            key("Return")
            type_text("muted")
            wait(lambda: FIXTURE.query(ipc, "get_notifications")["selected_id"] == choice,
                 "match by displayed button label")
            key("Return")
            for _ in range(12):
                event = json.loads(events.readline())
                if event["event"] == "notification/action":
                    assert event["payload"] == {"id": choice, "action": "retry-job"}, event
                    break
            else:
                raise AssertionError("missing filtered notification action")
    key("Escape")
    wait(lambda: panel() == "notification_center", "leave notification search")
    if panel():
        key("Escape")
    wait(lambda: not panel(), "closed notification center")

    def post(app, urgency=1):
        return FIXTURE.command(ipc, "notify", {
            "app": app, "title": "Build status", "urgency": urgency
        })["data"]["id"]

    def suppressed(identifier):
        rows = FIXTURE.query(ipc, "get_notifications")["notifications"]
        return next(row["suppressed"] for row in rows if row["id"] == identifier)

    # Mute one sender without affecting urgent notices, other senders or
    # access to the full history. Reopening on a muted row allows undo.
    first = post("Builder")
    key("alt+F11")
    wait(lambda: FIXTURE.query(ipc, "get_notifications")["selected_id"] == first,
         "select sender")
    key("m")
    key("Escape")
    wait(lambda: not panel(), "muted sender")
    assert not suppressed(post("Builder", 2))
    assert not suppressed(post("Calendar"))
    quiet = post("Builder")
    assert suppressed(quiet)
    key("alt+F11")
    wait(lambda: FIXTURE.query(ipc, "get_notifications")["selected_id"] == quiet,
         "select muted sender")
    key("m")
    key("Escape")
    wait(lambda: not panel(), "unmuted sender")
    assert not suppressed(post("Builder"))
    key("ctrl+alt+shift+m")
    wait(lambda: panel() == "music_player", "music library")
    # Wait for an actual launch to establish that the catalog is populated.
    # A still-loading empty list would otherwise pass the overflow check.
    type_text("plum concert")

    def play_when_ready():
        if panel() == "music_player":
            key("Return")
        return (home / "args").exists()

    wait(play_when_ready, "selected track")
    assert (home / "args").read_text().splitlines() == ["--music", "--", str(tracks[1])]
    (home / "args").unlink()
    key("ctrl+alt+shift+m")
    wait(lambda: panel() == "music_player", "cached music library")
    key("ctrl+Return")
    type_text("concert")
    assert panel() == "music_player" and not (home / "args").exists()
    key("Down")
    key("ctrl+Return")
    wait((home / "args").exists, "filtered queue")
    assert (home / "args").read_text().splitlines() == ["--music", "--", *map(str, reversed(tracks))]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--jwm", type=Path, default=ROOT / "target/debug/jwm")
    args = parser.parse_args()
    for backend in ("x11rb", "xcb"):
        with tempfile.TemporaryDirectory(prefix="jwm-pickers-") as tmp:
            children = FIXTURE.Children()
            try:
                run_case(args.jwm, backend, Path(tmp), children)
                print(f"PASS {backend} clipboard, launcher conversion, notification replacement and media queue")
            except Exception:
                log = Path(tmp) / "jwm.log"
                if log.exists():
                    print(log.read_text(errors="replace")[-2000:])
                raise
            finally:
                children.close()


if __name__ == "__main__":
    main()
