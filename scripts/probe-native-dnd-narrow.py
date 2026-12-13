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
import re
import shutil
import subprocess
import tempfile
import time

ROOT=Path(__file__).resolve().parents[1]
spec=importlib.util.spec_from_file_location("private_desktop",ROOT/"scripts/.dnd-private-800x600.py")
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
    parser.add_argument("--probe-compact-panel-cost",action="store_true")
    parser.add_argument("--damage-driver",type=Path)
    parser.add_argument("--skip-local-glass-draw",action="store_true")
    parser.add_argument("--perf-order",choices=("forward","reverse"),default="forward")
    parser.add_argument("--probe-initial",action="store_true",help="Capture idle initial modal at 0.1/0.6/1.5 seconds with software frame counters")
    parser.add_argument("--probe-entry",choices=("rpc","hotkey"),default="rpc")
    parser.add_argument("--startup-settle-ms",type=int,default=0)
    parser.add_argument("--probe-capture-first",action="store_true")
    parser.add_argument("--probe-control-center-contrast",action="store_true")
    parser.add_argument("--probe-volume-keyboard",action="store_true")
    parser.add_argument("--probe-target-seconds",type=float)
    parser.add_argument("--trace-render",action="store_true")
    parser.add_argument("--probe-warm-reopen",action="store_true")
    parser.add_argument("--probe-launcher-glass",action="store_true")
    parser.add_argument("--probe-scroll-press",action="store_true",help="Verify real scrollbar hold and release")
    parser.add_argument("--probe-toolbar-glass",action="store_true",help="Verify screenshot editor toolbar active and hover optics")
    parser.add_argument("--probe-dnd-switch",action="store_true",help="Verify real DND state and glass thumb travel")
    parser.add_argument("--probe-brightness",action="store_true",help="Exercise the real brightness slider without hardware")
    parser.add_argument("--probe-volume-grip",action="store_true",help="Verify Glass volume gestures with a private audio tool")
    parser.add_argument("--require-volume-rail-pixels", action="store_true",
                        help="Require visible filled and empty rounded rail segments")
    parser.add_argument("--textured-launcher",action="store_true",help="Compare controls over a synthetic wallpaper")
    parser.add_argument("--font-dir",type=Path,action="append",default=[])
    parser.add_argument("--dnd-font-size", type=int, choices=(14,18), required=True)
    args=parser.parse_args()
    if args.require_volume_rail_pixels and not args.probe_volume_grip:
        parser.error("--require-volume-rail-pixels requires --probe-volume-grip")
    if args.textured_launcher and not (args.probe_launcher_glass or args.probe_control_center_contrast or args.probe_volume_keyboard):
        parser.error("--textured-launcher requires a native textured contrast probe")
    binary=args.jwm.resolve(strict=True);out=args.evidence_dir.resolve();out.mkdir(parents=True,exist_ok=False)
    private=Path(tempfile.mkdtemp(prefix="jwm-appearance-"));children=fixture.Children()
    report={"status":"failed","scope":"isolated_x11_real_keyboard_ui","binary_sha256":hashlib.sha256(binary.read_bytes()).hexdigest(),"startup_settle_ms":args.startup_settle_ms,"steps":[]}
    env=os.environ.copy()
    for key in list(env):
        if key.startswith(("JWM_","EVA_","OPENAI_","ANTHROPIC_","JTERM_","PULSE_","PIPEWIRE_")) or key in ("DISPLAY","WAYLAND_DISPLAY","WAYLAND_SOCKET","XAUTHORITY","DBUS_SESSION_BUS_ADDRESS"):env.pop(key,None)
    for key,leaf in (("HOME","home"),("XDG_CONFIG_HOME","config"),("XDG_STATE_HOME","state"),("XDG_DATA_HOME","data"),("XDG_CACHE_HOME","cache"),("XDG_RUNTIME_DIR","runtime")):
        path=private/leaf;path.mkdir(mode=0o700);env[key]=str(path)
    env.update(LIBGL_ALWAYS_SOFTWARE="1",WINIT_UNIX_BACKEND="x11",JWM_COMPOSITOR_API="glx",RUST_LOG="warn",GTK_A11Y="none",GTK_USE_PORTAL="0")
    if args.trace_render or args.probe_scroll_press or args.probe_toolbar_glass or args.probe_dnd_switch or args.probe_volume_grip or args.probe_brightness:env["RUST_LOG"]="warn,ui_frame_trace=debug"
    if args.probe_volume_grip or args.probe_brightness or args.probe_volume_keyboard:
        audio = private / "volume-fixture"
        audio.mkdir(mode=0o700)
        (audio / "state.json").write_text(json.dumps({"level": 35, "muted": not (args.probe_brightness or args.probe_volume_keyboard), "writes": []}))
        for executable in ("wpctl", "pactl", "amixer"):
            target = audio / executable
            shutil.copyfile(ROOT / "scripts/fixtures/private-wpctl-volume.py", target)
            target.chmod(0o700)
        env["JWM_VOLUME_FIXTURE_ROOT"] = str(audio)
        env["PATH"] = str(audio) + os.pathsep + os.defpath
    if args.probe_brightness:
        brightness = private / "brightness-fixture"
        brightness.mkdir(mode=0o700)
        (brightness / "state.json").write_text(json.dumps({"raw": 3, "writes": []}))
        target = brightness / "brightnessctl"
        shutil.copyfile(ROOT / "scripts/fixtures/private-brightnessctl.py", target)
        target.chmod(0o700)
        env["JWM_BRIGHTNESS_FIXTURE_ROOT"] = str(brightness)
        env["PATH"] = str(brightness) + os.pathsep + env["PATH"]
    if args.font_dir:
        from xml.sax.saxutils import escape
        fontconfig=private/"fontconfig.xml"
        fontconfig.write_text('<fontconfig><include>/etc/fonts/fonts.conf</include>'+''.join('<dir>'+escape(str(path.resolve(strict=True)))+'</dir>'for path in args.font_dir)+'<cachedir>'+str(private/'cache/fontconfig')+'</cachedir></fontconfig>')
        env["FONTCONFIG_FILE"]=str(fontconfig)
        report["explicit_fixture_font_dirs"]=[str(path.resolve())for path in args.font_dir]
    if args.skip_local_glass_draw:
        assert args.probe_compact_panel_cost
        env["JWM_DIAGNOSTIC_SKIP_LOCAL_GLASS_DRAW"]="1"
    report["skip_local_glass_draw"]=args.skip_local_glass_draw
    (private/"config/jwm").mkdir(mode=0o700)
    subprocess.run([str(binary),"--backend","x11rb","--gen-config"],env=env,check=True,capture_output=True,timeout=30)
    config=next((private/"config/jwm").glob("config_*.toml"))
    text=fixture.edit_setting(config.read_text(),"status_bar","show_bar","false")
    text=fixture.edit_setting(text,"desktop_shell","enabled","false",required=False)
    text=fixture.edit_setting(text,"behavior","compositor","true")
    if args.textured_launcher:
        # Materialize the generated session's native default in its private config.
        wallpaper=private/"config/jwm/wallpaper.jpg"
        width,height=1280,800
        palette=(bytes((26,46,90)),bytes((45,119,155)),bytes((111,67,137)),bytes((207,127,79)))
        pixels=b"".join(palette[((x+2*y)//43)%len(palette)] for y in range(height) for x in range(width))
        ppm=f"P6\n{width} {height}\n255\n".encode()+pixels
        subprocess.run(["convert","ppm:-","-quality","98",str(wallpaper)],input=ppm,env=env,check=True,timeout=10)
        report["fixture_pixels_sha256"]=hashlib.sha256(pixels).hexdigest()
    config.write_text("# retained personal configuration note\n"+text)
    config.chmod(0o600)
    if args.probe_launcher_glass or args.probe_scroll_press:
        desktop_entries=private/"data/applications";desktop_entries.mkdir(exist_ok=True)
        for index in range(70 if args.probe_scroll_press else 3):
            (desktop_entries/f"liquid-fixture-{index}.desktop").write_text(
                f"[Desktop Entry]\nType=Application\nName=Liquid Fixture {index}\nExec=/bin/true\n")
    path=private/"runtime/jwm-ipc.sock"
    def query(name):
        data=fixture.query(path,name)
        if name in ("get_system_ui","get_ui_theme"):(out/("last-"+name+".json")).write_text(json.dumps(data,indent=2))
        return data
    def key(*keys):subprocess.run(["xdotool","key","--clearmodifiers",*keys],env=env,check=True,timeout=5);time.sleep(.08)
    def choose(index):
        key("Home")
        if index:subprocess.run(["xdotool","key","--clearmodifiers","--repeat",str(index),"--delay","30","Down"],env=env,check=True,timeout=5)
        key("Return")
        choices=["material","glass","glass-dark","aurora","nord","tokyo-night","paper","@density:compact","@density:comfortable","@density:spacious","@font:11","@font:14","@font:18","@surface:0.85","@surface:0.95","@surface:1","@motion:reduced","@motion:normal","@effects:low","@effects:balanced","@effects:rich","@save","@keep","@cancel"]
        if index not in (21,22,23):
            wait(lambda:query("get_ui_theme")["appearance_selection"]==choices[index],"stable appearance selection after preview")
    def open_theme():
        key("alt+F10");wait(lambda:query("get_system_ui")["kind"]=="control_center","Hub")
        key("t");wait(lambda:query("get_system_ui")["kind"]=="theme_picker","Theme settings")
    def capture(name):
        time.sleep(.6)  # Capture the settled card/selection, not an opening animation frame.
        subprocess.run(["import","-window","root",str(out/(name+".png"))],env=env,check=True,capture_output=True,timeout=5)
    render_trace=None
    try:
        bus=private/"bus.conf";bus.write_text('<busconfig><type>session</type><listen>unix:tmpdir='+env["XDG_RUNTIME_DIR"]+'</listen><policy context="default"><allow own="*"/><allow send_destination="*"/><allow receive_sender="*"/></policy></busconfig>')
        bus_log=out/"bus.log";children.spawn(["dbus-daemon","--nofork","--print-address=1","--config-file="+str(bus)],env,bus_log)
        env["DBUS_SESSION_BUS_ADDRESS"]=wait(lambda:bus_log.read_text().splitlines()[0] if bus_log.exists() and bus_log.read_text().strip() else None,"private bus")
        env["DISPLAY"]=children.display("Xvfb",env,out);env["DISPLAY"]=children.display("Xephyr",env,out)
        env["JWM_SOCKET"]=str(path);wm=children.spawn([str(binary),"--backend","x11rb"],env,out/"jwm.log");report["wm_pid"]=wm.pid
        wait(lambda:query("get_execution_context").get("monitors"),"private JWM")
        client=children.spawn(["xmessage","-title","Appearance fixture","-buttons","OK:0","Private appearance settings test"],env,out/"client.log")
        def ready_window():
            result=subprocess.run(["xdotool","search","--onlyvisible","--name","^Appearance fixture$"],env=env,capture_output=True,text=True,timeout=3)
            return result.stdout.splitlines()[0] if result.returncode==0 and result.stdout.strip() else None
        window=wait(ready_window,"native focus fixture")
        subprocess.run(["xdotool","windowactivate","--sync",window],env=env,check=True,timeout=5)
        wait(lambda:query("get_execution_context")["focus_token"],"native input focus")
        if args.textured_launcher:
            fixture.command(path,"togglefloating",{})
            subprocess.run(["xdotool","windowsize",window,"400","100"],env=env,check=True,timeout=5)
            subprocess.run(["xdotool","windowmove",window,"440","600"],env=env,check=True,timeout=5)
            # The rendered bands, not file creation, establish a valid fixture.
            def visible_wallpaper():
                png=out/"pattern-desktop.png"
                subprocess.run(["import","-window","root",str(png)],env=env,check=True,capture_output=True,timeout=5)
                row=subprocess.check_output(["convert",str(png),"-crop","800x1+240+300","-depth","8","RGB:-"],env=env,timeout=5)
                if len(row)!=800*3:
                    return False
                counts=[0]*len(palette)
                for index in range(0,len(row),3):
                    rgb=row[index:index+3]
                    distances=[sum((a-b)**2 for a,b in zip(rgb,color)) for color in palette]
                    nearest=min(range(len(palette)),key=distances.__getitem__)
                    if distances[nearest] < 24**2:
                        counts[nearest]+=1
                if min(counts)<60:
                    return False
                report["wallpaper_band_pixels"]=counts
                return True
            wait(visible_wallpaper,"presented synthetic wallpaper bands")
        time.sleep(max(0,min(args.startup_settle_ms,5000))/1000)
        if args.probe_volume_keyboard:
            from PIL import Image
            import csv
            import io

            def read_audio():
                denied = audio / "denied.log"
                if denied.exists():
                    raise AssertionError("unexpected mock audio command: " + denied.read_text().strip())
                return json.loads((audio / "state.json").read_text())

            def focus_witness(name):
                capture(name)
                with Image.open(out / (name + ".png")) as shot:
                    img = shot.convert("RGB")
                assert img.size == (1280, 800), img.size
                rgb = img.load()
                # Candidate selected line uses an optically saturated blue.
                # Search only the panel interior, away from text and scrollbar.
                votes = {y: sum(b >= 92 and b - r >= 49 and b - g >= 25 and r <= 51
                                for r, g, b in (rgb[x, y] for x in range(720, 1000)))
                         for y in range(66, 404)}
                max_votes = max(votes.values())
                rows = [y for y, value in votes.items() if value >= max(210, max_votes * .95)]
                if max_votes < 210 or not rows or rows[-1] - rows[0] > 28:
                    return {"votes": max_votes, "band": None, "valid": False}
                mid = (rows[0] + rows[-1]) // 2
                focused_crop = out / (name + "-ocr.png")
                img.crop((236, max(0, mid-10), 630, mid+11)).resize((1182, 63)).save(focused_crop)
                read = subprocess.check_output(["tesseract", str(focused_crop), "stdout", "--psm", "7", "tsv"],
                                               env=env, stderr=subprocess.DEVNULL, text=True, timeout=6)
                words = [row["text"] for row in csv.DictReader(io.StringIO(read), delimiter="\t")
                         if row.get("text")]
                return {"votes": max_votes, "band": [rows[0], rows[-1]], "words": words,
                        "valid": any(word.casefold().strip(":.") == "volume" for word in words)}

            assert read_audio() == {"level": 35, "muted": False, "writes": []}
            fixture.command(path, "set_config", {"key": "appearance.ui_theme", "value": "glass-dark"})
            wait(lambda: query("get_ui_theme")["theme"] == "glass-dark", "live Dark theme")
            key("alt+F10")
            wait(lambda: query("get_system_ui")["kind"] == "control_center", "live control center")
            report["volume_focus_attempts"] = []
            for step in range(32):
                row = focus_witness(f"seek-{step:02}")
                report["volume_focus_attempts"].append(row)
                if row["valid"]:
                    break
                key("Down")
            else:
                raise AssertionError("no labeled Volume row under the visible highlight")
            assert not read_audio()["writes"], "keyboard navigation touched an audio setting"
            key("Right")
            wait(lambda: read_audio()["level"] == 40, "Right advanced 35 to 40")
            capture("right-40")
            key("Left")
            wait(lambda: read_audio()["level"] == 35, "Left restored 35")
            capture("left-35")
            assert read_audio()["writes"] == [["volume", 40], ["volume", 35]]
            assert not (audio / "denied.log").exists()
            assert focus_witness("restored-volume")["valid"]
            report["audio"] = read_audio()
            key("Escape")
            wait(lambda: not query("get_system_ui")["active"], "closed after keyboard adjustment")
            report["status"] = "volume_keyboard_confirmed"
            return
        if args.probe_control_center_contrast:
            assert args.textured_launcher, "need painted synthetic background bands"
            captions = ("glass", "glass-dark", "paper")
            for theme in captions:
                fixture.command(path, "set_config", {"key": "appearance.ui_theme", "value": theme})
                wait(lambda: query("get_ui_theme")["theme"] == theme, theme + " theme")
                key("alt+F10")
                wait(lambda: query("get_system_ui")["kind"] == "control_center", "live control center")
                capture(theme + "-overview")
                key("Down")
                capture(theme + "-keyboard-focus")
                key("Up")
                capture(theme + "-focus-restored")
                from PIL import Image
                def strong_delta(first, second):
                    with Image.open(out / (theme + "-" + first + ".png")) as left, Image.open(out / (theme + "-" + second + ".png")) as right:
                        assert left.size == right.size
                        width, height = left.size
                        bounds = (width // 8, height // 8, width * 7 // 8, height * 7 // 8)
                        rgb1 = left.convert("RGB").crop(bounds)
                        rgb2 = right.convert("RGB").crop(bounds)
                        points = [(index % rgb1.width + bounds[0], index // rgb1.width + bounds[1])
                                  for index, (x, y) in enumerate(zip(rgb1.getdata(), rgb2.getdata(), strict=True))
                                  if sum(abs(a - b) for a, b in zip(x, y, strict=True)) >= 36]
                        return {"count": len(points),
                                "bbox": ([min(x for x, _ in points), min(y for _, y in points),
                                          max(x for x, _ in points), max(y for _, y in points)]
                                         if points else None)}
                moved = strong_delta("overview", "keyboard-focus")
                restored = strong_delta("overview", "focus-restored")
                report.setdefault("keyboard_observations", {})[theme] = {"moved": moved, "restored": restored}
                assert moved["count"] > 0, (theme, "no visible keyboard selection change")
                assert restored["count"] < moved["count"], (theme, "selection reversal not visible")
                key("Escape")
                wait(lambda: not query("get_system_ui")["active"], "closed after capture")
            report.update(status="native_contrast_frames_captured", themes=captions,
                          evidence="raw software-native X11 pixels; inspect visual contrast separately")
            return
        baseline=query("get_config");disk=config.read_text();original_tokens=query("get_ui_theme")["tokens"]
        def owned_trace():
            leaf=f"jwm-logs-{os.geteuid()}"
            stem=f"jwm_jwm_bar_global_*_p{wm.pid}"
            for directory in (Path("/var/tmp")/leaf,Path(tempfile.gettempdir())/leaf):
                hits=sorted(
                    (p for pattern in (stem+".log",stem+"_*.log") for p in directory.glob(pattern)
                     if p.is_file() and not p.is_symlink()),
                    key=lambda p:p.stat().st_mtime_ns,
                    reverse=True,
                )
                if hits:
                    return hits[0]
            return None
        if args.probe_brightness:
            trace = wait(owned_trace, "owned renderer log for brightness")
            pattern = re.compile(r"brightness_track x=([0-9.]+) w=([0-9.]+) y=([0-9.]+) h=([0-9.]+) level=(\d+) pressed=(true|false)")
            def bounds(level, pressed):
                candidates = [p for p in pattern.findall(trace.read_text())
                              if int(p[4]) == level and (p[5] == "true") == pressed]
                return tuple(map(float, candidates[-1][:4])) if candidates else None
            volume_pattern = re.compile(
                r"volume_grip .*?track_x=([0-9.]+) track_w=([0-9.]+) row_y=([0-9.]+) row_h=([0-9.]+) level=35 pressed=false")
            def volume_bounds(offset):
                with trace.open() as log:
                    log.seek(offset)
                    matches = volume_pattern.findall(log.read())
                return tuple(map(float, matches[-1])) if matches else None
            def brightness_state():
                return json.loads((brightness / "state.json").read_text())
            def audio_state():
                return json.loads((audio / "state.json").read_text())
            def pointer_track(rect, fraction, *args):
                x, w, y, h = rect
                subprocess.run(["xdotool", "mousemove", str(round(x + w * fraction)),
                                str(round(y + h * .5)), *args], env=env, check=True, timeout=5)
            fixture.command(path, "set_config", {"key": "appearance.ui_theme", "value": "glass"})
            wait(lambda: query("get_ui_theme")["theme"] == "glass", "glass theme")
            key("alt+F10")
            wait(lambda: query("get_system_ui")["kind"] == "control_center", "control center")
            for _ in range(15):
                if bounds(20, False):
                    break
                key("Down")
            wait(lambda: bounds(20, False), "painted native brightness row")
            time.sleep(.6)
            untouched = brightness_state()
            initial_audio = audio_state()
            assert untouched == {"raw": 3, "writes": []}, untouched
            assert initial_audio == {"level": 35, "muted": False, "writes": []}, initial_audio
            pointer_track(bounds(20, False), .54, "mousedown", "1")
            wait(lambda: brightness_state()["raw"] == 8, "brightness press wrote raw 8/15")
            held = wait(lambda: bounds(53, True), "53 percent receipt after quantized press")
            pointer_track(held, .79)
            wait(lambda: brightness_state()["raw"] == 12, "brightness drag wrote raw 12/15")
            wait(lambda: bounds(80, True), "80 percent receipt after quantized drag")
            before_release = brightness_state()
            release_offset = trace.stat().st_size
            subprocess.run(["xdotool", "mouseup", "1"], env=env, check=True, timeout=5)
            wait(lambda: bounds(80, False), "brightness pointer released")
            assert brightness_state() == before_release
            assert audio_state() == initial_audio, audio_state()
            volume_rect = wait(lambda: volume_bounds(release_offset), "volume visible during brightness release")
            capture("brightness-x11-released")
            painted = out / "brightness-x11-released.png"
            brightness_rect = bounds(80, False)
            assert volume_rect[2] + volume_rect[3] * .5 < brightness_rect[2] + brightness_rect[3] * .5
            def sample(rect, fraction):
                tx, tw, ry, rh = rect
                center_y = round(ry + rh * .5)
                left = round(tx + tw * fraction)
                raw = subprocess.check_output(
                    ["convert", str(painted), "-crop", f"16x1+{left}+{center_y}",
                     "+repage", "-depth", "8", "rgb:-"], env=env, timeout=5)
                assert len(raw) == 48, len(raw)
                return [list(raw[i::3]) for i in range(3)]
            def validated_rail(rect, fractions):
                fill, empty = (sample(rect, part) for part in fractions)
                assert all(max(channel) - min(channel) <= 5 for channel in fill), fill
                assert all(max(channel) - min(channel) <= 5 for channel in empty), empty
                assert sum(abs(a[0] - b[0]) for a, b in zip(fill, empty, strict=True)) >= 25
                return {"filled": [c[0] for c in fill], "empty": [c[0] for c in empty]}
            report.update(status="native_dual_glass_sliders_verified", backlight=before_release,
                          audio=audio_state(), brightness_rail=validated_rail(brightness_rect, (.35, .87)),
                          volume_rail=validated_rail(volume_rect, (.13, .65)),
                          physical_backlight=False)
            # With motion off, keep direct geometry and release semantics.
            # Fresh trace offsets cannot match an earlier pressed frame.
            fixture.command(path, "set_config", {"key": "animation.enabled", "value": False})
            grip_pattern = re.compile(
                r"brightness_grip x=-?[\d.]+ y=-?[\d.]+ w=([\d.]+) h=([\d.]+) "
                r"track_x=-?[\d.]+ track_w=[\d.]+ row_y=-?[\d.]+ row_h=[\d.]+ "
                r"level=(\d+) pressed=(true|false)")
            def grip_size(offset, level, held):
                with trace.open() as log:
                    log.seek(offset)
                    matches = grip_pattern.findall(log.read())
                return next(((float(w), float(h)) for w, h, value, pressed in reversed(matches)
                             if int(value) == level and (pressed == "true") == held), None)
            reduced_offset = trace.stat().st_size
            pointer_track(brightness_rect, .54, "mousedown", "1")
            try:
                reduced_held = wait(lambda: grip_size(reduced_offset, 53, True),
                                    "reduced-motion brightness grip pressed")
                assert reduced_held == (10.0, 10.0), reduced_held
                target = wait(lambda: bounds(53, True), "reduced-motion brightness track")
                pointer_track(target, .79)
                wait(lambda: brightness_state()["raw"] == 12, "reduced-motion brightness reads 12/15")
                wait(lambda: grip_size(reduced_offset, 80, True), "reduced-motion brightness at 80")
                reduced_device = brightness_state()
                assert reduced_device["writes"][len(before_release["writes"]):] == [
                    {"device": "jwm_fixture_panel", "raw": 8},
                    {"device": "jwm_fixture_panel", "raw": 12},
                ], reduced_device
            finally:
                released_offset = trace.stat().st_size
                subprocess.run(["xdotool", "mouseup", "1"], env=env, check=True, timeout=5)
            reduced_released = wait(lambda: grip_size(released_offset, 80, False),
                                    "reduced-motion brightness grip released")
            assert reduced_released == (12.0, 12.0), reduced_released
            assert brightness_state() == reduced_device and audio_state() == initial_audio
            report["reduced_motion"] = {"pressed_px": reduced_held, "released_px": reduced_released,
                                        "release_writes": 0, "device": reduced_device}
            before_release = reduced_device
            # Non-Glass keeps the useful plain-text rows, not a lens with
            # stale samples. Changing theme must not change either device.
            key("Escape")
            wait(lambda: not query("get_system_ui")["active"], "glass panel closed")
            changed_at = trace.stat().st_size
            fixture.command(path, "set_config", {"key": "appearance.ui_theme", "value": "paper"})
            wait(lambda: query("get_ui_theme")["theme"] == "paper", "paper theme")
            key("alt+F10")
            wait(lambda: query("get_system_ui")["kind"] == "control_center", "paper control center")
            for _ in range(14):
                key("Down")
            time.sleep(.5)
            capture("brightness-paper-fallback")
            with trace.open() as log:
                log.seek(changed_at)
                paper = log.read()
            assert "draw_end " in paper, "paper panel did not paint"
            assert not re.search(r"(?:volume_grip|brightness_grip|brightness_track) ", paper), paper[-2000:]
            assert brightness_state() == before_release and audio_state() == initial_audio
            assert not (audio / "denied.log").exists(), "fixture attempted a real audio fallback"
            report["paper"] = {"native_frame": True, "glass_slider_traces": 0,
                               "device_state_unchanged": True}
            return
        if args.probe_volume_grip:
            render_trace = wait(owned_trace, "fixture's owned renderer log")
            number = r"(-?[0-9.]+)"
            fields = ("x", "y", "w", "h", "track_x", "track_w", "row_y", "row_h")
            pattern = re.compile("volume_grip " + " ".join(f"{name}={number}" for name in fields)
                                 + r" level=(\d+) pressed=(true|false)")
            def grips(offset=0):
                with render_trace.open() as log:
                    log.seek(offset)
                    return [dict(zip(fields, map(float, parts[:-2]), strict=True),
                                 level=int(parts[-2]), pressed=parts[-1] == "true")
                            for parts in pattern.findall(log.read())]
            def audio_state():
                return json.loads((audio / "state.json").read_text())
            def point(grip, ratio):
                return (round(grip["track_x"] + ratio * grip["track_w"]),
                        round(grip["row_y"] + 0.5 * grip["row_h"]))
            def pointer(g, ratio, *event):
                x, y = point(g, ratio)
                subprocess.run(["xdotool", "mousemove", str(x), str(y), *event],
                               env=env, check=True, timeout=5)
            def current_grip(offset, pressed, level=None):
                return next((g for g in reversed(grips(offset))
                             if g["pressed"] == pressed and (level is None or g["level"] == level)), None)
            def near_state(level, muted):
                state = audio_state()
                return state if abs(state["level"] - level) <= 3 and state["muted"] == muted else None

            fixture.command(path, "set_config", {"key": "appearance.ui_theme", "value": "glass"})
            wait(lambda: query("get_ui_theme")["theme"] == "glass", "glass theme")
            opening = render_trace.stat().st_size
            key("alt+F10")
            wait(lambda: query("get_system_ui")["kind"] == "control_center", "control center")
            initial = None
            for downs in range(40):
                initial = current_grip(opening, False, 0)
                if initial:
                    break
                key("Down")
            assert initial, "never drew the muted Volume row"
            assert audio_state() == {"level": 35, "muted": True, "writes": []}
            capture("volume-glass-idle")

            onset = render_trace.stat().st_size
            pointer(initial, 0.24, "mousedown", "1")
            held = wait(lambda: current_grip(onset, True), "pressed grip")
            assert held["w"] == 10.0 and initial["w"] == 12.0, (held, initial)
            wait(lambda: near_state(24, False), "track press seeks and unmutes")
            capture("volume-glass-held")
            onset = render_trace.stat().st_size
            pointer(held, 0.72)
            applied = wait(lambda: near_state(72, False), "drag reaches final applied level")
            moved = wait(lambda: current_grip(onset, True, applied["level"]), "drawn drag level")
            assert moved["x"] > held["x"]
            onset = render_trace.stat().st_size
            subprocess.run(["xdotool", "mouseup", "1"], env=env, check=True, timeout=5)
            released = wait(lambda: current_grip(onset, False, applied["level"]), "released grip")
            assert released["w"] == 12.0
            capture("volume-glass-released")
            if args.require_volume_rail_pixels:
                target = out / "volume-glass-released.png"
                width = 32
                y = round(released["row_y"] + released["row_h"] * 0.5)
                def rail_strip(ratio):
                    x = round(released["track_x"] + ratio * released["track_w"])
                    raw = subprocess.check_output(
                        ["convert", str(target), "-crop", f"{width}x1+{x}+{y}",
                         "+repage", "-depth", "8", "rgb:-"], env=env, timeout=5)
                    assert len(raw) == 3 * width, len(raw)
                    channels = [raw[i::3] for i in range(3)]
                    center = [sorted(channel)[width // 2] for channel in channels]
                    # The solid central segment should not contain the old
                    # block/dither ink or stray samples from the HUD texture.
                    span = [max(channel) - min(channel) for channel in channels]
                    return {"median_rgb": center, "channel_spread": span}
                filled = rail_strip(.30)
                empty = rail_strip(.82)
                report["rail_pixels"] = {"filled": filled, "empty": empty}
                assert max(filled["channel_spread"] + empty["channel_spread"]) <= 22, report["rail_pixels"]
                assert sum(abs(x-y) for x, y in zip(filled["median_rgb"], empty["median_rgb"])) >= 18
            assert audio_state() == applied, "release issued an extra audio write"

            pointer(released, 0.48, "click", "2")
            middle = wait(lambda: near_state(applied["level"], True), "middle click mutes without seek")
            assert middle["level"] == applied["level"]
            assert middle["writes"][len(applied["writes"]):] == [["mute", True]], middle
            pointer(released, -16.0 / released["track_w"], "click", "1")
            outside = wait(lambda: near_state(applied["level"], False), "outside-track row click unmutes")
            assert outside["level"] == applied["level"]
            assert outside["writes"][len(middle["writes"]):] == [["mute", False]], outside

            fixture.command(path, "set_config", {"key": "animation.enabled", "value": False})
            onset = render_trace.stat().st_size
            pointer(released, 0.58, "mousedown", "1")
            reduced = wait(lambda: current_grip(onset, True), "reduced-motion pressed grip")
            assert reduced["w"] == 10
            reduced_state = wait(lambda: near_state(58, False), "reduced-motion audio read-back")
            onset = render_trace.stat().st_size
            subprocess.run(["xdotool", "mouseup", "1"], env=env, check=True, timeout=5)
            wait(lambda: current_grip(onset, False, reduced_state["level"]), "reduced-motion released grip")
            assert audio_state() == reduced_state
            key("Escape")
            start = render_trace.stat().st_size
            fixture.command(path, "set_config", {"key": "appearance.ui_theme", "value": "paper"})
            wait(lambda: query("get_ui_theme")["theme"] == "paper", "paper theme")
            key("alt+F10")
            wait(lambda: query("get_system_ui")["kind"] == "control_center", "paper control center")
            for _ in range(downs):
                key("Down")
            capture("volume-paper-fallback")
            assert not grips(start), "flat theme drew a glass grip"
            assert audio_state() == reduced_state
            assert not (audio / "denied.log").exists(), "fixture attempted a real audio fallback"
            report.update(status="native_volume_grip_verified", volume=reduced_state,
                          initial=initial, held=held, released=released, physical_display=False)
            return
        if args.probe_dnd_switch:
            render_trace=wait(owned_trace,"fixture's owned renderer log")
            fixture.command(path,"set_config",{"key":"appearance.ui_theme","value":"glass"})
            wait(lambda:query("get_ui_theme")["theme"]=="glass","glass theme")
            state=re.compile(r"dnd_switch on=(true|false) x=([0-9.]+) y=([0-9.]+) w=([0-9.]+) h=([0-9.]+) progress=([0-9.]+)")
            def samples(offset):
                with render_trace.open() as log:
                    log.seek(offset)
                    return [(on=="true",*map(float,coords)) for on,*coords in state.findall(log.read())]
            def probe_notification(label, suppressed):
                title = "Private Glass DND fixture: " + label
                posted = fixture.command(path, "notify", {
                    "title": title, "body": "Synthetic normal notification",
                    "urgency": 1, "timeout_ms": 1200,
                })["data"]["id"]
                try:
                    def lookup():
                        state = query("get_notifications")
                        assert state["do_not_disturb"] == suppressed, state
                        return next((item for item in state["notifications"]
                                     if item["id"] == posted), None)
                    item = wait(lookup, "retained notification with glass DND state")
                    assert item["summary"] == title and item["suppressed"] == suppressed, item
                    return {"retained": True, "suppressed": item["suppressed"]}
                finally:
                    fixture.command(path, "close_notification", {"id": posted})

            from PIL import Image
            import csv
            import io

            def measure_gap(name, geom):
                _, x, y, _, h, _ = geom
                with Image.open(out / (name + ".png")) as panel:
                    assert panel.size == (800,600), panel.size
                    # The 18-point label is wider and taller than its track.
                    # Include the whole visible row rather than a fixed crop
                    # measured back from the switch, which cut the leading D.
                    left = 34
                    pad = 6 if args.dnd_font_size == 18 else 3
                    crop = panel.crop((left, int(y)-pad, round(x)-4, int(y+h)+pad))
                    prepared = crop.resize((crop.width*3, crop.height*3))
                    path = out / (name + "-ocr.png")
                    prepared.save(path)
                tsv = subprocess.check_output(["tesseract", str(path), "stdout", "--psm", "7", "tsv"],
                                              env=env, stderr=subprocess.DEVNULL, text=True, timeout=8)
                words = [row for row in csv.DictReader(io.StringIO(tsv), delimiter="\t") if row["text"]]
                line = " ".join(row["text"] for row in words)
                assert re.search(r"\bDo\s+Not\s+Disturb\b", line, re.I), (name, line)
                right = left + max(int(row["left"])+int(row["width"]) for row in words) / 3
                gap = x - right
                assert 6 <= gap <= 32, (name, gap, line)
                return gap

            font = f"Sans {args.dnd_font_size}"
            fixture.command(path,"set_config",{"key":"appearance.system_ui_font","value":font})
            wait(lambda:query("get_config")["system_ui_font"]==font,"font configuration")
            report["font"]=font
            report["switch"]=[]
            original=query("get_dnd")["enabled"]
            for motion in (True,False):
                fixture.command(path,"set_config",{"key":"animation.enabled","value":motion})
                opening=render_trace.stat().st_size
                key("alt+F10")
                wait(lambda:query("get_system_ui")["kind"]=="control_center","control center")
                start=wait(lambda:next((r for r in reversed(samples(opening)) if r[0]==original and r[-1]==float(original)),None),"painted initial DND switch")
                capture(f"dnd-before-{motion}")
                start = next(r for r in reversed(samples(opening)) if r[0] == original and r[-1] == float(original))
                off_gap = measure_gap(f"dnd-before-{motion}", start)
                onset=render_trace.stat().st_size
                _,x,y,w,h,_=start
                subprocess.run(["xdotool","mousemove",str(round(x+w/2)),str(round(y+h/2)),"click","1"],env=env,check=True,timeout=5)
                wait(lambda:query("get_dnd")["enabled"]!=original,"authoritative DND toggle")
                wait(lambda:any(r[0]!=original and r[-1]==float(not original) for r in samples(onset)),"thumb reaches opposite side")
                transitions=[r[-1] for r in samples(onset) if r[0]!=original]
                assert bool(any(0<p<1 for p in transitions))==motion,transitions
                capture(f"dnd-after-{motion}")
                enabled = next(r for r in reversed(samples(onset)) if r[0] != original and r[-1] == float(not original))
                on_gap = measure_gap(f"dnd-after-{motion}", enabled)
                assert abs(enabled[1] - start[1]) <= 1, (start, enabled)
                clicked = probe_notification(f"pointer/{motion}", not original)
                key("Return")  # Same selected row, now by keyboard.
                wait(lambda:query("get_dnd")["enabled"]==original,"keyboard restores DND state")
                restored = probe_notification(f"keyboard/{motion}", original)
                key("Escape")
                wait(lambda:not query("get_system_ui")["active"],"control center Escape")
                report["switch"].append(dict(motion=motion,before=original,samples=transitions,
                                             pointer_notification=clicked,
                                             keyboard_notification=restored,
                                             label_gaps_px=[off_gap,on_gap], track_x=[start[1],enabled[1]],
                                             scroll_y=[start[2],enabled[2]]))
            fixture.command(path,"set_config",{"key":"appearance.ui_theme","value":"paper"})
            wait(lambda:query("get_ui_theme")["theme"]=="paper","paper fallback")
            opening=render_trace.stat().st_size
            key("alt+F10")
            wait(lambda:query("get_system_ui")["kind"]=="control_center","paper control center")
            capture("dnd-paper")
            assert not samples(opening), "Paper should not draw the Glass switch"
            assert query("get_dnd")["enabled"] == original
            key("Escape")
            wait(lambda:not query("get_system_ui")["active"],"paper Escape")
            report.update(status="native_dnd_switch_verified",physical_display=False,paper_has_no_glass_switch=True)
            return
        if args.probe_toolbar_glass:
            render_trace=wait(owned_trace,"fixture's owned renderer log")
            geometry=re.compile(r"toolbar_button index=(\d+) active=(true|false) enabled=(true|false) x=([0-9.]+) y=([0-9.]+) w=([0-9.]+) h=([0-9.]+)")
            optics=re.compile(r"toolbar_lens index=(\d+) active=(true|false)")
            def trace_from(offset):
                with render_trace.open() as log:
                    log.seek(offset)
                    return log.read()
            report["toolbar"]=[]
            for theme in ("glass","paper"):
                fixture.command(path,"set_config",{"key":"appearance.ui_theme","value":theme})
                wait(lambda:query("get_ui_theme")["theme"]==theme,"fixture theme")
                opening=render_trace.stat().st_size
                key("Print")
                key("g")
                subprocess.run(["xdotool","mousemove","290","180","mousedown","1"],env=env,check=True,timeout=5)
                try:
                    subprocess.run(["xdotool","mousemove","970","460"],env=env,check=True,timeout=5)
                    time.sleep(.12)
                finally:
                    subprocess.run(["xdotool","mouseup","1"],env=env,check=True,timeout=5)
                key("a")  # Select the Arrow tool without drawing or saving.
                def buttons():
                    data=geometry.findall(trace_from(opening))
                    if any(b[1]=="true" for b in data) and any(b[1]=="false" and b[2]=="true" for b in data):
                        return dict((row[0],row) for row in data)
                    return None
                placed=wait(buttons,"selected toolbar button and enabled hover target")
                active=next(i for i,row in placed.items() if row[1]=="true")
                target=next(row for row in placed.values() if row[1]=="false" and row[2]=="true")
                _,_,_,x,y,w,h=target
                capture(theme+"-toolbar-selected")
                onset=render_trace.stat().st_size
                subprocess.run(["xdotool","mousemove",str(round(float(x)+float(w)/2)),str(round(float(y)+float(h)/2))],env=env,check=True,timeout=5)
                if theme=="glass":
                    wait(lambda:(target[0],"false") in optics.findall(trace_from(onset)),"hovered glass toolbar lens")
                    assert (active,"true") in optics.findall(trace_from(opening))
                else:
                    wait(lambda:bool(geometry.findall(trace_from(onset))),"Paper toolbar repaints after hover")
                    assert not optics.findall(trace_from(opening)),"Paper must not draw a lens"
                capture(theme+"-toolbar-hover")
                report["toolbar"].append(dict(theme=theme,active=active,hover=target[0]))
                key("Escape")
            assert config.read_text()==disk,"fixture toolbar settings wrote config"
            report.update(status="native_toolbar_optics_verified",physical_display=False)
            return
        if args.probe_scroll_press:
            fixture.command(path,"set_config",{"key":"appearance.ui_theme","value":"glass"})
            wait(lambda:query("get_ui_theme")["theme"]=="glass","glass theme")
            # flexi_logger sends DEBUG to its PID-scoped file, not the
            # Info-only stdout captured by Children.spawn.
            render_trace=wait(owned_trace,"fixture's owned renderer log")
            trace=render_trace
            fields=re.compile(r"scroll_thumb x=([\d.]+) y=([\d.]+) w=([\d.]+) h=([\d.]+) pressure=([\d.]+) inset=([\d.]+) pressed=(true|false) motion=(true|false)")
            def records(offset):
                with trace.open() as log:
                    log.seek(offset)
                    return [(*map(float,row[:6]),row[6]=="true",row[7]=="true") for row in fields.findall(log.read())]
            report["trials"]=[]
            for motion in (True,False):
                fixture.command(path,"set_config",{"key":"animation.enabled","value":motion})
                opening=trace.stat().st_size
                key("alt+r");wait(lambda:query("get_system_ui")["kind"]=="launcher","real launcher")
                for letter in "liquid":
                    key(letter)
                capture(f"before-{motion}")
                rest=wait(lambda:next((r for r in reversed(records(opening)) if not r[6] and r[7]==motion and r[4]==0),None),"painted scrollbar at rest")
                left,top,width,height,*_=rest
                press_log=trace.stat().st_size
                subprocess.run(["xdotool","mousemove",str(round(left+width/2)),str(round(top+height/2)),"mousedown","1"],env=env,check=True,timeout=5)
                try:
                    held=wait(lambda:next((r for r in records(press_log) if r[6] and r[4]==1 and r[7]==motion),None),"held scrollbar reached target")
                    capture(f"held-{motion}")
                finally:
                    release_log=trace.stat().st_size
                    subprocess.run(["xdotool","mouseup","1"],env=env,check=True,timeout=5)
                settled=wait(lambda:next((r for r in records(release_log) if not r[6] and r[4]==0 and r[7]==motion),None),"released scrollbar returned to rest")
                capture(f"settled-{motion}")
                during_press=[r for r in records(press_log) if r[6]]
                during_release=[r for r in records(release_log) if not r[6]]
                if motion:
                    assert held[5]>0 and any(0<r[4]<1 for r in during_press),during_press
                    assert any(0<r[4]<1 for r in during_release),during_release
                else:
                    assert all(r[4]==1 and r[5]==0 for r in during_press),during_press
                    assert all(r[4]==0 and r[5]==0 for r in during_release),during_release
                assert settled[5]==0 and query("get_system_ui")["kind"]=="launcher"
                report["trials"].append(dict(motion=motion,rest=rest,held=held,settled=settled,
                                              press_samples=len(during_press),release_samples=len(during_release)))
                key("Escape");wait(lambda:not query("get_system_ui")["active"],"launcher Escape")
            assert config.read_text()==disk,"temporary motion controls wrote config"
            report.update(status="native_scroll_press_verified",physical_display=False)
            return
        if args.probe_launcher_glass:
            samples=[]
            for theme in ("glass","glass-dark","paper"):
                fixture.command(path,"set_config",{"key":"appearance.ui_theme","value":theme})
                wait(lambda:query("get_ui_theme")["theme"]==theme,"fixture theme")
                key("alt+r");wait(lambda:query("get_system_ui")["kind"]=="launcher","real launcher")
                for letter in "Liquid":
                    key(letter.lower())
                key("Home")
                capture(theme+"-first-row")
                key("Down")
                capture(theme+"-second-row")
                assert query("get_system_ui")["kind"]=="launcher"
                key("Escape");wait(lambda:not query("get_system_ui")["active"],"launcher Escape")
                samples.append(theme)
            assert config.read_text()==disk,"fixture theme preview wrote config"
            report.update(status="launcher_pixels_captured",themes=samples,physical_display=False,
                          coverage="owned X11 real launcher, keyboard and Escape; image evidence for visual review")
            return
        if args.probe_compact_panel_cost:
            assert args.damage_driver is not None
            driver=args.damage_driver.resolve(strict=True)
            log=out/"damage-driver.log"
            pump=children.spawn([str(driver)],env,log)
            wait(lambda:log.exists() and "damage=1" in log.read_text(),"independent XDamage fixture")
            report["mode"]="X11 GLX software; CPU only; identically sized repeating damage outside the panel"
            frames,warmup=60,15
            result=[]
            order=[("glass",False),("glass",True),("paper",False),("paper",True)]
            if args.perf_order=="reverse":
                order.reverse()
            for theme,panel in order:
                fixture.command(path,"set_config",{"key":"appearance.ui_theme","value":theme})
                wait(lambda:query("get_ui_theme")["theme"]==theme,"benchmark theme")
                assert not query("get_system_ui")["active"]
                if panel:
                    fixture.command(path,"control_center",{})
                    wait(lambda:query("get_system_ui")["kind"]=="control_center","benchmark panel")
                subprocess.run(["xdotool","mousemove","8","577"],env=env,check=True,timeout=5)
                capture(theme+("-open" if panel else "-closed"))
                fixture.command(path,"benchmark",{"action":"start","frames":frames,"warmup":warmup})
                try:
                    raw=None
                    for i in range(100):
                        assert pump.poll() is None, log.read_text()
                        time.sleep(.12)
                        try:
                            raw=query("benchmark_report")
                        except RuntimeError as error:
                            if "not complete" not in str(error):
                                raise
                            continue
                        if raw:
                            break
                    assert raw is not None, (theme,panel,"benchmark timed out")
                    assert raw["frame_time"]["count"]==frames, raw["frame_time"]
                    assert raw["zones"]["overlays"]["count"]==frames, raw["zones"]
                    assert raw["cadence"]["measurement_kind"]=="x11_swap_return" and raw["cadence"]["count"]==frames-1, raw["cadence"]
                    assert query("get_system_ui")["active"]==panel
                    result.append({"theme":theme,"panel_open":panel,"report":raw})
                finally:
                    if not raw:
                        fixture.command(path,"benchmark",{"action":"stop"},expect=False)
                if panel:
                    key("Escape");wait(lambda:not query("get_system_ui")["active"],"settled closed panel")
            report.update(status="compact_panel_cost_measured",physical_display=False,measurements=result)
            return
        if args.probe_initial:
            before=query("get_metrics")
            if args.probe_entry=="hotkey":open_theme()
            else:
                fixture.command(path,"control_center",{})
                wait(lambda:query("get_system_ui")["kind"]=="control_center","RPC Hub")
                key("t");wait(lambda:query("get_system_ui")["kind"]=="theme_picker","Theme after real modal key")
            report["entry_source"]=args.probe_entry
            report["startup_settle_ms"]=args.startup_settle_ms
            start=time.monotonic();timeline=[]
            targets=(max(0,min(args.probe_target_seconds,5)),) if args.probe_target_seconds is not None else (.1,.6,1.5)
            for target in targets:
                time.sleep(max(0,target-(time.monotonic()-start)))
                if args.probe_capture_first:
                    subprocess.run(["import","-window","root",str(out/("initial-"+str(target)+".png"))],env=env,check=True,capture_output=True,timeout=5)
                sample={"target_seconds":target,"elapsed_seconds":time.monotonic()-start,"capture_before_queries":args.probe_capture_first,"system_ui":query("get_system_ui"),"software_metrics":query("get_metrics"),"theme":query("get_ui_theme")}
                if not args.probe_capture_first:
                    subprocess.run(["import","-window","root",str(out/("initial-"+str(target)+".png"))],env=env,check=True,capture_output=True,timeout=5)
                timeline.append(sample)
            report.update(status="diagnostic_observed",before_metrics=before,timeline=timeline,measurement_kind="software_frame_counter_and_private_X11_capture_not_physical_latency")
            if args.probe_warm_reopen:
                time.sleep(1.5)
                key("Escape");wait(lambda:query("get_system_ui")["kind"]=="control_center","warm return Hub")
                key("Escape");wait(lambda:not query("get_system_ui")["active"],"warm close")
                report["warm_before_metrics"]=query("get_metrics")
                fixture.command(path,"control_center",{});wait(lambda:query("get_system_ui")["kind"]=="control_center","warm RPC Hub")
                key("t");wait(lambda:query("get_system_ui")["kind"]=="theme_picker","warm Theme")
                start_warm=time.monotonic();time.sleep(.6)
                subprocess.run(["import","-window","root",str(out/"warm-reopen-0.6.png")],env=env,check=True,capture_output=True,timeout=5)
                report["warm_after_metrics"]=query("get_metrics");report["warm_elapsed_seconds"]=time.monotonic()-start_warm
            return
        open_theme();capture("saved-global-defaults");choose(7);wait(lambda:query("get_config")["gap_px"]==4,"density preview")
        choose(12);wait(lambda:query("get_config")["system_ui_font"]=="Sans 18","font preview")
        choose(13);theme=wait(lambda:(j if (j:=query("get_ui_theme"))["surface_opacity"]<.9 else None),"surface preview")
        assert theme["scope"]=="preview" and theme["tokens"]["text"]==original_tokens["text"]
        assert config.read_text()==disk,"preview wrote the config file"
        capture("large-text-preview")
        key("Escape");wait(lambda:query("get_config")["system_ui_font"]==baseline["system_ui_font"],"cancel font rollback")
        assert query("get_config")["gap_px"]==baseline["gap_px"] and config.read_text()==disk
        key("Escape");report["steps"].append("multiple preset preview and Escape restore owned values without writing")
        open_theme();choose(9);choose(12);choose(16);choose(21)
        wait(lambda:not query("get_system_ui")["active"],"explicit Save")
        saved=query("get_config");assert saved["gap_px"]==12 and saved["status_bar_height"]==44 and saved["system_ui_font"]=="Sans 18" and not saved["animation_enabled"]
        assert abs(saved["ui_density"]-1.2)<1e-6
        written=config.read_text();assert "# retained personal configuration note" in written and re.search(r'system_ui_font\s*=\s*"Sans 18"',written)
        report["steps"].append("explicit Save persists density, font and motion atomically and retains comments")
        open_theme();choose(11)
        fixture.command(path,"set_config",{"key":"appearance.gap_px","value":31})
        key("Escape");wait(lambda:query("get_config")["gap_px"]==31,"newer revision retained")
        assert config.read_text()==written
        report["steps"].append("cancelling an invalidated preview preserves a newer IPC configuration revision")
        report["status"]="passed";report["saved_config"]={key:saved[key] for key in ("gap_px","status_bar_height","system_ui_font","animation_enabled","ui_surface_opacity","ui_density")}
    except Exception as error:
        report["error"]=str(error)
        if args.probe_volume_keyboard:
            for filename in ("state.json", "denied.log"):
                receipt = audio / filename
                if receipt.is_file():
                    shutil.copyfile(receipt, out / ("mock-audio-" + filename))
        try:
            report["ui_at_failure"]=query("get_system_ui")
            if not report["ui_at_failure"]["active"]:
                report["diagnostic_hub_command"]=fixture.command(path,"control_center",{},expect=False)
                report["ui_after_diagnostic_command"]=query("get_system_ui")
        except Exception as diagnostic:report["diagnostic_error"]=str(diagnostic)
        try:capture("failure")
        except Exception:pass
        raise
    finally:
        children.close()
        if render_trace is not None and render_trace.is_file():
            shutil.copyfile(render_trace,out/"render-trace.log")
        (out/"result.json").write_text(json.dumps(report,indent=2)+"\n")
        shutil.rmtree(private)


if __name__=="__main__":main()
