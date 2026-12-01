#!/usr/bin/python3
"""Exercise the normal GTK/CLI Video entry on a private D-Bus and X11 session."""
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

with tempfile.TemporaryDirectory(prefix="jwm-video-gtk-") as temporary:
    root = Path(temporary)
    runtime = root / "runtime"
    runtime.mkdir(mode=0o700)
    environment = {**os.environ, "XDG_STATE_HOME": str(root / "state"),
        "XDG_CONFIG_HOME": str(root / "config"),"XDG_DATA_HOME":str(root/"data"), "XDG_CACHE_HOME": str(root / "cache"),
        "XDG_RUNTIME_DIR": str(runtime), "GIO_USE_VFS": "local", "GTK_USE_PORTAL": "0",
        "GTK_A11Y": "atspi", "NO_AT_BRIDGE": "0", "GDK_BACKEND": "x11"}
    for name in ("PULSE_SERVER", "PIPEWIRE_REMOTE", "WAYLAND_DISPLAY", "WAYLAND_SOCKET"):
        environment.pop(name, None)
    video = root / "fixture.mp4"
    subprocess.run(["ffmpeg","-v","error","-y","-f","lavfi","-i",
        "testsrc=size=160x90:rate=15","-t","10","-c:v","libx264","-pix_fmt","yuv420p",str(video)],check=True)
    log = (root / "video.log").open("w+")
    process = subprocess.Popen([str(args.binary),"--",str(video)],env=environment,stdout=log,stderr=log)
    bus = Gio.bus_get_sync(Gio.BusType.SESSION,None)
    destination = "org.mpris.MediaPlayer2.jwm_video"
    path = "/org/mpris/MediaPlayer2"
    interface = "org.mpris.MediaPlayer2.Player"
    signals = []
    subscription = bus.signal_subscribe(None,None,None,path,None,Gio.DBusSignalFlags.NONE,
        lambda _bus,_sender,_path,_interface,name,values,_data: signals.append((name,values.unpack())),None)
    def call(iface,method,parameters=None):
        return bus.call_sync(destination,path,iface,method,parameters,None,Gio.DBusCallFlags.NONE,3000,None)
    def value(name):
        return call("org.freedesktop.DBus.Properties","Get",GLib.Variant("(ss)",(interface,name))).get_child_value(0).get_variant()
    def wait(predicate):
        deadline = time.monotonic()+12
        while time.monotonic()<deadline:
            assert process.poll() is None,"Video exited before completion"
            context = GLib.MainContext.default()
            for _ in range(100):
                if not context.pending(): break
                context.iteration(False)
            try:
                result = predicate()
                if result: return result
            except GLib.Error:
                pass
            time.sleep(.05)
        log.flush();log.seek(0)
        raise AssertionError("Expected Video state was not observed\n"+log.read())
    def nodes():
        pending=[pyatspi.Registry.getDesktop(0)]
        found=[]
        while pending and len(found)<1000:
            node=pending.pop();found.append(node)
            try: pending.extend(node[index] for index in range(min(node.childCount,100)))
            except Exception: pass
        return [node for node in found if node.get_process_id()==process.pid]
    def screenshot_dialog():
        result=subprocess.run(["xdotool","search","--onlyvisible","--name","Save video screenshot"],capture_output=True,text=True)
        return result.stdout.splitlines()[0] if result.returncode==0 and result.stdout.strip() else None
    def button(name):
        return next((node for node in nodes() if node.name==name and node.getRoleName()=="push button"),None)
    try:
        wait(lambda: value("PlaybackStatus").unpack()=="Playing")
        wait(lambda: value("Position").unpack()>150_000)
        metadata=value("Metadata")
        track=metadata.lookup_value("mpris:trackid",None)
        assert track.get_type_string()=="o"
        assert metadata.lookup_value("xesam:url",None).unpack()==video.as_uri()
        assert metadata.lookup_value("mpris:length",None).unpack()>=9_000_000
        pause=wait(lambda: button("Pause"));assert pause.queryAction().doAction(0)
        wait(lambda: value("PlaybackStatus").unpack()=="Paused")
        call(interface,"SetPosition",GLib.Variant("(ox)",(track.unpack(),2_000_000)))
        wait(lambda: 1_900_000<=value("Position").unpack()<=2_200_000)
        wait(lambda: any(name=="Seeked" and 1_900_000<=values[0]<=2_200_000 for name,values in signals))
        call(interface,"SetPosition",GLib.Variant("(ox)",("/org/jwm/Video/stale",7_000_000)))
        assert 1_900_000<=value("Position").unpack()<=2_200_000
        call("org.freedesktop.DBus.Properties","Set",GLib.Variant("(ssv)",(interface,"Volume",GLib.Variant("d",.35))))
        assert abs(value("Volume").unpack()-.35)<.001
        call(interface,"PlayPause");wait(lambda:value("PlaybackStatus").unpack()=="Playing")
        call(interface,"Pause");wait(lambda:value("PlaybackStatus").unpack()=="Paused")
        assert wait(lambda:button("Next frame")).queryAction().doAction(0)
        wait(lambda:2_030_000<=value("Position").unpack()<=2_150_000 and value("PlaybackStatus").unpack()=="Paused")
        assert wait(lambda:button("Save screenshot…")).queryAction().doAction(0)
        dialog=wait(screenshot_dialog)
        subprocess.run(["xdotool","windowfocus","--sync",dialog,"key","Escape"],check=True)
        wait(lambda:screenshot_dialog() is None)
        assert not list(root.glob("*.png")),"native Save As cancel must not create a screenshot"
        assert wait(lambda:button("Save screenshot…")).queryAction().doAction(0)
        screenshot_path=root/"native-frame.png"
        dialog=wait(screenshot_dialog)
        subprocess.run(["xdotool","windowfocus","--sync",dialog,"key","ctrl+l","type","--clearmodifiers",str(screenshot_path.with_suffix(""))],check=True)
        subprocess.run(["xdotool","key","Return"],check=True)
        time.sleep(.2)
        if screenshot_dialog() is not None:
            subprocess.run(["xdotool","key","alt+s"],check=True)
        wait(lambda:screenshot_path.exists() and any(node.name=="Screenshot saved" for node in nodes()))
        import gi
        gi.require_version("GdkPixbuf","2.0")
        from gi.repository import GdkPixbuf
        image=GdkPixbuf.Pixbuf.new_from_file(str(screenshot_path))
        assert (image.get_width(),image.get_height())==(160,90)
        speed=wait(lambda:next((node for node in nodes() if node.getRoleName()=="spin button"),None))
        speed.queryValue().currentValue=3.
        wait(lambda:abs(value("Rate").unpack()-3.)<.001)
        assert value("MinimumRate").unpack()==.25 and value("MaximumRate").unpack()==4.
        call("org.freedesktop.DBus.Properties","Set",GLib.Variant("(ssv)",(interface,"Rate",GLib.Variant("d",2.))))
        wait(lambda:value("Rate").unpack()==2.)
        for rate in (float("nan"),5.):
            try:
                call("org.freedesktop.DBus.Properties","Set",GLib.Variant("(ssv)",(interface,"Rate",GLib.Variant("d",rate))))
                raise AssertionError("unsupported Rate must be rejected")
            except GLib.Error:pass
        assert value("Rate").unpack()==2.
        call(interface,"SetPosition",GLib.Variant("(ox)",(track.unpack(),2_000_000)))
        wait(lambda:1_950_000<=value("Position").unpack()<=2_050_000)
        assert wait(lambda:button("Set A")).queryAction().doAction(0)
        wait(lambda:any("A 2.000 s" in node.name for node in nodes()))
        call(interface,"SetPosition",GLib.Variant("(ox)",(track.unpack(),4_000_000)))
        wait(lambda:3_950_000<=value("Position").unpack()<=4_050_000)
        assert wait(lambda:button("Set B")).queryAction().doAction(0)
        wait(lambda:any("B 4.000 s" in node.name for node in nodes()))
        call(interface,"Play")
        wraps=0;previous=2_000_000;deadline=time.monotonic()+5
        while wraps<2 and time.monotonic()<deadline:
            position=value("Position").unpack()
            if previous-position>1_000_000:wraps+=1
            previous=position;time.sleep(.05)
        assert wraps>=2,"native A–B controls must repeat actual playback"
        call(interface,"Pause");wait(lambda:value("PlaybackStatus").unpack()=="Paused")
        assert wait(lambda:button("Clear A–B")).queryAction().doAction(0)
        wait(lambda:any(node.name=="A — · B —" for node in nodes()))
        call("org.freedesktop.DBus.Properties","Set",GLib.Variant("(ssv)",(interface,"Rate",GLib.Variant("d",1.5))))
        call(interface,"SetPosition",GLib.Variant("(ox)",(track.unpack(),2_000_000)))
        wait(lambda:1_950_000<=value("Position").unpack()<=2_050_000)
        info=wait(lambda:button("Playback information"));assert info.queryAction().doAction(0)
        wait(lambda:any("Negotiated video output" in node.name and "video/x-raw" in node.name for node in nodes()))
        call("org.mpris.MediaPlayer2","Raise")
        # Quit follows the actual GTK close path, which must durably checkpoint.
        call("org.mpris.MediaPlayer2","Quit")
        exited=process.wait(timeout=5)
        log.flush();log.seek(0)
        assert exited==0,f"Video exit {exited}\n"+log.read()
        import sqlite3
        with sqlite3.connect(root/"state/jwm-video/resume.sqlite3") as saved:
            position,paused,rate=saved.execute("SELECT p.position,p.paused,coalesce(r.speed,1) FROM playback p LEFT JOIN playback_rates r ON r.path=p.path AND r.updated=p.updated").fetchone()
            assert paused==1 and 1.9<=position<=2.4 and rate==1.5,(position,paused,rate)
        process=subprocess.Popen([str(args.binary)],env=environment,stdout=log,stderr=log)
        resume=wait(lambda:button("Resume last video"));assert resume.queryAction().doAction(0)
        wait(lambda:value("PlaybackStatus").unpack()=="Paused")
        wait(lambda:1_900_000<=value("Position").unpack()<=2_400_000)
        assert value("Rate").unpack()==1.5,"normal GUI restart must restore saved speed"
        restored=value("Metadata").lookup_value("mpris:trackid",None).unpack()
        assert restored!=track.unpack(),"new process owns a new track identity"
        call(interface,"Stop");wait(lambda:value("PlaybackStatus").unpack()=="Stopped")
        call(interface,"Play");wait(lambda:value("PlaybackStatus").unpack()=="Playing")
        assert value("Position").unpack()<1_000_000
        explicit=root/"explicit.mp4";explicit.write_bytes(video.read_bytes())
        subprocess.run([str(args.binary),"--",str(explicit)],env=environment,check=True,timeout=8,stdout=log,stderr=log)
        wait(lambda:value("Metadata").lookup_value("xesam:url",None).unpack()==explicit.as_uri())
        assert value("Metadata").lookup_value("mpris:trackid",None).unpack()!=restored
        broken=root/"broken.mp4";broken.write_bytes(b"invalid video file")
        subprocess.run([str(args.binary),"--",str(broken)],env=environment,check=True,timeout=8,stdout=log,stderr=log)
        wait(lambda:value("Metadata").lookup_value("xesam:url",None).unpack()==broken.as_uri() and value("PlaybackStatus").unpack()=="Stopped")
        call("org.mpris.MediaPlayer2","Quit")
        exited=process.wait(timeout=5)
        log.flush();log.seek(0)
        assert exited==0,f"Video exit {exited}\n"+log.read()
        assert all("Position" not in values[1] for name,values in signals if name=="PropertiesChanged")
        print("PASS Video GTK/CLI, native frame step/Save As/cancel, speed and A/B/Clear, MPRIS rate/bounds/controls, saved speed resume, identity/seek/volume/errors")
    finally:
        bus.signal_unsubscribe(subscription)
        if process.poll() is None: process.terminate();process.wait(timeout=5)
        log.close()
