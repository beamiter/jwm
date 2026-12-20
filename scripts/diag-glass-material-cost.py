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
    reuse_marker = private/"runtime"/"private-optics-reuse"
    if args.optics_only:
        env["JWM_GLASS_DIAG_REUSE_MARKER"] = str(reuse_marker)
        env["JWM_DIAG_GLASS_DAMAGE_PARTS"] = "1"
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

        if args.optics_only:
            assert original_theme["theme"].lower() == args.optics_theme, original_theme
            report["optics_theme"] = args.optics_theme
            from PIL import Image, ImageChops

            def panel_rect():
                import re
                hit = re.findall(r"^GLASS_PANEL_RECT ([\d.]+) ([\d.]+) ([\d.]+) ([\d.]+)$",
                                 (out/"jwm.log").read_text(), re.M)
                return tuple(map(float, hit[-1])) if hit else None

            key("alt+F10")
            wait(lambda: query("get_system_ui").get("kind") == "control_center", "native Glass panel")
            wait(panel_rect, "actual panel rectangle")
            # The normal-motion spring can retain subpixel residuals after
            # the GUI stops scheduling frames. Force the same actual source
            # changes until successive rendered coordinates stop drifting.
            history = []
            for i in range(36):
                before = query("get_metrics")["frame_count"]
                gc.change(foreground=(0x1668aa,0xbe4e27)[i%2])
                paint.fill_rectangle(gc,0,0,64,64)
                d.sync()
                wait(lambda: query("get_metrics")["frame_count"] > before, "spring settle backdrop frame")
                history.append(panel_rect())
                if len(history)>=6 and len(set(history[-6:]))==1:
                    break
                time.sleep(.1)
            assert len(history)>=6 and len(set(history[-6:]))==1, history
            px, py, pw, ph = history[-1]
            assert pw > 150 and ph > 90, (px,py,pw,ph)
            assert paint.query_tree().parent.id == d.screen().root.id
            x0, y0 = int(px+12), int(py+12)
            x1, y1 = int(px+pw-12), int(py+ph-12)
            inside = (round(px+pw/2-geom.x)-32, round(py+ph/2-geom.y)-32)
            assert all(k >= 0 for k in inside) and inside[0]+64 <= geom.width and inside[1]+64 <= geom.height
            palette = (0x1668aa, 0xbe4e27)
            results = []
            for label, (x,y) in (("corner",(0,0)),("inside",inside)):
                pictures = []
                for ordinal, rgb in enumerate(palette):
                    before = query("get_metrics")["frame_count"]
                    gc.change(foreground=rgb)
                    paint.fill_rectangle(gc,x,y,64,64)
                    d.sync()
                    sample = paint.get_image(x+8,y+8,1,1,X.ZPixmap,0xffffffff).data
                    assert int.from_bytes(sample,"little") & 0xffffff == rgb
                    # A first paint may intentionally match the base blue;
                    # the second must produce a verified separate presentation.
                    if ordinal:
                        wait(lambda: query("get_metrics")["frame_count"] > before, f"{label} fresh frame")
                    name = f"optics-{label}-{ordinal}"
                    capture(name)
                    assert panel_rect() == (px,py,pw,ph), (panel_rect(),(px,py,pw,ph))
                    pictures.append(Image.open(out/(name+".png")).convert("RGB"))
                a,b = pictures
                delta = ImageChops.difference(a,b)
                panel_pixels = sum(value != (0,0,0) for value in delta.crop((x0,y0,x1,y1)).getdata())
                total_pixels = sum(value != (0,0,0) for value in delta.getdata())
                assert total_pixels > 0, (label, "no visible desktop change")
                row = dict(case=label, patch_root=[geom.x+x,geom.y+y,64,64],
                           panel=[px,py,pw,ph], panel_crop=[x0,y0,x1,y1],
                           panel_delta_pixels=panel_pixels, any_delta_pixels=total_pixels)
                print("GLASS_OPTICAL_REGION", json.dumps(row), flush=True)
                results.append(row)
            assert results[1]["panel_delta_pixels"] > 0, results

            def repaint_region(x,y,rgb):
                prior = query("get_metrics")["frame_count"]
                trace_off = (out/"jwm.log").stat().st_size
                gc.change(foreground=rgb)
                paint.fill_rectangle(gc,x,y,64,64)
                d.sync()
                sample = paint.get_image(x+8,y+8,1,1,X.ZPixmap,0xffffffff).data
                assert int.from_bytes(sample,"little") & 0xffffff == rgb
                wait(lambda: query("get_metrics")["frame_count"] > prior, "controlled repaint")
                # Correlate accumulated parts, not the full raw NonEmpty area.
                import re
                with (out/"jwm.log").open("rb") as trace:
                    trace.seek(trace_off)
                    lines = trace.read().decode("utf-8","replace").splitlines()
                exact = [l for l in lines if re.search(
                    rf"^GLASS_NATIVE_DAMAGE_PARTS id=\d+ count=1 rect={x},{y},64,64\s", l)]
                draws = [n for n,l in enumerate(lines)
                         if l.startswith(("GLASS_CAPTURE_PROVENANCE ", "GLASS_CASE_REUSE"))]
                assert exact and draws and lines.index(exact[0]) < draws[-1], (x,y,lines)
                return exact[0]

            # Restore the original stock corner phase, material and geometry
            # before reusing the last known post-scrim frame.
            repaint_region(*inside,palette[0])
            repaint_region(0,0,palette[0])
            capture("optics-reference-reset")
            reference_blue = Image.open(out/"optics-corner-0.png").convert("RGB")
            current_blue = Image.open(out/"optics-reference-reset.png").convert("RGB")
            assert ImageChops.difference(reference_blue,current_blue).getbbox() is None
            last_size = (out/"jwm.log").stat().st_size
            reuse_marker.touch(mode=0o600, exist_ok=False)
            try:
                repaint_region(0,0,palette[1])
                capture("optics-corner-reused")
            finally:
                reuse_marker.unlink()
            with (out/"jwm.log").open("rb") as receipt:
                receipt.seek(last_size)
                assert b"GLASS_CASE_REUSE" in receipt.read(), "diagnostic cache bypass did not run"
            reused = Image.open(out/"optics-corner-reused.png").convert("RGB")
            stock = Image.open(out/"optics-corner-1.png").convert("RGB")
            difference = ImageChops.difference(reused,stock)
            reuse_diff = sum(rgb != (0,0,0) for rgb in difference.getdata())
            print("GLASS_CASE_PARITY",json.dumps(dict(case="outside-corner",
                changed_pixels=reuse_diff, width=stock.width, height=stock.height)),flush=True)
            assert reuse_diff == 0, (reuse_diff, difference.getbbox())

            # With the private experiment disabled, the exact same inside
            # change must again render the real optical response.
            repaint_region(*inside,palette[1])
            capture("optics-inside-after-reuse")
            inside_after = Image.open(out/"optics-inside-after-reuse.png").convert("RGB")
            inside_stock = Image.open(out/"optics-inside-1.png").convert("RGB")
            assert ImageChops.difference(inside_stock,inside_after).getbbox() is None
            # Freeze the prior known post-scrim capture to establish where
            # reuse is observably unsafe, not just where an input rectangle lies.
            # The source is owned by this fixture; no environment flag selects
            # the locations or authorizes anything in the product.
            repaint_region(*inside,palette[0])
            check_positions = [("inside-negative-control", inside, None)]
            for gap in (0,8,24,48):
                points = {
                    "left": (int(px)-geom.x-64-gap, inside[1]),
                    "right": (int(px+pw+0.999)-geom.x+gap, inside[1]),
                    "bottom": (inside[0], int(py+ph+0.999)-geom.y+gap),
                }
                for edge, (x,y) in points.items():
                    assert 0 <= x <= geom.width-64 and 0 <= y <= geom.height-64
                    check_positions.append((f"outside-{edge}-gap-{gap}", (x,y), gap))
            region_results = []
            for label, (x,y), gap in check_positions:
                exact_damage = repaint_region(x,y,palette[1])
                capture(label+"-before")
                repaint_region(x,y,palette[0])
                capture(label+"-blue")
                receipt_off = (out/"jwm.log").stat().st_size
                reuse_marker.touch(mode=0o600, exist_ok=False)
                try:
                    repaint_region(x,y,palette[1])
                    capture(label+"-stale")
                finally:
                    reuse_marker.unlink()
                with (out/"jwm.log").open("rb") as reads:
                    reads.seek(receipt_off)
                    assert b"GLASS_CASE_REUSE" in reads.read(), label
                repaint_region(x,y,palette[0])
                repaint_region(x,y,palette[1])
                capture(label+"-recovered")
                assert panel_rect() == (px,py,pw,ph), label
                before_pic, stale_pic, recovered_pic = (
                    Image.open(out/(label+suffix+".png")).convert("RGB")
                    for suffix in ("-before","-stale","-recovered")
                )
                assert ImageChops.difference(before_pic,recovered_pic).getbbox() is None, label
                delta = ImageChops.difference(before_pic,stale_pic)
                panel_pixels = sum(rgb != (0,0,0) for rgb in
                                   delta.crop((int(px),int(py),int(px+pw),int(py+ph))).getdata())
                if gap is None:
                    assert panel_pixels > 0, label
                row = dict(case=label, theme=args.optics_theme, gap=gap, patch_root=[geom.x+x,geom.y+y,64,64],
                           stale_panel_pixels=panel_pixels,
                           full_recovery=True, exact_damage=exact_damage)
                region_results.append(row)
                print("GLASS_NEGATIVE_CONTROL",json.dumps(row),flush=True)
                repaint_region(x,y,palette[0])
            def since(offset):
                with (out/"jwm.log").open("rb") as reads:
                    reads.seek(offset)
                    return reads.read().decode("utf-8","replace").splitlines()

            # One server grab batches two disjoint regions on the fixture's
            # only drawable. A bounding-extents-only implementation cannot
            # distinguish this pair from a large update under the panel.
            def paired_damage(points, rgb):
                prior = query("get_metrics")["frame_count"]
                off = (out/"jwm.log").stat().st_size
                d.grab_server()
                try:
                    gc.change(foreground=rgb)
                    for x,y in points:
                        paint.fill_rectangle(gc,x,y,64,64)
                finally:
                    d.ungrab_server()
                d.sync()
                for x,y in points:
                    sample = paint.get_image(x+8,y+8,1,1,X.ZPixmap,0xffffffff).data
                    assert int.from_bytes(sample,"little") & 0xffffff == rgb
                wait(lambda: query("get_metrics")["frame_count"] > prior, "paired native repaint")
                exact = [l for l in since(off) if " count=2 rect=" in l and " parts=Some(" in l
                         and all(f"[{x}, {y}, 64, 64]" in l for x,y in points)]
                assert exact, (points,since(off))
                return exact[-1]

            far_pair = ((0,0),(geom.width-64,geom.height-64))
            mixed_pair = ((0,0),inside)
            for label, points, must_change in (("disjoint-far",far_pair,False),
                                                ("mixed-near-far",mixed_pair,True)):
                paired_damage(points,palette[0])
                exact = paired_damage(points,palette[1])
                capture(label+"-stock")
                paired_damage(points,palette[0])
                reuse_marker.touch(mode=0o600,exist_ok=False)
                try:
                    paired_damage(points,palette[1])
                    capture(label+"-forced")
                finally:
                    reuse_marker.unlink()
                pic = Image.open(out/(label+"-stock.png")).convert("RGB")
                forced = Image.open(out/(label+"-forced.png")).convert("RGB")
                bbox = ImageChops.difference(pic,forced).getbbox()
                assert (bbox is not None) == must_change, (label,bbox)
                print("GLASS_DISJOINT_DAMAGE",json.dumps(dict(case=label, exact=exact,
                      stale_bbox=bbox)),flush=True)
                paired_damage(points,palette[0])

            stable = [line for line in since(0) if line.startswith("GLASS_CAPTURE_PROVENANCE ")]
            assert any("owned=true " in line for line in stable), stable[-3:]
            print(stable[-1], flush=True)
            key("Escape")
            wait(lambda: not query("get_system_ui").get("active"), "closed Glass before solid control")
            fixture.command(path, "set_config", {"key":"appearance.control_center_solid","value":True})
            wait(lambda: query("get_ui_theme").get("control_center_solid") is True, "solid applied")
            solid_off = (out/"jwm.log").stat().st_size
            key("alt+F10")
            wait(lambda: query("get_system_ui").get("kind")=="control_center", "isolated solid panel")
            capture("provenance-solid")
            solid_trace = since(solid_off)
            assert "GLASS_CAPTURE_SCOPE skipped solid=true locked=false" in solid_trace
            assert not any(line.startswith(("GLASS_CAPTURE_PROVENANCE ", "GLASS_CASE_REUSE"))
                           for line in solid_trace), solid_trace
            key("Escape")
            wait(lambda: not query("get_system_ui").get("active"), "closed solid before Glass reopen")
            fixture.command(path, "set_config", {"key":"appearance.control_center_solid","value":False})
            wait(lambda: query("get_ui_theme").get("control_center_solid") is False, "Glass restored")
            glass_off = (out/"jwm.log").stat().st_size
            key("alt+F10")
            wait(lambda: query("get_system_ui").get("kind")=="control_center", "native Glass re-open")
            capture("provenance-reopened")
            reopen = [line for line in since(glass_off) if line.startswith("GLASS_CAPTURE_PROVENANCE ")]
            assert reopen and all("owned=true " in line for line in reopen), reopen
            assert not any(line.startswith("GLASS_CASE_REUSE") for line in since(glass_off))
            print("GLASS_CAPTURE_TRANSITION solid_bypassed=true glass_reopened_owned=true",
                  flush=True)
            print(reopen[0], flush=True)
            report.update(status="passed", optics=results, cached_outside_difference=reuse_diff,
                          invalidation_controls=region_results, reopened_capture=reopen[0])
            d.close()
            return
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
                for j in range(0, width, 32):
                    gc.change(foreground=color[(j//32+index)%2])
                    paint.fill_rectangle(gc,j,0,min(32,width-j),height)
                d.sync()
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
            base_frames = last
            base_cpu = cpu_ticks()
            wall_start = time.perf_counter_ns()
            for frame in range(1,49):
                paint_frame(frame)
                last = after_paint(last, f"sample {frame}", frame)
            wall = time.perf_counter_ns() - wall_start
            spent = cpu_ticks() - base_cpu
            frames = last - base_frames
            assert query("get_system_ui").get("kind")=="control_center"
            assert frames >= 48 and spent > 0, dict(frames=frames, cpu_ticks=spent, solid=solid)
            row = dict(arm="solid" if solid else "glass", updates=48, frames=frames, cpu_ticks=spent,
                       window=[width,height], wall_ns=wall)
            results.append(row)
            print(json.dumps(row), flush=True)
            if n in (0,1):
                capture("active-"+row["arm"])
            key("Escape")
            wait(lambda: not query("get_system_ui").get("active"), "Escape closed control center")
        assert inactive.read_bytes() == inactive_baseline
        assert all(len([item for item in results if item["arm"]==role])==4 for role in ("glass","solid"))
        hertz=os.sysconf("SC_CLK_TCK")
        arms = {}
        for arm in ("glass","solid"):
            series = [item for item in results if item["arm"]==arm]
            arms[arm] = dict(cpu_ms_per_phase_median=statistics.median(item["cpu_ticks"]*1000/hertz for item in series),
                             cpu_ms_per_recorded_frame_median=statistics.median(item["cpu_ticks"]*1000/hertz/item["frames"] for item in series),
                             frames=[item["frames"] for item in series])
        print(json.dumps(dict(scope="owned X11 software GLX with count-acknowledged backdrop updates and identical polling",paired_cpu=arms)),flush=True)
        report.update(status="passed",receipt=arms,samples=results)
        d.close()
    except Exception as error:
        report["error"] = repr(error)
        raise
    finally:
        children.close();(out/"result.json").write_text(json.dumps(report,indent=2)+"\n");shutil.rmtree(private)


if __name__=="__main__":main()
