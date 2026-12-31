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
    def read_positions():
        direct=value("Position").unpack()
        properties=call("org.freedesktop.DBus.Properties","GetAll",GLib.Variant("(s)",(interface,)))
        return direct,properties.unpack()[0]["Position"]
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
    def timeline():
        return next((node.queryValue() for node in nodes()
                     if node.name=="Playback position" and node.getRoleName()=="slider"
                     and node.queryValue().maximumValue>=9),None)
    def windows():
        result=subprocess.run(["xdotool","search","--onlyvisible","--all","--pid",str(process.pid),
            "--name","^JWM Video$"],capture_output=True,text=True,check=True)
        return set(result.stdout.splitlines())
    def focus(window):
        subprocess.run(["xdotool","windowfocus","--sync",window],timeout=4,check=True)
    def current_track():
        return value("Metadata").lookup_value("mpris:trackid",None).unpack()
    def stable_identity(expected_track, path):
        # Read the real D-Bus property repeatedly while this window owns
        # the service. Source identity is stable, not the clock position.
        for _ in range(8):
            metadata=value("Metadata")
            track=metadata.lookup_value("mpris:trackid",None)
            assert track.get_type_string()=="o" and track.unpack()==expected_track
            assert metadata.lookup_value("xesam:url",None).unpack()==path.as_uri()
            assert metadata.lookup_value("xesam:title",None).unpack()==path.name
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
        stable_identity(track.unpack(),video)
        slider=wait(timeline)
        # The system may send a burst before even the first flush has
        # finished. Each relative jump must continue the previous one.
        call(interface,"SetPosition",GLib.Variant("(ox)",(track.unpack(),3_000_000)))
        for offset in (1_000_000, 1_000_000, -1_000_000, 2_000_000):
            call(interface,"Seek",GLib.Variant("(x)",(offset,)))
        wait(lambda: 5.9 <= slider.currentValue <= 6.1
             and 5_900_000 <= value("Position").unpack() <= 6_100_000)
        assert value("PlaybackStatus").unpack()=="Paused" and current_track()==track.unpack()
        print("PASS Video paused absolute and consecutive relative seeks reach the same slider and clock position")
        # A stale system request cannot cancel a valid drag. A successful
        # one must supersede even the last still-throttled slider change.
        slider.currentValue=3.
        slider.currentValue=7.
        call(interface,"SetPosition",GLib.Variant("(ox)",("/org/jwm/Video/stale",1_000_000)))
        wait(lambda:6.9<=slider.currentValue<=7.2 and 6_900_000<=value("Position").unpack()<=7_200_000)
        slider.currentValue=3.
        slider.currentValue=8.
        call(interface,"SetPosition",GLib.Variant("(ox)",(track.unpack(),2_000_000)))
        wait(lambda: 1_900_000<=value("Position").unpack()<=2_200_000)
        wait(lambda:1.9<=slider.currentValue<=2.2 and 1_900_000<=value("Position").unpack()<=2_200_000)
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
        speed=wait(lambda:next((node for node in nodes() if node.getRoleName()=="spin button"
            and node.queryValue().minimumValue==.25 and node.queryValue().maximumValue==4.
            and node.getState().contains(pyatspi.STATE_SENSITIVE)),None))
        main,=windows()
        focus(main)
        subprocess.run(["xdotool","key","--clearmodifiers","alt+s"],check=True,timeout=4)
        wait(lambda:speed.getState().contains(pyatspi.STATE_FOCUSED))
        subprocess.run(["xdotool","key","--clearmodifiers","ctrl+a","2"],check=True,timeout=4)
        # Hold the uncommitted text across several transport refreshes.
        time.sleep(.25)
        assert speed.queryValue().currentValue==value("Rate").unpack()==1.
        subprocess.run(["xdotool","key","Return"],check=True,timeout=4)
        wait(lambda:speed.queryValue().currentValue==value("Rate").unpack()==2.)
        assert current_track()==track.unpack() and value("PlaybackStatus").unpack()=="Paused"
        print("PASS focused speed entry preserves keyboard input until Return")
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
        # During the flush a live read can still see the previous paused
        # frame. Neither Get nor GetAll may briefly report a rewind to zero.
        for observed in read_positions():
            assert min(abs(observed-p) for p in (2_000_000,4_000_000))<=50_000,observed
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
        stable_identity(restored,video)
        call(interface,"Stop");wait(lambda:value("PlaybackStatus").unpack()=="Stopped")
        assert read_positions()==(0,0)
        for second_command in ("Pause", "PlayPause"):
            # Keep the restored rate. Its preroll must honor the latest command.
            call(interface, "Play")
            call(interface, second_command)
            wait(lambda:value("PlaybackStatus").unpack()=="Paused")
            held=value("Position").unpack()
            time.sleep(.18)
            assert value("PlaybackStatus").unpack()=="Paused", second_command
            assert abs(value("Position").unpack()-held)<50_000
            assert current_track()==restored
            call(interface,"Stop");wait(lambda:value("PlaybackStatus").unpack()=="Stopped")
            assert read_positions()==(0,0)
        call(interface,"Play");wait(lambda:value("PlaybackStatus").unpack()=="Playing")
        assert value("Position").unpack()<1_000_000
        call(interface,"Pause");wait(lambda:value("PlaybackStatus").unpack()=="Paused")
        first_slider=wait(timeline)
        first_window,=windows()
        explicit=root/"explicit.mp4";explicit.write_bytes(video.read_bytes())
        subprocess.run([str(args.binary),"--",str(explicit)],env=environment,check=True,timeout=8,stdout=log,stderr=log)
        wait(lambda:value("Metadata").lookup_value("xesam:url",None).unpack()==explicit.as_uri())
        assert value("Metadata").lookup_value("mpris:trackid",None).unpack()!=restored
        wait(lambda:value("PlaybackStatus").unpack()=="Playing")
        second_window,=windows()-{first_window}
        second_track=current_track()
        call(interface,"Pause");wait(lambda:value("PlaybackStatus").unpack()=="Paused")
        stable_identity(second_track,explicit)
        start=len(signals)
        call(interface,"SetPosition",GLib.Variant("(ox)",(second_track,4_000_000)))
        wait(lambda:abs(value("Position").unpack()-4_000_000)<150_000
             and any(n=="Seeked" and abs(v[0]-4_000_000)<150_000 for n,v in signals[start:]))
        # Seek the other window to the very same timestamp. It must move,
        # but it cannot announce a seek for the still-active second player.
        start=len(signals)
        assert first_slider.currentValue<2.
        first_slider.currentValue=4.
        wait(lambda:abs(first_slider.currentValue-4.)<.15)
        time.sleep(.16)
        wait(lambda:current_track()==second_track and abs(value("Position").unpack()-4_000_000)<150_000)
        assert not any(n=="Seeked" for n,_ in signals[start:]),signals[start:]
        focus(first_window)
        wait(lambda:current_track()==restored and abs(value("Position").unpack()-4_000_000)<150_000)
        stable_identity(restored,video)
        start=len(signals)
        call(interface,"SetPosition",GLib.Variant("(ox)",(restored,0)))
        wait(lambda:read_positions()==(0,0) and first_slider.currentValue==0
             and any(n=="Seeked" and v[0]==0 for n,v in signals[start:]))
        call(interface,"SetPosition",GLib.Variant("(ox)",(restored,1_500_000)))
        wait(lambda:abs(value("Position").unpack()-1_500_000)<150_000)
        focus(second_window)
        wait(lambda:current_track()==second_track and abs(value("Position").unpack()-4_000_000)<150_000)
        assert [v[0] for n,v in signals[start:] if n=="Seeked" and v[0]==0]==[0]
        print("PASS latest system seek and per-window slider/Seeked ownership across focus changes")
        # Return during a flush. Each property query can observe either
        # confirmed time of the first player, never zero or the other player.
        focus(first_window)
        wait(lambda:current_track()==restored and abs(value("Position").unpack()-1_500_000)<150_000)
        call(interface,"SetPosition",GLib.Variant("(ox)",(restored,7_000_000)))
        focus(second_window)
        wait(lambda:current_track()==second_track and abs(value("Position").unpack()-4_000_000)<150_000)
        focus(first_window)
        wait(lambda:current_track()==restored)
        positions=read_positions()
        assert all(min(abs(p-1_500_000),abs(p-7_000_000))<150_000 for p in positions),positions
        wait(lambda:abs(value("Position").unpack()-7_000_000)<150_000)
        call(interface,"SetPosition",GLib.Variant("(ox)",(restored,1_500_000)))
        wait(lambda:abs(value("Position").unpack()-1_500_000)<150_000)
        focus(second_window)
        wait(lambda:current_track()==second_track and abs(value("Position").unpack()-4_000_000)<150_000)
        stable_identity(second_track,explicit)
        print("PASS the selected player's last confirmed time survives a focus round trip")
        print("PASS repeated MPRIS metadata preserves exact per-source URI, title and generation across reopen and focus")
        # Exercise the GTK EOS handler, which pauses before a later Play.
        call(interface,"SetPosition",GLib.Variant("(ox)",(second_track,9_500_000)))
        wait(lambda:abs(value("Position").unpack()-9_500_000)<100_000)
        call(interface,"Play")
        wait(lambda:value("PlaybackStatus").unpack()=="Paused"
             and any(node.name=="Playback finished" for node in nodes()))
        call(interface,"Play")
        wait(lambda:value("PlaybackStatus").unpack()=="Playing"
             and 200_000<value("Position").unpack()<1_500_000)
        assert current_track()==second_track
        call(interface,"Pause")
        wait(lambda:value("PlaybackStatus").unpack()=="Paused")
        print("PASS same-track playback advances after reaching EOS")
        broken=root/"broken.mp4";broken.write_bytes(b"invalid video file")
        subprocess.run([str(args.binary),"--",str(broken)],env=environment,check=True,timeout=8,stdout=log,stderr=log)
        wait(lambda:value("Metadata").lookup_value("xesam:url",None).unpack()==broken.as_uri() and value("PlaybackStatus").unpack()=="Stopped")
        assert read_positions()==(0,0)
        # Quit must preserve the last focused video even when an older
        # paused window and an unplayable window are still open.
        focus(first_window)
        wait(lambda:current_track()==restored and abs(value("Position").unpack()-1_500_000)<150_000)
        focus(second_window)
        wait(lambda:current_track()==second_track and value("PlaybackStatus").unpack()=="Paused")
        call(interface,"SetPosition",GLib.Variant("(ox)",(second_track,4_200_000)))
        wait(lambda:abs(value("Position").unpack()-4_200_000)<100_000)
        call("org.mpris.MediaPlayer2","Quit")
        exited=process.wait(timeout=5)
        log.flush();log.seek(0)
        assert exited==0,f"Video exit {exited}\n"+log.read()
        with sqlite3.connect(root/"state/jwm-video/resume.sqlite3") as saved:
            history=saved.execute("SELECT path,position,paused FROM playback ORDER BY updated DESC,path").fetchall()
            assert [path for path,_,_ in history]==[os.fsencode(explicit),os.fsencode(video)],history
            assert all(paused and abs(position-target)<.15
                       for (_,position,paused),target in zip(history,(4.2,1.5))),history
        print("PASS Quit saves the focused video last and preserves both paused positions")
        assert all("Position" not in values[1] for name,values in signals if name=="PropertiesChanged")
        print("PASS Video GTK/CLI, native frame step/Save As/cancel, speed and A/B/Clear, MPRIS rate/bounds/controls, saved speed resume, identity/seek/volume/errors")
    finally:
        bus.signal_unsubscribe(subscription)
        if process.poll() is None: process.terminate();process.wait(timeout=5)
        log.close()
