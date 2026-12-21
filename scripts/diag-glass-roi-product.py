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
    parser.add_argument("--optics-theme",choices=("glass","glass-dark","paper"),default="glass")
    parser.add_argument("--arm",choices=("stock","product"),required=True)
    parser.add_argument("--solid",action="store_true")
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
    scope_marker = private/"runtime"/"local-panel-glass"
    env["RUST_LOG"]="warn,x11_glass_roi=trace"
    backlight = private/"backlight-percent"
    backlight.write_text("43")
    fakebin=private/"fakebin"
    fakebin.mkdir()
    helper=fakebin/"brightnessctl"
    helper.write_text("""#!/usr/bin/env python3
import os,sys
from pathlib import Path
p=Path(os.environ["PRIVATE_GLASS_BACKLIGHT_PERCENT"])
args=sys.argv[1:]
with Path(os.environ["PRIVATE_GLASS_BACKLIGHT_QUERIES"]).open("a") as out:
    print(repr(args),file=out)
if "-m" in args:
    assert "-d" not in args or args[args.index("-d")+1]=="private-fixture"
    v=p.read_text()
    print(f"private-fixture,backlight,{v},{v}%,100")
elif "set" in args:
    raw=args[args.index("set")+1]
    pinned=args[args.index("-d")+1] if "-d" in args else None
    if raw.isdigit() and pinned=="private-fixture":
        v=int(raw)
    elif raw.endswith("%+") and raw[:-2].isdigit() and pinned is None:
        v=min(100,int(p.read_text())+int(raw[:-2]))
    elif raw.endswith("%-") and raw[:-2].isdigit() and pinned is None:
        v=max(1,int(p.read_text())-int(raw[:-2]))
    else:
        raise SystemExit(f"unexpected isolated brightness value: {raw!r}, device: {pinned!r}")
    if not 1<=v<=100:
        raise SystemExit("brightness out of range")
    p.write_text(str(v))
    with Path(os.environ["PRIVATE_GLASS_BACKLIGHT_WRITES"]).open("a") as out:
        print(v,file=out)
else:
    raise SystemExit("unexpected private brightness helper command")
""")
    helper.chmod(0o700)
    power_profile=private/"power-profile"
    power_profile.write_text("balanced")
    power_tool=fakebin/"powerprofilesctl"
    power_tool.write_text("""#!/usr/bin/env python3
import os,sys
from pathlib import Path
p=Path(os.environ["PRIVATE_GLASS_POWER_PROFILE"])
args=sys.argv[1:]
if args==["get"]:
    print(p.read_text())
elif args==["list"]:
    active=p.read_text()
    for profile in ("performance", "balanced", "power-saver"):
        print(("* " if profile==active else "  ")+profile+":")
elif args==["set", "performance"]:
    p.write_text("performance")
else:
    raise SystemExit("unexpected isolated power profile invocation")
""")
    power_tool.chmod(0o700)
    env["PRIVATE_GLASS_POWER_PROFILE"]=str(power_profile)
    env["PRIVATE_GLASS_BACKLIGHT_PERCENT"]=str(backlight)
    env["PRIVATE_GLASS_BACKLIGHT_WRITES"]=str(out/"backlight-writes.log")
    env["PRIVATE_GLASS_BACKLIGHT_QUERIES"]=str(out/"backlight-queries.log")
    env["PATH"]=str(fakebin)+os.pathsep+env["PATH"]
    if args.font_dir:
        from xml.sax.saxutils import escape
        fontconfig=private/"fontconfig.xml"
        fontconfig.write_text('<fontconfig><include>/etc/fonts/fonts.conf</include>'+''.join('<dir>'+escape(str(path.resolve(strict=True)))+'</dir>'for path in args.font_dir)+'<cachedir>'+str(private/'cache/fontconfig')+'</cachedir></fontconfig>')
        env["FONTCONFIG_FILE"]=str(fontconfig)
        report["explicit_fixture_font_dirs"]=[str(path.resolve())for path in args.font_dir]
    (private/"config/jwm").mkdir(mode=0o700)
    subprocess.run([str(binary),"--backend","xcb","--gen-config"],env=env,check=True,capture_output=True,timeout=30)
    config=private/"config/jwm/config_x11.toml"
    inactive=private/"config/jwm/config_wayland.toml"
    inactive_baseline=inactive.read_bytes()
    text=fixture.edit_setting(config.read_text(),"status_bar","show_bar","false")
    text=fixture.edit_setting(text,"desktop_shell","enabled","false",required=False)
    text=fixture.edit_setting(text,"behavior","compositor","true")
    # Read-only CPU / memory / network labels poll real runner state every
    # two seconds. Disable only those unrelated dynamic labels in this profile.
    text=fixture.edit_setting(text,"behavior","resource_rows","false")
    text=fixture.edit_setting(text,"appearance","ui_theme",json.dumps(args.optics_theme))
    text=fixture.edit_setting(text,"animation","enabled","false")
    text=fixture.edit_setting(text,"appearance","control_center_solid","true" if args.solid else "false")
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
        env["JWM_SOCKET"]=str(path);wm=children.spawn([str(binary),"--backend","xcb"],env,out/"jwm.log");report["wm_pid"]=wm.pid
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
        assert original_theme["control_center_solid"] is args.solid
        import statistics
        geom = paint.get_geometry()
        assert geom.width >= 200 and geom.height >= 120, (geom.width, geom.height)
        gc = paint.create_gc()

        from PIL import Image, ImageChops
        assert original_theme["theme"].lower()==args.optics_theme, original_theme
        for n,color in enumerate((0x1a8ba4,0x3d64ab,0x974f44,0xc9a05c,0x38734c)):
            gc.change(foreground=color)
            paint.fill_rectangle(gc, geom.width*n//5,0,geom.width//5+4,geom.height)
        d.sync()
        key("alt+F10")
        wait(lambda: query("get_system_ui").get("kind")=="control_center","true X11 Hub")
        require_scoped=args.arm=="product" and not args.solid and args.optics_theme in ("glass","glass-dark")
        def traces():
            # flexi_logger sends Trace to its per-process file, while the
            # captured stdout only duplicates Info and above.
            matches=[]
            for prefix in (Path("/var/tmp"),Path(tempfile.gettempdir())):
                folder=prefix/f"jwm-logs-{os.geteuid()}"
                for logfile in folder.glob(f"jwm_jwm_bar_global_*_p{wm.pid}*.log"):
                    matches.extend(line for line in logfile.read_text(errors="replace").splitlines()
                                   if "scoped Control Center blur" in line)
            if matches:
                (out/"product-scope-receipt.log").write_text("\n".join(matches)+"\n")
            return len(matches)
        if require_scoped:
            wait(lambda:traces()>0,"exact product scoped path actually painted")
        capture("resolved")
        for shot in range(4):
            capture("verification")
            stock=Image.open(out/"resolved.png").convert("RGB")
            again=Image.open(out/"verification.png").convert("RGB")
            if ImageChops.difference(stock,again).getbbox() is None:
                break
            (out/"verification.png").replace(out/"resolved.png")
        else:
            raise AssertionError("stock/candidate independently repeated screen did not settle")
        assert (traces()>0)==require_scoped,(args.arm,args.optics_theme,args.solid,traces())
        assert require_scoped or args.arm=="stock", "test context requires Glass"
        if require_scoped:
            assert not query("get_blur_status")["glass_backdrop_valid"], "partial texture appeared valid globally"
        scoped_before = traces()
        wait(lambda:fixture.command(path,"set_power_profile",{"profile":"performance"},expect=False).get("success"),
             "production IPC adopted private power profile",timeout=4)
        wait(lambda:power_profile.read_text()=="performance","private power profile readback",timeout=.7)
        wait(lambda:query("get_blur_status")["glass_backdrop_valid"],"absolute full cache valid during active power-profile OSD",timeout=.7)
        subprocess.run(["import","-window","root",str(out/"active-osd.png")],env=env,check=True,capture_output=True,timeout=3)
        frame_before=Image.open(out/"resolved.png").convert("RGB")
        frame_active=Image.open(out/"active-osd.png").convert("RGB")
        upper=ImageChops.difference(frame_before,frame_active).crop((0,0,frame_before.width,100))
        assert upper.getbbox() is not None, "power-profile OSD did not change the actual top of viewport"
        assert query("get_system_ui")["kind"]=="control_center", "power-profile action closed the modal"
        if require_scoped:
            assert traces()==scoped_before, "local stamp appeared while OSD was active"
        time.sleep(2)
        gc.change(foreground=0x9264aa)
        paint.fill_rectangle(gc, 8, 8, geom.width-16, 54)
        d.sync()
        if require_scoped:
            wait(lambda:traces()>scoped_before,"local blur resumes after the OSD and a real repaint")
            assert not query("get_blur_status")["glass_backdrop_valid"]
        capture("recovered")
        report.update(osd_cache="full", power_readback=power_profile.read_text(),
                      active_top_difference=upper.getbbox(), resumed_scoped=require_scoped)
        key("Escape")
        wait(lambda:not query("get_system_ui").get("active"),"Escape release")
        assert inactive.read_bytes()==inactive_baseline
        report.update(status="passed",path_used="local" if require_scoped else "unchanged",
                      count=traces(),theme=args.optics_theme,solid=args.solid)
        print("GLASS_PRODUCT_SMOKE",json.dumps(report),flush=True)
        d.close()
    except Exception as error:
        report["error"]=repr(error)
        raise
    finally:
        children.close()
        (out/"result.json").write_text(json.dumps(report,indent=2)+"\n")
        shutil.rmtree(private)
if __name__=="__main__":
    main()
