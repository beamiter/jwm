#!/usr/bin/python3
"""Run the opt-in 4K60 GLMemory gate on an owned headless GPU compositor."""
import argparse
import atexit
import json
import os
from pathlib import Path
import shlex
import shutil
import stat
import subprocess
import sys
import tempfile
import time

parser=argparse.ArgumentParser(description=__doc__)
parser.add_argument("--test-target",choices=("presentation","playback_controls","av_sync","subtitle_delay"),default="presentation")
parser.add_argument("--audio-device",default="hw:0,1")
parser.add_argument("--decoder",required=True,help="Exact expected GStreamer hardware decoder factory")
parser.add_argument("--render-device",type=Path,default=Path("/dev/dri/renderD128"))
parser.add_argument("--expect-renderer",required=True,help="Required substring in the actual GDK GL renderer")
parser.add_argument("--evidence-dir",type=Path)
parser.add_argument("--private-bus-child",action="store_true",help=argparse.SUPPRESS)
parser.add_argument("--work-dir",type=Path,help=argparse.SUPPRESS)
args=parser.parse_args()
if not args.private_bus_child:
    with tempfile.TemporaryDirectory(prefix="jwm-video-gpu-wayland-") as temporary:
        work=Path(temporary);runtime=work/"runtime";runtime.mkdir(mode=0o700)
        environment={**os.environ,"XDG_RUNTIME_DIR":str(runtime),"XDG_CONFIG_HOME":str(work/"config"),
            "XDG_CACHE_HOME":str(work/"cache"),"XDG_DATA_HOME":str(work/"data"),"XDG_STATE_HOME":str(work/"state")}
        command=["dbus-run-session","--",sys.executable,__file__,"--private-bus-child","--work-dir",str(work),
            "--decoder",args.decoder,"--audio-device",args.audio_device,"--test-target",args.test_target,"--render-device",str(args.render_device),"--expect-renderer",args.expect_renderer]
        if args.evidence_dir:command += ["--evidence-dir",str(args.evidence_dir.resolve())]
        try:result=subprocess.call(command,env=environment)
        finally:
            unmount=shutil.which("fusermount3") or shutil.which("fusermount")
            if unmount:subprocess.run([unmount,"-u","-z",str(runtime/"doc")],stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
        raise SystemExit(result)

work=args.work_dir
assert work is not None
for tool in ("sway","pkg-config","cargo","cc","ffmpeg"):
    if not shutil.which(tool):raise SystemExit(f"Required tool is unavailable: {tool}")
assert stat.S_ISCHR(args.render_device.stat().st_mode),"render device must be a DRM character device"
opened=os.open(args.render_device,os.O_RDWR);os.close(opened)
evidence=args.evidence_dir or work/"evidence";evidence.mkdir(parents=True,exist_ok=True)
crate=Path(__file__).resolve().parents[1]
config=work/"sway.conf"
config.write_text("output HEADLESS-1 resolution 3840x2160 scale 1\ndefault_border none\nfocus_follows_mouse no\n")
environment={**os.environ,"WLR_BACKENDS":"headless","WLR_RENDERER":"gles2",
    "WLR_RENDER_DRM_DEVICE":str(args.render_device.resolve()),"WLR_LIBINPUT_NO_DEVICES":"1",
    "WLR_NO_HARDWARE_CURSORS":"1","GDK_BACKEND":"wayland","GIO_USE_VFS":"local","GTK_USE_PORTAL":"0",
    "G_DEBUG":"fatal-criticals","JWM_VIDEO_EXPECT_DECODER":args.decoder,"JWM_VIDEO_REQUIRE_GL":"1","JWM_VIDEO_REQUIRE_60FPS":"1",
    "JWM_VIDEO_PRESENTATION_REPORT":str((evidence/"presentation.json").resolve()),
    "JWM_VIDEO_CONTROL_REPORT":str((evidence/"playback-controls.json").resolve())}
for name in ("DISPLAY","WAYLAND_DISPLAY","WAYLAND_SOCKET","SWAYSOCK","GSK_RENDERER","JWM_VIDEO_PRESENTATION"):
    environment.pop(name,None)
probe=work/"gdk-gl-info"
flags=shlex.split(subprocess.check_output(["pkg-config","--cflags","--libs","gtk4"],text=True))
subprocess.run(["cc",str(crate/"tests/gdk-gl-info.c"),"-o",str(probe),*flags,"-lGL"],check=True)
def stop_owned(process):
    if process.poll() is None:
        process.terminate()
        try:process.wait(timeout=5)
        except subprocess.TimeoutExpired:process.kill();process.wait()

audio_server=None
if args.test_target=="av_sync":
    pulse=work/"pulse";pulse.mkdir(mode=0o700)
    conf=work/"pulse.pa";conf.write_text(f"load-module module-native-protocol-unix socket={pulse}/native auth-anonymous=1\nload-module module-alsa-sink device={args.audio_device} sink_name=jwm_av rate=48000 channels=2 format=s16le tsched=0 fragments=4 fragment_size=960\nset-default-sink jwm_av\n")
    cookie=work/"pulse-cookie";cookie.write_bytes(os.urandom(256));cookie.chmod(0o600)
    environment.update(PULSE_COOKIE=str(cookie),PULSE_RUNTIME_PATH=str(pulse),PULSE_STATE_PATH=str(work/"pulse-state"),PULSE_SERVER=f"unix:{pulse}/native",JWM_VIDEO_PULSE_SERVER=f"unix:{pulse}/native",JWM_VIDEO_PULSE_DEVICE="jwm_av",JWM_VIDEO_PULSE_MONITOR="jwm_av.monitor",JWM_VIDEO_AV_REPORT=str((evidence/"av-sync.json").resolve()))
    audio_server=subprocess.Popen(["pulseaudio","-n","--daemonize=no","--use-pid-file=no","--exit-idle-time=-1","--realtime=no","--file="+str(conf),"--log-target=file:"+str((evidence/"pulseaudio.log").resolve()),"--fail=yes"],env=environment)
    atexit.register(stop_owned,audio_server)
    for _ in range(60):
        if (pulse/"native").exists() or audio_server.poll() is not None:break
        time.sleep(.05)
    observed_audio=subprocess.run(["pactl","list","sinks"],env=environment,capture_output=True,text=True)
    (evidence/"audio-sink.txt").write_text(observed_audio.stdout+observed_audio.stderr)
    assert observed_audio.returncode==0 and "HARDWARE" in observed_audio.stdout and "jwm_av" in observed_audio.stdout,observed_audio.stdout+observed_audio.stderr
with (evidence/"sway.log").open("w+") as log:
    compositor=subprocess.Popen(["sway","--unsupported-gpu","-d","-c",str(config)],env=environment,stdout=log,stderr=log)
    try:
        deadline=time.monotonic()+12;wayland=None
        runtime=Path(environment["XDG_RUNTIME_DIR"])
        while time.monotonic()<deadline and compositor.poll() is None:
            wayland=next((path for path in runtime.glob("wayland-*") if path.is_socket()),None)
            if wayland:break
            time.sleep(.1)
        if not wayland:
            log.flush();log.seek(0);raise AssertionError("Owned GPU compositor failed\n"+log.read()[-12000:])
        environment["WAYLAND_DISPLAY"]=wayland.name
        observed=subprocess.run([str(probe)],env=environment,capture_output=True,text=True,timeout=12)
        (evidence/"gdk-gl-info.txt").write_text(observed.stdout+observed.stderr)
        assert observed.returncode==0,observed.stderr
        renderer=next(line.split("=",1)[1] for line in observed.stdout.splitlines() if line.startswith("GL_RENDERER="))
        assert args.expect_renderer.lower() in renderer.lower(),f"Unexpected actual GDK renderer: {renderer}"
        assert not any(word in renderer.lower() for word in ("llvmpipe","softpipe","software rasterizer")),renderer
        print(observed.stdout,flush=True)
        command=["cargo","+1.92.0","test","--locked","--manifest-path",str(crate/"Cargo.toml"),
            "--test",args.test_target,"--","--ignored","--nocapture"]
        report_path=evidence/{"presentation":"presentation.json","av_sync":"av-sync.json","playback_controls":"playback-controls.json","subtitle_delay":"subtitle-delay.json"}[args.test_target]
        report_path.unlink(missing_ok=True)
        result=subprocess.run(command,env=environment,capture_output=True,text=True,timeout=90)
        (evidence/"gate.log").write_text(result.stdout+result.stderr)
        if report_path.exists():
            report=json.loads(report_path.read_text())
            report["gate_exit_code"]=result.returncode
            if args.test_target=="av_sync":report["audio_device"]=args.audio_device;report["audio_sink_evidence"]=(evidence/"audio-sink.txt").read_text()
            report["owned_compositor"]={"backend":"headless","renderer":"gles2","render_device":str(args.render_device.resolve())}
            report["gdk_gl_context"]=dict(line.split("=",1) for line in observed.stdout.splitlines() if "=" in line)
            report_path.write_text(json.dumps(report,indent=2)+"\n")
        print((result.stdout+result.stderr)[-6500:],flush=True)
        raise SystemExit(result.returncode)
    finally:
        if audio_server is not None:stop_owned(audio_server)
        compositor.terminate()
        try:compositor.wait(timeout=5)
        except subprocess.TimeoutExpired:compositor.kill();compositor.wait()
