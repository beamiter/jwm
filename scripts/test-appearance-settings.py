#!/usr/bin/env python3
"""Real appearance preview/save/cancel on an isolated X11 desktop.
No existing desktop, user's config, credentials, or model is used.
"""
import argparse
import hashlib
import importlib.util
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import time

try:
    import tomllib
except ModuleNotFoundError:  # Python 3.10
    import tomli as tomllib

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
    parser.add_argument("--probe-warm-reopen",action="store_true")
    parser.add_argument("--font-dir",type=Path,action="append",default=[])
    args=parser.parse_args()
    binary=args.jwm.resolve(strict=True);out=args.evidence_dir.resolve();out.mkdir(parents=True,exist_ok=False)
    private=Path(tempfile.mkdtemp(prefix="jwm-appearance-"));children=fixture.Children()
    report={"status":"failed","scope":"isolated_x11_real_keyboard_ui","binary_sha256":hashlib.sha256(binary.read_bytes()).hexdigest(),"startup_settle_ms":args.startup_settle_ms,"steps":[]}
    env=fixture.isolated_environment()
    for key in list(env):
        if key.startswith(("EVA_", "ANTHROPIC_", "JTERM_")):
            env.pop(key)
    env["DBUS_SYSTEM_BUS_ADDRESS"]="unix:path="+str(private/"no-system-bus")
    for key,leaf in (("HOME","home"),("XDG_CONFIG_HOME","config"),("XDG_STATE_HOME","state"),("XDG_DATA_HOME","data"),("XDG_CACHE_HOME","cache"),("XDG_RUNTIME_DIR","runtime")):
        path=private/leaf;path.mkdir(mode=0o700);env[key]=str(path)
    env.update(LIBGL_ALWAYS_SOFTWARE="1",WINIT_UNIX_BACKEND="x11",JWM_COMPOSITOR_API="glx",RUST_LOG="warn",GTK_A11Y="none",GTK_USE_PORTAL="0")
    if args.trace_render:env["RUST_LOG"]="warn,ui_frame_trace=debug"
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
        client=children.spawn(["xmessage","-title","Appearance fixture","-buttons","OK:0","Private appearance settings test"],env,out/"client.log")
        def ready_window():
            result=subprocess.run(["xdotool","search","--onlyvisible","--name","^Appearance fixture$"],env=env,capture_output=True,text=True,timeout=3)
            return result.stdout.splitlines()[0] if result.returncode==0 and result.stdout.strip() else None
        window=wait(ready_window,"native focus fixture")
        subprocess.run(["xdotool","windowactivate","--sync",window],env=env,check=True,timeout=5)
        wait(lambda:query("get_execution_context")["focus_token"],"native input focus")
        time.sleep(max(0,min(args.startup_settle_ms,5000))/1000)
        active_config=query("get_config_status")
        report["config_path_identity"]={"matches_x11_fixture":active_config["path"]==str(config),"exists":active_config["exists"]}
        assert report["config_path_identity"]=={"matches_x11_fixture":True,"exists":True}, active_config
        baseline=query("get_config");disk=config.read_text();original_theme=query("get_ui_theme")
        original_tokens=original_theme["tokens"]
        assert original_theme["control_center_solid"] is False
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
        open_theme();capture("saved-global-defaults");choose("@density:compact");wait(lambda:query("get_config")["gap_px"]==4,"density preview")
        choose("@font:20");wait(lambda:query("get_config")["system_ui_font"]=="Sans 20","extra-large font preview")
        choose("@surface:0.85");theme=wait(lambda:(j if (j:=query("get_ui_theme"))["surface_opacity"]<.9 else None),"surface preview")
        assert theme["scope"]=="preview" and theme["tokens"]["text"]==original_tokens["text"]
        choose("@control-center:solid")
        solid=wait(lambda:(j if (j:=query("get_ui_theme"))["control_center_solid"] is True else None),
                   "solid control-center preview")
        assert solid["scope"]=="preview"
        assert all(solid[key]==theme[key] for key in ("theme","surface_opacity","density","font","tokens"))
        assert config.read_text()==disk,"preview wrote the config file"
        capture("extra-large-text-preview")
        key("Escape");wait(lambda:query("get_config")["system_ui_font"]==baseline["system_ui_font"],"cancel font rollback")
        assert query("get_config")["gap_px"]==baseline["gap_px"] and config.read_text()==disk
        assert query("get_ui_theme")["control_center_solid"] is False
        key("Escape");report["steps"].append("multiple preset preview and Escape restore owned values without writing")
        key("alt+r")
        wait(lambda:query("get_system_ui")["kind"]=="launcher", "settings launcher")
        subprocess.run(["xdotool","type","--clearmodifiers","--delay","35","settings: motion"],
                       env=env,check=True,timeout=5)
        key("Return")
        wait(lambda:query("get_ui_theme")["appearance_selection"]=="@motion:reduced",
             "launcher forwards the motion filter")
        key("Down")
        assert query("get_ui_theme")["appearance_selection"]=="@motion:normal"
        key("Down")
        assert query("get_ui_theme")["appearance_selection"]=="@motion:reduced"
        key("shift+space")
        wait(lambda:query("get_ui_theme")["scope"]=="preview","filtered keyboard preview")
        assert not query("get_config")["animation_enabled"] and config.read_text()==disk
        key("Escape")
        wait(lambda:query("get_system_ui")["kind"]=="control_center","return from search to Hub")
        key("Escape")
        wait(lambda:not query("get_system_ui")["active"],"close after launcher route")
        assert query("get_config")==baseline and config.read_text()==disk
        report["steps"].append("launcher forwards the motion filter, Shift+Space previews and Escape rolls back")
        open_theme()
        key(*"motion")
        focus_action("F6", None, "@motion:reduced")
        key("Return")
        wait(lambda:query("get_ui_theme")["scope"]=="preview", "motion preview before focus")
        key("Down")
        capture("focus-list")
        focus_action("F6", "revert", "@motion:normal")
        focus_action("Right", "keep", "@motion:normal")
        capture("focus-keep")
        focus_action("Tab", "save", "@motion:normal")
        focus_action("shift+Tab", "keep", "@motion:normal")
        focus_action("F6", None, "@motion:normal")
        focus_action("shift+F6", "save", "@motion:normal")
        assert not query("get_config")["animation_enabled"] and config.read_text() == disk
        key("z")
        assert query("get_ui_theme")["appearance_focus"] is None
        assert query("get_ui_theme")["appearance_selection"] is None
        capture("focus-empty-results")
        focus_action("F6", "revert", None)
        key("space")
        wait(lambda: query("get_system_ui")["kind"]=="control_center", "revert from empty results")
        key("Escape")
        wait(lambda:not query("get_system_ui")["active"],"close after footer revert")
        assert query("get_config")==baseline and config.read_text()==disk
        report["steps"].append("F6 cycles focus independently, typing resumes filtering and Space reverts even without results")
        open_theme();choose("@density:spacious");choose("@font:18");choose("@motion:reduced")
        choose("@control-center:solid");choose("@save")
        wait(lambda:not query("get_system_ui")["active"],"explicit Save")
        saved=query("get_config");assert saved["gap_px"]==12 and saved["status_bar_height"]==44 and saved["system_ui_font"]=="Sans 18" and not saved["animation_enabled"]
        assert abs(saved["ui_density"]-1.2)<1e-6
        written=config.read_text()
        on_disk=tomllib.loads(written)
        written_appearance=on_disk.get("appearance", {})
        persisted={
            "retained_comment": "# retained personal configuration note" in written,
            "system_ui_font": written_appearance.get("system_ui_font"),
            "gap_px": written_appearance.get("gap_px"),
            "status_bar_height": written_appearance.get("status_bar_height"),
            "ui_density": written_appearance.get("ui_density"),
            "control_center_solid": written_appearance.get("control_center_solid"),
            "animation_enabled": on_disk.get("animation", {}).get("enabled"),
        }
        report["save_file_receipt"]=persisted
        density=persisted["ui_density"]
        assert isinstance(density,float) and abs(density-1.2)<1e-6, persisted
        assert {key:value for key,value in persisted.items() if key!="ui_density"}=={
            "retained_comment": True, "system_ui_font": "Sans 18", "gap_px": 12,
            "status_bar_height": 44, "animation_enabled": False, "control_center_solid": True,
        }, persisted
        report["steps"].append("explicit Save persists density, font, motion and opaque Control Center atomically and retains comments")
        open_theme();choose("@control-center:theme")
        wait(lambda:query("get_ui_theme")["control_center_solid"] is False,"preview theme Control Center")
        assert config.read_text()==written
        key("Escape")
        wait(lambda:query("get_ui_theme")["control_center_solid"] is True,"cancel restores saved solid Control Center")
        key("Escape")
        wait(lambda:not query("get_system_ui")["active"],"exit Hub after rollback")
        report["steps"].append("theme-background preview cancels back to saved solid material without writing")
        search_baseline=query("get_config")
        search_disk=config.read_text()
        search_toml=tomllib.loads(search_disk)
        open_theme()
        key(*"motion")
        wait(lambda:query("get_ui_theme")["appearance_selection"]=="@motion:reduced",
             "motion query selects reduced motion")
        key("Down")
        wait(lambda:query("get_ui_theme")["appearance_selection"]=="@motion:normal",
             "filtered Down selects normal motion")
        key("ctrl+u")
        assert query("get_ui_theme")["appearance_selection"]=="@motion:normal", "clear lost current selection"
        # Moving past the motion provider proves the complete catalog is back.
        key("Down")
        assert query("get_ui_theme")["appearance_selection"]=="@effects:low"
        key(*"zzzznomatchingappearance")
        key("Return")
        assert query("get_system_ui")["kind"]=="theme_picker", "empty result Enter dismissed settings"
        assert query("get_config")==search_baseline, "empty result Enter changed configuration"
        assert config.read_text()==search_disk
        key("ctrl+u")
        key(*"compact")
        wait(lambda:query("get_ui_theme")["appearance_selection"]=="@density:compact",
             "compact query selects compact density")
        key("Return")
        wait(lambda:query("get_config")["gap_px"]==4, "filtered compact density preview")
        preview_config=query("get_config")
        assert config.read_text()==search_disk, "filtered preview persisted early"
        # Leave an unapplied font candidate under the cursor when saving.
        key("ctrl+u")
        key(*"font")
        key("Home")
        assert query("get_ui_theme")["appearance_selection"]=="@font:11"
        capture("filtered-preview")
        key("ctrl+s")
        wait(lambda:not query("get_system_ui")["active"], "Ctrl+S saves filtered preview")
        after_search=query("get_config")
        assert after_search==preview_config, "Ctrl+S applied an unpreviewed cursor candidate"
        assert after_search["system_ui_font"]==search_baseline["system_ui_font"]
        allowed={"gap_px","status_bar_height","status_bar_padding","ui_density"}
        assert {k:v for k,v in after_search.items() if k not in allowed}=={
            k:v for k,v in search_baseline.items() if k not in allowed
        }, "density search/save changed unrelated live settings"
        search_written=tomllib.loads(config.read_text())
        def unrelated_density_fields(document):
            return {section:({k:v for k,v in values.items() if k not in allowed}
                             if section=="appearance" else values)
                    for section,values in document.items()}
        assert unrelated_density_fields(search_written)==unrelated_density_fields(search_toml), "filtered Save changed unrelated persisted settings"
        assert inactive.read_bytes()==inactive_baseline, "filtered Save changed Wayland configuration"
        capture("filtered-density-saved")
        report["steps"].append("real keyboard filtering retains selection on clear, ignores empty Enter and Ctrl+S saves only the preview")
        written=config.read_text()
        # Stage normal motion, then highlight the unpreviewed Reduced row.
        open_theme()
        key(*"motion", "Down", "Return", "Up")
        wait(lambda:query("get_config")["animation_enabled"],"preview normal motion")
        time.sleep(.5)
        focus_action("F6", "revert", "@motion:reduced")
        focus_action("Tab", "keep", "@motion:reduced")
        key("KP_Enter")
        wait(lambda:not query("get_system_ui")["active"], "keypad Enter keeps session")
        assert query("get_config")["animation_enabled"] and config.read_text()==written
        open_theme()
        key(*"motion", "Down", "Return", "Up")
        time.sleep(.5)
        focus_action("F6", "revert", "@motion:reduced")
        focus_action("End", "save", "@motion:reduced")
        capture("focus-save")
        key("Return")
        wait(lambda:not query("get_system_ui")["active"], "Enter saves the preview")
        assert query("get_config")["animation_enabled"]
        saved_motion = tomllib.loads(config.read_text())
        before_motion = tomllib.loads(written)
        before_motion["animation"]["enabled"] = True
        assert saved_motion == before_motion
        assert inactive.read_bytes() == inactive_baseline
        report["steps"].append("focused Keep and Save only act on the preview while a different row is highlighted")
        written=config.read_text()
        open_theme();choose("@font:14")
        fixture.command(path,"set_config",{"key":"appearance.gap_px","value":31})
        key("Escape");wait(lambda:query("get_config")["gap_px"]==31,"newer revision retained")
        assert config.read_text()==written
        assert inactive.read_bytes()==inactive_baseline,"X11 Save modified the Wayland template"
        report["steps"].append("cancelling an invalidated preview preserves a newer IPC configuration revision")
        report["status"]="passed";report["saved_config"]={key:saved[key] for key in ("gap_px","status_bar_height","system_ui_font","animation_enabled","ui_surface_opacity","ui_density")}
    except Exception as error:
        report["error"]=str(error)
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
        children.close();(out/"result.json").write_text(json.dumps(report,indent=2)+"\n");shutil.rmtree(private)


if __name__=="__main__":main()
