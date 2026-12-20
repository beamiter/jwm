#!/usr/bin/env python3
"""Real appearance preview/save/cancel on an isolated X11 desktop.
No existing desktop, user's config, credentials, or model is used.
"""
import argparse
import hashlib
import importlib.util
import json
import os
import re
from pathlib import Path
import shutil
import subprocess
import tempfile
import time
import tomllib

ROOT=Path(__file__).resolve().parents[1]
spec=importlib.util.spec_from_file_location("private_desktop",ROOT/"eva/tests/desktop-ipc.py")
fixture=importlib.util.module_from_spec(spec)



def wait(call,label,timeout=15):
    deadline=time.monotonic()+timeout
    while time.monotonic()<deadline:
        try:
            value=call()
            if value:return value
        except (OSError,ValueError,RuntimeError):pass
        time.sleep(.05)
    raise RuntimeError(label+" timed out")


def main():
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--jwm",type=Path,required=True)
    parser.add_argument("--evidence-dir",type=Path,required=True)
    parser.add_argument("--probe-initial",action="store_true",help="Capture idle initial modal at 0.1/0.6/1.5 seconds with software frame counters")
    parser.add_argument("--probe-entry",choices=("rpc","hotkey"),default="rpc")
    parser.add_argument("--startup-settle-ms",type=int,default=0)
    parser.add_argument("--probe-capture-first",action="store_true")
    parser.add_argument("--probe-target-seconds",type=float)
    parser.add_argument("--trace-render",action="store_true")
    parser.add_argument("--optics-only",action="store_true")
    parser.add_argument("--optics-theme",choices=("glass","glass-dark"),default="glass")
    parser.add_argument("--probe-warm-reopen",action="store_true")
    parser.add_argument("--font-dir",type=Path,action="append",default=[])
    parser.add_argument("--size", choices=("1280x800","1281x803"),required=True)
    args=parser.parse_args()
    path_source=Path(spec.origin)
    base=path_source.read_text().replace("1280x800",args.size)
    exec(compile(base, str(path_source), "exec"), fixture.__dict__)
    binary=args.jwm.resolve(strict=True);out=args.evidence_dir.resolve();out.mkdir(parents=True,exist_ok=False)
    private=Path(tempfile.mkdtemp(prefix="jwm-appearance-"));children=fixture.Children()
    report={"status":"failed","scope":"isolated_x11_real_keyboard_ui","binary_sha256":hashlib.sha256(binary.read_bytes()).hexdigest(),"startup_settle_ms":args.startup_settle_ms,"steps":[]}
    env=os.environ.copy()
    for key in list(env):
        if key.startswith(("JWM_","EVA_","OPENAI_","ANTHROPIC_","JTERM_","PULSE_","PIPEWIRE_")) or key in ("DISPLAY","WAYLAND_DISPLAY","WAYLAND_SOCKET","XAUTHORITY","DBUS_SESSION_BUS_ADDRESS"):env.pop(key,None)
    for key,leaf in (("HOME","home"),("XDG_CONFIG_HOME","config"),("XDG_STATE_HOME","state"),("XDG_DATA_HOME","data"),("XDG_CACHE_HOME","cache"),("XDG_RUNTIME_DIR","runtime")):
        path=private/leaf;path.mkdir(mode=0o700);env[key]=str(path)
    env.update(LIBGL_ALWAYS_SOFTWARE="1",WINIT_UNIX_BACKEND="x11",JWM_COMPOSITOR_API="glx",RUST_LOG="warn",GTK_A11Y="none",GTK_USE_PORTAL="0")
    if args.trace_render:env["RUST_LOG"]="warn,ui_frame_trace=debug"
    reuse_marker = private/"runtime"/"private-optics-reuse"
    env["JWM_PRIVATE_GLASS_ROI_SHADOW"] = "1"
    if args.font_dir:
        from xml.sax.saxutils import escape
        fontconfig=private/"fontconfig.xml"
        fontconfig.write_text('<fontconfig><include>/etc/fonts/fonts.conf</include>'+''.join('<dir>'+escape(str(path.resolve(strict=True)))+'</dir>'for path in args.font_dir)+'<cachedir>'+str(private/'cache/fontconfig')+'</cachedir></fontconfig>')
        env["FONTCONFIG_FILE"]=str(fontconfig)
        report["explicit_fixture_font_dirs"]=[str(path.resolve())for path in args.font_dir]
    (private/"config/jwm").mkdir(mode=0o700)
    subprocess.run([str(binary),"--backend","x11rb","--gen-config"],env=env,check=True,capture_output=True,timeout=30)
    config=private/"config/jwm/config_x11.toml"
    inactive=private/"config/jwm/config_wayland.toml"
    inactive_baseline=inactive.read_bytes()
    text=fixture.edit_setting(config.read_text(),"status_bar","show_bar","false")
    text=fixture.edit_setting(text,"desktop_shell","enabled","false",required=False)
    text=fixture.edit_setting(text,"behavior","compositor","true")
    text=fixture.edit_setting(text,"appearance","ui_theme",json.dumps(args.optics_theme))
    config.write_text("# retained personal configuration note\n"+text)
    config.chmod(0o600)
    path=private/"runtime/jwm-ipc.sock"
    def query(name):
        data=fixture.query(path,name)
        if name in ("get_system_ui","get_ui_theme"):(out/("last-"+name+".json")).write_text(json.dumps(data,indent=2))
        return data
    def key(*keys):subprocess.run(["xdotool","key","--clearmodifiers",*keys],env=env,check=True,timeout=5);time.sleep(.08)
    choices = (
        "material", "glass", "glass-dark", "aurora", "nord", "tokyo-night", "paper",
        "@density:compact", "@density:comfortable", "@density:spacious",
        "@font:11", "@font:14", "@font:18", "@font:20",
        "@surface:0.85", "@surface:0.95", "@surface:1",
        "@control-center:solid", "@control-center:theme",
        "@motion:reduced", "@motion:normal", "@effects:low", "@effects:balanced", "@effects:rich",
        "@save", "@keep", "@cancel",
    )
    def choose(choice):
        index = choices.index(choice)
        key("Home")
        for _ in range(index):
            key("Down")
        actual=query("get_ui_theme")["appearance_selection"]
        if choice in ("@save", "@keep", "@cancel"):
            report["action_selection_before_enter"]={"expected":choice,"actual":actual}
        assert actual==choice, f"selected {actual!r} before Enter, expected {choice!r}"
        key("Return")
        if choice not in ("@save", "@keep", "@cancel"):
            wait(lambda: query("get_ui_theme")["appearance_selection"] == choice,
                 "stable appearance selection after preview")
    def open_theme():
        key("alt+F10");wait(lambda:query("get_system_ui")["kind"]=="control_center","Hub")
        key("t");wait(lambda:query("get_system_ui")["kind"]=="theme_picker","Theme settings")
    def focus_action(shortcut, expected, selection):
        key(shortcut)
        def ready():
            state = query("get_ui_theme")
            return (state["appearance_focus"] == expected
                    and state["appearance_selection"] == selection)
        wait(ready, f"{shortcut} should focus {expected} and keep row {selection}", timeout=4)
    def capture(name):
        time.sleep(.6)  # Capture the settled card/selection, not an opening animation frame.
        subprocess.run(["import","-window","root",str(out/(name+".png"))],env=env,check=True,capture_output=True,timeout=5)
    try:
        bus=private/"bus.conf";bus.write_text('<busconfig><type>session</type><listen>unix:tmpdir='+env["XDG_RUNTIME_DIR"]+'</listen><policy context="default"><allow own="*"/><allow send_destination="*"/><allow receive_sender="*"/></policy></busconfig>')
        bus_log=out/"bus.log";children.spawn(["dbus-daemon","--nofork","--print-address=1","--config-file="+str(bus)],env,bus_log)
        env["DBUS_SESSION_BUS_ADDRESS"]=wait(lambda:bus_log.read_text().splitlines()[0] if bus_log.exists() and bus_log.read_text().strip() else None,"private bus")
        env["DISPLAY"]=children.display("Xvfb",env,out);env["DISPLAY"]=children.display("Xephyr",env,out)
        env["JWM_SOCKET"]=str(path);wm=children.spawn([str(binary),"--backend","x11rb"],env,out/"jwm.log");report["wm_pid"]=wm.pid
        wait(lambda:query("get_execution_context").get("monitors"),"private JWM")
        # Own the single drawing surface; an xmessage widget may repaint
        # its white background while this script is writing the same window.
        from Xlib import X, display as xdisplay
        d = xdisplay.Display(env["DISPLAY"])
        screen = d.screen()
        paint = screen.root.create_window(0, 0, 700, 520, 0, screen.root_depth,
                                          X.InputOutput, X.CopyFromParent,
                                          background_pixel=0x1668aa)
        paint.set_wm_name("Appearance fixture")
        paint.set_wm_class("glass-benchmark", "GlassBenchmark")
        paint.map()
        d.sync()
        window = str(paint.id)
        wait(lambda: paint.get_attributes().map_state == X.IsViewable, "owned native backdrop")
        subprocess.run(["xdotool","windowactivate","--sync",window],env=env,check=True,timeout=5)
        wait(lambda:query("get_execution_context")["focus_token"],"native input focus")
        time.sleep(max(0,min(args.startup_settle_ms,5000))/1000)
        active_config=query("get_config_status")
        report["config_path_identity"]={"matches_x11_fixture":active_config["path"]==str(config),"exists":active_config["exists"]}
        assert report["config_path_identity"]=={"matches_x11_fixture":True,"exists":True}, active_config
        baseline=query("get_config");disk=config.read_text();original_theme=query("get_ui_theme")
        original_tokens=original_theme["tokens"]
        assert original_theme["control_center_solid"] is False
        import statistics
        geom = paint.get_geometry()
        assert geom.width >= 200 and geom.height >= 120, (geom.width, geom.height)
        gc = paint.create_gc()

        assert original_theme["theme"].lower() == args.optics_theme, original_theme
        regex = re.compile(r"^GLASS_ROI_SHADOW frame=(\d+x\d+) panel=(\[[0-9, ]+\]) levels=(\d+) texels=(\d+) differences=(\d+) gl_error=(\d+) scene=(\d+)/(\d+) unique_reference=(true|false)$", re.M)
        def evidence():
            return regex.findall((out/"jwm.log").read_text())
        for cycle in range(2):
            before=len(evidence())
            key("alt+F10")
            wait(lambda:query("get_system_ui").get("kind")=="control_center","native Glass panel")
            wait(lambda:len(evidence())>before,"shadow of live render")
            for index in range(8):
                after=len(evidence())
                gc.change(foreground=[0xe02541,0x184ada,0x0e9c53,0xffbf00][(index+cycle)%4])
                paint.fill_rectangle(gc, 12+20*index, 27+8*index, max(geom.width-172,12), max(geom.height-112,12))
                d.sync()
                wait(lambda:len(evidence())>after,"fresh source with a new render")
            capture(f"stock-card-{cycle}")
            key("Escape")
            wait(lambda:not query("get_system_ui").get("active"),"Escape closed Control Center")
        all_logs=(out/"jwm.log").read_text()
        rows=regex.findall(all_logs)
        assert len(rows)>=16, rows
        assert all(size==args.size and int(level)>0 and int(texels)>0 and delta=="0" and error=="0" and 0<int(copied)<=int(total)
                   for size, bounds, level, texels, delta, error, copied, total, unique in rows), rows
        assert sum(v[-1]=="true" for v in rows)>=8, rows
        assert len(set(v[1] for v in rows))>=2, rows
        surfaces=re.findall(r"^GLASS_ROI_SURFACE frame=(\d+x\d+) mismatch=(\d+) negative=(\d+) error=(\d+)$",
                            all_logs,re.M)
        print("GLASS_ROI_SURFACE_COUNTS", len(rows), len(surfaces),
              "first_bad", next((v for v in surfaces if v[1]!="0" or v[3]!="0"),None), flush=True)
        assert len(surfaces)==len(rows), (len(surfaces),len(rows))
        assert all(size==args.size and mismatch=="0" and error=="0"
                   for size,mismatch,negative,error in surfaces), surfaces
        assert sum(int(v[2])>0 for v in surfaces)>=8, surfaces
        report["card_surface_witnesses"]=surfaces
        assert inactive.read_bytes()==inactive_baseline
        report.update(status="passed", scope="isolated X11 software GLX; packed 10-bit equal backdrop texels for same-frame full and clipped chains; displayed card remains stock", witnesses=rows)
        print("GLASS_ROI_SHADOW_RESULT", json.dumps(report),flush=True)
        d.close()
    except Exception as error:
        report["error"] = repr(error)
        raise
    finally:
        children.close()
        (out/"result.json").write_text(json.dumps(report,indent=2)+"\n")
        shutil.rmtree(private)

if __name__=="__main__":
    main()
