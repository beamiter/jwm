#!/usr/bin/python3
"""Exercise Video queue/history through the normal GTK/CLI entry on a private D-Bus and X11 session."""
import argparse
import os
from pathlib import Path
import subprocess
import sys
import shutil
import tempfile
import time

from chooser_entry import focused_location, paste_exact_fixture

def evidence(probe):
    """A disappearing optional probe must never hide the queue assertion."""
    try:
        return probe()
    except Exception as error:
        return f"unavailable ({type(error).__name__}): {str(error)[:240]}"


def status_labels(nodes):
    labels = []
    for node in nodes:
        label = evidence(lambda: (
            node.name if node.getRoleName() in ("label", "alert", "status bar") else ""
        ))
        if label:
            labels.append(label)
        if len(labels) == 24:
            break
    return labels


def focused_chooser_location(nodes, dialog):
    for node in nodes:
        try:
            if not focused_location(node, pyatspi, dialog):
                continue
            parent = node.parent
            for _ in range(16):
                if parent is None:
                    break
                if parent.name == "Enqueue videos":
                    return node
                parent = parent.parent
        except (GLib.Error, NotImplementedError):
            continue
    return None


parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--binary", type=Path, required=True)
parser.add_argument("--private-bus-child", action="store_true", help=argparse.SUPPRESS)
args = parser.parse_args()
if not args.private_bus_child:
    with tempfile.TemporaryDirectory(prefix="jwm-video-session-") as session:
        session_root=Path(session)
        runtime=session_root/"runtime";runtime.mkdir(mode=0o700)
        environment={**os.environ,"XDG_STATE_HOME":str(session_root/"state"),
            "XDG_CONFIG_HOME":str(session_root/"config"),"XDG_DATA_HOME":str(session_root/"data"),"XDG_CACHE_HOME":str(session_root/"cache"),
            "XDG_RUNTIME_DIR":str(runtime),"GIO_USE_VFS":"local","GTK_USE_PORTAL":"0",
            "GTK_A11Y":"atspi","NO_AT_BRIDGE":"0","GDK_BACKEND":"x11"}
        try:
            result=subprocess.call(["xvfb-run", "-a", "dbus-run-session", "--", sys.executable,
                __file__, "--private-bus-child", "--binary", str(args.binary.resolve())],env=environment)
        finally:
            # Portal and GVfs services may leave disconnected FUSE mounts
            # after the private bus exits. Release only this test's mounts.
            unmount=shutil.which("fusermount3") or shutil.which("fusermount")
            if unmount:
                for mount in ("doc", "gvfs"):
                    subprocess.run([unmount, "-u", "-z", str(runtime / mount)],
                                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        raise SystemExit(result)

import pyatspi
import sqlite3
from gi.repository import Gio, GLib
with tempfile.TemporaryDirectory(prefix="jwm-video-queue-gtk-") as temporary:
    root=Path(temporary);runtime=root/"runtime";runtime.mkdir(mode=0o700)
    env={**os.environ,"XDG_RUNTIME_DIR":str(runtime),"XDG_STATE_HOME":str(root/"state"),"XDG_CONFIG_HOME":str(root/"config"),"XDG_DATA_HOME":str(root/"data"),"XDG_CACHE_HOME":str(root/"cache"),"GIO_USE_VFS":"local","GTK_USE_PORTAL":"0","GTK_A11Y":"atspi","NO_AT_BRIDGE":"0","GDK_BACKEND":"x11"}
    for name in ("PULSE_SERVER","WAYLAND_DISPLAY","WAYLAND_SOCKET"):env.pop(name,None)
    clips=[]
    for color in ("red","lime","blue"):
        path=root/(color+".mp4");clips.append(path)
        subprocess.run(["ffmpeg","-v","error","-y","-f","lavfi","-i",f"color=c={color}:size=160x90:rate=30","-t","2","-c:v","libx264","-preset","ultrafast","-pix_fmt","yuv420p",str(path)],check=True)
    log=(root/"video.log").open("w+");bus=Gio.bus_get_sync(Gio.BusType.SESSION,None);destination="org.mpris.MediaPlayer2.jwm_video";path="/org/mpris/MediaPlayer2";interface="org.mpris.MediaPlayer2.Player"
    process=subprocess.Popen([str(args.binary),"--",*map(str,clips)],env=env,stdout=log,stderr=log)
    def call(iface,method,parameters=None):return bus.call_sync(destination,path,iface,method,parameters,None,Gio.DBusCallFlags.NONE,3000,None)
    def value(name):return call("org.freedesktop.DBus.Properties","Get",GLib.Variant("(ss)",(interface,name))).get_child_value(0).get_variant().unpack()
    def uri():return value("Metadata").get("xesam:url")
    def wait(predicate):
        deadline=time.monotonic()+12
        while time.monotonic()<deadline:
            assert process.poll() is None,"Video exited early"
            for _ in range(100):
                if not GLib.MainContext.default().pending():break
                GLib.MainContext.default().iteration(False)
            try:
                result=predicate()
                if result:return result
            except GLib.Error:pass
            time.sleep(.02)
        log.flush();log.seek(0)
        windows=subprocess.run(["xdotool","search","--onlyvisible","--name",".*"],capture_output=True,text=True).stdout.split()
        titles=[subprocess.run(["xdotool","getwindowname",identifier],capture_output=True,text=True).stdout.strip() for identifier in windows]
        raise AssertionError("Video queue state timeout "+repr(titles)+"\n"+log.read())
    def nodes():
        pending=[pyatspi.Registry.getDesktop(0)];found=[]
        while pending and len(found)<1500:
            node=pending.pop();found.append(node)
            try:pending.extend(node[i] for i in range(min(node.childCount,100)))
            except Exception:pass
        # AT-SPI may return None when a child vanishes during traversal.
        return [node for node in found if node is not None and node.get_process_id()==process.pid]
    def button(name):return next((n for n in nodes() if n.name==name and n.getRoleName()=="push button"),None)
    def click(name):assert wait(lambda:button(name)).queryAction().doAction(0)
    def quit():
        call("org.mpris.MediaPlayer2","Quit");code=process.wait(timeout=5);log.flush();log.seek(0);assert code==0,f"Video exit {code}\n"+log.read()
    try:
        for clip in clips:wait(lambda:uri()==clip.as_uri() and value("PlaybackStatus")=="Playing")
        wait(lambda:value("PlaybackStatus")=="Paused");assert not value("CanGoNext")
        quit()
        process=subprocess.Popen([str(args.binary),"--",*map(str,clips)],env=env,stdout=log,stderr=log)
        wait(lambda:uri()==clips[0].as_uri());call(interface,"Pause");wait(lambda:value("PlaybackStatus")=="Paused");assert value("CanGoNext")
        held=uri();time.sleep(.25);assert uri()==held
        quit()
        process=subprocess.Popen([str(args.binary)],env=env,stdout=log,stderr=log)
        def queued_paths():
            with sqlite3.connect(root/"state/jwm-video/resume.sqlite3") as db:
                return [os.fsdecode(path) for (path,) in db.execute(
                    "SELECT path FROM video_queue ORDER BY slot"
                )]

        def chooser_windows():
            return subprocess.run(
                ["xdotool","search","--onlyvisible","--name","^Enqueue videos$"],
                capture_output=True,text=True,timeout=3,
            ).stdout.split()

        click("Restore queue");wait(lambda:value("CanGoNext"))
        expected_before=list(map(str,clips[1:]))
        expected_after=[*expected_before,str(clips[0])]
        assert queued_paths()==expected_before
        def toggle_upcoming():
            control = wait(lambda: next((n for n in nodes() if n.name == "Upcoming videos"
                                         and n.getRoleName() in ("push button", "toggle button")), None))
            assert control.queryAction().doAction(0)
        def removal_buttons():
            return [n for n in nodes() if n.name == "Remove" and n.getRoleName() == "push button"]
        def removal_descriptions():
            return sorted(n.description or "" for n in removal_buttons())
        toggle_upcoming()
        wait(lambda: removal_descriptions() == sorted(expected_before))
        toggle_upcoming()
        click("Enqueue videos…")
        dialog=wait(chooser_windows)
        submitted=False
        try:
            target=str(clips[0].resolve(strict=True))
            subprocess.run(["xdotool","windowfocus","--sync",dialog[0]],check=True)
            subprocess.run(["xdotool","key","ctrl+l"],check=True)
            paste_exact_fixture(wait, lambda:focused_chooser_location(nodes(), dialog[0]), target, dialog[0], pyatspi.WINDOW_COORDS)
            # The GtkFileChooserDialog maps Return to its Accept response.
            # Do not also activate the button while GTK is resolving the path.
            subprocess.run(["xdotool","key","Return"],check=True)
            submitted=True
            wait(lambda:not chooser_windows())
            wait(lambda:queued_paths()==expected_after)
        except AssertionError as error:
            # Collect after the gate expires: querying AT-SPI during the chooser
            # transition would change the timing of the behavior under test.
            actual=evidence(queued_paths)
            visible=evidence(lambda:bool(chooser_windows()))
            labels=evidence(lambda:status_labels(nodes()))
            raise AssertionError(
                f"Enqueue target={clips[0].name!r}; "
                f"submitted={submitted!r}; "
                f"chooser_visible={visible!r}; "
                f"before={expected_before!r}; expected={expected_after!r}; "
                f"actual={actual!r}; labels={labels!r}"
            ) from error
        # Keep a real AT-SPI reference through an advance. The same control
        # must remove the same occurrence after earlier rows have moved.
        toggle_upcoming()
        wait(lambda: removal_descriptions() == sorted(expected_after))
        red_remove = next(n for n in removal_buttons() if n.description == str(clips[0]))
        click("Play next queued video");wait(lambda:uri()==clips[1].as_uri() and value("PlaybackStatus")=="Playing")
        call(interface, "Pause")
        wait(lambda: value("PlaybackStatus") == "Paused")
        wait(lambda: removal_descriptions() == sorted(expected_after[1:]))
        assert red_remove.queryAction().doAction(0)
        wait(lambda: queued_paths() == [str(clips[2])]
             and removal_descriptions() == [str(clips[2])])
        toggle_upcoming()
        replacement=root/"replacement.mp4";replacement.write_bytes(clips[0].read_bytes());os.replace(replacement,clips[2])
        call(interface, "Play")
        wait(lambda:value("PlaybackStatus")=="Paused" and any("changed" in n.name for n in nodes()))
        assert uri()==clips[1].as_uri() and value("CanGoNext")
        try:call(interface,"Next");raise AssertionError("Changed queued video was played")
        except GLib.Error:pass
        click("Playback history")
        changed=wait(lambda:next((n for n in nodes() if n.getRoleName()=="push button" and n.name.startswith(str(clips[2])+" ·")),None));assert changed.queryAction().doAction(0)
        wait(lambda:any("Saved video changed" in n.name for n in nodes()));assert uri()==clips[1].as_uri()
        entry=wait(lambda:next((n for n in nodes() if n.getRoleName()=="push button" and n.name.startswith(str(clips[0])+" ·")),None));assert entry.queryAction().doAction(0)
        wait(lambda:uri()==clips[0].as_uri());wait(lambda:value("PlaybackStatus")=="Paused")
        quit()
        print("PASS Video GTK multi-open EOS order, queue restore/next, retained AT-SPI removal, changed-file refusal, native history activation and saved pause, clean multi-window Quit")
    finally:
        if process.poll() is None:process.terminate();process.wait(timeout=5)
        log.close()
