#!/usr/bin/env python3
"""Diagnostic: native Wayland Files opens two matching documents from one panel."""
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import subprocess
import sys

import gi
gi.require_version("Atspi", "2.0")
from gi.repository import Atspi, GLib

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("sftp_display", HERE / "sftp-native-open.py")
fixture = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fixture)
SEARCH = "JWM Files · 查找子目录文件名"
VIEWER = "JWM search benchmark viewer"
BASENAME = "handoff 机房.txt"
QUERY = "handoff"
MIME = "org.jwm.SearchProbe.desktop"
STOCK = "Stock GTK scoped menu control"


def nodes(tree):
    yield tree
    for child in tree.get("nodes", []) + tree.get("floating_nodes", []):
        yield from nodes(child)


def unique(items):
    items = list(items)
    assert len(items) <= 1, "identity was ambiguous"
    return next(iter(items), None)


def quote(arg):
    value = str(arg)
    assert re.fullmatch(r"[/a-zA-Z0-9_.-]+", value), value
    return value


def desktop(root, scope):
    applications = root / "data" / "applications"
    applications.mkdir()
    (applications / MIME).write_text(
        f"[Desktop Entry]\nType=Application\nName={VIEWER}\n"
        f"Exec={quote(sys.executable)} {quote(HERE / 'search_benchmark_viewer.py')} %f\n"
        "MimeType=text/plain;\nTerminal=false\nNoDisplay=true\n", encoding="utf-8")
    (root / "config" / "mimeapps.list").write_text(
        f"[Default Applications]\ntext/plain={MIME};\n"
        f"[Added Associations]\ntext/plain={MIME};\n", encoding="utf-8")
    fixture.run("update-desktop-database", str(applications))
    assert MIME in fixture.run("gio", "mime", "text/plain").splitlines()[0]
    os.environ.update(JWM_SEARCH_PROFILE_ROOT=str(root), JWM_SEARCH_OUTPUT_ROOT=str(root),
                      JWM_SEARCH_VIEWER_EVENTS=str(root / "viewer.jsonl"),
                      JWM_SEARCH_CORPUS_PARENT=str(scope))


def stock_menu():
    gi.require_version("Gtk","4.0")
    from gi.repository import Gio, Gtk
    Gtk.init()
    app=Gtk.Application(application_id="org.jwm.StockMenuProbe")
    def activate(app):
        win=Gtk.ApplicationWindow(application=app,title=STOCK,default_width=520,default_height=260)
        menu=Gio.Menu()
        group=Gio.Menu()
        target=Gio.Menu()
        item=Gio.SimpleAction.new("stock-leaf",None)
        win.add_action(item)
        target.append("Stock unique leaf text","win.stock-leaf")
        group.append_submenu("Stock unique submenu text",target)
        group.append("Stock sibling text","win.stock-leaf")
        menu.append_section(None,group)
        button=Gtk.MenuButton(label="Stock actions",menu_model=menu)
        win.set_child(button)
        win.present()
    app.connect("activate",activate)
    return app.run([sys.argv[0]])


def main(binary, root):
    assert os.geteuid() != 0 and os.environ.get("DBUS_SESSION_BUS_ADDRESS")
    assert not any(os.environ.get(k) for k in ("DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "SWAYSOCK"))
    assert "JWM_FILES_WATCHED_SEARCH" not in os.environ
    root.mkdir(mode=0o700)
    for part in ("home", "config", "data", "state", "cache", "run"):
        (root / part).mkdir(mode=0o700)
    original_bus = os.environ["DBUS_SESSION_BUS_ADDRESS"]
    environment = fixture.environment(root, "wayland")
    os.environ.clear()
    os.environ.update(environment, DBUS_SESSION_BUS_ADDRESS=original_bus, GIO_USE_VFS="local")
    scope = root / "search-root"
    targets = {}
    for label in ("alpha", "beta"):
        parent = scope / label
        parent.mkdir(parents=True)
        path = parent / BASENAME
        body = f"native-wayland-exact-{label}-sample\n"
        path.write_text(body, encoding="utf-8")
        targets[label] = (path, body, hashlib.sha256(body.encode()).hexdigest())
    (scope / "unrelated.txt").write_text("not a matching filename", encoding="utf-8")
    desktop(root, scope)
    events = root / "viewer.jsonl"
    events.touch()
    audit = root / "steps.jsonl"
    trace = root / "files.log"

    def emit(kind, **detail):
        with audit.open("a", encoding="utf-8") as out:
            print(json.dumps(dict(event=kind, **detail), ensure_ascii=False), file=out)

    with fixture.display_session(root, "wayland") as seat, trace.open("w") as log:
        assert "DISPLAY" not in os.environ and seat.anchor.poll() is None
        Atspi.init()
        Atspi.set_timeout(750, 1000)
        # Use exactly the same GTK4 popover menu type on the owned Wayland
        # server, before launching Files. This distinguishes toolkit names
        # from app-specific accessibility exposure.
        stock_log=(root / "stock.log").open("w")
        control=subprocess.Popen([sys.executable,__file__,"--stock"],stdout=stock_log,stderr=stock_log)
        try:
            def stock_surface():
                assert control.poll() is None, "stock GTK control exited"
                return unique(n for n in nodes(seat.message("-t","get_tree"))
                              if n.get("pid")==control.pid and n.get("name")==STOCK)
            stock=fixture.wait_for(stock_surface,"stock GTK window mapped")
            assert all(x.get("success") for x in seat.message(f'[con_id={stock["id"]}] focus'))
            fixture.wait_for(lambda: stock_surface()["focused"],"stock GTK window focused")
            fixture.verify_owned_socket(seat.wayland,seat.owner)
            fixture.run("wtype","-k","Shift_L","-s","120","-k","Tab","-s","180","-k","space")
            def stock_items():
                access=fixture.shared.application(Atspi,control.pid)
                if access is None:
                    return None
                items=[{"role":n.get_role_name(),"name":n.get_name(),
                        "description":n.get_description(),
                        "focused":n.get_state_set().contains(Atspi.StateType.FOCUSED)}
                       for n in fixture.shared.descendants(access)
                       if n.get_role() in (Atspi.Role.MENU,Atspi.Role.MENU_ITEM)
                       and n.get_state_set().contains(Atspi.StateType.SHOWING)]
                return items if any(x["role"]=="menu item" for x in items) else None
            observation=fixture.wait_for(stock_items,"stock GTK menu has showing accessible items")
            emit("stock-menu-observation",nodes=observation)
            fixture.run("grim",str(root / "stock-menu.png"))
        finally:
            fixture.stop_process(control)
            stock_log.close()
        app = subprocess.Popen([str(binary), str(scope)], stdout=log, stderr=log,
                               env={**os.environ, "WAYLAND_DEBUG":"client"})
        try:
            def wait(probe, message, seconds=15):
                def attempt():
                    assert app.poll() is None, "Files exited before validation"
                    try:
                        return probe()
                    except GLib.Error:
                        return None
                value = fixture.wait_for(attempt, message, seconds=seconds)
                emit("observed", step=message)
                return value

            def surface(pid, title=None):
                return unique(n for n in nodes(seat.message("-t", "get_tree"))
                              if n.get("pid")==pid and n.get("app_id") is not None
                              and (n.get("name")==title if title else n.get("name","").startswith("JWM Files")))

            def focus(pid, cid, title=None):
                assert surface(pid,title)["id"]==cid
                response=seat.message(f"[con_id={cid}] focus")
                assert all(entry.get("success") for entry in response)
                wait(lambda: (node := surface(pid,title)) and node["id"]==cid and node["focused"], "focused exact Wayland surface")

            def send(pid, cid, args, *, title=None, files=True):
                node=surface(pid,title)
                assert node and node["id"]==cid and node["focused"] and seat.anchor.poll() is None
                fixture.verify_owned_socket(seat.wayland, seat.owner)
                offset=trace.stat().st_size
                fixture.run("wtype","-k","Shift_L","-s","120",*args)
                if files:
                    def delivered():
                        with trace.open("rb") as source:
                            source.seek(offset)
                            return re.search(r"wl_keyboard@\d+\.key\(\s*\d+,\s*\d+,\s*[2-9]\d*,\s*1\s*\)",
                                             source.read().decode(errors="replace"))
                    wait(delivered, "GTK received native Wayland key")
                emit("input", con_id=cid, args=args, files_trace_checked=files)

            def accessible_for(pid,title):
                a=fixture.shared.application(Atspi,pid)
                if a is None:
                    return None
                return unique(n for n in fixture.shared.descendants(a) if n.get_name()==title
                              and n.get_role() in (Atspi.Role.FRAME, Atspi.Role.DIALOG))

            def text(n):
                value=n.get_text_iface()
                if value is None:
                    return ""
                # The GI Accessible.get_text accessor shadows the actual
                # Text.get_text(start, end) method on this GTK stack.
                count=Atspi.Text.get_character_count(value)
                return Atspi.Text.get_text(value,0,min(count,4096)) if count>0 else ""

            def rows():
                window=accessible_for(app.pid,SEARCH)
                if window is None:
                    return {}
                found={}
                for n in fixture.shared.descendants(window):
                    if n.get_role() not in (Atspi.Role.LIST_ITEM, Atspi.Role.TABLE_ROW) or not n.get_state_set().contains(Atspi.StateType.SHOWING):
                        continue
                    observed={s for c in fixture.shared.descendants(n)
                              for field in (c.get_name(),c.get_description(),text(c)) if field
                              for s in field.splitlines()}
                    for label, (path,_,_) in targets.items():
                        rel=path.relative_to(scope).as_posix()
                        if str(path) in observed or rel in observed or (BASENAME in observed
                            and any(s in observed for s in (label,str(path.parent)))):
                            assert label not in found, "duplicate accessible row identity"
                            found[label]=n
                return found

            def query_state():
                window=accessible_for(app.pid,SEARCH)
                if window is None:
                    return None
                return any(text(n)==QUERY and n.get_state_set().contains(Atspi.StateType.EDITABLE)
                           for n in fixture.shared.descendants(window))

            main=wait(lambda: surface(app.pid), "main Files Wayland window maps")
            focus(app.pid,main["id"])
            def scope_ready():
                access=fixture.shared.application(Atspi,app.pid)
                if access is None:
                    return False
                visible={n.get_name() for n in fixture.shared.descendants(access)
                         if n.get_state_set().contains(Atspi.StateType.SHOWING)}
                return all(any(value==name or value.endswith(" "+name) for value in visible)
                           for name in ("alpha","beta","unrelated.txt"))
            wait(scope_ready,"the exact Files directory is loaded before search invocation")
            def focused_control(expected):
                access=fixture.shared.application(Atspi,app.pid)
                if access is None:
                    return False
                for n in fixture.shared.descendants(access):
                    states=n.get_state_set()
                    if not states.contains(Atspi.StateType.FOCUSED) or n.get_role() in (Atspi.Role.FRAME, Atspi.Role.DIALOG):
                        continue
                    # A GTK MenuButton can delegate focus to its inner
                    # toggle. The accessible name can be on either object.
                    for item in (n,n.get_parent()):
                        if item is not None and item.get_name()==expected:
                            return True
                    for descendant in fixture.shared.descendants(n,budget=6):
                        if descendant.get_name()==expected and descendant.get_state_set().contains(Atspi.StateType.SHOWING):
                            return True
                return False

            def menu_state(stage, shot=False):
                access=fixture.shared.application(Atspi,app.pid)
                if access is None:
                    return
                observed=[]
                for n in fixture.shared.descendants(access,budget=1600):
                    state=n.get_state_set()
                    if state.contains(Atspi.StateType.FOCUSED) or n.get_role() in (
                            Atspi.Role.MENU, Atspi.Role.MENU_ITEM):
                        observed.append({"role":n.get_role_name(), "name":n.get_name(),
                                         "focused":state.contains(Atspi.StateType.FOCUSED),
                                         "showing":state.contains(Atspi.StateType.SHOWING)})
                emit("menu-observation", ordered_stage=stage, nodes=observed)
                if shot:
                    fixture.verify_owned_socket(seat.wayland,seat.owner)
                    fixture.run("grim",str(root / f"{stage}.png"))

            def control_by_key(label,steps):
                if focused_control(label):
                    emit("native-menu-focus", control=label)
                    return
                for key,budget in steps:
                    for index in range(budget):
                        send(app.pid,main["id"],["-k",key])
                        if index < 4 or index == budget-1:
                            menu_state(f"{label}-{key}-{index}")
                        if focused_control(label):
                            emit("native-menu-focus", control=label)
                            return
                raise AssertionError(f"native keyboard did not focus menu control {label!r}")

            control_by_key("操作",[("Tab",30)])
            send(app.pid,main["id"],["-k","space"])
            menu_state("menu-open",shot=True)
            control_by_key("查找与位置",[("Tab",20),("Down",20)])
            send(app.pid,main["id"],["-k","Return"])
            menu_state("find-open",shot=True)
            control_by_key("查找子目录文件名",[("Tab",12),("Down",16)])
            send(app.pid,main["id"],["-k","Return"])
            panel=wait(lambda: surface(app.pid,SEARCH), "search panel maps through visible menu")
            emit("launcher", source="native-keyboard-menu")
            focus(app.pid,panel["id"],SEARCH)
            fixture.run("wtype", QUERY)
            wait(query_state,"exact query visible in editable field")
            send(app.pid,panel["id"],["-k","Return"],title=SEARCH)
            wait(lambda: set(rows())==set(targets),"both same-name rows expose distinct paths")

            for index,label in enumerate(("alpha","beta")):
                def focused_row():
                    items=rows()
                    matches=[key for key,n in items.items()
                             if n.get_state_set().contains(Atspi.StateType.FOCUSED)]
                    assert len(matches)<=1, "more than one current result claims focus"
                    return matches[0] if matches else None

                # On some GTK Wayland stacks the remote Component.GrabFocus
                # operation is unsupported. Send real Tab keys and observe
                # the result focus instead; never use an assumed row index.
                current=focused_row()
                for _ in range(18):
                    if current is not None:
                        break
                    send(app.pid,panel["id"],["-k","Tab"],title=SEARCH)
                    current=focused_row()
                assert current is not None, "native Tab did not reach an exact result row"
                if current!=label:
                    here=rows()[current].get_index_in_parent()
                    there=rows()[label].get_index_in_parent()
                    assert abs(there-here)==1, "fixture results are not adjacent"
                    arrow="Down" if there>here else "Up"
                    send(app.pid,panel["id"],["-k",arrow],title=SEARCH)
                wait(lambda: focused_row()==label,f"{label} reached by native keyboard")
                node=rows()[label]
                if not node.get_state_set().contains(Atspi.StateType.SELECTED):
                    selector=node.get_parent().get_selection_iface()
                    assert selector is not None and Atspi.Selection.select_child(selector,node.get_index_in_parent()), "exact row cannot be selected"
                    emit("selection", target=label, source="atspi-selection-fallback")
                else:
                    emit("selection", target=label, source="native-keyboard")
                wait(lambda: (item:=rows().get(label)) and all(item.get_state_set().contains(state)
                     for state in (Atspi.StateType.FOCUSED, Atspi.StateType.SELECTED)), f"{label} exact row selected and focused")
                send(app.pid,panel["id"],["-k","Return"],title=SEARCH)
                def painted():
                    data=[json.loads(line) for line in events.read_text().splitlines()]
                    assert not any(row["event"]!="visible-open" for row in data), data
                    assert len(data)<=index+1, "unexpected extra external open"
                    return data[index] if len(data)==index+1 else None
                receipt=wait(painted,f"{label} viewer produced a paint receipt")
                path,body,digest=targets[label]
                assert (receipt["opened_path"],receipt["opened_content"],receipt["opened_sha256"])==(str(path),body,digest)
                assert receipt["paint_boundary"]=="gdk-frame-clock-after-paint"
                viewer=wait(lambda: surface(receipt["pid"],VIEWER), "independent native viewer maps")
                def body_is_exposed():
                    window=accessible_for(receipt["pid"],VIEWER)
                    return window and any(n.get_state_set().contains(Atspi.StateType.SHOWING)
                                          and body.strip() in (n.get_name().strip(),text(n).strip())
                                          for n in fixture.shared.descendants(window))
                wait(body_is_exposed, f"{label} exact body visible through AT-SPI")
                emit("exact-open", target=label, receipt=receipt, panel=panel["id"], viewer=viewer["id"])
                focus(receipt["pid"],viewer["id"],VIEWER)
                assert not surface(app.pid,SEARCH)["focused"], "Files unexpectedly retained focus"
                send(receipt["pid"],viewer["id"],["-M","ctrl","-k","w","-m","ctrl"],title=VIEWER,files=False)
                wait(lambda: surface(receipt["pid"],VIEWER) is None,"exact external viewer closed")
                focus(app.pid,panel["id"],SEARCH)
                wait(lambda: query_state() and set(rows())==set(targets) and
                     rows()[label].get_state_set().contains(Atspi.StateType.SELECTED),
                     "original Wayland panel retained exact query, both rows and selected item")
        except Exception:
            try:
                menu_state("failed-menu",shot=True)
                access=fixture.shared.application(Atspi,app.pid)
                if access is not None:
                    snapshot=[{"role": n.get_role_name(), "name": n.get_name(),
                               "description": n.get_description(), "text": text(n)}
                              for n in fixture.shared.descendants(access)
                              if n.get_state_set().contains(Atspi.StateType.SHOWING)]
                    emit("native-visible-accessible-diagnostic", nodes=snapshot)
            except Exception as diagnostic:
                emit("snapshot-unavailable", error=str(diagnostic))
            raise
        finally:
            fixture.stop_process(app)


if __name__=="__main__":
    if sys.argv[1:]==["--stock"]:
        raise SystemExit(stock_menu())
    main(Path(sys.argv[1]).resolve(strict=True),Path(sys.argv[2]).resolve())
