#!/usr/bin/python3
"""Exercise native Video subtitle timing on a private D-Bus and X11 session."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import shutil
import tempfile
import time

from chooser_entry import (focused_location, paste_exact_fixture,
                           submission_witness, submit_exact_fixture)
from subtitle_pixel_region import fixture_filter, screenshot_clock, subtitle_pixels
from subtitle_frame_evidence import observe_late_frames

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
            command=["xvfb-run", "-a", "-s", "-screen 0 1600x1100x24 -nolisten tcp",
                "dbus-run-session", "--", sys.executable,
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

import gi
import pyatspi
gi.require_version("GdkPixbuf", "2.0")
from gi.repository import Gio, GLib, GdkPixbuf
with tempfile.TemporaryDirectory(prefix="jwm-video-subtitle-ui-") as temporary:
    root=Path(temporary);runtime=root/"runtime";runtime.mkdir(mode=0o700)
    env={**os.environ,"XDG_RUNTIME_DIR":str(runtime),"XDG_STATE_HOME":str(root/"state"),"XDG_CONFIG_HOME":str(root/"config"),"XDG_DATA_HOME":str(root/"data"),"XDG_CACHE_HOME":str(root/"cache"),"GIO_USE_VFS":"local","GTK_USE_PORTAL":"0","GTK_A11Y":"atspi","NO_AT_BRIDGE":"0","GDK_BACKEND":"x11","GST_PLUGIN_FEATURE_RANK":"nvh264sldec:NONE,nvh264dec:NONE"}
    for name in ("PULSE_SERVER","WAYLAND_DISPLAY","WAYLAND_SOCKET"):env.pop(name,None)
    # This owned fixture runs a debug build; opt in to bounded numeric
    # sink/after-paint evidence without enabling a release trace.
    env["JWM_VIDEO_FRAME_TRACE"]="1"
    video=root/"fixture.mp4";cue=root/"cue.srt";cue.write_text("1\n00:00:02,000 --> 00:00:03,000\nTIMING MARKER\n\n")
    subprocess.run(["ffmpeg","-v","error","-y","-f","lavfi","-i",fixture_filter(),"-t","8","-c:v","libx264","-preset","ultrafast","-pix_fmt","yuv420p",str(video)],check=True)
    # Queue the same path twice so a pathname lookup cannot pass the
    # stale-chooser check on its own.
    log=(root/"video.log").open("w+");process=subprocess.Popen([str(args.binary),"--",str(video),str(video)],env=env,stdout=log,stderr=log)
    bus=Gio.bus_get_sync(Gio.BusType.SESSION,None);destination="org.mpris.MediaPlayer2.jwm_video";path="/org/mpris/MediaPlayer2";interface="org.mpris.MediaPlayer2.Player"
    def call(iface,method,parameters=None):return bus.call_sync(destination,path,iface,method,parameters,None,Gio.DBusCallFlags.NONE,3000,None)
    def value(name):return call("org.freedesktop.DBus.Properties","Get",GLib.Variant("(ss)",(interface,name))).get_child_value(0).get_variant()
    def windows(title):return subprocess.run(["xdotool","search","--onlyvisible","--name",title],capture_output=True,text=True).stdout.split()
    def nodes():
        pending=[pyatspi.Registry.getDesktop(0)];found=[]
        while pending and len(found)<1500:
            node=pending.pop()
            if node is None:continue
            found.append(node)
            try:pending.extend(node[i] for i in range(min(node.childCount,100)))
            except Exception:pass
        return [node for node in found if node.get_process_id()==process.pid]
    def wait(predicate, timeout=12):
        until=time.monotonic()+timeout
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
    def shows_under(node, title):
        parent=node.parent
        for _ in range(16):
            if parent is None:return False
            if parent.name==title:return True
            parent=parent.parent
        return False
    def file_dialog(title,file,stage):
        dialogs=wait(lambda:windows(title))
        assert len(dialogs)==1, ("ambiguous subtitle chooser",dialogs)
        dialog=dialogs[0]
        assert int(subprocess.check_output(["xdotool","getwindowpid",dialog],timeout=3))==process.pid
        subprocess.run(["xdotool","windowfocus","--sync",dialog,"key","ctrl+l"],check=True,timeout=5)
        def location():
            for node in nodes():
                try:
                    if (focused_location(node, pyatspi, dialog)
                        and shows_under(node,"Load subtitles")):
                        return node
                except (GLib.Error,NotImplementedError):
                    continue
            return None
        target=str(file.resolve(strict=True))
        original=None
        before=None
        try:
            original=paste_exact_fixture(wait,location,target,dialog,pyatspi.WINDOW_COORDS)
            print("NATIVE_SUBTITLE_CHOOSER exact_fixture_path=True",flush=True)
            # The clipboard owner's teardown or asynchronous chooser completion
            # must not redirect Return. Never refocus/retry or send a second key.
            before=submit_exact_fixture(location,original,target,dialog)
            print("NATIVE_SUBTITLE_SUBMIT "+json.dumps({"stage":stage,**before}),flush=True)
            wait(lambda:not windows(title))
        except Exception:
            # No input, window activation or retry after a failed submit.
            # Retain only bounded fixture state and a screenshot of our own
            # dialog, before the separate playback-information diagnostic.
            try:
                mapped=dialog in windows(title)
                owner=mapped and int(subprocess.check_output(
                    ["xdotool","getwindowpid",dialog],timeout=3))==process.pid
                print("NATIVE_SUBTITLE_SUBMIT_FAILURE "+json.dumps({
                    "stage":stage,"before":before,
                    "original_dialog_mapped":mapped,"owner_matches":owner,
                }),flush=True)
                if owner and args.evidence_dir is not None:
                    subprocess.run(["import","-window",dialog,
                        str(root/("chooser-"+stage+"-failure.png"))],
                        check=True,timeout=5)
            except Exception as error:
                print(f"NATIVE_SUBTITLE_SUBMIT_FAILURE window witness unavailable: {type(error).__name__}",flush=True)
            try:
                after=submission_witness(location,original,target,dialog)
                print("NATIVE_SUBTITLE_SUBMIT_FAILURE_ENTRY "+json.dumps({
                    "stage":stage,"after":after,
                }),flush=True)
            except Exception as error:
                print(f"NATIVE_SUBTITLE_SUBMIT_FAILURE entry witness unavailable: {type(error).__name__}",flush=True)
            raise
    def playback_failure_witness():
        # Collect only after failure so this window cannot alter cue timing.
        button=next((n for n in nodes() if n.name=="Playback information"
                     and n.getRoleName()=="push button"),None)
        if button is None or not button.queryAction().doAction(0):return
        def details():
            selected, output=None,None
            for node in nodes():
                try:
                    if node.getRoleName()!="label" or not shows_under(node,"Playback information"):
                        continue
                    label=node.name
                    if label.startswith("Subtitle track:"):
                        selected=label[:200]
                    elif label.startswith("Active video decoder") and "Negotiated video output\n" in label:
                        output=label.split("Negotiated video output\n",1)[1].split("\n\n",1)[0][:1024]
                except GLib.Error:
                    continue
            return (selected,output) if selected and output else None
        selected,output=wait(details,timeout=3)
        print(f"NATIVE_SUBTITLE_FAILURE {selected}; negotiated={output}",flush=True)
    def track_id():return value("Metadata").lookup_value("mpris:trackid",None).unpack()
    def seek(seconds):
        sent=time.monotonic_ns()
        call(interface,"SetPosition",GLib.Variant("(ox)",(track_id(),int(seconds*1_000_000))))
        returned=time.monotonic_ns()
        wait(lambda:abs(value("Position").unpack()/1e6-seconds)<.06 and value("PlaybackStatus").unpack()=="Paused")
        observed=time.monotonic_ns()
        time.sleep(.12)
        print(f"NATIVE_SUBTITLE_SEEK target_us={int(seconds*1_000_000)} sent_ns={sent} returned_ns={returned} observed_ns={observed}",flush=True)
    def capture(name, expected_frame="in-cue", *, since=None):
        main=wait(lambda:windows("^JWM Video$"))[0]
        file=root/(name+".png")
        started=time.monotonic()
        begin_ns=time.monotonic_ns()
        subprocess.run(["import","-window",main,str(file)],check=True,timeout=5)
        end_ns=time.monotonic_ns()
        captured=time.monotonic()
        image=GdkPixbuf.Pixbuf.new_from_file(str(file))
        try:
            count, box=subtitle_pixels(image)
        except ValueError as error:
            raise AssertionError(f"{name}: could not identify actual video pixels: {error}") from error
        pos=value("Position").unpack()
        frame=screenshot_clock(image,box)
        print(f"NATIVE_SUBTITLE_PNG {name} xid={main} video={box} "
              f"{image.get_width()}x{image.get_height()} white_video={count} "
              f"position_us={pos} frame_band={frame} "
              f"capture_ms={round((captured-started)*1000)} "
              f"capture_begin_ns={begin_ns} capture_end_ns={end_ns} "
              f"since_action_ms={None if since is None else round((captured-since)*1000)}",flush=True)
        if frame != expected_frame:
            # The first exact pixel gate still fails. These two read-only
            # follow-ups cannot make it pass and precede any info dialog.
            try:
                original_track=track_id()
                def classify(path):
                    follow=GdkPixbuf.Pixbuf.new_from_file(str(path))
                    white, region=subtitle_pixels(follow)
                    return screenshot_clock(follow,region),white
                receipt=observe_late_frames(window=main,expected_pid=process.pid,directory=root,name=name,
                    owner=lambda wid:int(subprocess.check_output(["xdotool","getwindowpid",wid],timeout=3)),
                    screenshot=lambda wid,path:subprocess.run(["import","-window",wid,str(path)],check=True,timeout=5),
                    classify=classify,state=lambda:dict(position_us=value("Position").unpack(),
                        paused=value("PlaybackStatus").unpack()=="Paused",same_track=track_id()==original_track))
                print("NATIVE_SUBTITLE_FRAME_FOLLOWUP "+json.dumps(dict(stage=name,expected=expected_frame,first=frame,samples=receipt)),flush=True)
            except Exception as error:
                print(f"NATIVE_SUBTITLE_FRAME_FOLLOWUP unavailable: {type(error).__name__}",flush=True)
        assert frame == expected_frame, (name, "screenshot did not present requested frame band", frame, expected_frame)
        return count
    try:
        wait(lambda:value("PlaybackStatus").unpack()=="Playing");call(interface,"Pause");wait(lambda:value("PlaybackStatus").unpack()=="Paused")
        # Give anti-aliased glyphs room before applying the same bright-pixel
        # gate. The default 960x640 window left only a 507x283 video area.
        main=wait(lambda:windows("^JWM Video$"))[0]
        subprocess.run(["xdotool","windowsize","--sync",main,"1440","960"],check=True,timeout=5)
        seek(2.4)
        plain=capture("plain")
        first=track_id()
        assert value("CanGoNext").unpack()
        click("Load subtitles…")
        dialog=wait(lambda:windows("^Load subtitles$"))[0]
        assert int(subprocess.check_output(["xdotool","getwindowpid",dialog],timeout=3))==process.pid
        call(interface,"Next")
        wait(lambda:track_id()!=first and value("PlaybackStatus").unpack()=="Playing")
        second=track_id()
        assert value("Metadata").lookup_value("xesam:url",None).unpack()==video.as_uri()
        call(interface,"Pause")
        wait(lambda:value("PlaybackStatus").unpack()=="Paused" and value("CanSeek").unpack())
        assert windows("^Load subtitles$")==[dialog]
        file_dialog("^Load subtitles$",cue,"stale")
        wait(lambda:value("CanSeek").unpack() and value("PlaybackStatus").unpack()=="Paused")
        time.sleep(.2)
        seek(2.4)
        stale=capture("stale")
        assert track_id()==second and abs(stale-plain)<=10,(first,second,plain,stale)
        wait(lambda:any(n.name=="Video changed. Choose subtitles for the current video." for n in nodes()))
        print("PASS previous subtitle chooser cannot affect the next occurrence of the same file")
        click("Load subtitles…");file_dialog("^Load subtitles$",cue,"current")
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
        assert track_id()==second and baseline-plain>=20,(second,baseline,plain)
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
        wait(reset_result)
        reset_sent=time.monotonic()
        subprocess.run(["xdotool","key","Return"],check=True)
        wait(lambda:delay.queryValue().currentValue==0)
        reset=capture("reset", since=reset_sent)
        if abs(reset-baseline)>10:
            # Keep the first-frame assertion. This second observation only
            # distinguishes late presentation from persistent divergence;
            # do not seek, change delay, or invoke reset a second time.
            try:
                after=capture("reset-followup", since=reset_sent)
                print(f"NATIVE_SUBTITLE_RESET_FOLLOWUP first={reset} later={after} "
                      f"baseline={baseline} status={value('PlaybackStatus').unpack()} "
                      f"delay={delay.queryValue().currentValue}",flush=True)
            except Exception as error:
                print(f"NATIVE_SUBTITLE_RESET_FOLLOWUP unavailable: {type(error).__name__}",flush=True)
        assert abs(reset-baseline)<=10,(reset,baseline)
        seek(1.4);before_earlier=capture("before-earlier", "early")
        delay.queryValue().currentValue=-.8;time.sleep(.15);earlier=capture("earlier", "early");assert earlier-before_earlier>=20,(earlier,before_earlier)
        call("org.freedesktop.DBus.Properties","Set",GLib.Variant("(ssv)",(interface,"Rate",GLib.Variant("d",2.))))
        wait(lambda:value("Rate").unpack()==2. and value("PlaybackStatus").unpack()=="Paused");assert abs(delay.queryValue().currentValue+.8)<.001
        call("org.mpris.MediaPlayer2","Quit");code=process.wait(timeout=5);log.flush();log.seek(0);assert code==0,f"Video exit {code}\n"+log.read()
        assert cue.read_text()=="1\n00:00:02,000 --> 00:00:03,000\nTIMING MARKER\n\n"
        print("PASS native subtitle chooser, signed edit survives refresh, zero/later/earlier PNG cue pixels, palette reset, paused2x state, untouched original and Quit")
    except AssertionError:
        try:
            playback_failure_witness()
        except Exception as error:
            print(f"NATIVE_SUBTITLE_FAILURE witness unavailable: {type(error).__name__}",flush=True)
        raise
    finally:
        if args.evidence_dir is not None:
            args.evidence_dir.mkdir(parents=True,exist_ok=True)
            for stage in ("plain","stale","base","later","reset","reset-followup","before-earlier","earlier","chooser-stale-failure","chooser-current-failure"):
                image=root/(stage+".png")
                if image.is_file():
                    shutil.copyfile(image,args.evidence_dir/image.name)
                for index in (1,2):
                    extra=root/f"{stage}-frame-followup-{index}.png"
                    if extra.is_file():
                        shutil.copyfile(extra,args.evidence_dir/extra.name)
            log.flush()
            log.seek(0)
            trace=[line for line in log if line.startswith("JWM_VIDEO_FRAME_TRACE ") and len(line)<=512][:256]
            if trace:
                (args.evidence_dir/"video-frame-trace.log").write_text("".join(trace))
            log.seek(0)
            native_trace=[line for line in log if line.startswith("JWM_VIDEO_NATIVE_FRAME ") and len(line)<=256][:1280]
            if native_trace:
                (args.evidence_dir/"video-native-frame-trace.log").write_text("".join(native_trace))
        if process.poll() is None:process.terminate();process.wait(timeout=5)
        log.close()
