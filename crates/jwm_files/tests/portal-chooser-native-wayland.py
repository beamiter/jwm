"""Owned headless Wayland + real GTK Portal with synthetic caller. No host desktop."""
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import time
from urllib.parse import unquote, urlsplit

import pyatspi
from gi.repository import Gio, GLib

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("private_sway", HERE / "sftp-native-open.py")
fixture = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fixture)
DEST = "org.freedesktop.portal.Desktop"
PORTAL = "/org/freedesktop/portal/desktop"
REQUEST = "org.freedesktop.portal.Request"
CHOOSER = "org.freedesktop.portal.FileChooser"
GTK = "org.freedesktop.impl.portal.desktop.gtk"
DBUS = "org.freedesktop.DBus"


def wait(probe, label, seconds=12, *, atspi=False):
    stale = None
    context = GLib.MainContext.default()
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        while context.pending():
            context.iteration(False)
        try:
            value = probe()
        except GLib.Error as error:
            # GTK replaces accessible objects while changing folders. Retry
            # the entire read, never a partial tree or an input action.
            if not (atspi and error.domain == "atspi_error"
                    and "object /org/a11y/atspi/accessible/" in error.message
                    and "does not exist" in error.message):
                raise
            stale = error
            value = None
        if value is not None and value is not False:
            return value
        time.sleep(0.05)
    raise AssertionError(label) from stale


def one(items):
    values = list(items)
    assert len(values) <= 1, "target identity is ambiguous"
    return values[0] if values else None


def nodes(tree):
    yield tree
    for child in tree.get("nodes", []) + tree.get("floating_nodes", []):
        yield from nodes(child)


def accessible(node):
    pending = [node]
    for _ in range(2400):
        if not pending:
            return
        item = pending.pop()
        if item is not None:
            yield item
            pending.extend(item)
    raise RuntimeError("isolated accessibility tree exceeded its bound")


def chooser_control(pid, title, name, roles):
    app = one(n for n in pyatspi.Registry.getDesktop(0) if n.get_process_id() == pid)
    windows = (pyatspi.ROLE_FRAME, pyatspi.ROLE_DIALOG, pyatspi.ROLE_WINDOW,
               getattr(pyatspi, "ROLE_FILE_CHOOSER", -1))
    window = one(n for n in accessible(app) if n.name == title and n.getRole() in windows)
    return one(n for n in accessible(window) if n.name == name and n.getRole() in roles
               and n.getState().contains(pyatspi.STATE_SHOWING))


def chooser_rows(pid, title, names):
    """Resolve every target and the decoy in one pass over the current table."""
    node = chooser_control(pid, title, "Files", (pyatspi.ROLE_TABLE,))
    if node is None:
        return None
    table = node.queryTable()
    rows, columns = table.nRows, table.nColumns
    if not 0 < rows <= 12 or not 0 < columns <= 16:
        return None
    found = {}
    for row in range(rows):
        for col in range(columns):
            for cell in accessible(table.getAccessibleAt(row, col)):
                name = cell.name
                if name in names and cell.getState().contains(pyatspi.STATE_SHOWING):
                    assert name not in found or found[name] == row, "ambiguous chooser row"
                    found[name] = row
    return (table, found) if len(found) == len(names) else None


def main(root, out, broker):
    assert os.geteuid() != 0 and os.environ.get("GDK_BACKEND") == "wayland"
    assert os.environ.get("DBUS_SESSION_BUS_ADDRESS")
    assert not any(os.environ.get(k) for k in ("DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "SWAYSOCK"))
    assert all(Path(os.environ[k]).resolve().is_relative_to(root)
               for k in ("HOME","XDG_RUNTIME_DIR","XDG_CONFIG_HOME","XDG_DESKTOP_PORTAL_DIR"))
    corpus = root / "native chooser fixture"
    corpus.mkdir()
    expected = {
        "交接 % 甲.txt": "Wayland chooser alpha payload\n".encode(),
        "资料 β % 乙.txt": "Wayland chooser beta payload\n".encode(),
    }
    for name, body in expected.items():
        (corpus/name).write_bytes(body)
    decoy = corpus / "交接 % 甲 copy.txt"
    decoy.write_bytes(b"do not append this file\n")

    def receipt(row):
        with (out/"native-wayland-chooser.jsonl").open("a",encoding="utf-8") as file:
            print(json.dumps(row,ensure_ascii=False),file=file)
        print(json.dumps(row,ensure_ascii=False),flush=True)

    with fixture.display_session(root,"wayland") as seat:
        fixture.verify_owned_socket(seat.wayland,seat.owner)
        fixture.run("dbus-update-activation-environment","WAYLAND_DISPLAY","GDK_BACKEND",
                    "XDG_CURRENT_DESKTOP","XDG_CONFIG_HOME","XDG_DATA_HOME",
                    "XDG_RUNTIME_DIR","XDG_DESKTOP_PORTAL_DIR","NO_AT_BRIDGE")
        assert pyatspi.Registry.getDesktop(0) is not None, "private AT-SPI registry unavailable"
        with (out/"broker.log").open("w") as log:
            process = subprocess.Popen([str(broker),"--verbose"], stdout=log, stderr=log)
        try:
            bus = Gio.bus_get_sync(Gio.BusType.SESSION,None)
            def call(dest,obj,interface,method,params,result):
                return bus.call_sync(dest,obj,interface,method,params,GLib.VariantType.new(result),
                                     Gio.DBusCallFlags.NONE,4000,None).unpack()
            def lookup(dest,method,result):
                try:
                    return call(DBUS,"/org/freedesktop/DBus",DBUS,method,
                                GLib.Variant("(s)",(dest,)),result)[0]
                except GLib.Error:
                    return None
            assert wait(lambda: lookup(DEST,"GetConnectionUnixProcessID","(u)")==process.pid,"private broker owner")
            owner=lookup(DEST,"GetNameOwner","(s)")
            assert owner and process.poll() is None
            responses={}
            def response(_conn,_sender,path,_interface,_signal,value,_data):
                responses.setdefault(path,[]).append(value.unpack())
            subscription=bus.signal_subscribe(owner,REQUEST,"Response",None,None,
                                               Gio.DBusSignalFlags.NONE,response,None)
            try:
                for mode in ("open","cancel"):
                    title=f"JWM native Wayland portal multiple {mode}"
                    params={"multiple":GLib.Variant("b",True),
                            "current_folder":GLib.Variant("ay",os.fsencode(corpus)+b"\0"),
                            "accept_label":GLib.Variant("s","JWM approve selected files"),
                            "handle_token":GLib.Variant("s",f"proof_{mode}")}
                    handle,=call(DEST,PORTAL,CHOOSER,"OpenFile",GLib.Variant("(ssa{sv})",("",title,params)),"(o)")
                    pid=wait(lambda:lookup(GTK,"GetConnectionUnixProcessID","(u)"),"native GTK backend owner")
                    def dialog():
                        return one(n for n in nodes(seat.message("-t","get_tree"))
                                   if n.get("pid")==pid and n.get("name")==title and n.get("app_id") is not None)
                    view=wait(dialog,"exact GTK chooser Wayland toplevel")
                    flags=seat.message(f'[con_id={view["id"]}] focus')
                    assert flags and all(flag.get("success") for flag in flags)
                    wait(lambda: (node:=dialog()) and node["focused"],"exact GTK chooser focused")
                    def atspi_backend():
                        return one(n for n in pyatspi.Registry.getDesktop(0) if n.get_process_id()==pid)
                    def find_by_name(name, roles):
                        return chooser_control(pid, title, name, roles)
                    def cell(name):
                        return find_by_name(name, (pyatspi.ROLE_TABLE_CELL, pyatspi.ROLE_LIST_ITEM))
                    def selected(name):
                        node = cell(name)
                        return node is not None and (node.getState().contains(pyatspi.STATE_SELECTED)
                                                     or node.parent.getState().contains(pyatspi.STATE_SELECTED))
                    choices=list(expected)
                    try:
                        table, rows = wait(lambda: chooser_rows(pid, title, (*choices, decoy.name)),
                                           "exact two targets and decoy visible in chooser", atspi=True)
                        assert len(set(rows.values())) == len(rows), rows
                        assert min(rows[name] for name in choices) < rows[decoy.name] < max(
                            rows[name] for name in choices), rows
                        for name in choices:
                            wait(lambda: cell(name), "exact visible chooser cell "+name, atspi=True)
                            row=rows[name]
                            receipt({"selected_via":"named-table-row","name":name,"row":row})
                            if not table.isRowSelected(row):
                                assert table.addRowSelection(row), (name,row)
                        assert not table.isRowSelected(rows[decoy.name])
                        for name in choices:
                            wait(lambda: selected(name), "exact file is selected: "+name, atspi=True)
                        other = wait(lambda: cell(decoy.name), "exact visible decoy", atspi=True)
                        assert not other.getState().contains(pyatspi.STATE_SELECTED)
                        fixture.run("grim",str(out/f"{mode}-selected.png"))
                        verb="JWM approve selected files" if mode=="open" else "Cancel"
                        button=wait(lambda:find_by_name(verb,(pyatspi.ROLE_PUSH_BUTTON,)),
                                    "exact chooser action "+verb, atspi=True)
                        assert button.getState().contains(pyatspi.STATE_SENSITIVE) and dialog()["focused"]
                        action=button.queryAction()
                        indexes=[i for i in range(action.nActions) if action.getName(i) in ("click","press")]
                        idx,=indexes
                        assert action.doAction(idx)
                        code, result=wait(lambda: responses.get(handle),"one chooser response")[0]
                        assert len(responses[handle])==1
                        wait(lambda:dialog() is None,"native chooser closed")
                        uris=result.get("uris",[])
                        found={}
                        if mode=="open":
                            assert code==0 and len(uris)==len(expected)
                            for raw in uris:
                                uri=urlsplit(raw)
                                assert uri.scheme=="file" and not uri.netloc and not uri.query and not uri.fragment
                                path=Path(unquote(uri.path,errors="strict"))
                                assert path.parent==corpus and path.name in expected and path.name not in found
                                body=path.read_bytes()
                                assert body==expected[path.name]
                                found[path.name]=hashlib.sha256(body).hexdigest()
                            assert set(found)==set(expected)
                        else:
                            assert code==1 and not uris
                        assert decoy.read_bytes()==b"do not append this file\n"
                        receipt({"case":mode,"status":code,"selected":choices,"uris":uris,"sha256":found,
                                 "wayland":True,"xwayland":False,"gtk_pid":pid,
                                 "portal_broker_pid":process.pid,"compositor_id":view["id"],"input":"atspi-actions"})
                    except Exception as error:
                        try:
                            control=atspi_backend()
                            snapshot=[{"role":n.getRoleName(),"name":n.name,
                                       "description":n.description,
                                       "showing":n.getState().contains(pyatspi.STATE_SHOWING),
                                       "selected":n.getState().contains(pyatspi.STATE_SELECTED)}
                                      for n in accessible(control)]
                            receipt({"diagnostic":mode,"error":str(error),"gtk_pid":pid,"nodes":snapshot})
                        except Exception as snapshot_error:
                            print("Accessibility diagnostic unavailable:",str(snapshot_error),flush=True)
                        fixture.run("grim",str(out/f"{mode}-failed.png"))
                        raise
            finally:
                bus.signal_unsubscribe(subscription)
        finally:
            fixture.stop_process(process)


if __name__=="__main__":
    main(*(Path(arg).resolve(strict=True) for arg in sys.argv[1:]))
