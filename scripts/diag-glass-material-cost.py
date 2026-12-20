#!/usr/bin/env python3
"""Real appearance preview/save/cancel on an isolated X11 desktop.
No existing desktop, user's config, credentials, or model is used.
"""
import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time
import tomllib

ROOT=Path(__file__).resolve().parents[1]
spec=importlib.util.spec_from_file_location("private_desktop",ROOT/"eva/tests/desktop-ipc.py")
fixture=importlib.util.module_from_spec(spec)
spec.loader.exec_module(fixture)


def wait(call,label,timeout=15):
    deadline=time.monotonic()+timeout
    while time.monotonic()<deadline:
        try:
            value=call()
            if value:return value
        except (OSError,ValueError,RuntimeError):pass
        time.sleep(.05)
    raise RuntimeError(label+" timed out")



def accumulated_damage(display_name, window):
    # Own a second Damage object on the same synthetic drawable; never read
    # or subtract the compositor's own object.
    import ctypes as c

    class Rect(c.Structure):
        _fields_ = [("x", c.c_short), ("y", c.c_short),
                    ("width", c.c_ushort), ("height", c.c_ushort)]

    x11 = c.CDLL("libX11.so.6")
    damage = c.CDLL("libXdamage.so.1")
    fixes = c.CDLL("libXfixes.so.3")
    ptr, word, integer = c.c_void_p, c.c_ulong, c.c_int

    def declare(lib, name, result, *args):
        fn = getattr(lib, name)
        fn.restype, fn.argtypes = result, list(args)
        return fn

    conn = declare(x11, "XOpenDisplay", ptr, c.c_char_p)(display_name.encode())
    assert conn
    sync = declare(x11, "XSync", integer, ptr, integer)
    release = declare(x11, "XFree", integer, ptr)
    close = declare(x11, "XCloseDisplay", integer, ptr)
    for lib, prefix in ((damage, "XDamage"), (fixes, "XFixes")):
        major, minor = integer(), integer()
        query = declare(lib, prefix+"QueryVersion", integer, ptr, c.POINTER(integer), c.POINTER(integer))
        assert query(conn, c.byref(major), c.byref(minor)), prefix
    monitor = declare(damage, "XDamageCreate", word, ptr, word, integer)(conn, window, 3)
    parts = declare(fixes, "XFixesCreateRegion", word, ptr, c.POINTER(Rect), integer)(conn, None, 0)
    assert monitor and parts
    subtract = declare(damage, "XDamageSubtract", None, ptr, word, word, word)
    fetch = declare(fixes, "XFixesFetchRegion", c.POINTER(Rect), ptr, word, c.POINTER(integer))
    sync(conn, 0)

    def take():
        subtract(conn, monitor, 0, parts)
        count = integer()
        rects = fetch(conn, parts, c.byref(count))
        try:
            return tuple((r.x, r.y, r.width, r.height) for r in rects[:count.value]) if rects else ()
        finally:
            if rects:
                release(c.cast(rects, ptr))

    def finish():
        declare(damage, "XDamageDestroy", None, ptr, word)(conn, monitor)
        declare(fixes, "XFixesDestroyRegion", None, ptr, word)(conn, parts)
        close(conn)

    return take, finish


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
    parser.add_argument("--profile",choices=("full","corner"),default="full")
    parser.add_argument("--probe-warm-reopen",action="store_true")
    parser.add_argument("--font-dir",type=Path,action="append",default=[])
    args=parser.parse_args()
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
    env["JWM_DIAG_GLASS_DAMAGE_PARTS"]="1"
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
    text=fixture.edit_setting(text,"appearance","ui_theme",'"glass"')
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
        print("GLASS_FIXTURE_DRAWABLE", args.profile, window, flush=True)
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
        damage_take, damage_finish = accumulated_damage(env["DISPLAY"], paint.id)
        from collections import Counter
        def cpu_ticks():
            line = Path(f"/proc/{wm.pid}/stat").read_text()
            fields = line[line.rindex(")") + 2:].split()
            return int(fields[11]) + int(fields[12])

        wait(lambda: str(query("get_ui_theme")["theme"]).lower() == "glass", "isolated Glass theme applied")
        assert not query("get_system_ui").get("active")
        panel_baseline = query("get_ui_theme")
        results = []
        for n, solid in enumerate((False, True, True, False, True, False, False, True)):
            fixture.command(path, "set_config", {"key":"appearance.control_center_solid", "value":solid})
            wait(lambda: query("get_ui_theme").get("control_center_solid") is solid, "expected panel material")
            key("alt+F10")
            wait(lambda:query("get_system_ui").get("kind")=="control_center", "opened native control center")
            before_theme = query("get_ui_theme")
            for field in ("theme", "surface_opacity", "density", "font", "tokens"):
                assert before_theme[field] == panel_baseline[field], (field,before_theme[field])
            color = (0x1668aa, 0xbe4e27)
            width = geom.width
            height = geom.height
            def paint_frame(index):
                if args.profile == "corner":
                    gc.change(foreground=color[index%2])
                    paint.fill_rectangle(gc,0,0,64,64)
                else:
                    for j in range(0, width, 32):
                        gc.change(foreground=color[(j//32+index)%2])
                        paint.fill_rectangle(gc,j,0,min(32,width-j),height)
                d.sync()
                if args.profile == "corner":
                    far = paint.get_image(width-12, height-12, 1, 1, X.ZPixmap, 0xffffffff).data
                    assert int.from_bytes(far, "little") & 0xffffff == color[0]
                sample = paint.get_image(8, 8, 1, 1, X.ZPixmap, 0xffffffff).data
                assert len(sample) == 4
                value = int.from_bytes(sample, byteorder="little") & 0xffffff
                assert value == color[index%2], (index, hex(value), hex(color[index%2]))
            for frame in range(6):
                paint_frame(frame)
                time.sleep(.05)
            # First ensure an actual fresh XDamage pulse yields a separate
            # render. Then pace each input by a compositor count acknowledgement
            # rather than flooding llvmpipe and silently timing dropped frames.
            last = query("get_metrics")["frame_count"]
            def after_paint(prior, phase, index):
                def witness():
                    count = query("get_metrics")["frame_count"]
                    return count if count > prior else None
                try:
                    return wait(witness, f"{phase}: after window repaint from frame {prior}", timeout=3)
                except RuntimeError:
                    from Xlib import X
                    points = [(8, 8), (40, 8), (72, 8)]
                    pix = [paint.get_image(x, y, 1, 1, X.ZPixmap, 0xffffffff).data.hex()
                           for x, y in points]
                    wanted = [f"{color[(x//32+index)%2]:06x}" for x, y in points]
                    failure = dict(case=phase, index=index, count_prior=prior,
                                   metrics=query("get_metrics"), panel=query("get_system_ui"),
                                   paint_sample_hex=pix, expected_rgb=wanted, solid=solid,
                                   window=[width, height])
                    report["failed_frame"] = failure
                    print("GLASS_FRAME_STALL", json.dumps(failure), flush=True)
                    raise
            paint_frame(0)
            last = after_paint(last, "calibration", 0)
            trace_start = (out/"jwm.log").stat().st_size
            damage_take()  # Drain startup and warmup from the independent object.
            detected = Counter()
            base_frames = last
            base_cpu = cpu_ticks()
            wall_start = time.perf_counter_ns()
            for frame in range(1,49):
                paint_frame(frame)
                last = after_paint(last, f"sample {frame}", frame)
                detected[damage_take()] += 1
            print("GLASS_ACCUMULATED_DAMAGE", json.dumps(dict(
                profile=args.profile, arm="solid" if solid else "glass",
                samples=sum(detected.values()),
                rects=[dict(parts=bits, count=n) for bits,n in detected.most_common(8)])), flush=True)
            wall = time.perf_counter_ns() - wall_start
            spent = cpu_ticks() - base_cpu
            frames = last - base_frames
            with (out/"jwm.log").open("rb") as log:
                log.seek(trace_start)
                timings = [line.decode(errors="replace").strip() for line in log
                           if b"GLASS_CAPTURE_TRACE" in line]
            print("GLASS_PHASE_CAPTURES", json.dumps(dict(
                profile=args.profile, arm="solid" if solid else "glass",
                updates=48, frames=frames, observations=len(timings),
                first=timings[0] if timings else None, last=timings[-1] if timings else None)), flush=True)
            assert query("get_system_ui").get("kind")=="control_center"
            assert frames >= 48 and spent > 0, dict(frames=frames, cpu_ticks=spent, solid=solid)
            row = dict(arm="solid" if solid else "glass", updates=48, frames=frames, cpu_ticks=spent,
                       window=[width,height], wall_ns=wall, profile=args.profile,
                       changed_pixels=4096 if args.profile=="corner" else width*height)
            results.append(row)
            print(json.dumps(row), flush=True)
            if n in (0,1):
                capture("active-"+row["arm"])
            key("Escape")
            wait(lambda: not query("get_system_ui").get("active"), "Escape closed control center")
        from collections import Counter
        areas = Counter()
        native_parts = Counter()
        import re
        prefix = f"GLASS_XDAMAGE id={window} area="
        for receipt in (out/"jwm.log").read_text().splitlines():
            native = re.fullmatch(r"GLASS_NATIVE_DAMAGE_PARTS id=\d+ count=(\d+) rect=(-?\d+,-?\d+,\d+,\d+) us=(\d+)", receipt)
            if native:
                native_parts[(native[1], native[2])] += 1
            if receipt.startswith(prefix):
                area, geometry = receipt[len(prefix):].split(" geometry=", 1)
                areas[(area, geometry)] += 1
        assert areas and native_parts, "owned backdrop must report native damage and accumulated parts"
        print("GLASS_NATIVE_REGIONS_SUMMARY", json.dumps(dict(profile=args.profile,
            sample=[dict(rectangles=n, bounds=rect, count=count)
                    for (n,rect),count in native_parts.most_common(12)])), flush=True)
        print("GLASS_OWNED_XDAMAGE_REGIONS", json.dumps(dict(
            profile=args.profile, events=sum(areas.values()),
            sample=[dict(area=a, geometry=g, count=n) for (a,g),n in areas.most_common(16)])), flush=True)
        assert inactive.read_bytes() == inactive_baseline
        assert all(len([item for item in results if item["arm"]==role])==4 for role in ("glass","solid"))
        hertz=os.sysconf("SC_CLK_TCK")
        arms = {}
        for arm in ("glass","solid"):
            series = [item for item in results if item["arm"]==arm]
            arms[arm] = dict(cpu_ms_per_phase_median=statistics.median(item["cpu_ticks"]*1000/hertz for item in series),
                             cpu_ms_per_recorded_frame_median=statistics.median(item["cpu_ticks"]*1000/hertz/item["frames"] for item in series),
                             frames=[item["frames"] for item in series])
        print(json.dumps(dict(scope="owned X11 software GLX with count-acknowledged backdrop updates and identical polling",profile=args.profile,paired_cpu=arms)),flush=True)
        report.update(status="passed",profile=args.profile,receipt=arms,samples=results)
        damage_finish()
        d.close()
    except Exception as error:
        report["error"] = repr(error)
        raise
    finally:
        children.close();(out/"result.json").write_text(json.dumps(report,indent=2)+"\n");shutil.rmtree(private)


if __name__=="__main__":main()
