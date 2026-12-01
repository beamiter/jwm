#!/usr/bin/python3
"""Exercise Video command palette through the normal GTK/CLI entry on a private D-Bus and X11 session."""
import argparse
import os
from pathlib import Path
import subprocess
import sys
import shutil
import tempfile
import time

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
from gi.repository import Gio, GLib
with tempfile.TemporaryDirectory(prefix="jwm-video-palette-") as temporary:
    root=Path(temporary);runtime=root/"runtime";runtime.mkdir(mode=0o700)
    env={**os.environ,"XDG_RUNTIME_DIR":str(runtime),"XDG_STATE_HOME":str(root/"state"),"XDG_CONFIG_HOME":str(root/"config"),"XDG_DATA_HOME":str(root/"data"),"XDG_CACHE_HOME":str(root/"cache"),"GIO_USE_VFS":"local","GTK_USE_PORTAL":"0","GTK_A11Y":"atspi","NO_AT_BRIDGE":"0","GDK_BACKEND":"x11","GST_PLUGIN_FEATURE_RANK":"nvh264sldec:NONE,nvh264dec:NONE"}
    for name in ("PULSE_SERVER","WAYLAND_DISPLAY","WAYLAND_SOCKET"):env.pop(name,None)
    video=root/"fixture.mp4"
    subprocess.run(["ffmpeg","-v","error","-y","-f","lavfi","-i","testsrc=size=160x90:rate=30","-t","15","-c:v","libx264","-preset","ultrafast","-pix_fmt","yuv420p",str(video)],check=True)
    log=(root/"video.log").open("w+");process=subprocess.Popen([str(args.binary),"--",str(video)],env=env,stdout=log,stderr=log)
    bus=Gio.bus_get_sync(Gio.BusType.SESSION,None);destination="org.mpris.MediaPlayer2.jwm_video";path="/org/mpris/MediaPlayer2";interface="org.mpris.MediaPlayer2.Player"
    def call(iface,method,parameters=None):return bus.call_sync(destination,path,iface,method,parameters,None,Gio.DBusCallFlags.NONE,3000,None)
    def value(name):return call("org.freedesktop.DBus.Properties","Get",GLib.Variant("(ss)",(interface,name))).get_child_value(0).get_variant().unpack()
    def windows(title):return subprocess.run(["xdotool","search","--onlyvisible","--name",title],capture_output=True,text=True).stdout.split()
    def wait(predicate):
        until=time.monotonic()+12
        while time.monotonic()<until:
            assert process.poll() is None,"Video exited early"
            for _ in range(100):
                if not GLib.MainContext.default().pending():break
                GLib.MainContext.default().iteration(False)
            try:
                result=predicate()
                if result:return result
            except GLib.Error:pass
            time.sleep(.02)
        log.flush();log.seek(0);raise AssertionError("Palette state timeout\n"+log.read())
    def nodes():
        pending=[pyatspi.Registry.getDesktop(0)];found=[]
        while pending and len(found)<1500:
            node=pending.pop();found.append(node)
            try:pending.extend(node[i] for i in range(min(node.childCount,100)))
            except Exception:pass
        return [node for node in found if node.get_process_id()==process.pid]
    def key(*keys):subprocess.run(["xdotool","key","--clearmodifiers",*keys],check=True)
    def palette():
        main=wait(lambda:windows("^JWM Video$"))[0]
        subprocess.run(["xdotool","windowfocus","--sync",main],check=True);key("ctrl+k")
        dialog=wait(lambda:windows("Command palette|Commands|命令"))[0]
        subprocess.run(["xdotool","windowfocus","--sync",dialog],check=True)
        return dialog
    def choose(query):
        palette();subprocess.run(["xdotool","type","--clearmodifiers",query],check=True);key("Return")
    try:
        wait(lambda:value("PlaybackStatus")=="Playing")
        palette();subprocess.run(["xdotool","type","--clearmodifiers","next frame"],check=True)
        wait(lambda:any(node.name=="No matching commands" for node in nodes()));key("Escape");wait(lambda:not windows("Command palette|Commands|命令"))
        choose("play / pause video");wait(lambda:value("PlaybackStatus")=="Paused")
        wait(lambda:any(node.name=="Next frame" and node.getRoleName()=="push button" and node.getState().contains(pyatspi.STATE_SENSITIVE) for node in nodes()))
        before=value("Position");choose("next frame");wait(lambda:value("Position")>before+15_000);assert value("PlaybackStatus")=="Paused"
        held=value("Position");palette();subprocess.run(["xdotool","type","--clearmodifiers","playback history"],check=True);key("Escape")
        wait(lambda:not windows("Command palette|Commands|命令"));assert not windows("^Playback history$") and value("Position")==held
        choose("open video");dialog=wait(lambda:windows("^Open video$"))[0];subprocess.run(["xdotool","windowfocus","--sync",dialog],check=True);key("ctrl+k");time.sleep(.15)
        assert not windows("Command palette|Commands|命令"),"palette must not steal a native modal context"
        key("Escape");wait(lambda:not windows("^Open video$"))
        palette();subprocess.run(["xdotool","type","--clearmodifiers","playback"],check=True);key("Down","Return")
        wait(lambda:windows("^Playback information$"))
        palette();subprocess.run(["xdotool","type","--clearmodifiers","playback"],check=True);key("Down","Up","Return")
        wait(lambda:windows("^Playback history$"))
        call("org.mpris.MediaPlayer2","Quit");code=process.wait(timeout=5);log.flush();log.seek(0);assert code==0,f"Video exit {code}\n"+log.read()
        print("PASS Video Ctrl+K/type/Return pauses and steps real playback; Escape cancels; Open routes native chooser; modal Ctrl+K stays native; shared-query Down/Up selects information/history; clean Quit")
    finally:
        if process.poll() is None:process.terminate();process.wait(timeout=5)
        log.close()
