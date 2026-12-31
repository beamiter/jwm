#!/usr/bin/python3
"""Exercise native Video timeline previews on a private D-Bus and X11 session."""
import argparse
import hashlib
import os
from pathlib import Path
import subprocess
import sys
import shutil
import tempfile
import threading
import time

from timeline_visibility import timeline_showing

# One low bit per channel byte; bit_count measures matching pixels, not bytes
# of color or alpha. Process one scanline at a time to exclude row padding.
_LOW_CHANNEL = bytes(int(value < 30) for value in range(256))
_HIGH_CHANNEL = bytes(int(value > 220) for value in range(256))


def count_blue_red(pixels, width, height, stride, channels):
    assert channels in (3, 4) and width > 0 and height > 0
    assert stride >= width * channels
    assert len(pixels) >= (height - 1) * stride + width * channels
    pixels = bytes(pixels)
    blue = red = 0
    for y in range(height):
        row = pixels[y * stride:y * stride + width * channels]
        r, g, b = row[0::channels], row[1::channels], row[2::channels]
        low_g = int.from_bytes(g.translate(_LOW_CHANNEL), "little")
        blue += (int.from_bytes(b.translate(_HIGH_CHANNEL), "little")
                 & int.from_bytes(r.translate(_LOW_CHANNEL), "little") & low_g).bit_count()
        red += (int.from_bytes(r.translate(_HIGH_CHANNEL), "little")
                & int.from_bytes(b.translate(_LOW_CHANNEL), "little") & low_g).bit_count()
    return blue, red


parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--binary", type=Path, required=True)
parser.add_argument("--observe-baseline", action="store_true", help="observe pre-coalescing binary without asserting in-motion success")
parser.add_argument("--verify-revisit", action="store_true", help="verify a returned timeline bucket after leaving")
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
                __file__, "--private-bus-child", "--binary", str(args.binary.resolve()),
                *(["--observe-baseline"] if args.observe_baseline else []),
                *(["--verify-revisit"] if args.verify_revisit else [])],env=environment)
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
with tempfile.TemporaryDirectory(prefix="jwm-video-thumb-ui-") as temporary:
    root=Path(temporary);runtime=root/"runtime";runtime.mkdir(mode=0o700)
    env={**os.environ,"XDG_RUNTIME_DIR":str(runtime),"XDG_STATE_HOME":str(root/"state"),"XDG_CONFIG_HOME":str(root/"config"),"XDG_DATA_HOME":str(root/"data"),"XDG_CACHE_HOME":str(root/"cache"),"GIO_USE_VFS":"local","GTK_USE_PORTAL":"0","GTK_A11Y":"atspi","NO_AT_BRIDGE":"0","GDK_BACKEND":"x11","GST_PLUGIN_FEATURE_RANK":"nvh264sldec:NONE,nvh264dec:NONE"}
    for name in ("PULSE_SERVER","WAYLAND_DISPLAY","WAYLAND_SOCKET"):env.pop(name,None)
    movie=root/"tiles.mp4"
    subprocess.run(["ffmpeg","-v","error","-y","-f","lavfi","-i","color=c=red:size=320x180:rate=30:duration=2","-f","lavfi","-i","color=c=blue:size=320x180:rate=30:duration=2","-filter_complex","[0:v][1:v]concat=n=2:v=1:a=0[out]","-map","[out]","-c:v","libx264","-preset","ultrafast","-g","30","-pix_fmt","yuv420p",str(movie)],check=True)
    print("TIMELINE_SOURCE_SHA256",hashlib.sha256(movie.read_bytes()).hexdigest(),flush=True)
    launcher=root/"jwm-video";shutil.copy2(args.binary,launcher)
    log=(root/"video.log").open("w+");process=subprocess.Popen([str(launcher),"--",str(movie)],env=env,stdout=log,stderr=log)
    bus=Gio.bus_get_sync(Gio.BusType.SESSION,None);destination="org.mpris.MediaPlayer2.jwm_video";path="/org/mpris/MediaPlayer2";interface="org.mpris.MediaPlayer2.Player"
    def call(iface,method,parameters=None):return bus.call_sync(destination,path,iface,method,parameters,None,Gio.DBusCallFlags.NONE,3000,None)
    def value(name):return call("org.freedesktop.DBus.Properties","Get",GLib.Variant("(ss)",(interface,name))).get_child_value(0).get_variant().unpack()
    def nodes():
        pending=[pyatspi.Registry.getDesktop(0)];found=[]
        while pending and len(found)<1500:
            node=pending.pop()
            # AT-SPI may return a null child while the transient popup closes.
            if node is None:continue
            found.append(node)
            try:pending.extend(node[i] for i in range(min(node.childCount,100)))
            except Exception:pass
        return [node for node in found if node.get_process_id()==process.pid]
    def children():
        result=set()
        for task in Path(f"/proc/{process.pid}/task").glob("*/children"):
            try:result.update(map(int,task.read_text().split()))
            except FileNotFoundError:pass
        return result
    maximum_children=0
    def wait(predicate):
        global maximum_children
        deadline=time.monotonic()+12
        while time.monotonic()<deadline:
            assert process.poll() is None,"Video exited early"
            maximum_children=max(maximum_children,len(children()));assert maximum_children<=1,"preview launched overlapping children"
            for _ in range(100):
                if not GLib.MainContext.default().pending():break
                GLib.MainContext.default().iteration(False)
            try:
                result=predicate()
                if result:return result
            except GLib.Error:pass
            time.sleep(.02)
        log.flush();log.seek(0);raise AssertionError("Thumbnail UI timeout\n"+log.read())
    def desktop_blue(name, *, timeout=None):
        picture=root/(name+".png")
        capture_started=time.monotonic_ns()
        subprocess.run(["import","-window","root",str(picture)],check=True,timeout=timeout)
        capture_returned=time.monotonic_ns()
        image=GdkPixbuf.Pixbuf.new_from_file(str(picture));pixels=image.get_pixels()
        decoded=time.monotonic_ns()
        blue,red=count_blue_red(pixels,image.get_width(),image.get_height(),image.get_rowstride(),image.get_n_channels())
        counted=time.monotonic_ns()
        print(f"TIMELINE_WINDOW_PIXELS {name} blue={blue} red={red}",flush=True)
        if os.environ.get("JWM_VIDEO_THUMB_GUI_EVIDENCE"):
            destination=Path(os.environ["JWM_VIDEO_THUMB_GUI_EVIDENCE"]);destination.mkdir(parents=True,exist_ok=True);shutil.copyfile(picture,destination/picture.name)
        ended=time.monotonic_ns()
        # This measures the observer, not the compositor's first paint. Keep
        # the full pixel gate and both arms' first-input clock unchanged.
        print(f"TIMELINE_OBSERVER {name} capture_ms={(capture_returned-capture_started)/1e6:.3f} "
              f"png_decode_ms={(decoded-capture_returned)/1e6:.3f} "
              f"pixel_count_ms={(counted-decoded)/1e6:.3f} "
              f"evidence_ms={(ended-counted)/1e6:.3f}",flush=True)
        return blue,red
    def popup_red():
        identifiers=subprocess.run(["xdotool","search","--onlyvisible","--name","^jwm-video$"],capture_output=True,text=True).stdout.split()
        for identifier in identifiers:
            data=dict(line.split("=",1) for line in subprocess.check_output(["xdotool","getwindowgeometry","--shell",identifier],text=True).splitlines())
            if 160<=int(data["WIDTH"])<400 and 90<=int(data["HEIGHT"])<300:
                picture=root/"popup.png";subprocess.run(["import","-window",identifier,str(picture)],check=True)
                image=GdkPixbuf.Pixbuf.new_from_file(str(picture));pixels=image.get_pixels();red=0
                for y in range(image.get_height()):
                    for x in range(image.get_width()):
                        i=y*image.get_rowstride()+x*image.get_n_channels();r,g,b=pixels[i:i+3];red+=r>220 and g<30 and b<30
                print(f"TIMELINE_POPUP red={red}",flush=True);return red
        return 0
    def slider_point(ratio, offset=0):
        rect=slider.queryComponent().getExtents(pyatspi.WINDOW_COORDS)
        return (int(geometry["X"])+rect.x+int(rect.width*ratio)+offset,
                int(geometry["Y"])+rect.y+rect.height//2)

    def move(ratio, offset=0):
        x,y=slider_point(ratio,offset)
        subprocess.run(["xdotool","mousemove","--sync",str(x),str(y)],check=True)

    def player_state():
        return call("org.freedesktop.DBus.Properties", "GetAll",
                    GLib.Variant("(s)", (interface,))).unpack()[0]

    def paused_at_target():
        state = player_state()
        if (state["PlaybackStatus"] == "Paused" and state["Rate"] == 2.
                and abs(state["Position"] - 500_000) < 50_000
                and state["Metadata"].get("mpris:trackid") == track):
            return state

    def assert_unchanged(stage):
        state = player_state()
        same_metadata = state["Metadata"] == held["Metadata"]
        assert (state["PlaybackStatus"] == "Paused" and state["Rate"] == 2.
                and abs(state["Position"] - held["Position"]) < 50_000 and same_metadata), (
            stage, state["PlaybackStatus"], state["Rate"], held["Position"],
            state["Position"], same_metadata)

    try:
        wait(lambda:value("PlaybackStatus")=="Playing");call(interface,"Pause");wait(lambda:value("PlaybackStatus")=="Paused")
        track=value("Metadata")["mpris:trackid"];call(interface,"SetPosition",GLib.Variant("(ox)",(track,500_000)));wait(lambda:abs(value("Position")-500_000)<50_000)
        call("org.freedesktop.DBus.Properties","Set",GLib.Variant("(ssv)",(interface,"Rate",GLib.Variant("d",2.))))
        # A rate change can initiate a second flushing seek. Require the
        # requested position and track before recording the paused state.
        held = wait(paused_at_target)
        slider=wait(lambda:next((n for n in nodes() if n.getRoleName()=="slider" and n.queryValue().maximumValue>3.),None))
        main=subprocess.check_output(["xdotool","search","--onlyvisible","--name","^JWM Video$"],text=True).split()[0];geometry=dict(line.split("=",1) for line in subprocess.check_output(["xdotool","getwindowgeometry","--shell",main],text=True).splitlines())
        subprocess.run(["xdotool","mousemove","0","0"],check=True);baseline=desktop_blue("before")
        assert_unchanged("before hover")
        replacement=root/"replacement-launcher";replacement.write_text("#!/bin/sh\ntouch '"+str(root/"wrong-image")+"'\nexit 1\n");replacement.chmod(0o700);os.replace(replacement,launcher)
        stationary_started = time.monotonic_ns()
        move(.75)
        wait(lambda:any(n.name.startswith("Preview 00:03.") for n in nodes()))
        preview_named_at = time.monotonic_ns()
        shown = desktop_blue("hover-blue")
        print(f"TIMELINE_STATIONARY caption_ms={(preview_named_at-stationary_started)/1e6:.3f} "
              f"pixels_observed_ms={(time.monotonic_ns()-stationary_started)/1e6:.3f}", flush=True)
        print(f"TIMELINE_PREVIEW_NAME_TO_SCREENSHOT_MS {(time.monotonic_ns()-preview_named_at)/1e6:.3f}", flush=True)
        try:
            assert shown[0]-baseline[0]>10_000 and shown[1]>50_000,(baseline,shown)
        except AssertionError:
            # A second observation is evidence only. It never rescues the first gate.
            if os.environ.get("JWM_VIDEO_THUMB_GUI_EVIDENCE"):
                try:
                    desktop_blue("hover-blue-followup", timeout=2)
                    print(f"TIMELINE_PREVIEW_NAME_TO_FOLLOWUP_MS {(time.monotonic_ns()-preview_named_at)/1e6:.3f}", flush=True)
                except Exception as error:
                    print(f"TIMELINE_FOLLOWUP_CAPTURE_FAILED {type(error).__name__}", flush=True)
            raise
        assert_unchanged("after hover")
        # Verify both jitter endpoints resolve to the identical displayed
        # timestamp before testing motion. Do not infer bucket equality from
        # nominal widget geometry (theme padding and thumb width can differ).
        def clear_hover():
            subprocess.run(["xdotool","mousemove","0","0"],check=True)
            wait(lambda:not children() and not preview_caption())
        def preview_caption():
            return next((n.name for n in nodes() if n.name.startswith("Preview 00:")
                         and timeline_showing(n, slider, process.pid, main, pyatspi)),None)
        # A fixed +/-1px pair can straddle a quantized boundary. Find
        # two distinct points 2px apart with independently painted equal
        # captions, using only a bounded neighborhood of the blue region.
        samples=[]
        pair=None
        for offset in (-5,-3,-1,1,3,5,7):
            clear_hover()
            point=slider_point(.75,offset)
            move(.75,offset)
            caption=wait(preview_caption)
            assert slider_point(.75,offset)==point,"slider moved during calibration"
            samples.append((offset,point,caption))
            if len(samples)>=2:
                left,right=samples[-2:]
                if left[2]==right[2] and right[2].startswith("Preview 00:03."):
                    pair=(left,right)
                    break
        print("TIMELINE_JITTER_CALIBRATION",samples,flush=True)
        assert pair is not None,"no same-timestamp pair in bounded neighborhood"
        left,right=pair
        endpoints=[left[2],right[2]]
        clear_hover()
        x1,y1=slider_point(.75,left[0])
        x2,y2=slider_point(.75,right[0])
        assert (x1,y1)==left[1] and (x2,y2)==right[1]
        assert y1==y2 and x2-x1==2
        # Feed real alternating X11 motion for 3s at 25ms intervals.
        # Require the matching caption and pixels BEFORE the injector exits.
        motion_times=[]
        motion_errors=[]
        motion_stop=threading.Event()
        def inject_motion():
            try:
                for i in range(120):
                    if motion_stop.is_set():break
                    x=x1 if i%2==0 else x2
                    subprocess.run(["xdotool","mousemove",str(x),str(y1)],check=True,timeout=.5)
                    motion_times.append(time.monotonic())
                    if motion_stop.wait(.025):break
            except Exception as error:
                motion_errors.append(type(error).__name__)
        motion=threading.Thread(target=inject_motion)
        motion.start()
        try:
            def while_moving():
                assert not motion_errors,motion_errors
                if not motion.is_alive():
                    assert args.observe_baseline,"continuous motion ended before matching preview"
                    return "idle"
                if len(motion_times)>=5 and preview_caption()==endpoints[0]:
                    return "active"
                return None
            observed=wait(while_moving)
            if observed=="active":
                first_caption_ms=(time.monotonic()-motion_times[0])*1000
                assert motion.is_alive() and not motion_errors
                jitter_pixels=desktop_blue("hover-jitter",timeout=2)
                pixels_observed_ms=(time.monotonic()-motion_times[0])*1000
                assert motion.is_alive() and not motion_errors,"motion ended before matching pixels were captured"
                assert jitter_pixels[0]-baseline[0]>10_000 and jitter_pixels[1]>50_000,(baseline,jitter_pixels)
                assert preview_caption()==endpoints[0],"preview vanished while motion continued"
                assert_unchanged("during same-timestamp motion")
                stamps=motion_times[:]
                maximum_gap=max(b-a for a,b in zip(stamps,stamps[1:]))
                print(f"TIMELINE_SAME_BUCKET_MOTION_MS {first_caption_ms:.3f} max_input_gap_ms={maximum_gap*1000:.3f}",flush=True)
                assert maximum_gap<.12 and time.monotonic()-stamps[-1]<.12, "motion trace has a debounce-length gap"
                print(f"TIMELINE_COMPARISON during_motion=1 caption_ms={first_caption_ms:.3f} pixels_observed_ms={pixels_observed_ms:.3f}",flush=True)
            else:
                # Only the explicit baseline observer may reach this branch.
                # A missing in-motion image is not sufficient: prove the old
                # product still renders the identical target once motion ends.
                assert args.observe_baseline and observed=="idle"
                assert len(motion_times)==120 and not motion_errors
                wait(lambda: preview_caption()==endpoints[0])
                caption_observed=time.monotonic()
                idle_caption_ms=(caption_observed-motion_times[-1])*1000
                first_caption_ms=(caption_observed-motion_times[0])*1000
                jitter_pixels=desktop_blue("hover-after-idle",timeout=2)
                pixels_observed=time.monotonic()
                idle_pixels_ms=(pixels_observed-motion_times[-1])*1000
                pixels_observed_ms=(pixels_observed-motion_times[0])*1000
                assert jitter_pixels[0]-baseline[0]>10_000 and jitter_pixels[1]>50_000,(baseline,jitter_pixels)
                assert preview_caption()==endpoints[0],"idle preview vanished"
                assert_unchanged("after same-timestamp motion")
                print(f"TIMELINE_COMPARISON during_motion=0 caption_ms={first_caption_ms:.3f} pixels_observed_ms={pixels_observed_ms:.3f} idle_caption_ms={idle_caption_ms:.3f} idle_pixels_observed_ms={idle_pixels_ms:.3f}",flush=True)
            motion.join(timeout=8)
            assert not motion.is_alive() and not motion_errors,motion_errors
            assert len(motion_times)==120,"incomplete motion trace"
            maximum_gap=max(b-a for a,b in zip(motion_times,motion_times[1:]))
            assert maximum_gap<.12,"completed motion trace has a debounce-length gap"
            span_ms=(motion_times[-1]-motion_times[0])*1000
            print(f"TIMELINE_COMPARISON_INPUT count={len(motion_times)} max_gap_ms={maximum_gap*1000:.3f} span_ms={span_ms:.3f}",flush=True)
        finally:
            motion_stop.set()
            motion.join(timeout=2)
            assert not motion.is_alive(),"motion injector did not stop"
        if args.verify_revisit:
            # The same calibrated blue bucket is revisited after the previous
            # popup and child have gone away. The backend test independently
            # proves that this exact request uses the validation protocol.
            clear_hover()
            assert slider_point(.75,left[0])==left[1]
            started=time.monotonic_ns()
            move(.75,left[0])
            wait(lambda:preview_caption()==endpoints[0])
            caption_ready=time.monotonic_ns()
            revisited=desktop_blue("hover-revisit")
            assert revisited[0]-baseline[0]>10_000 and revisited[1]>50_000,(baseline,revisited)
            assert preview_caption()==endpoints[0]
            assert_unchanged("after exact bucket revisit")
            print(f"TIMELINE_REVISIT caption_ms={(caption_ready-started)/1e6:.3f} "
                  f"pixels_observed_ms={(time.monotonic_ns()-started)/1e6:.3f} "
                  f"blue={revisited[0]-baseline[0]}",flush=True)
        assert not (root/"wrong-image").exists(),"worker followed the replaced launcher instead of the loaded executable"
        subprocess.run(["xdotool","mousemove","0","0"],check=True);wait(lambda:not children());time.sleep(.1);hidden=desktop_blue("leave");assert abs(hidden[0]-baseline[0])<500
        move(.25);wait(lambda:any(n.name.startswith("Preview 00:") and .7<float(n.name.split(":")[-1])<1.3 for n in nodes()));red=desktop_blue("hover-red");assert abs(red[0]-baseline[0])<500 and popup_red()>10_000
        changed=root/"changed.mp4";changed.write_bytes(movie.read_bytes());os.replace(changed,movie)
        wait(lambda:any("Video changed" in n.name for n in nodes()));cleared=desktop_blue("changed");assert abs(cleared[0]-baseline[0])<500
        wait(lambda:not children());call("org.mpris.MediaPlayer2","Quit");code=process.wait(timeout=5);log.flush();log.seek(0);assert code==0,f"Video exit {code}\n"+log.read()
        print(f"PASS real hover red/blue pixels, no playback/metadata/rate mutation, pinned executable replacement, changed-source suppression, maximum children={maximum_children}, slots drained, Quit")
    finally:
        if process.poll() is None:process.terminate();process.wait(timeout=5)
        log.close()
