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
    subprocess.run([str(binary),"--backend","x11rb","--gen-config"],env=env,check=True,capture_output=True,timeout=30)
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
        assert original_theme["control_center_solid"] is args.solid
        import statistics
        geom = paint.get_geometry()
        assert geom.width >= 200 and geom.height >= 120, (geom.width, geom.height)
        gc = paint.create_gc()

        from PIL import Image, ImageChops
        frame_re = re.compile(r"^SCOPED_GLASS_FRAME (stock|local) (\[[^\]]+\]) layout focused=(\S+) osd=(true|false)$",re.M)
        lens_re = re.compile(r"^SCOPED_GLASS_CONSUMER (card|switch|slider) (\[[^\]]+\])$",re.M)
        rail_re = re.compile(r"^SCOPED_GLASS_RAIL (stock|local) (brightness|volume) (\[[^\]]+\]) (\[[^\]]+\]) (\d+) (true|false) (\d+)$",re.M)
        def textlog():
            return (out/"jwm.log").read_text()
        def last(mode):
            rows=frame_re.findall(textlog())
            return (len(rows),rows[-1]) if rows and rows[-1][0]==mode else None
        def paint_spans(alternate=False):
            for n,color in enumerate((0x1a8ba4,0x3d64ab,0x974f44,0xc9a05c,0x38734c)):
                gc.change(foreground=color if not alternate else color ^ 0x007f6e)
                paint.fill_rectangle(gc,geom.width*n//5,0,geom.width//5+4,geom.height)
            d.sync()
        def mode_frame(mode):
            if mode=="local":
                scope_marker.touch()
            else:
                scope_marker.unlink(missing_ok=True)
            for alternate in (True,False):
                n=len(frame_re.findall(textlog()))
                paint_spans(alternate)
                wait(lambda: last(mode) and last(mode)[0]>n, f"actual {mode} frame", timeout=8)
            return last(mode)[1]
        def snap(label):
            time.sleep(.23)
            file=out/(label+".png")
            subprocess.run(["import","-window","root",str(file)],env=env,check=True,timeout=5)
            return Image.open(file).convert("RGB")
        pairs=[]
        scope_marker.unlink(missing_ok=True)
        key("alt+F10")
        wait(lambda:query("get_system_ui").get("kind")=="control_center","private Control Center")
        time.sleep(.5)
        expected_env=tomllib.loads(config.read_text())
        assert expected_env["animation"]["enabled"] is False
        assert expected_env["behavior"]["resource_rows"] is False
        for cycle in range(2):
            if cycle:
                mode_frame("local")
                queries=out/"backlight-queries.log"
                wait(lambda:queries.exists() and "-m" in queries.read_text(),"real backlight read")
                def locate(mode, selected=False):
                    for offset in range(25):
                        previous=len(rail_re.findall(textlog()))
                        shown=mode_frame(mode)
                        rail=next((row for row in reversed(rail_re.findall(textlog())[previous:])
                                   if row[0]==mode and row[1]=="brightness"),None)
                        if rail and (not selected or shown[2]==f"Some({rail[6]})"):
                            return rail
                        key("Down")
                    print("GLASS_SCOPED_MISSING_SLIDER",query("get_system_ui"),queries.read_text(),
                          lens_re.findall(textlog())[-16:],flush=True)
                    raise AssertionError("no actual requested brightness rail in the visible control rows")

                def xd(*args):
                    return subprocess.run(["xdotool",*args],env=env,check=True,timeout=5,
                                          text=True,capture_output=True)
                def attempt(mode, direction):
                    slider=locate(mode)
                    x,y,w,h=json.loads(slider[2])
                    first,last=(.61,.81) if direction>0 else (.39,.19)
                    a,b,c=round(x+w*first),round(y+h*.5),round(x+w*last)
                    canvas=screen.root.get_geometry()
                    assert 0<a<canvas.width and 0<c<canvas.width and 0<b<canvas.height
                    initial=int(backlight.read_text())
                    def advance(v):
                        try:
                            return wait(lambda: (int(backlight.read_text())-v)*direction>=4,
                                        "isolated brightness applied",timeout=2)
                        except RuntimeError:
                            return False
                    xd("mousemove","--sync",str(a),str(b),"mousedown","1")
                    try:
                        press=bool(advance(initial))
                        after=int(backlight.read_text())
                        xd("mousemove","--sync",str(c),str(b))
                        drag=bool(advance(after))
                    finally:
                        xd("mouseup","1")
                    print("GLASS_RAIL_POINTER_CONTROL",mode,slider,[a,b,c],initial,
                          int(backlight.read_text()),press,drag,xd("getmouselocation").stdout.strip(),
                          queries.read_text()[-500:],flush=True)
                    return press,drag
                pointer_stock=attempt("stock",1)
                pointer_local=attempt("local",-1 if any(pointer_stock) else 1)
                assert pointer_stock==pointer_local==(True, True),(pointer_stock,pointer_local)
                writes = [int(v) for v in (out/"backlight-writes.log").read_text().split()]
                assert len(writes)==4, ("two real separate writes per arm, no duplicate on release",writes)
                print("GLASS_SCOPED_BACKLIGHT",backlight.read_text(),
                      (out/"backlight-writes.log").read_text(),flush=True)
                xd("mousemove","--sync","1000","770")
                # Do not compare samples on different phases of the genuine
                # brightness OSD. First wait for the compositor's own inactive
                # receipt, then require repeatable unmodified full captures.
                mode_frame("stock")
                wait(lambda: last("stock") and last("stock")[1][3]=="false",
                     "Brightness OSD expired in real compositor",timeout=8)
                for probe in range(5):
                    mode_frame("stock")
                    before=snap(f"stability-stock-{probe}-a")
                    mode_frame("stock")
                    after=snap(f"stability-stock-{probe}-b")
                    if ImageChops.difference(before,after).getbbox() is None:
                        break
                else:
                    raise AssertionError("real stock screenshot did not settle; cannot compare A/B")
            for _ in range(4):
                mode_frame("stock")
            # Interleave identical final backdrop and actual visible rendered
            # card. No stale full cache sampled by the private local path.
            state=mode_frame("stock")
            stock=snap(f"stock-{cycle}")
            state_local=mode_frame("local")
            local=snap(f"local-{cycle}")
            state_stock=mode_frame("stock")
            recovered=snap(f"recovered-{cycle}")
            assert state[1:]==state_local[1:]==state_stock[1:], (state,state_local,state_stock)
            bounds=ImageChops.difference(stock,local).getbbox()
            same_as_first=ImageChops.difference(stock,recovered).getbbox()
            pairs.append(dict(cycle=cycle,delta=bounds,stock_repeat_delta=same_as_first,shape=state[1:]))
            print("GLASS_SCOPED_SCREEN_PAIR",json.dumps(pairs[-1]),flush=True)
            assert same_as_first is None, pairs[-1]
            assert bounds is None, pairs[-1]
        key("Escape")
        wait(lambda:not query("get_system_ui").get("active"),"regular Escape closes Control Center")
        lenses=lens_re.findall(textlog())
        counts={name:sum(1 for row in lenses if row[0]==name) for name in ("card","switch","slider")}
        assert counts["card"]>=4 and counts["switch"] and counts["slider"], counts
        assert inactive.read_bytes()==inactive_baseline
        print("GLASS_SCOPED_SCREEN_RESULT",json.dumps(dict(consumers=counts,pairs=pairs)),flush=True)
        report.update(status="passed",pointer_stock=pointer_stock,pointer_local=pointer_local,scope="isolated X11 software GLX active local capture and explicit card/switch/slider consumers with no global partial cache",pairs=pairs,lenses=counts)
        d.close()
    except Exception as error:
        report["error"] = repr(error)
        raise
    finally:
        children.close()
        (out/"result.json").write_text(json.dumps(report,indent=2)+"\n")
        shutil.rmtree(private)

if __name__=="__main__":
    main()        from PIL import Image, ImageChops
        assert original_theme["theme"].lower()==args.optics_theme, original_theme
        for n,color in enumerate((0x1a8ba4,0x3d64ab,0x974f44,0xc9a05c,0x38734c)):
            gc.change(foreground=color)
            paint.fill_rectangle(gc, geom.width*n//5,0,geom.width//5+4,geom.height)
        d.sync()
        key("alt+F10")
        wait(lambda: query("get_system_ui").get("kind")=="control_center","true X11 Hub")
        require_scoped=args.arm=="product" and not args.solid and args.optics_theme in ("glass","glass-dark")
        def traces():
            return (out/"jwm.log").read_text().count("scoped Control Center blur")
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
