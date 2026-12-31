#!/usr/bin/env python3
"""Check workspace, tab, switcher and launcher actions in private X11 sessions.

Build jwm first. Requires Xvfb with GLX, dbus-run-session, xmessage, xprop and xdotool.
Each test owns its display, runtime directory, session bus and all test windows.
"""
import argparse
import datetime
import importlib.util
import json
from pathlib import Path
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
    apps = work / "XDG_DATA_HOME/applications"
    apps.mkdir()
    (apps / "org.jwm.Navigation.desktop").write_text(
        "[Desktop Entry]\nType=Application\nName=NavigationFixture\nExec=/usr/bin/true\n"
    )
    (apps / "org.jwm.Planner.desktop").write_text(
        "[Desktop Entry]\nType=Application\nName=PlannerFixture\nExec=/usr/bin/true\n"
    )
    env.update(LIBGL_ALWAYS_SOFTWARE="1", LP_NUM_THREADS="2", JWM_COMPOSITOR_API="glx",
               DBUS_SYSTEM_BUS_ADDRESS="unix:path=" + str(work / "no-system-bus"))
    env["DISPLAY"] = children.display("Xvfb", env, work)
    ipc = work / "XDG_RUNTIME_DIR/jwm-ipc.sock"
    subprocess.run([binary, "--backend", backend, "--gen-config"], env=env, check=True, timeout=15)
    config = work / "XDG_CONFIG_HOME/jwm/config_x11.toml"
    text = FIXTURE.disable_desktop_shell(config.read_text())
    text = FIXTURE.edit_setting(text, "status_bar", "show_bar", "false")
    text = FIXTURE.edit_setting(text, "animation", "enabled", "false")
    text = FIXTURE.edit_setting(text, "behavior", "wallpaper_effect", '"off"', False)
    config.write_text(text)
    wm = children.spawn(["dbus-run-session", "--", binary, "--backend", backend],
                        env, work / "jwm.log")

    def query(name):
        return FIXTURE.query(ipc, name)

    def wait(predicate, label):
        deadline = time.monotonic() + 12
        while time.monotonic() < deadline and wm.poll() is None:
            try:
                if predicate():
                    return
            except TimeoutError:
                # Only repeat read-only probes during busy software rendering.
                pass
            time.sleep(.04)
        raise AssertionError(f"{backend} did not reach {label}")

    def xdo(*args):
        subprocess.run(["xdotool", *map(str, args)], env=env, check=True, timeout=8)

    def require(condition, label):
        if not condition:
            raise AssertionError(f"{backend} {label}")

    def tabs():
        return [w["id"] for w in query("get_tab_bar")["windows"]]

    def selected():
        return query("get_tab_bar")["selected_id"]

    def panel():
        return query("get_system_ui")["kind"]

    wait(ipc.is_socket, "IPC startup")
    require(query("get_version")["backend"] == backend, "unexpected backend")
    monitor = query("get_monitors")[0]
    width = monitor["w"]
    xdo("mousemove", 2, 2)
    for index in range(4):
        name = f"Window{index}"
        children.spawn(["xmessage", "-name", name, "-title", name, name], env, work / name)
        wait(lambda: any(w["name"] == name for w in query("get_windows")), name)
    wait(lambda: len(tabs()) == 4, "four tabs")
    a, b, c, d = tabs()
    FIXTURE.command(ipc, "focus_tab", [str(monitor["num"]), "0"])
    FIXTURE.command(ipc, "movestack", {"value": 0})
    require(tabs() == [a, b, c, d], "zero step moved tabs")
    for step, target in [(-1, d), (1, a)]:
        FIXTURE.command(ipc, "focusstack", {"value": step})
        wait(lambda: selected() == target, f"focus wrap to {target}")

    # A tab click must notify a bar subscriber without polling the selected ID.
    y = query("get_tab_bar")["reserved"] // 2
    with socket.socket(socket.AF_UNIX) as client:
        client.settimeout(5)
        client.connect(str(ipc))
        client.sendall(b'{"subscribe":["bar"]}\n')
        with client.makefile("rb") as events:
            require(json.loads(events.readline())["success"], "bar subscription failed")
            xdo("mousemove", width * 3 // 8, y, "click", 1)
            for _ in range(8):
                event = json.loads(events.readline())
                if event["event"] == "monitor/bar" and event["payload"]["selected_id"] == b:
                    break
            else:
                raise AssertionError("missing selected_id on tab click")

    # Park B on tag 2, drag A to the last visible slot, then show both tags.
    # B must still occupy its old slot and the combined view must survive a peek.
    FIXTURE.command(ipc, "tag", {"tag": 2})
    wait(lambda: tabs() == [a, c, d], "parked tab")
    # A wheel release while the left button is held must not end the drag.
    xdo("mousemove", width // 6, y, "mousedown", 1, "click", 5,
        "mousemove", width * 5 // 6, y, "mouseup", 1)
    wait(lambda: tabs() == [c, d, a], "tab drag")
    FIXTURE.command(ipc, "view", {"tag": 3})
    wait(lambda: tabs() == [c, b, d, a], "preserved off-tag slot")
    FIXTURE.command(ipc, "toggle_tags_overview", {})
    wait(lambda: panel() == "tags_overview", "workspace grid")
    xdo("key", "Return")
    wait(lambda: not panel(), "workspace peek")
    require(query("get_monitors")[0]["active_tags"] == 3, "peek changed the active tags")

    # Alt+Tab initially selects row 1. A single wheel step on a short
    # list must select row 2 even though the viewport has nothing to scroll.
    # Park over the second of four centered cards before establishing
    # the explicit MRU order C, B, D, A. Scrolling outside is inert.
    xdo("mousemove", width * 3 // 8, monitor["h"] // 2)
    for index in reversed(range(4)):
        FIXTURE.command(ipc, "focus_tab", [str(monitor["num"]), str(index)])
    wait(lambda: selected() == c, "switcher starting focus")
    xdo("keydown", "Alt_L", "key", "Tab")
    wait(lambda: panel() == "window_switcher", "switcher")
    # Panel activation is published before the compositor paints its hit map.
    # Request a fresh frame with two moves that return to the original row.
    frame = query("get_metrics")["frame_count"]
    xdo("key", "Home", "Down")
    wait(lambda: query("get_metrics")["frame_count"] > frame, "painted switcher")
    xdo("click", 5, "keyup", "Alt_L")
    wait(lambda: not panel(), "modifier release")
    chosen = selected()
    require(chosen == d, f"wheel selected {chosen} instead of {d}")

    FIXTURE.command(ipc, "toggle_expose", {})
    wait(lambda: query("get_effects")["expose"], "Expose")
    xdo("key", "Home", "End", "Return")
    wait(lambda: not query("get_effects")["expose"], "Expose selection")
    require(selected() == a, "End did not select the last Expose cell")

    # The wheel and Expose just promoted D then A, giving A, D, C, B.
    # A digit previews a row until release, and a missing number is inert.
    xdo("keydown", "Alt_L", "key", "Tab")
    wait(lambda: panel() == "window_switcher", "numbered window switcher")
    xdo("key", "4", "9")
    require(panel() == "window_switcher" and selected() == a, "digit committed early")
    xdo("keyup", "Alt_L")
    wait(lambda: not panel() and selected() == b, "numbered window on Alt release")

    # A blank switcher search has no release or close target.
    xdo("keydown", "Alt_L", "key", "Tab")
    wait(lambda: panel() == "window_switcher", "filter windows")
    xdo("key", "--delay", 50, "slash", "BackSpace", "Delete", "z", "z", "z", "Return")
    require(panel() == "window_switcher", "empty search dismissed the switcher")
    xdo("keyup", "Alt_L")
    wait(lambda: not panel() and selected() == b, "cancel empty switcher search")
    require(len(tabs()) == 4, "search edit closed a window")

    # With Alt still held, undo a word that removed all matches. Either
    # redo key should restore zero results and leave focus alone on release.
    name = next(w["name"] for w in query("get_windows") if w["id"] == d)
    for revision, target in [(("ctrl+z", "ctrl+y"), b),
                             (("ctrl+z", "ctrl+shift+z"), b), (("ctrl+z",), d)]:
        xdo("keydown", "Alt_L", "key", "Tab")
        wait(lambda: panel() == "window_switcher", "switcher search history")
        xdo("key", "--delay", 35, *name.lower(), "space", "z", "z", "z", *revision)
        require(panel() == "window_switcher" and selected() == b,
                "releasing Ctrl committed the switcher")
        xdo("keyup", "Alt_L")
        wait(lambda: not panel() and selected() == target, f"switcher release after {revision}")

    # The two reports share a title and class. The newest work instance
    # also says "report" in its instance, but not in its title.
    for instance, title in [("workbox", "Sales Report"), ("personal", "Sales Report"),
                            ("workreport", "Memo")]:
        children.spawn(["xmessage", "-name", instance, "-title", title, instance],
                       env, work / instance)
        wait(lambda: any(w["instance"] == instance and w["name"] == title
                         for w in query("get_windows")), instance)
    wait(lambda: len(tabs()) == 7, "launcher candidates")
    targets = {w["instance"]: w["id"] for w in query("get_windows")}
    # Copying a selection must keep editing. With no selection, copy the
    # live window title without switching to the matched application.
    previous = selected()
    search = "/instance:personal" if previous != targets["personal"] else "/instance:workbox"
    xdo("key", "alt+r")
    wait(lambda: panel() == "launcher", "launcher title copy")
    xdo("type", "--clearmodifiers", "--delay", 30, search)
    xdo("key", "ctrl+a", "ctrl+c")

    def copied(text):
        entries = query("get_clipboard")["entries"]
        return entries and entries[0]["preview"] == text

    wait(lambda: panel() == "launcher" and copied(search), "copy selected query")
    xdo("key", "ctrl+End", "ctrl+c")
    wait(lambda: not panel() and copied("Sales Report"), "copy window title")
    require(selected() == previous, "copying the window title moved focus")
    for text, target in [
        ("windows: class:xmessage title:report instance:work", "workbox"),
        ("/screen:current tag:1 is:visible class:xmessage instance:personal", "personal"),
        ("/app:xmessage title:report -app:personal", "workbox"),
        ('/application:"personal" -app:sales', "personal"),
        ('/title:"Sales Report" -instance:personal', "workbox"),
        ('/"Sales Report" -workbox', "personal"),
        ("/tag:9,1 is:minimized,visible instance:workbox", "workbox"),
        ("/screen:other,current -is:minimized,urgent instance:personal", "personal"),
        ("/tag:1-3,5 -tag:6-9 instance:workbox", "workbox"),
        # Both reports inherited the combined view of tags 1 and 2.
        ("/is:multitag tag:1-1 tag:2-2 -tag:3-5 instance:personal", "personal"),
        ("/-is:single tag:current -tag:other instance:workbox", "workbox"),
        ("/tag:current,9 instance:personal", "personal"),
        ('/title:"Sales Report" -is:focused', "workbox"),
        ('/tag:current -is:focused title:"Sales Report"', "personal"),
        ('/is:sameapp -is:focused title:"Sales Report"', "workbox"),
        ("/is:sameapp instance:personal", "personal"),
        ('/tag:focused -is:focused title:"Sales Report"', "workbox"),
        ("/tag:focused instance:personal", "personal"),
        ('/tag:=2,1 -is:focused title:"Sales Report"', "workbox"),
        ("/tag:=1-2 instance:personal", "personal"),
        ('/tagcount:2 -is:focused title:"Sales Report"', "workbox"),
        ("/tagcount:2-4 tag:1 instance:personal", "personal"),
    ]:
        require(selected() != targets[target], f"{target} unexpectedly already focused")
        xdo("key", "alt+r")
        wait(lambda: panel() == "launcher", "window search")
        xdo("type", "--clearmodifiers", "--delay", 30, text)
        xdo("key", "Return")
        wait(lambda: not panel() and selected() == targets[target], f"launcher focus on {target} with {text!r}")
        require(len(tabs()) == 7, "launcher opened a duplicate window")

    # A partial membership match, a wrong count or an unfinished exclusion
    # must not switch to the other report.
    xdo("key", "alt+r")
    wait(lambda: panel() == "launcher", "exact workspace assignment")
    for text in (
        "/instance:workbox tag:=1", "/instance:workbox -tag:=1,",
        "/instance:workbox tagcount:1", "/instance:workbox -tagcount:2-",
    ):
        xdo("key", "ctrl+u")
        xdo("type", "--clearmodifiers", "--delay", 30, text)
        xdo("key", "Return")
        require(panel() == "launcher" and selected() == targets["personal"], text)
    xdo("key", "Escape")
    wait(lambda: not panel(), "close exact workspace search")

    # The currently focused report is the sole eligible result. Its peer
    # must not be reachable with a numbered shortcut.
    xdo("key", "alt+r")
    wait(lambda: panel() == "launcher", "identify focused window")
    xdo("type", "--clearmodifiers", "--delay", 30, "/is:focused title:report")
    xdo("key", "ctrl+2")
    require(panel() == "launcher" and selected() == targets["personal"], "two focused reports")
    xdo("key", "Return")
    wait(lambda: not panel() and selected() == targets["personal"], "focused report")

    # Two X11 instances share both title and class. Browse the older match
    # without changing focus, then use the pointer to switch back.
    combined_tags = query("get_monitors")[0]["active_tags"]
    for pointer, source, target in [
        (False, "personal", "workbox"),
        (True, "workbox", "personal"),
    ]:
        xdo("key", "alt+o")
        wait(lambda: panel() == "tags_overview", "workspace window cycle")
        xdo("type", "--clearmodifiers", "--delay", 35, 'title:"Sales Report"')
        if pointer:
            xdo("keydown", "Control_L", "click", 4, "keyup", "Control_L")
        else:
            xdo("key", "ctrl+Tab")
        require(panel() == "tags_overview" and selected() == targets[source],
                "workspace preview stole focus")
        if pointer:
            xdo("keydown", "Control_L", "click", 2, "keyup", "Control_L")
        else:
            xdo("key", "ctrl+Return")
        wait(lambda: not panel() and selected() == targets[target],
             f"workspace cycle focused {target}")

    # Activating a search result selects its exact workspace. Restore the
    # combined view (including the parked B tab) for the launcher checks.
    FIXTURE.command(ipc, "view", {"tag": combined_tags})
    wait(lambda: len(tabs()) == 7 and selected() == targets["personal"],
         "combined workspace view after window cycle")

    # An out-of-range shortcut must leave the window query intact. The first
    # numbered result should still point to the sole matching window.
    xdo("key", "alt+r")
    wait(lambda: panel() == "launcher", "numbered window search")
    # Move from an empty app search to Windows, then to Settings and back.
    # The instance filter must survive all three scope changes.
    xdo("type", "--clearmodifiers", "--delay", 30, "apps:instance:workreport")
    xdo("key", "ctrl+Tab", "ctrl+Tab", "ctrl+shift+Tab")
    xdo("key", "ctrl+2")
    require(panel() == "launcher" and selected() == targets["personal"],
            "unused launcher shortcut changed focus")
    xdo("key", "ctrl+1")
    wait(lambda: not panel() and selected() == targets["workreport"],
         "numbered shortcut focuses the matching window")
    require(len(tabs()) == 7, "numbered shortcut opened a duplicate window")

    # Rename a window after a query with no matches. Enter must follow
    # the new match without a keypress to refresh the results.
    xdo("key", "alt+r")
    wait(lambda: panel() == "launcher", "live window search")
    xdo("type", "--clearmodifiers", "--delay", 30, "/title:revised")
    # The IPC ID is independent of the XID. Resolve the real X window by instance.
    xdo("search", "--classname", "^workbox$", "set_window", "--name", "Revised", "%1")
    wait(lambda: any(w["id"] == targets["workbox"] and w["name"] == "Revised"
                     for w in query("get_windows")), "live title update")
    xdo("key", "Return")
    wait(lambda: not panel() and selected() == targets["workbox"], "focus renamed window")

    # A workspace change can turn an empty filter into a match without
    # changing any client properties. Keep the launcher open throughout.
    workbox = targets["workbox"]
    original_tags = next(w["tags"] for w in query("get_windows") if w["id"] == workbox)
    original_view = query("get_monitors")[0]["active_tags"]
    FIXTURE.command(ipc, "tag", {"tag": 1})
    wait(lambda: workbox in tabs(), "visible workbox before view change")
    xdo("key", "alt+r")
    wait(lambda: panel() == "launcher", "live visibility search")
    xdo("type", "--clearmodifiers", "--delay", 30, "/tag:other is:hidden instance:workbox")
    FIXTURE.command(ipc, "view", {"tag": 2})
    wait(lambda: workbox not in tabs() and panel() == "launcher", "workbox hidden on tag 2")
    xdo("key", "Return")
    wait(lambda: not panel() and selected() == workbox and workbox in tabs(),
         "focus newly hidden window")
    FIXTURE.command(ipc, "tag", {"tag": original_tags})
    FIXTURE.command(ipc, "view", {"tag": original_view})
    wait(lambda: len(tabs()) == 7 and query("get_monitors")[0]["active_tags"] == original_view,
         "restored combined view")

    # Three peers make forward and reverse select different windows. Put
    # an unrelated app between them to distinguish this from Alt+Tab.
    for instance in ("workbox", "personal", "workreport"):
        xdo("search", "--classname", f"^{instance}$", "set_window", "--class", "Study", "%1")
    wait(lambda: sum(w["class"].lower() == "study" for w in query("get_windows")) == 3,
         "three same-app windows")
    # Suspending a title search to see the other windows of that app
    # must preserve both the query and its selection, even from zero hits.
    xdo("mousemove", 2, 2, "key", "alt+e")
    wait(lambda: query("get_status")["expose"]["active"], "searchable overview")
    xdo("type", "--clearmodifiers", "--delay", 40, 'class:study -title:memo -instance:personal')
    wait(lambda: query("get_status")["expose"]["matches"] == 1, "one title")
    xdo("key", "ctrl+Tab")
    wait(lambda: query("get_status")["expose"]["matches"] == 3, "all Study windows")
    previous = selected()
    xdo("key", "F2", "Right", "Tab")
    wait(lambda: query("get_status")["expose"]["matches"] == 2, "compare two Study windows")
    require(selected() == previous, "comparing changed focus")
    xdo("key", "Escape")
    wait(lambda: query("get_status")["expose"]["matches"] == 3, "restore Study grid")
    xdo("type", "--clearmodifiers", "--delay", 40, "zzzz")
    wait(lambda: query("get_status")["expose"]["matches"] == 0, "empty application")
    xdo("key", "Return", "ctrl+Tab")
    wait(lambda: query("get_status")["expose"]["matches"] == 1, "restored title search")
    xdo("key", "Return")
    wait(lambda: not query("get_status")["expose"]["active"] and selected() == workbox,
         "restored overview selection")

    # Keep Alt down throughout. A partial phrase has no activation target.
    # Completing it finds the other report even though its title has spaces.
    for complete, target in [(False, workbox), (True, targets["personal"])]:
        xdo("keydown", "Alt_L", "key", "Tab")
        wait(lambda: panel() == "window_switcher", "phrase search")
        xdo("key", "--delay", 35, "shift+apostrophe", "s", "a", "l", "e", "s",
            "space", "r", "e", "p", "o", "r", "t")
        if complete:
            xdo("key", "--delay", 35, "shift+apostrophe", "space", "minus", "w", "o", "r", "k")
        xdo("keyup", "Alt_L")
        wait(lambda: not panel() and selected() == target, "switcher phrase on release")

    for target in (targets["workreport"], targets["personal"], c, workbox):
        FIXTURE.command(ipc, "focus_tab", [str(monitor["num"]), str(tabs().index(target))])
        wait(lambda: selected() == target, f"MRU order at {target}")
    xdo("keydown", "Super_L", "key", "grave")
    wait(lambda: panel() == "window_switcher", "same-app switcher")
    xdo("keyup", "Super_L")
    wait(lambda: not panel() and selected() == targets["personal"], "skip unrelated window")
    xdo("keydown", "Super_L", "key", "grave")
    wait(lambda: panel() == "window_switcher", "same-app reverse traversal")
    xdo("key", "shift+grave", "keyup", "Super_L")
    wait(lambda: not panel(), "release same-app switcher")
    require(selected() == targets["personal"], "reverse step did not return to current app window")
    FIXTURE.command(ipc, "application_switcher", {"value": -1})
    wait(lambda: selected() == targets["workreport"], "same-app IPC reverse switch")
    xdo("keydown", "Super_L", "key", "shift+grave")
    wait(lambda: panel() == "window_switcher", "open same-app switcher in reverse")
    xdo("keyup", "Super_L")
    wait(lambda: not panel() and selected() == workbox, "same-app reverse shortcut")

    xdo("keydown", "Super_L", "key", "grave")
    wait(lambda: panel() == "window_switcher", "numbered same-app switcher")
    xdo("key", "3", "Escape", "keyup", "Super_L")
    wait(lambda: not panel() and selected() == workbox, "cancel same-app digit")
    xdo("keydown", "Super_L", "key", "grave")
    wait(lambda: panel() == "window_switcher", "same-app switcher after cancel")
    xdo("key", "1", "keyup", "Super_L")
    wait(lambda: not panel() and selected() == workbox, "same-app digit on Super release")

    # Start on C and highlight workreport. The third Study window
    # is workbox. Without isolation the third result would be personal.
    # In the grouped view, two Tab steps pass the other app and return
    # to Study. Backtick then changes the document on the same card.
    for gesture in [("F2", "3"), ("shift+grave",), ("F3", "Tab", "Tab", "shift+grave"),
                    ("F3", "F2", "3", "F2")]:
        for target in (workbox, a, b, d, targets["personal"], targets["workreport"], c):
            FIXTURE.command(ipc, "focus_tab", [str(monitor["num"]), str(tabs().index(target))])
            wait(lambda: selected() == target, f"mixed-app MRU at {target}")
        xdo("keydown", "Alt_L", "key", "Tab")
        wait(lambda: panel() == "window_switcher", "mixed-app switcher")
        xdo("key", *gesture)
        require(panel() == "window_switcher" and selected() == c, "app switch committed early")
        xdo("keyup", "Alt_L")
        wait(lambda: not panel() and selected() == workbox, f"highlighted app via {gesture}")

    # Send one window from the combined view to tag 3 without following it.
    # Enter follows the move only on a separate press.
    moved = selected()
    require(moved in tabs(), "missing focus for keyboard workspace move")
    xdo("key", "alt+o")
    wait(lambda: panel() == "tags_overview", "workspace move grid")
    xdo("key", "Home", "Right", "Right", "shift+Return")
    wait(lambda: moved not in tabs() and panel() == "tags_overview", "keyboard workspace move")
    require(query("get_monitors")[0]["active_tags"] == original_view, "move changed the view")
    require(any(w["id"] == moved and w["tags"] == 4 for w in query("get_windows")),
            "window did not move to tag 3")
    xdo("key", "F2", "Tab")
    require(panel() == "tags_overview" and query("get_monitors")[0]["active_tags"] == original_view,
            "inspecting a workspace changed focus before confirmation")
    xdo("key", "Return")
    # A single window on tag 3 has no tab strip, so check focus directly.
    wait(lambda: not panel() and query("get_monitors")[0]["active_tags"] == 4
         and any(w["id"] == moved and w["is_focused"] for w in query("get_windows")),
         "follow keyboard workspace move")

    # Workspace 3 is the last occupied cell. Jump over all empty workspaces
    # in both directions, only switching the view on confirmation.
    for key, expected in [("Tab", 1), ("shift+Tab", 4)]:
        xdo("key", "alt+o")
        wait(lambda: panel() == "tags_overview", "workspace cycle")
        previous = query("get_monitors")[0]["active_tags"]
        xdo("key", key)
        require(panel() == "tags_overview" and query("get_monitors")[0]["active_tags"] == previous,
                "Tab committed a workspace before Enter")
        xdo("key", "Return")
        wait(lambda: not panel() and query("get_monitors")[0]["active_tags"] == expected,
             f"cycle occupied workspaces with {key}")

    # Searching should consume shortcut letters without changing a setting.
    xdo("key", "alt+F10")
    wait(lambda: panel() == "control_center", "Control Center")
    initial = query("get_dnd")["enabled"]
    xdo("key", "slash", "d", "n", "d", "space")
    require(panel() == "control_center" and query("get_dnd")["enabled"] == initial,
            "typing changed a control")
    xdo("key", "Return")
    wait(lambda: query("get_dnd")["enabled"] != initial, "filtered DND switch")
    xdo("key", "Return")
    wait(lambda: query("get_dnd")["enabled"] == initial, "restored DND switch")
    xdo("key", "Escape")
    wait(lambda: panel() == "control_center", "return from filter")
    xdo("key", "Escape")
    wait(lambda: not panel(), "close Control Center")

    def layouts():
        state = query("get_monitors")[0]
        return state["layout"], state["prev_layout"]

    original = layouts()
    xdo("key", "alt+space")
    wait(lambda: panel() == "layout_picker", "layout chooser")
    xdo("key", "p", "5")
    wait(lambda: "grid" in layouts()[0], "numbered layout preview")
    xdo("key", "c")
    wait(lambda: layouts() == original, "compare with original layout and history")
    xdo("key", "ctrl+Tab")
    wait(lambda: "grid" in layouts()[0], "return to candidate layout")
    xdo("key", "Escape")
    wait(lambda: not panel() and layouts() == original, "layout and history restored")

    # A client may exit by itself while its application is isolated.
    # Restore the other window without requiring another key or mouse event.
    temporary = children.spawn(["xmessage", "-title", "Temporary", "Temporary"],
                               env, work / "temporary")
    wait(lambda: any(w["name"] == "Temporary" and w["is_focused"]
                     for w in query("get_windows")), "temporary window")
    xdo("key", "alt+e")
    wait(lambda: query("get_status")["expose"]["matches"] == 2, "two applications")
    xdo("key", "ctrl+Tab")
    wait(lambda: query("get_status")["expose"]["matches"] == 1, "one application")
    temporary.terminate()
    wait(lambda: query("get_status")["expose"] == dict(active=True, matches=1, total=1),
         "remaining application after client exit")
    xdo("key", "Return")
    wait(lambda: not query("get_status")["expose"]["active"] and
         any(w["id"] == moved and w["is_focused"] for w in query("get_windows")),
         "focus remaining window")

    # Leave the renamed window minimized on workspace 3. Browsing and
    # plain Enter must leave it there. A miss must keep the grid open.
    FIXTURE.command(ipc, "minimize", {})
    wait(lambda: any(w["id"] == workbox and w["is_minimized"] for w in query("get_windows")),
         "minimized search target")
    xdo("key", "alt+o")
    wait(lambda: panel() == "tags_overview", "workspace search")
    xdo("type", "--clearmodifiers", "--delay", 40, "nomatchingtitle")
    xdo("key", "Return", "ctrl+Return")
    require(panel() == "tags_overview" and query("get_monitors")[0]["active_tags"] == 4,
            "empty workspace search switched the view")
    xdo("key", "ctrl+u")
    xdo("type", "--clearmodifiers", "--delay", 40, "memo")
    xdo("key", "Return")
    wait(lambda: not panel() and query("get_monitors")[0]["active_tags"] == 1,
         "workspace found by window title")

    # Ctrl+Enter activates the window as well as the matching workspace.
    xdo("key", "alt+o")
    wait(lambda: panel() == "tags_overview", "workspace window search")
    xdo("type", "--clearmodifiers", "--delay", 35, 'title:"Revised" -instance:personal')
    require(query("get_monitors")[0]["active_tags"] == 1 and
            any(w["id"] == workbox and w["is_minimized"] for w in query("get_windows")),
            "browsing workspace matches restored a window")
    xdo("key", "F2", "Escape")
    require(panel() == "tags_overview" and query("get_monitors")[0]["active_tags"] == 1,
            "returning from window cards discarded the search")
    xdo("key", "ctrl+Return")
    wait(lambda: not panel() and query("get_monitors")[0]["active_tags"] == 4
         and any(w["id"] == workbox and w["is_focused"] and not w["is_minimized"]
                 for w in query("get_windows")), "restore and focus on workspace 3")
    FIXTURE.command(ipc, "view", {"tag": 1})
    wait(lambda: query("get_monitors")[0]["active_tags"] == 1, "restore workspace 1")

    # Enter opens the matching control. Only a separate action may change it.
    xdo("key", "alt+r")
    wait(lambda: panel() == "launcher", "settings search")
    xdo("type", "--clearmodifiers", "--delay", 35, "settings: dnd")
    xdo("key", "Return")
    wait(lambda: panel() == "control_center", "launcher control")
    require(query("get_dnd")["enabled"] == initial, "deep link changed DND")
    xdo("key", "Escape")
    wait(lambda: panel() == "launcher", "return to settings search")
    xdo("key", "Return")
    wait(lambda: panel() == "control_center", "preserved launcher selection")
    xdo("key", "Escape", "Escape")
    wait(lambda: not panel(), "close settings search")

    def notify(sender, title):
        return FIXTURE.command(ipc, "notify", {
            "app": sender, "title": title, "timeout_ms": 800
        })["data"]["id"]

    earlier = notify("Work Mail", "Thread start")
    unrelated = notify("Work Mail Pro", "Separate sender")
    latest = notify("Work Mail", "New reply")
    xdo("key", "alt+F11")
    wait(lambda: panel() == "notification_center", "notification center")
    wait(lambda: query("get_notifications")["selected_id"] == latest, "latest sender")
    xdo("key", "F4", "Down")
    wait(lambda: query("get_notifications")["selected_id"] == earlier, "exact sender")
    xdo("key", "F4")
    wait(lambda: query("get_notifications")["selected_id"] == latest, "restore notification")
    xdo("key", "Down")
    wait(lambda: query("get_notifications")["selected_id"] == unrelated, "all senders")
    xdo("key", "F1")
    wait(lambda: query("get_dnd")["enabled"], "timed quiet period")
    xdo("key", "q")
    wait(lambda: not query("get_dnd")["enabled"], "early end of quiet period")
    xdo("key", "Escape")
    wait(lambda: not panel(), "close notifications")

    # Allow the local clock to cross midnight while the panel opens.
    before = datetime.date.today()
    xdo("key", "alt+F9")
    wait(lambda: panel() == "calendar", "calendar")
    expected = {(day + datetime.timedelta(days=8)).isoformat()
                for day in (before, datetime.date.today())}
    xdo("key", "shift+Right", "shift+Down", "Return")
    wait(lambda: any(row["preview"] in expected for row in query("get_clipboard")["entries"]),
         "calendar copied the selected date")
    # An earlier end date still produces a chronologically ordered interval.
    end = query("get_clipboard")["entries"][0]["preview"]
    start = datetime.date.fromisoformat(end) - datetime.timedelta(days=7)
    xdo("key", "space", "shift+Up", "Return")
    wait(lambda: query("get_clipboard")["entries"][0]["preview"] == f"{start}/{end}",
         "calendar copied the date range")
    xdo("key", "y", "Page_Down", "Escape", "Return")
    require(panel() == "calendar", "leaving year view closed the calendar")
    require(query("get_clipboard")["entries"][0]["preview"] == f"{start}/{end}",
            "browsing the year changed the selected range")
    xdo("key", "y", "Right", "Left", "Return")
    require(panel() == "calendar", "opening a month closed the calendar")
    xdo("key", "space", "shift+Down", "Return")
    wait(lambda: query("get_clipboard")["entries"][0]["preview"] == end,
         "calendar returned to single date")
    day = datetime.date.fromisoformat(end)
    monday = day - datetime.timedelta(days=day.weekday())
    week = f"{monday}/{monday + datetime.timedelta(days=6)}"
    xdo("key", "w", "ctrl+Down", "ctrl+Up")
    require(query("get_clipboard")["entries"][0]["preview"] == end, "week copied before Enter")
    xdo("key", "Return")
    wait(lambda: query("get_clipboard")["entries"][0]["preview"] == week, "whole ISO week")

    # A week can cross a month boundary. Reset to the opening day,
    # eight days before the first copied date, even if midnight has passed.
    xdo("key", "t", "m", "ctrl+Right", "ctrl+Left")
    require(query("get_clipboard")["entries"][0]["preview"] == week, "month copied before Enter")
    today = day - datetime.timedelta(days=8)
    month_start = today.replace(day=1)
    quarter_start = today.replace(month=((today.month - 1) // 3) * 3 + 1, day=1)

    def period(first, length):
        year, month = divmod(first.month - 1 + length, 12)
        following = first.replace(year=first.year + year, month=month + 1)
        return f"{first}/{following - datetime.timedelta(days=1)}"

    month = period(month_start, 1)
    quarter = period(quarter_start, 3)
    xdo("key", "Return")
    wait(lambda: query("get_clipboard")["entries"][0]["preview"] == month, "whole month")
    xdo("key", "q", "ctrl+Page_Up", "ctrl+Page_Down")
    require(query("get_clipboard")["entries"][0]["preview"] == month, "quarter copied early")
    xdo("key", "ctrl+c")
    wait(lambda: query("get_clipboard")["entries"][0]["preview"] == quarter, "whole quarter")
    xdo("key", "Escape")
    wait(lambda: not panel(), "close calendar")

    # A lookup in the shortcut guide is read-only even if Enter is pressed.
    xdo("key", "alt+shift+slash")
    wait(lambda: panel() == "keybindings", "shortcut guide")
    xdo("key", "End", "Page_Up", "Home")
    xdo("type", "--clearmodifiers", "--delay", 40, "ctrl+alt+v")
    xdo("key", "ctrl+Tab", "Return", "ctrl+shift+Tab", "Return")
    xdo("key", "ctrl+u")
    xdo("type", "--clearmodifiers", "--delay", 30, "key:ctrl+alt+v action:clipboard -record")
    xdo("key", "Return")
    require(query("get_clipboard")["entries"][0]["preview"] == quarter, "shortcut changed clipboard")
    require(panel() == "keybindings", "shortcut lookup dismissed the guide")
    xdo("key", "ctrl+u", "Escape")
    wait(lambda: not panel(), "close shortcut guide")

    # Changing category preserves the last selection, without applying it.
    initial_font = query("get_ui_theme")["font"]
    xdo("key", "alt+F10")
    wait(lambda: panel() == "control_center", "open hub for appearance")
    xdo("key", "t")
    wait(lambda: panel() == "theme_picker", "appearance")
    xdo("key", "ctrl+Tab", "ctrl+Tab", "Down")
    wait(lambda: query("get_ui_theme")["appearance_selection"] == "@font:14", "font choice")
    xdo("key", "ctrl+Tab")
    wait(lambda: query("get_ui_theme")["appearance_selection"] == "@density:compact", "density")
    xdo("key", "ctrl+shift+Tab")
    wait(lambda: query("get_ui_theme")["appearance_selection"] == "@font:14", "restored font choice")
    require(query("get_ui_theme")["font"] == initial_font, "changed font without previewing")
    xdo("key", "Escape", "Escape")
    wait(lambda: not panel(), "close appearance")

    def newest():
        return query("get_clipboard")["entries"][0]["preview"]

    xdo("key", "alt+r")
    wait(lambda: panel() == "launcher", "date calculator")
    for invalid in ("2023-02-29", "2021-W53-5", "2024-01-31+1mo-", "end of mon",
                    "5th Fri of month 2024-02-14", "23rd workday of month 2024-02-14",
                    "end of 2024-2", "last Fri of 2024-13",
                    "2023-366", "2024-000", "2024-06",
                    "start of nex month 2024-01-31", "weekdays today", "weekdays today to"):
        xdo("key", "ctrl+u")
        xdo("type", "--clearmodifiers", "--delay", 30, f"date: {invalid}")
        xdo("key", "Return")
        require(panel() == "launcher" and newest() == quarter, invalid)
    xdo("key", "ctrl+u")
    xdo("type", "--clearmodifiers", "--delay", 40, "date: 2024-03-01 - 1d")
    xdo("key", "Return")
    wait(lambda: not panel() and newest() == "2024-02-29", "calendar arithmetic")

    for expression, expected in [
        ("2024-02-29 + 1y", "2025-02-28"),
        ("2024-01-31 + 1 month", "2024-02-29"),
        ("2024-03-01 + 1 weekday", "2024-03-04"),
        ("2020-W53-5", "2021-01-01"),
        ("2024-060", "2024-02-29"),
        ("2024-366 to 2025-001", "1"),
        ("2024-01-31+1mo+1wd", "2024-03-01"),
        ("2024-01-31+1q", "2024-04-30"),
        ("this mon to next fri", "11"),
        ("2020-W53-5+1wd to 2021-W01-7-1d", "5"),
        ("end of month 2024-02-14 +1wd", "2024-03-01"),
        ("2024-04-22 start of quarter", "2024-04-01"),
        ("2nd Tuesday of month 2024-02-01", "2024-02-13"),
        ("5th Thu of month 2024-02-14", "2024-02-29"),
        ("last Fri of month 2024-02-14", "2024-02-23"),
        ("3rd weekday of month 2024-06-15", "2024-06-05"),
        ("last workday of month 2024-03-01", "2024-03-29"),
        ("end of next month 2024-01-31", "2024-02-29"),
        ("start of last quarter 2024-01-15", "2023-10-01"),
        ("last Fri of 2024-02", "2024-02-23"),
        ("end of 2024-02", "2024-02-29"),
        ("start of 2024-02 to end of 2024-02", "28"),
        ("start of week to end of week", "6"),
        ("weekdays start of week to end of week", "4"),
        ("weekdays 2024-03-01 to 2024-03-03", "0"),
        ("workdays 2024-03-03 to 2024-03-01", "-1"),
        ("2024-03-01 - 1wd", "2024-02-29"),
    ]:
        xdo("key", "alt+r")
        wait(lambda: panel() == "launcher", "date offset")
        xdo("type", "--clearmodifiers", "--delay", 35, "date: " + expression)
        xdo("key", "Return")
        wait(lambda: not panel() and newest() == expected, expression)

    xdo("key", "alt+r")
    wait(lambda: panel() == "launcher", "world clock")
    xdo("type", "--clearmodifiers", "--delay", 35, "time: 2025-03-09 02:30 New York to Tokyo")
    xdo("key", "Return")
    require(panel() == "launcher" and newest() == "2024-02-29", "DST gap changed clipboard")
    for query_text in ("2025-11-02 1:30 AM New York", "2026-07-14 13pm UTC"):
        xdo("key", "ctrl+u")
        xdo("type", "--clearmodifiers", "--delay", 30, f"time: {query_text} to Tokyo")
        xdo("key", "Return")
        require(panel() == "launcher" and newest() == "2024-02-29", query_text)
    xdo("key", "ctrl+u")
    xdo("type", "--clearmodifiers", "--delay", 35, "time: 2026-07-14 17:30 Los Angeles to Tokyo")
    xdo("key", "Return")
    wait(lambda: not panel() and newest() == "2026-07-15 09:30 +09:00", "world clock across midnight")

    xdo("key", "alt+r")
    wait(lambda: panel() == "launcher", "ISO week time")
    xdo("type", "--clearmodifiers", "--delay", 30, "time: 2026-W29-2 5pm Beijing to Tokyo")
    xdo("key", "Return")
    wait(lambda: not panel() and newest() == "2026-07-14 18:00 +09:00", "ISO week across cities")

    xdo("key", "alt+r")
    wait(lambda: panel() == "launcher", "month end across cities")
    xdo("type", "--clearmodifiers", "--delay", 30, "time: end of month 2024-02-14 5pm London to Tokyo")
    xdo("key", "Return")
    wait(lambda: not panel() and newest() == "2024-03-01 02:00 +09:00", "leap day in London")

    xdo("key", "alt+r")
    wait(lambda: panel() == "launcher", "last Friday across cities")
    xdo("type", "--clearmodifiers", "--delay", 30, "time: last Friday of 2024-02 5pm London to Tokyo")
    xdo("key", "Return")
    wait(lambda: not panel() and newest() == "2024-02-24 02:00 +09:00", "last Friday in London")

    xdo("key", "alt+r")
    wait(lambda: panel() == "launcher", "ordinal date across cities")
    xdo("type", "--clearmodifiers", "--delay", 30, "time: 2024-060 5pm London to Tokyo")
    xdo("key", "Return")
    wait(lambda: not panel() and newest() == "2024-03-01 02:00 +09:00", "ordinal leap day in London")

    for hour, expected in [
        ("5:30 PM", "2026-01-04 02:30 +09:00"),
        ("midnight", "2026-01-03 09:00 +09:00"),
        ("12pm", "2026-01-03 21:00 +09:00"),
    ]:
        xdo("key", "alt+r")
        wait(lambda: panel() == "launcher", "12-hour clock")
        xdo("type", "--clearmodifiers", "--delay", 30, f"time: 2026-01-03 {hour} UTC to Tokyo")
        xdo("key", "Return")
        wait(lambda: not panel() and newest() == expected, hour)

    xdo("key", "alt+r")
    wait(lambda: panel() == "launcher", "meeting planner")
    xdo("type", "--clearmodifiers", "--delay", 35, "time: 2026-01-03 9am UTC to Tokyo, Paris")
    xdo("key", "shift+Left", "Home", "Right")
    require(newest() == "2026-01-03 21:00 +09:00", "time adjustment copied before Enter")
    xdo("key", "Return")
    wait(lambda: not panel() and newest().startswith(
        "UTC 2026-01-03 09:15 +00:00 Tokyo 2026-01-03 18:15 +09:00 Paris"
    ), "meeting cities in query order")

    # Civil day and week steps keep the source clock at 09:00 even
    # across the 23-hour New York day. Reset and page back from a week.
    for start, keys, expected in [
        ("09:00", ("shift+Page_Down", "Home", "Page_Down"),
         "New York 2026-03-08 09:00 -04:00 London 2026-03-08 13:00 +00:00 Tokyo"),
        ("09:00", ("shift+Page_Down", "Page_Up"),
         "New York 2026-03-13 09:00 -04:00 London 2026-03-13 13:00 +00:00 Tokyo"),
        ("02:30", ("Page_Down",),
         "New York 2026-03-07 02:30 -05:00 London 2026-03-07 07:30 +00:00 Tokyo"),
    ]:
        before = newest()
        xdo("key", "alt+r")
        wait(lambda: panel() == "launcher", "civil meeting")
        xdo("type", "--clearmodifiers", "--delay", 30,
            f"time: 2026-03-07 {start} New York to London, Tokyo")
        xdo("key", *keys)
        require(newest() == before, "meeting date adjustment copied before Enter")
        xdo("key", "Return")
        wait(lambda: not panel() and newest().startswith(expected), "meeting local date and DST")

    xdo("key", "alt+r")
    wait(lambda: panel() == "launcher", "color contrast")
    xdo("type", "--clearmodifiers", "--delay", 40, "contrast: #777 on #fff")
    xdo("key", "Return")
    wait(lambda: not panel() and newest() == "4.48:1", "copy contrast ratio near AA threshold")

    xdo("key", "alt+r")
    wait(lambda: panel() == "launcher", "contrast target")
    xdo("type", "--clearmodifiers", "--delay", 30, "contrast: #777 on #777 to AAA")
    xdo("key", "ctrl+1", "Return")
    require(panel() == "launcher" and newest() == "4.48:1", "unreachable AAA target copied")
    xdo("key", "ctrl+u")
    xdo("type", "--clearmodifiers", "--delay", 30, "contrast: #777 on #fff to AA")
    xdo("key", "Return")
    wait(lambda: not panel() and newest() == "#767676", "copy adjusted color instead of ratio")

    for line in ("Third", "Second", "First"):
        FIXTURE.command(ipc, "clipboard_record", {"text": line})
    xdo("key", "ctrl+alt+v")
    wait(lambda: panel() == "clipboard_picker", "mark clipboard copies")
    xdo("key", "ctrl+space", "Down", "Down", "ctrl+space", "Up", "ctrl+space")
    require(newest() == "First", "marking a copy changed the clipboard")
    xdo("key", "Return")
    wait(lambda: not panel() and newest() == "First Third Second", "clipboard selection order")

    xdo("key", "ctrl+alt+v")
    wait(lambda: panel() == "clipboard_picker", "choose a separator")
    xdo("key", "Down", "ctrl+space", "Down", "ctrl+space", "F3", "ctrl+Up")
    require(newest() == "First Third Second", "separator change copied the selection early")
    xdo("key", "Return")
    wait(lambda: not panel() and newest() == "Second, First", "reordered comma-separated copies")

    # Jump directly across two marks, then move the last mark to the front.
    # The highlighted history item stays put after the first move.
    for line in ("Edge C", "Edge B", "Edge A"):
        FIXTURE.command(ipc, "clipboard_record", {"text": line})
    xdo("key", "ctrl+alt+v")
    wait(lambda: panel() == "clipboard_picker", "reorder a whole selection")
    xdo("type", "--clearmodifiers", "--delay", 35, "Edge")
    xdo("key", "ctrl+a", "F3", "ctrl+shift+Down", "Down", "Down", "ctrl+shift+Up")
    require(newest() == "Edge A", "moving to an edge copied the selection early")
    xdo("key", "Return")
    wait(lambda: not panel() and newest() == "Edge C, Edge B, Edge A", "first and last marks")

    for line in ("stale", "green", "a\nbcd", "brown"):
        FIXTURE.command(ipc, "clipboard_record", {"text": line})
    xdo("key", "ctrl+alt+v")
    wait(lambda: panel() == "clipboard_picker", "filter recent text")
    xdo("type", "--clearmodifiers", "--delay", 35, "pos:<=3 lines:1 chars:5")
    xdo("key", "ctrl+a", "F3", "Return")
    wait(lambda: not panel() and newest() == "brown, green", "combine recent single-line copies")

    xdo("key", "ctrl+alt+v")
    wait(lambda: panel() == "clipboard_picker", "review marked copies")
    xdo("type", "--clearmodifiers", "--delay", 35, "pos:<=5 is:unmarked chars:5")
    xdo("key", "ctrl+a", "ctrl+u")
    xdo("type", "--clearmodifiers", "--delay", 35, "is:marked lines:1")
    # Removing brown must not arm green. A repeated toggle is inert, and
    # the multiline copy remains part of the marked batch while hidden.
    xdo("key", "Home", "ctrl+space", "ctrl+space", "F3", "Return")
    wait(lambda: not panel() and newest() == "a bcd, green, stale", "review filtered marks")

    FIXTURE.command(ipc, "clipboard_record", {"text": "rgba(255, 0, 0, 0.5)"})
    xdo("key", "ctrl+alt+v")
    wait(lambda: panel() == "clipboard_picker", "color actions")
    xdo("key", "F1")
    wait(lambda: not panel() and newest() == "#FF000080", "HEX with alpha")

    FIXTURE.command(ipc, "clipboard_record", {
        "text": "https://example.org/a?x=1&utm_source=mail#part"
    })
    xdo("key", "ctrl+alt+v")
    wait(lambda: panel() == "clipboard_picker", "link actions")
    xdo("key", "F1")
    wait(lambda: not panel() and newest() == "https://example.org/a?x=1#part", "clean link")
    xdo("key", "ctrl+alt+v")
    wait(lambda: panel() == "clipboard_picker", "link host")
    xdo("key", "F2")
    wait(lambda: not panel() and newest() == "example.org", "host only")

    xdo("key", "ctrl+alt+w")
    wait(lambda: panel() == "wallpaper_picker", "wallpaper library")
    xdo("key", "ctrl+Tab", "ctrl+Tab")
    xdo("type", "--clearmodifiers", "--delay", 40, "noimagexyz")
    xdo("key", "Return")
    require(panel() == "wallpaper_picker", "empty wallpaper search closed picker")
    xdo("key", "ctrl+u", "ctrl+shift+Tab", "Escape")
    wait(lambda: not panel(), "close wallpaper picker")

    pins = work / "XDG_DATA_HOME/jwm/launcher-pins"
    xdo("key", "alt+r")
    wait(lambda: panel() == "launcher", "pin application")
    xdo("type", "--clearmodifiers", "--delay", 40, "apps:is:desktop -is:pinned name:navigationfixture")
    xdo("key", "ctrl+p")
    wait(lambda: pins.exists() and pins.read_text().strip() == "desktop org.jwm.Navigation",
         "pin saved")
    xdo("key", "Return")
    require(panel() == "launcher", "pinning left an excluded app active")
    xdo("key", "Escape")
    wait(lambda: not panel(), "close launcher")
    xdo("key", "alt+r")
    wait(lambda: panel() == "launcher", "reopen launcher")
    xdo("key", "ctrl+shift+Tab", "ctrl+p")
    wait(lambda: pins.read_text() == "", "unpin from Pinned")
    xdo("key", "Return")
    require(panel() == "launcher", "unpin left a launch target")
    xdo("key", "Escape")
    wait(lambda: not panel(), "close Pinned")

    for app in ("Navigation", "Planner"):
        xdo("key", "alt+r")
        wait(lambda: panel() == "launcher", "pin order fixture")
        xdo("type", "--clearmodifiers", "--delay", 30, f"apps:{app.lower()}fixture")
        xdo("key", "ctrl+p")
        wait(lambda: pins.read_text().startswith(f"desktop org.jwm.{app}\n"), "new pin first")
        xdo("key", "Escape")
        wait(lambda: not panel(), "close after pinning")
    xdo("key", "alt+r")
    wait(lambda: panel() == "launcher", "reorder pins")
    xdo("key", "ctrl+shift+Tab", "ctrl+Down")
    wait(lambda: pins.read_text().splitlines() == ["desktop org.jwm.Navigation",
                                                  "desktop org.jwm.Planner"], "move pin down")
    xdo("key", "ctrl+p")
    wait(lambda: pins.read_text().strip() == "desktop org.jwm.Navigation", "moved pin kept focus")
    xdo("key", "Escape")
    wait(lambda: not panel(), "close after rearranging pins")

    # Use a fresh tag for real minimize/reveal transactions. A returned
    # singleton must reclaim its old column, and a row must rejoin its peers.
    FIXTURE.command(ipc, "view", {"tag": 256})
    wait(lambda: query("get_monitors")[0]["active_tags"] == 256, "empty scrolling workspace")
    FIXTURE.command(ipc, "setlayout", {"layout": "scrolling"})

    def strip():
        return query("get_scroll")["monitors"][0]

    def columns():
        return [([w["id"] for w in col["windows"]], col["width_factor"])
                for col in strip()["columns"]]

    for index in range(3):
        name = f"ScrollFixture{index}"
        children.spawn(["xmessage", "-name", name, "-title", name, name], env, work / name)
        wait(lambda: any(w["name"] == name for w in query("get_windows")), name)
    wait(lambda: len(columns()) == 3, "three scrolling columns")
    first, middle, last = [ids[0] for ids, _ in columns()]

    def active_window():
        # The EWMH property can be absent until the WM flushes its X11 queue.
        return subprocess.run(["xdotool", "getactivewindow"], env=env, timeout=5,
                              stdout=subprocess.PIPE, stderr=subprocess.DEVNULL).stdout.strip()

    def minimize_and_reveal(target):
        FIXTURE.command(ipc, "focus_window", {"id": target})
        wait(lambda: strip()["focused_window"] == target, "focus scrolling tile")
        # Reasserting the same visual focus must still repair native focus
        # metadata, even when the compositor can reuse the last frame.
        native = subprocess.check_output(["xdotool", "getwindowfocus"],
                                         env=env, timeout=5).strip()
        require(native and active_window() == native, "native scrolling focus")
        subprocess.run(["xprop", "-root", "-remove", "_NET_ACTIVE_WINDOW"],
                       env=env, check=True, timeout=5)
        require(not active_window(), "could not clear active window")
        FIXTURE.command(ipc, "focus_window", {"id": target})
        wait(lambda: active_window() == native, "active window after repeated focus")
        FIXTURE.command(ipc, "setmfact", {"value": 0.25})
        before = columns()
        require(any(target in ids and width == 1.25 for ids, width in before),
                f"failed to set scrolling width {before}")
        FIXTURE.command(ipc, "minimize", {})
        wait(lambda: all(target not in ids for ids, _ in columns()), "minimized row removed")
        FIXTURE.command(ipc, "focus_window", {"id": target})
        wait(lambda: strip()["focused_window"] == target, "focus restored scrolling tile")
        after = columns()
        require(after == before, f"scrolling position or width changed {before} -> {after}")

    minimize_and_reveal(first)
    FIXTURE.command(ipc, "focus_window", {"id": last})
    FIXTURE.command(ipc, "scrolling_consume", {"value": -1})
    wait(lambda: [len(ids) for ids, _ in columns()] == [1, 2], "grouped scrolling rows")
    minimize_and_reveal(last)

    # Check an entire column and a single row while other tiles stay live.
    # A maximized tile can enter PiP before returning to the strip.
    for target, actions in [
        (middle, ["togglepip"]),
        (first, ["togglemaximize", "togglepip"]),
    ]:
        FIXTURE.command(ipc, "focus_window", {"id": target})
        wait(lambda: strip()["focused_window"] == target, "focus before changing mode")
        before = columns()
        for entering, sequence in [(True, actions), (False, reversed(actions))]:
            for action in sequence:
                FIXTURE.command(ipc, action, {})
                flag = "is_pip" if action == "togglepip" else "is_maximized"
                wait(lambda: any(w["id"] == target and w[flag] == entering
                                 for w in query("get_windows")), f"{action} state {entering}")
                if entering:
                    wait(lambda: all(target not in ids for ids, _ in columns()),
                         f"{action} removed the tile")
        wait(lambda: any(target in ids for ids, _ in columns()), "tile returned")
        after = columns()
        require(after == before, f"{actions} changed scrolling layout {before} -> {after}")

    # Moving a visible tile leaves the hidden row in the original column.
    # First swap its neighbor, then merge the replacement into another
    # column so the minimized tile is the only one left in its column.
    for action, peer, arg, restored in [
        ("swap_direction", last, {"direction": "left"}, [[last], [middle, first]]),
        ("scrolling_consume", first, {"value": -1}, [[last, first], [middle]]),
    ]:
        FIXTURE.command(ipc, "focus_window", {"id": middle})
        wait(lambda: strip()["focused_window"] == middle, "focus top row before move")
        FIXTURE.command(ipc, "minimize", {})
        wait(lambda: all(middle not in ids for ids, _ in columns()), "top row hidden")
        FIXTURE.command(ipc, "focus_window", {"id": peer})
        wait(lambda: strip()["focused_window"] == peer, "focus remaining row")
        FIXTURE.command(ipc, "setmfact", {"value": 0.125})
        widths = [width for _, width in columns()]
        FIXTURE.command(ipc, action, arg)
        FIXTURE.command(ipc, "focus_window", {"id": middle})
        wait(lambda: strip()["focused_window"] == middle, "restore top row after move")
        expected = list(zip(restored, widths, strict=True))
        actual = columns()
        require(actual == expected, f"{action} moved a hidden row: {actual} != {expected}")

    # A live UnmapNotify must hand the window back to the client. Closing
    # the same process also unmaps it, but there is then no window to reset.
    name = "WithdrawFixture"
    client = children.spawn(["xmessage", "-name", name, "-title", name, name], env, work / name)

    def managed():
        return any(w["name"] == name for w in query("get_windows"))

    wait(managed, "withdrawal fixture mapped")
    xid, = subprocess.check_output(["xdotool", "search", "--name", f"^{name}$"],
                                   env=env, text=True, timeout=8).splitlines()

    def has_state(state):
        text = subprocess.check_output(["xprop", "-id", xid, "WM_STATE"],
                                       env=dict(env, LC_ALL="C"), text=True, timeout=8)
        return f"window state: {state}" in text

    wait(lambda: has_state("Normal"), "initial Normal state")
    xdo("windowunmap", "--sync", xid)
    wait(lambda: not managed() and has_state("Withdrawn"), "live client withdrawal")
    xdo("windowmap", "--sync", xid)
    wait(lambda: managed() and has_state("Normal"), "same client remapped")
    log = work / "jwm.log"
    before = log.stat().st_size
    client.terminate()
    client.wait(timeout=5)
    wait(lambda: not managed(), "destroyed client retired")
    with log.open("rb") as output:
        output.seek(before)
        require(b"[cleanup_window_state] Failed" not in output.read(), "cleanup after destruction")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--jwm", type=Path, default=ROOT / "target/debug/jwm")
    args = parser.parse_args()
    for backend in ("x11rb", "xcb"):
        with tempfile.TemporaryDirectory(prefix="jwm-navigation-") as tmp:
            children = FIXTURE.Children()
            try:
                run_case(args.jwm.resolve(), backend, Path(tmp), children)
                print(f"PASS {backend} focus, tabs, workspace cards and search, switcher, Expose comparison, "
                      "app isolation and grouping, launcher, controls, layout comparison, notification sender, timed quiet, year view, "
                      "date ranges, weeks, months and quarters, world clock, meeting shifts, color contrast, clipboard ordering and separators, shortcut categories, "
                      "appearance, date arithmetic, clipboard colors and links, ordered app pins, wallpapers, scrolling restore and withdrawal")
            except Exception:
                log = Path(tmp) / "jwm.log"
                if log.exists():
                    print(log.read_text(errors="replace")[-2000:])
                raise
            finally:
                children.close()


if __name__ == "__main__":
    main()
