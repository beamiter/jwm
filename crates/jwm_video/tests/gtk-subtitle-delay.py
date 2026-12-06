#!/usr/bin/python3
"""Exercise native Video subtitle timing on a private D-Bus and X11 session."""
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
parser.add_argument("--evidence-dir", type=Path)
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
            command=["xvfb-run", "-a", "dbus-run-session", "--", sys.executable,
                __file__, "--private-bus-child", "--binary", str(args.binary.resolve())]
            if args.evidence_dir is not None:
                command.extend(["--evidence-dir",str(args.evidence_dir.resolve())])
            result=subprocess.call(command,env=environment)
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
from gi.repository import Gio, GLib, GdkPixbuf
with tempfile.TemporaryDirectory(prefix="jwm-video-subtitle-ui-") as temporary:
    root=Path(temporary);runtime=root/"runtime";runtime.mkdir(mode=0o700)
    env={**os.environ,"XDG_RUNTIME_DIR":str(runtime),"XDG_STATE_HOME":str(root/"state"),"XDG_CONFIG_HOME":str(root/"config"),"XDG_DATA_HOME":str(root/"data"),"XDG_CACHE_HOME":str(root/"cache"),"GIO_USE_VFS":"local","GTK_USE_PORTAL":"0","GTK_A11Y":"atspi","NO_AT_BRIDGE":"0","GDK_BACKEND":"x11","GST_PLUGIN_FEATURE_RANK":"nvh264sldec:NONE,nvh264dec:NONE"}
    for name in ("PULSE_SERVER","WAYLAND_DISPLAY","WAYLAND_SOCKET"):env.pop(name,None)
    video=root/"fixture.mp4";cue=root/"cue.srt";cue.write_text("1\n00:00:02,000 --> 00:00:03,000\nTIMING MARKER\n\n")
    subprocess.run(["ffmpeg","-v","error","-y","-f","lavfi","-i","color=c=black:size=320x180:rate=30","-t","8","-c:v","libx264","-preset","ultrafast","-pix_fmt","yuv420p",str(video)],check=True)
    log=(root/"video.log").open("w+");process=subprocess.Popen([str(args.binary),"--",str(video)],env=env,stdout=log,stderr=log)
    bus=Gio.bus_get_sync(Gio.BusType.SESSION,None);destination="org.mpris.MediaPlayer2.jwm_video";path="/org/mpris/MediaPlayer2";interface="org.mpris.MediaPlayer2.Player"
    def call(iface,method,parameters=None):return bus.call_sync(destination,path,iface,method,parameters,None,Gio.DBusCallFlags.NONE,3000,None)
    def value(name):return call("org.freedesktop.DBus.Properties","Get",GLib.Variant("(ss)",(interface,name))).get_child_value(0).get_variant()
    def windows(title):return subprocess.run(["xdotool","search","--onlyvisible","--name",title],capture_output=True,text=True).stdout.split()
    def nodes():
        pending=[pyatspi.Registry.getDesktop(0)];found=[]
        while pending and len(found)<1500:
            node=pending.pop();found.append(node)
            try:pending.extend(node[i] for i in range(min(node.childCount,100)))
            except Exception:pass
        return [node for node in found if node.get_process_id()==process.pid]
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
        log.flush();log.seek(0)
        titles=[subprocess.run(["xdotool","getwindowname",i],capture_output=True,text=True).stdout.strip() for i in windows(".*")]
        raise AssertionError("Subtitle UI timeout "+repr(titles)+"\n"+log.read())
    def click(name):assert wait(lambda:next((n for n in nodes() if n.name==name and n.getRoleName()=="push button"),None)).queryAction().doAction(0)
    def file_dialog(title,file):
        dialog=wait(lambda:windows(title))[0];subprocess.run(["xdotool","windowfocus","--sync",dialog,"key","ctrl+l","type","--clearmodifiers",str(file)],check=True);subprocess.run(["xdotool","key","Return"],check=True);time.sleep(.2)
        if windows(title):subprocess.run(["xdotool","key","alt+l" if title=="^Load subtitles$" else "alt+s"],check=True)
        wait(lambda:not windows(title))
    def seek(seconds):
        track=value("Metadata").lookup_value("mpris:trackid",None).unpack();call(interface,"SetPosition",GLib.Variant("(ox)",(track,int(seconds*1_000_000))))
        wait(lambda:abs(value("Position").unpack()/1e6-seconds)<.06 and value("PlaybackStatus").unpack()=="Paused");time.sleep(.12)
    def image_region():
        # Keep the lookup and extents in the same attempt. GTK may destroy
        # accessibility objects while updating the video widget.
        best=None
        for node in nodes():
            try:
                if node.getRoleName()!="image":continue
                rect=node.queryComponent().getExtents(pyatspi.WINDOW_COORDS)
            except GLib.Error:
                continue
            if rect.width>300 and rect.height>100 and (
                best is None or rect.width*rect.height>best.width*best.height
            ):
                best=rect
        return best
    def capture(name):
        main=wait(lambda:windows("^JWM Video$"))[0]
        region=wait(image_region)
        file=root/(name+".png")
        subprocess.run(["import","-window",main,"-crop",f"{region.width}x{region.height}+{region.x}+{region.y}",str(file)],check=True)
        image=GdkPixbuf.Pixbuf.new_from_file(str(file));pixels=image.get_pixels();count=0
        for y in range(image.get_height()):
            for x in range(image.get_width()):
                i=y*image.get_rowstride()+x*image.get_n_channels();count+=all(v>160 for v in pixels[i:i+3])
        print(f"NATIVE_SUBTITLE_PNG {name} xid={main} crop={region.x},{region.y} "
              f"{image.get_width()}x{image.get_height()} white={count}",flush=True)
        return count
    try:
        wait(lambda:value("PlaybackStatus").unpack()=="Playing");call(interface,"Pause");wait(lambda:value("PlaybackStatus").unpack()=="Paused")
        click("Load subtitles…");file_dialog("^Load subtitles$",cue)
        delay=wait(lambda:next((n for n in nodes() if n.getRoleName()=="spin button" and n.queryValue().minimumValue==-60. and n.getState().contains(pyatspi.STATE_SENSITIVE)),None))
        wait(lambda:value("CanSeek").unpack() and value("PlaybackStatus").unpack()=="Paused")
        time.sleep(.2)
        seek(2.4)
        main=wait(lambda:windows("^JWM Video$"))[0];subprocess.run(["xdotool","windowfocus","--sync",main],check=True)
        bounds=delay.queryComponent().getExtents(pyatspi.WINDOW_COORDS)
        geometry=dict(line.split("=",1) for line in subprocess.check_output(["xdotool","getwindowgeometry","--shell",main],text=True).splitlines())
        subprocess.run(["xdotool","mousemove","--sync",str(int(geometry["X"])+bounds.x+bounds.width//3),str(int(geometry["Y"])+bounds.y+bounds.height//2),"click","1","key","ctrl+a"],check=True)
        subprocess.run(["xdotool","type","--clearmodifiers","--","-"],check=True);time.sleep(.25)
        subprocess.run(["xdotool","key","ctrl+a","ctrl+c"],check=True)
        pending_text=subprocess.check_output(["xclip","-selection","clipboard","-o"],timeout=3).decode()
        assert pending_text=="-",f"status refresh overwrote an uncommitted signed edit: {pending_text!r}"
        subprocess.run(["xdotool","key","ctrl+a"],check=True);subprocess.run(["xdotool","type","--clearmodifiers","0"],check=True);subprocess.run(["xdotool","key","Return"],check=True)
        baseline=capture("base")
        delay.queryValue().currentValue=.8;wait(lambda:abs(delay.queryValue().currentValue-.8)<.001);time.sleep(.15)
        later=capture("later");assert baseline-later>=20,(baseline,later)
        main=wait(lambda:windows("^JWM Video$"))[0];subprocess.run(["xdotool","windowfocus","--sync",main,"key","ctrl+k"],check=True);dialog=wait(lambda:windows("^Command palette$"))[0]
        subprocess.run(["xdotool","windowfocus","--sync",dialog],check=True)
        subprocess.run(["xdotool","type","--clearmodifiers","Reset subtitle delay"],check=True)
        def reset_result():
            for node in nodes():
                if node.name!="Reset subtitle delay":continue
                parent=node.parent
                for _ in range(12):
                    if parent is None:break
                    if parent.name=="Command palette":return True
                    parent=parent.parent
            return False
        wait(reset_result);subprocess.run(["xdotool","key","Return"],check=True)
        wait(lambda:delay.queryValue().currentValue==0);reset=capture("reset");assert abs(reset-baseline)<=10,(reset,baseline)
        seek(1.4);before_earlier=capture("before-earlier")
        delay.queryValue().currentValue=-.8;time.sleep(.15);earlier=capture("earlier");assert earlier-before_earlier>=20,(earlier,before_earlier)
        call("org.freedesktop.DBus.Properties","Set",GLib.Variant("(ssv)",(interface,"Rate",GLib.Variant("d",2.))))
        wait(lambda:value("Rate").unpack()==2. and value("PlaybackStatus").unpack()=="Paused");assert abs(delay.queryValue().currentValue+.8)<.001
        call("org.mpris.MediaPlayer2","Quit");code=process.wait(timeout=5);log.flush();log.seek(0);assert code==0,f"Video exit {code}\n"+log.read()
        assert cue.read_text()=="1\n00:00:02,000 --> 00:00:03,000\nTIMING MARKER\n\n"
        print("PASS native subtitle chooser, signed edit survives refresh, zero/later/earlier PNG cue pixels, palette reset, paused2x state, untouched original and Quit")
    finally:
        if args.evidence_dir is not None:
            args.evidence_dir.mkdir(parents=True,exist_ok=True)
            for stage in ("base","later","reset","before-earlier","earlier"):
                image=root/(stage+".png")
                if image.is_file():
                    shutil.copyfile(image,args.evidence_dir/image.name)
        if process.poll() is None:process.terminate();process.wait(timeout=5)
        log.close()
