#!/usr/bin/env python3
"""Exercise actual native layer-shell surfaces in a private nested JWM session.

The private host only supplies a nested output and pointer input. Use
--dri3-render-node for wayland-x11, which needs DRI3 support absent in Xvfb.
All three panels and the test task use the real Wayland protocols. XWayland is
checked separately with xmessage. Saves compositor screenshots and raw state.
DRM/KMS physical-session acceptance remains a distinct matrix, never inferred
from this nested run. Build jwm with backend-wayland-nested. The full run
also needs jwm_shell's native_shell_client example and a second bar.
Use --hover-only for the three-edge pointer and screenshot checks.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import signal
import struct
import subprocess
import tempfile
import time
from fixtures.shared_shell_agents import AgentHeader
from fixtures.shell_screenshots import pixel_data, screenshot_path
from fixtures.status_bar_selection import check_shell_theme, generated_status_bar, select_shell_theme
from fixtures.xvfb import desktop_environment, start_xvfb
from private_x11_glx import FIXTURE

ROOT = Path(__file__).resolve().parents[1]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--agent-summary", action="store_true", help="Verify registered-state summary, collapsed Agent entry, picker routes and quiet waiting deduplication")
    parser.add_argument("--density-transitions", action="store_true", help="Verify live density hit regions remain aligned with visible native controls")
    parser.add_argument("--theme-transitions", action="store_true", help="Verify live global theme inheritance in the running header and native sidebars")
    parser.add_argument("--hover-only", action="store_true", help="check native edge dwell, wheel and drag behavior without a second frontend or app fixture")
    parser.add_argument("--keyboard-mode", action="store_true", help="Verify explicit native sidebar focus and real app key delivery")
    parser.add_argument("--backend", choices=("wayland-x11", "wayland-winit"), default="wayland-winit")
    parser.add_argument("--dri3-render-node", type=Path,
                        help="Run on a private headless Sway and Xwayland using this DRM render node")
    parser.add_argument("--bin-dir", type=Path, default=ROOT / "target/release")
    parser.add_argument("--shell-bin", type=Path, default=ROOT / "crates/jwm_shell/target/debug/jwm-shell")
    parser.add_argument("--client-bin", type=Path, default=ROOT / "crates/jwm_shell/target/debug/examples/native_shell_client")
    parser.add_argument("--bar", default="relm_bar")
    parser.add_argument("--bar-bin", type=Path)
    parser.add_argument("--generated-status-bar", action="store_true", help="require and preserve the freshly generated status_bar table")
    parser.add_argument("--second-bar", default="tao_pixels_bar")
    parser.add_argument("--second-bar-bin", type=Path)
    parser.add_argument("--size", default="1280x800")
    parser.add_argument("--theme", choices=("light", "dark"), default="light")
    parser.add_argument("--host-scale", type=float, default=1.0, help="Outer host DPI; the inner compositor output keeps its independent scale")
    parser.add_argument("--evidence-dir", type=Path, default=ROOT / "artifacts/shared-shell-wayland")
    args = parser.parse_args()
    width, height = map(int, args.size.split("x"))
    directory = ROOT / "bars" / args.bar
    default_bar = directory / ("src-tauri/target/debug" if (directory / "src-tauri").is_dir() else "target/debug") / args.bar
    bar = (args.bar_bin or default_bar).resolve()
    second = (args.second_bar_bin or ROOT / "bars" / args.second_bar / "target/debug" / args.second_bar).resolve()
    evidence = (args.evidence_dir / f"{args.backend}-{args.bar}-{args.size}-{args.theme}-host{args.host_scale:g}x").resolve()
    if args.hover_only:
        evidence = evidence / "hover"
    evidence.mkdir(parents=True, exist_ok=True)
    result = {"backend": args.backend, "bar": args.bar, "size": [width, height], "theme": args.theme,
              "host_scale": args.host_scale, "transport": "native_wayland_layer_shell", "status": "running", "steps": [], "screenshots": []}
    children = []
    host = FIXTURE.Children()
    session_process = None
    launched_application = None
    started = time.monotonic()
    with tempfile.TemporaryDirectory(prefix="jwm-native-shell-") as temporary:
        work = Path(temporary)
        # This fixture checks presentation warnings and frontend status logs.
        # Keep the caller's log filter from silencing either signal.
        env = dict(desktop_environment(work), LIBGL_ALWAYS_SOFTWARE="1", GDK_BACKEND="x11", NO_AT_BRIDGE="1",
                   RUST_LOG="info,smithay=warn",
                   JWM_SHELL_BIN=str(args.shell_bin.resolve()), WINIT_X11_SCALE_FACTOR=str(args.host_scale))
        # The outer Xvfb display is for winit. Run Relm on JWM's Wayland socket
        # without waiting for the nested XWayland server to start.
        if args.bar == "relm_bar":
            env["GDK_BACKEND"] = "wayland"
        if os.environ.get("JWM_NESTED_XWAYLAND") == "0":
            env["JWM_NESTED_XWAYLAND"] = "0"
        env["XBAR_CONFIG"] = str(work / "xbar.toml")
        (work / "xbar.toml").write_text(f'theme="{args.theme}"\nui_theme="inherit"\n[edge_shell]\nenabled=true\n')
        (work / "bin").mkdir()
        env["PATH"] = str(work / "bin") + os.pathsep + env.get("PATH", "")
        env["JWM_TEST_LAUNCH_PID"] = str(work / "launched-application.pid")
        terminal = work / "bin/x-terminal-emulator"
        terminal.write_text("#!/bin/sh\nprintf '%s\\n' \"$$\" > \"$JWM_TEST_LAUNCH_PID\"\nexec xmessage -name SharedNativeLaunchedTerminal -title SharedNativeLaunchedTerminal 'native shared shell application survival' 2> \"$JWM_TEST_LAUNCH_PID.stderr\"\n")
        terminal.chmod(0o700)
        log = (evidence / "session.log").open("w+")

        def run(*argv, extra_env=None):
            return subprocess.check_output(list(map(str, argv)), env=env if extra_env is None else dict(env, **extra_env),
                                           text=True, stderr=subprocess.STDOUT, timeout=20)

        def spawn(*argv, extra_env=None, **kwargs):
            child = subprocess.Popen(list(map(str, argv)), env=env if extra_env is None else dict(env, **extra_env),
                                     stdout=log, stderr=log, start_new_session=True, **kwargs)
            children.append(child)
            return child

        def wait_for(predicate, label, timeout=25):
            deadline, last = time.monotonic() + timeout, None
            while time.monotonic() < deadline:
                try:
                    value = predicate()
                    if value:
                        return value
                except (OSError, ValueError, AssertionError, subprocess.SubprocessError, StopIteration) as error:
                    last = str(error)
                time.sleep(0.08)
            raise AssertionError(f"{label}; last={last}")

        def msg(name, values=None, success=True):
            argv = [args.bin_dir / "jwm-tool", "msg", name, "--raw"]
            if values is not None:
                argv += ["--args", json.dumps(values)]
            response = json.loads(run(*argv))
            if not success:
                return response
            assert response.get("success", True), response
            return response.get("data", response)

        def state():
            return msg("get_desktop_shell")

        def ready():
            current = state()
            if not current["host"]["ready"] or len(current["host"]["panels"]) != 3:
                return None
            rows = {row["id"]: row for row in msg("get_windows")}
            for panel in current["host"]["panels"]:
                row = rows.get(panel["window"])
                if row is None:
                    return None
                expected = f'jwm-shell-{current["session"]}-{panel["output"]}-{panel["role"]}'
                assert row["name"].startswith(expected + "-") and row["class"] == row["name"], row
                assert row["is_dock"], row
            assert current["host"]["backend"].startswith("wayland"), current
            return current

        def set_config(key, value):
            # Assignments are idempotent; a bounded IPC deadline may expire
            # while a WebKit top is being reaped. Retry only transport failures,
            # retaining their exact output in evidence, never rejected values.
            for attempt in range(3):
                try:
                    return msg("set_config", {"key": key, "value": value})
                except subprocess.CalledProcessError as error:
                    output = str(error.output)
                    result.setdefault("transport_retries", []).append({"key": key, "attempt": attempt + 1, "output": output[-2000:]})
                    transient = any(word in output.lower() for word in ("timed out", "timeout", "deadline", "temporarily unavailable", "connection reset", "broken pipe"))
                    if not transient or attempt == 2:
                        raise
                    time.sleep(0.1)

        def inspected_controls():
            raw = run(args.shell_bin, "--inspect-controls")
            # A missing private ALSA device can emit diagnostics on stderr,
            # which this fixture captures with stdout. Keep the actual JSON
            # array machine-readable without discarding the diagnostics log.
            for line in reversed(raw.splitlines()):
                try:
                    value = json.loads(line)
                except ValueError:
                    continue
                if isinstance(value, list):
                    return value
            raise AssertionError("missing control inventory JSON: " + raw[-2000:])

        def controls(edge, kind, identity):
            rows = inspected_controls()
            row = next(item for item in rows if item["output"] == 0 and item["edge"] == edge)
            key = "index" if kind == "workspace" else "id"
            return next(item["rect"] for item in row["controls"] if item["kind"] == kind and item.get(key) == identity)

        def pointer(x, y, click=False, *, button=1):
            run("xdotool", "windowfocus", outer)
            run("xdotool", "mousemove", "--window", outer, int(x), int(y))
            time.sleep(0.15)
            if click:
                run("xdotool", "click", str(button))

        def reveal_left():
            # Allow the configured dwell before waiting for the slide to finish.
            delay = state()["config"]["reveal_delay_ms"] / 1000
            pointer(0, height / 2)
            time.sleep(delay + 0.3)

        def capture(name):
            source = Path(msg("take_screenshot_fullscreen")["path"])
            assert source.is_relative_to(work / "pictures"), source
            wait_for(lambda: source.is_file() and source.stat().st_size > 32, "compositor screenshot")
            data = source.read_bytes()
            assert data[:8] == b"\x89PNG\r\n\x1a\n" and struct.unpack(">II", data[16:24]) == (width, height)
            destination = evidence / f"{name}.png"
            destination.write_bytes(data)
            artifact = screenshot_path(destination, ROOT)
            if artifact not in result["screenshots"]:
                result["screenshots"].append(artifact)
            return destination

        def changed_pixels(first, second, rectangle):
            from PIL import Image, ImageChops
            difference = ImageChops.difference(Image.open(first).convert("RGB").crop(rectangle),
                                              Image.open(second).convert("RGB").crop(rectangle))
            return sum(pixel != (0, 0, 0) for pixel in pixel_data(difference))

        def record(step):
            result["steps"].append(step)
            print("PASS:", step, flush=True)

        def finish_session():
            # A compositor which died after its last screenshot must not pass.
            # Keep this distinct from the best-effort failure cleanup below.
            if session_process.poll() is None:
                FIXTURE.command(work / "runtime/jwm-ipc.sock", "quit", {})
                result["session_exit"] = session_process.wait(timeout=10)
            else:
                result["session_exit"] = session_process.returncode
                raise RuntimeError(f"nested session exited before quit ({session_process.returncode})")
            if result["session_exit"]:
                raise RuntimeError(f"nested session exited uncleanly ({result['session_exit']})")
            record("private compositor acknowledges quit and exits cleanly")

        def exercise_hover():
            pointer(width // 2, height // 2)
            for edge in ("left", "right", "bottom"):
                set_config("desktop_shell." + edge, "hover")
            wait_for(lambda: msg("get_monitors")[0]["ww"] == width, "withdraw pinned panels")
            config = state()["config"]
            show = config["reveal_delay_ms"] / 1000 + 0.35
            hide = config["hide_delay_ms"] / 1000 + 0.35
            time.sleep(hide)
            hidden = capture("hover-baseline")
            cx, cy = width // 2, height // 2
            for edge, x, y, region in (
                ("left", 0, cy, (0, 60, 90, height - 40)),
                ("right", width - 1, cy, (width - 90, 60, width, height - 40)),
                ("bottom", cx, height - 1, (90, height - 76, width - 90, height)),
            ):
                def check(label, visible):
                    shot = capture(f"hover-{edge}-{label}")
                    # The cursor itself can move between captures.
                    delta = changed_pixels(hidden, shot, region)
                    result.setdefault("hover_changed_pixels", {}).setdefault(edge, {})[label] = delta
                    assert (delta > 5000) == visible, (edge, label, delta, "expected visible", visible)

                # XTEST drives the outer window. The shell receives native
                # wl_pointer events and all screenshots come from JWM itself.
                glide = []
                for step in range(15):
                    dx, dy = (step, 0) if edge == "bottom" else (0, step)
                    glide.extend(("mousemove", "--window", outer, x + dx, y + dy, "sleep", "0.04"))
                run("xdotool", *glide, "mousemove", "--window", outer, cx, cy)
                check("slow-glide", False)
                for button, label in ((5, "scroll"), (1, "click")):
                    run("xdotool", "mousemove", "--window", outer, x, y, "sleep", "0.05", "click", button)
                    time.sleep(show)
                    check(label, False)
                    pointer(cx, cy)
                pointer(x, y)
                time.sleep(show)
                check("stationary", True)
                # Drag from the panel's empty inset and release in the
                # desktop. There must be no need for another mouse motion.
                px = 8 if edge == "left" else width - 9 if edge == "right" else cx
                py = height - 9 if edge == "bottom" else cy
                run("xdotool", "mousemove", "--window", outer, px, py, "sleep", "0.08",
                    "mousedown", 1, "sleep", "0.06", "mousemove", "--window", outer, cx, cy,
                    "sleep", "0.06", "mouseup", 1)
                time.sleep(hide)
                check("drag-out", False)
                record(f"{edge} ignores glides, wheel events and clicks, opens at rest and hides after drag-out")

        def task(identity):
            return next(row for row in msg("get_windows") if row["id"] == identity)

        def process_identity(pid):
            try:
                fields = Path(f"/proc/{pid}/stat").read_text().rpartition(")")[2].split()
                return (pid, int(fields[19])) if fields[0] != "Z" else None
            except (OSError, IndexError, ValueError):
                return None

        xprobe_sequence = 0

        def inner_xinfo(title, refresh=False):
            nonlocal xprobe_sequence
            xprobe_sequence += 1
            destination = work / f"xprobe-{xprobe_sequence}.json"
            code = r"""import json,re,subprocess,sys,time
from pathlib import Path
windows=subprocess.check_output(['xdotool','search','--name','^'+re.escape(sys.argv[2])+'$'],text=True).splitlines()
window=windows[0]
if sys.argv[3]=='refresh':
    import ctypes,ctypes.util
    x11=ctypes.CDLL(ctypes.util.find_library('X11'))
    x11.XOpenDisplay.argtypes=[ctypes.c_char_p];x11.XOpenDisplay.restype=ctypes.c_void_p
    display=x11.XOpenDisplay(None)
    class Expose(ctypes.Structure):
        _fields_=[('type',ctypes.c_int),('serial',ctypes.c_ulong),('send_event',ctypes.c_int),('display',ctypes.c_void_p),('window',ctypes.c_ulong),('x',ctypes.c_int),('y',ctypes.c_int),('width',ctypes.c_int),('height',ctypes.c_int),('count',ctypes.c_int)]
    event=(ctypes.c_long*24)();expose=Expose.from_buffer(event)
    expose.type=12;expose.display=display;expose.window=int(window);expose.width=100;expose.height=40
    x11.XSendEvent.argtypes=[ctypes.c_void_p,ctypes.c_ulong,ctypes.c_int,ctypes.c_long,ctypes.c_void_p]
    x11.XSendEvent(display,int(window),0,1<<15,ctypes.byref(event))
    x11.XFlush.argtypes=[ctypes.c_void_p];x11.XFlush(display)
    x11.XCloseDisplay.argtypes=[ctypes.c_void_p];x11.XCloseDisplay(display)
    time.sleep(0.2)
raw=subprocess.check_output(['xdotool','getwindowgeometry','--shell',window],text=True)
fields=dict(re.findall(r'^(\w+)=(\S+)$',raw,re.M))
Path(sys.argv[1]).write_text(json.dumps({'window':int(window),'geometry':[int(fields[key]) for key in ('X','Y','WIDTH','HEIGHT')]}))
"""
            msg("spawn", {"cmd": ["python3", "-c", code, str(destination), title, "refresh" if refresh else "query"]})
            wait_for(lambda: destination.is_file(), "actual inner XWayland geometry probe")
            return json.loads(destination.read_text())

        try:
            binaries = {"jwm": args.bin_dir / "jwm", "jwm-tool": args.bin_dir / "jwm-tool",
                        "host": args.shell_bin, "primary_bar": bar}
            if not args.hover_only:
                binaries.update(native_client=args.client_bin, replacement_bar=second)
            versions = {}
            for role, path in binaries.items():
                assert path.is_file() and os.access(path, os.X_OK), f"missing executable: {path}"
                with path.open("rb") as executable:
                    digest = hashlib.sha256()
                    for chunk in iter(lambda: executable.read(1024 * 1024), b""):
                        digest.update(chunk)
                    versions[role] = {"path": str(path.resolve()), "sha256": digest.hexdigest()}
            (evidence / "binaries.sha256.json").write_text(json.dumps(versions, indent=2) + "\n")
            servers = ["sway", "Xwayland", "xdpyinfo"] if args.dri3_render_node else ["Xvfb"]
            dependencies = [*servers, "xdotool", "dbus-run-session"]
            if not args.hover_only:
                dependencies.append("xmessage")
            for name in dependencies:
                assert shutil.which(name), f"missing dependency: {name}"
            (work / "bin" / args.bar).symlink_to(bar)
            if not args.hover_only and args.second_bar != args.bar:
                (work / "bin" / args.second_bar).symlink_to(second)
            if args.dri3_render_node:
                env["DISPLAY"] = host.xwayland(env, evidence, args.dri3_render_node)
                result["display_server"] = "headless_sway_xwayland_dri3"
            else:
                env["DISPLAY"] = start_xvfb(spawn, width, height)
                result["display_server"] = "Xvfb"
            run(args.bin_dir / "jwm", "--backend", args.backend, "--gen-config")
            config = work / "config/jwm/config_wayland.toml"
            text = config.read_text()
            if args.generated_status_bar:
                original_status_bar = generated_status_bar(text, args.bar)
            else:
                text = re.sub(r'(?ms)^\[status_bar\]\n.*?(?=^\[|\Z)', f'[status_bar]\nname="{args.bar}"\nshow_bar=true\nposition="top"\nlayout="single"\n\n', text)
            text = re.sub(r'(?ms)^\[desktop_shell\]\n.*?(?=^\[|\Z)', '', text)
            text += '\n[desktop_shell]\nenabled=true\nleft="always"\nright="always"\nbottom="always"\n'
            for key, value in {"wallpaper": json.dumps(str(ROOT / "assets/wallpapers/cloud-sea.png")),
                               "wallpaper_effect": '"off"', "wallpaper_colors": "false",
                               "status_bar_height": "42", "status_bar_padding": "5"}.items():
                text = re.sub(r'(?m)^' + key + r' = .*$', f'{key} = {value}', text)
            text, ui_theme = select_shell_theme(text, args.theme)
            config.write_text(text)
            if args.generated_status_bar:
                assert generated_status_bar(config.read_text(), args.bar) == original_status_bar
                result["generated_status_bar"] = original_status_bar
            run(args.bin_dir / "jwm", "--backend", args.backend, "--check-config")
            session_process = spawn("dbus-run-session", "--", args.bin_dir / "jwm", "--backend", args.backend)
            outer = wait_for(lambda: run("xdotool", "search", "--name", "JWM ").splitlines()[0], "nested output window")
            # Xvfb has no parent WM to honor winit's EWMH fullscreen request.
            # Set this private nested output to the physical matrix dimensions
            # explicitly, including when the outer toolkit DPI is2x.
            run("xdotool", "windowsize", outer, width, height)
            wait_for(lambda: any(row["w"] == width and row["h"] == height for row in msg("get_monitors")), "nested physical output dimensions")
            initial = wait_for(ready, "three registered native Wayland panels", timeout=60)
            selected = wait_for(lambda: next((row for row in state()["host"]["top_bars"]
                if row.get("window") and row.get("pid") and Path(f'/proc/{row["pid"]}/exe').resolve() == bar), None),
                "actual selected top frontend mapped", timeout=45)
            if args.generated_status_bar:
                with Path(f'/proc/{selected["pid"]}/exe').open("rb") as executable:
                    actual_sha256 = hashlib.file_digest(executable, "sha256").hexdigest()
                assert actual_sha256 == versions["primary_bar"]["sha256"], selected
                assert generated_status_bar(config.read_text(), args.bar) == original_status_bar
                result["generated_top_bar"] = {"pid": selected["pid"], "window": selected["window"], "sha256": actual_sha256}
                record("generated status_bar retained and actual selected executable bytes verified")
            initial = ready()
            result["initial_ui_theme"] = check_shell_theme(msg, wait_for, ui_theme)
            host_pid = initial["host"]["pid"]
            assert initial["outputs"][0]["scale"] == 1.0, "Inner output scale must match native wl_output, independently of host DPI"
            result["initial_state"] = initial
            result["initial_windows"] = msg("get_windows")
            windows = {row["id"]: row for row in result["initial_windows"]}
            expected = {"left": (0, 0, 90, height), "right": (width - 90, 0, 90, height),
                        "bottom": (0, height - 76, width, 76)}
            for panel in initial["host"]["panels"]:
                row = windows[panel["window"]]
                assert tuple(row[key] for key in ("x", "y", "w", "h")) == expected[panel["role"]], row
            sensors = [row for row in windows.values() if row["name"].startswith("jwm-shell-") and row["name"].endswith("-sensor")]
            assert len(sensors) == 3, sensors
            assert {(row["x"], row["y"], row["w"], row["h"]) for row in sensors} == {(0, 0, 2, height), (width - 2, 0, 2, height), (0, height - 2, width, 2)}, sensors
            monitor = msg("get_monitors")[0]
            assert monitor["wx"] == 90 and monitor["ww"] == width - 180, monitor
            assert 0 < monitor["wy"] < height and 0 < monitor["wh"] < height - 76, monitor
            from PIL import Image
            header_attempt = 0
            def header_painted():
                nonlocal header_attempt
                header_attempt += 1
                pinned = capture("native-pinned-" + str(header_attempt))
                header = pixel_data(Image.open(pinned).convert("RGB").crop((5, 5, width - 5, 47)))
                pixels = sum(sum(pixel) > 30 for pixel in header)
                colored = sum(max(pixel) > 80 and max(pixel) - min(pixel) > 30 for pixel in header)
                result["header_visible_pixels"] = pixels
                result["header_colored_widget_pixels"] = colored
                # The monochrome Leptos/React Loading fallback is not an
                # operational primary bar. Require its real workspace/status
                # controls, whose selected state has an explicit accent color.
                return pixels > 200 and colored > 100
            wait_for(header_painted, "mapped primary frontend paints visible header pixels", timeout=25)
            record("native layer-shell roles and exclusive workspace depths, without duplicate reservations")
            if args.hover_only:
                exercise_hover()
                assert ready()["host"]["pid"] == host_pid
                finish_session()
                result["status"] = "passed"
                print(json.dumps({"status": result["status"], "evidence": str(evidence)}))
                return
            rect = controls("left", "workspace", 1)
            pointer(rect[0] + rect[2] / 2, rect[1] + rect[3] / 2, True)
            wait_for(lambda: state()["outputs"][0]["snapshot"]["active_tag"] == 1, "native pointer workspace action")
            record("physical pointer enters the real native panel and changes workspace")
            sockets = wait_for(lambda: list((work / "runtime").glob("wayland-*")), "native Wayland socket")
            wayland = next(path.name for path in sockets if path.is_socket())
            event_log = work / "native-events.log"
            keyboard_log = work / "keyboard.log"
            client_env = {"WAYLAND_DISPLAY": wayland, "GDK_BACKEND": "wayland"}
            if args.keyboard_mode:
                client_env.update(JWM_TEST_KEYBOARD_LOG=str(keyboard_log), JWM_TEST_EVENT_LOG=str(event_log))
            native = spawn(args.client_bin, extra_env=client_env)
            native_row = wait_for(lambda: next((row for row in msg("get_windows") if row["name"] == "SharedShellNativeTask"), None), "real native xdg task")
            native_id = native_row["id"]
            if args.agent_summary:
                context = msg("get_execution_context")
                target = next(row for row in context["windows"] if str(row["id"]) == str(native_id))
                registered = {"session_id":"shared-shell-ui-fixture", "project_id":"jwm-ui-fixture", "provider":"forge", "host_id":"ui-fixture", "host_incarnation":"ui-fixture-v1", "pane_id":"fixture-pane", "window_token":target["target_token"], "title":"Registered UI fixture", "status":"running", "can_reveal":True, "revision":1}
                def publish_session(status, revision):
                    registered["status"], registered["revision"] = status, revision
                    return msg("register_agent_session", {"wm_instance_id":context["wm_instance_id"], "session":registered})
                header = AgentHeader(args.bar, evidence, capture, msg, wait_for)
                target_point, notice_id = header.publish_and_locate(publish_session, width)
                left = next(row for row in inspected_controls() if row["output"] == 0 and row["edge"] == "left")
                toggle = next(row["rect"] for row in left["controls"] if row["kind"] == "agent_toggle")
                assert not any(row["kind"] == "agent_sessions" for row in left["controls"]), "Agent section must start collapsed"
                pointer(toggle[0] + toggle[2] / 2, toggle[1] + toggle[3] / 2, True)
                time.sleep(0.2)
                assert not msg("get_system_ui")["active"], "expansion must not launch or focus a terminal"
                capability = msg("get_agent_summary")
                assert capability.get("picker_available"), capability
                # The offline inspector describes a collapsed panel. The live
                # disclosure adds a single row beneath the toggle.
                pointer(toggle[0] + toggle[2] / 2, toggle[1] + toggle[3] + 8 + 14, True)
                wait_for(lambda: msg("get_system_ui")["kind"] == "launcher", "expanded Agent entry opens canonical session picker")
                capture("agent-sidebar-session-picker")
                run("xdotool", "key", "Escape")
                wait_for(lambda: not msg("get_system_ui")["active"], "session picker releases modal focus")
                pointer(toggle[0] + toggle[2] / 2, toggle[1] + toggle[3] / 2, True)
                header.exercise(target_point, lambda x, y, button=1: pointer(x, y, True, button=button),
                                lambda key: run("xdotool", "key", key), "agent-header-session-picker")
                publish_session("running", 4)
                msg("unregister_agent_session", {"wm_instance_id":context["wm_instance_id"], "session_id":registered["session_id"], "host_id":registered["host_id"], "host_incarnation":registered["host_incarnation"]})
                result["agent_summary_fixture"] = {"kind":"synthetic registered metadata bound to a real native window; no provider reveal claim", "waiting_notice_id":notice_id}
                record("registered Agent summary/collapse and quiet waiting deduplication respect backend picker capability")
            if args.keyboard_mode:
                def app_keys():
                    return [int(key) for key in keyboard_log.read_text().splitlines()] if keyboard_log.exists() else []

                def focus_events():
                    return re.findall(r"^\d+ \d+ keyboard_(enter|leave) \d+$", event_log.read_text(), re.M)

                def key_and_wait_for_focus(key, expected):
                    # The first key routes to the exclusive layer. On dismissal
                    # the application regains focus only after the layer commits
                    # its policy. Observe that transition before sending more keys.
                    previous = len(focus_events())
                    run("xdotool", "key", key)

                    def focus_changed():
                        events = focus_events()
                        return len(events) > previous and events[-1] == expected

                    wait_for(focus_changed, f"{key} sends keyboard_{expected} to the native client")

                msg("focus_window", {"id": native_id})
                pointer(40, height / 2)
                run("xdotool", "key", "b")
                wait_for(lambda: 48 in app_keys(), "hover keeps keyboard delivery on native application")
                record("hover panel does not take application keyboard focus")
                def keyboard_control():
                    left = next(row for row in inspected_controls() if row["output"] == 0 and row["edge"] == "left")
                    return next(row["rect"] for row in left["controls"] if row["kind"] == "keyboard_mode")
                rect = wait_for(keyboard_control, "explicit native keyboard control")
                def click_keyboard_control():
                    pointer(rect[0] + rect[2] / 2, rect[1] + rect[3] / 2, True)

                click_keyboard_control()
                key_and_wait_for_focus("Tab", "leave")
                assert 15 not in app_keys(), "Tab escaped the explicit sidebar keyboard owner"
                capture("native-keyboard-focus")
                key_and_wait_for_focus("Escape", "enter")
                run("xdotool", "key", "c")
                wait_for(lambda: 46 in app_keys(), "Escape returns real keyboard delivery to native application")
                assert 1 not in app_keys(), "sidebar Escape leaked into the application"
                record("explicit keyboard mode owns Tab and Escape restores native app delivery")
                pointer(width / 2, height / 2)
                reveal_left()
                click_keyboard_control()
                # First control -> previous is Keyboard mode, previous is Hide.
                key_and_wait_for_focus("Up", "leave")
                run("xdotool", "key", "Up")
                key_and_wait_for_focus("Return", "enter")
                run("xdotool", "key", "d")
                wait_for(lambda: 32 in app_keys(), "Enter dismissal restores application keyboard focus")
                assert 28 not in app_keys(), "sidebar Enter leaked into the application"
                assert 103 not in app_keys(), "sidebar Up leaked into the application"
                record("arrows and Enter activate sidebar dismissal without leaking keys")
                # Each path lands on Hide. A reverse Tab from Home wraps
                # to the keyboard button, which is also the End target.
                for first_key, steps, activate, codes in [
                    ("Home", ["Shift+Tab", "Up"], "space", {102, 15, 103, 57}),
                    ("End", ["Up"], "KP_Enter", {107, 103, 96}),
                ]:
                    pointer(width / 2, height / 2)
                    reveal_left()
                    click_keyboard_control()
                    before = len(app_keys())
                    key_and_wait_for_focus(first_key, "leave")
                    run("xdotool", "key", "--delay", "60", *steps)
                    key_and_wait_for_focus(activate, "enter")
                    assert not codes.intersection(app_keys()[before:]), "sidebar keys escaped to the application"
                record("Home, reverse Tab, End, Space and keypad Enter return focus through Hide")
                result["native_application_keys"] = app_keys()
                result["native_keyboard_focus_events"] = focus_events()
                # Hide also dismisses a pinned panel. Restore the initial
                # state before subsequent density or launcher checks.
                pointer(width / 2, height / 2)
                reveal_left()
                # Derive traversal from the actual launcher. Agent and
                # shortcut counts vary with output height and user density.
                rail = next(row for row in inspected_controls() if row["output"] == 0 and row["edge"] == "left")
                enabled = [hit for hit in rail["controls"] if hit["enabled"]]
                tags = {hit["index"]: hit for hit in enabled if hit["kind"] == "workspace"}
                if all(i in tags for i in range(4)) and tags[0]["rect"][1] == tags[1]["rect"][1]:
                    click_keyboard_control()
                    key_and_wait_for_focus("Home", "leave")
                    tabs = ["Tab"] * enabled.index(tags[0])
                    run("xdotool", "key", "--delay", "45", *tabs, "Right", "Down", "Return")
                    wait_for(lambda: state()["outputs"][0]["snapshot"]["active_tag"] == 3,
                             "grid traversal selects the second column of the next row")
                    click_keyboard_control()
                    run("xdotool", "key", "2")
                    wait_for(lambda: state()["outputs"][0]["snapshot"]["active_tag"] == 1,
                             "workspace digit restores original desktop")
                    record("arrow keys follow the workspace grid and a number selects the original workspace")
            if args.theme_transitions:
                from PIL import Image
                pointer(width / 2, height / 2)
                reveal_left()
                samples = {}
                sidebar_samples = {}
                # Each setting must change the theme, including the first one.
                opposite = "glass" if ui_theme == "glass-dark" else "glass-dark"
                for theme in (opposite, "aurora", "material", "nord", "tokyo-night", "paper", ui_theme):
                    marker = "inherited appearance: " + theme
                    count = (evidence / "session.log").read_text().count(marker)
                    shell_marker = "shared appearance: " + theme
                    shell_count = (evidence / "session.log").read_text().count(shell_marker)
                    set_config("appearance.ui_theme", theme)
                    wait_for(lambda: (evidence / "session.log").read_text().count(marker) > count, "current-source Xilem consumes semantic tokens for " + theme)
                    wait_for(lambda: (evidence / "session.log").read_text().count(shell_marker) > shell_count, "current-source Shell consumes semantic tokens for " + theme)
                    time.sleep(0.25)
                    current = capture("theme-" + theme + "-shared-header")
                    rendered = Image.open(current).convert("RGB")
                    samples[theme] = list(rendered.getpixel((width // 2, 8)))
                    sidebar_samples[theme] = list(rendered.getpixel((16, height // 2 + 80)))
                assert len(set(map(tuple, samples.values()))) == 7, ("named themes did not produce seven distinct header surface hues", samples)
                assert len(set(map(tuple, sidebar_samples.values()))) == 7, ("named themes did not produce seven distinct sidebar surface hues", sidebar_samples)
                result["theme_header_samples"] = samples
                result["theme_sidebar_samples"] = sidebar_samples
                record("current-source default header and native sidebar repaint seven distinct live semantic theme hues")
                old_font = msg("get_ui_theme")["font"]
                before_font = capture("font-before-inheritance")
                marker = "inherited appearance: glass"
                count = (evidence / "session.log").read_text().count(marker)
                set_config("appearance.system_ui_font", "Noto Sans CJK SC Regular 14")
                wait_for(lambda: (evidence / "session.log").read_text().count(marker) > count, "running header consumes global font preview")
                time.sleep(0.3)
                after_font = capture("font-after-inheritance")
                changed = changed_pixels(before_font, after_font, (200, 0, int(width*0.6), 50))
                assert changed > 100, ("header font did not repaint after global family/size change", changed)
                result["font_header_changed_pixels"] = changed
                set_config("appearance.system_ui_font", old_font)
                record("default header consumes global font family and size with real text pixel change")
            if args.density_transitions:
                def app_control():
                    left = next(row for row in inspected_controls() if row["output"] == 0 and row["edge"] == "left")
                    return next(hit["rect"] for hit in left["controls"] if hit["kind"] == "control"), left["panel"]
                baseline_control, baseline_panel = app_control()
                marker = "shared appearance: glass"
                count = (evidence / "session.log").read_text().count(marker)
                set_config("appearance.ui_density", 0.8)
                wait_for(lambda: (evidence / "session.log").read_text().count(marker) > count, "native sidebar applies compact density")
                time.sleep(0.2)
                compact_control, compact_panel = app_control()
                assert compact_panel == baseline_panel, "density must not silently resize output reservations"
                assert compact_control[2] < baseline_control[2], (baseline_control, compact_control)
                capture("density-compact")
                original_tag = state()["outputs"][0]["snapshot"]["active_tag"]
                left = next(row for row in inspected_controls() if row["output"] == 0 and row["edge"] == "left")
                workspace = next(hit for hit in left["controls"] if hit["kind"] == "workspace" and hit["index"] != original_tag)
                wx, wy, ww, wh = workspace["rect"]
                pointer(wx + ww / 2, wy + wh / 2, True)
                wait_for(lambda: state()["outputs"][0]["snapshot"]["active_tag"] == workspace["index"], "compact visual and pointer regions activate the same workspace control")
                restored = controls("left", "workspace", original_tag)
                pointer(restored[0] + restored[2] / 2, restored[1] + restored[3] / 2, True)
                wait_for(lambda: state()["outputs"][0]["snapshot"]["active_tag"] == original_tag, "compact workspace control restores the original context")
                set_config("appearance.ui_density", 1.0)
                result["density_controls"] = {"normal":baseline_control,"compact":compact_control}
                record("compact density keeps native control pixels, input regions and output reservations aligned")
            # Spawn through JWM's active child environment: it owns the
            # XWayland DISPLAY, which may differ from this fixture's outer Xvfb.
            msg("spawn", {"cmd": ["xmessage", "-timeout", "120", "-title", "SharedShellXWaylandTask", "native and XWayland inventory"]})
            xrow = wait_for(lambda: next((row for row in msg("get_windows") if row["name"] == "SharedShellXWaylandTask"), None), "mixed XWayland task")
            xid = xrow["id"]
            msg("focus_window", {"id": xid})
            msg("maximize")
            wait_for(lambda: task(xid)["is_maximized"], "mixed XWayland maximize")
            def xgeometry_matches():
                actual = inner_xinfo("SharedShellXWaylandTask")
                expected = task(xid)
                result["mixed_x11_geometry"] = {"actual": actual, "wm": expected}
                # WM x/y describe the outer decoration box; configure sends the
                # client content origin after its explicit server-side border.
                border = expected["border_w"]
                target = [expected["x"] + border, expected["y"] + border, expected["w"], expected["h"]]
                return result["mixed_x11_geometry"] if all(abs(left - right) <= 2 for left, right in zip(actual["geometry"], target)) else None
            wait_for(xgeometry_matches, "actual XWayland geometry settles after WM maximize", timeout=15)
            msg("minimize")
            wait_for(lambda: task(xid)["is_minimized"], "mixed XWayland minimize")
            inner_xinfo("SharedShellXWaylandTask", refresh=True)
            assert task(xid)["is_minimized"], "an XWayland repaint remapped a minimized client"
            rect = wait_for(lambda: controls("bottom", "task", xid), "mixed task Dock allocation")
            pointer(rect[0] + rect[2] / 2, rect[1] + rect[3] / 2, True)
            wait_for(lambda: not task(xid)["is_minimized"] and task(xid)["is_focused"], "mixed XWayland Dock restore")
            msg("killclient")
            wait_for(lambda: all(row["id"] != xid for row in msg("get_windows")), "real XWayland close")
            record("mixed native/XWayland tasks: actual X geometry, maximize, hidden repaint, Dock restore and close")
            msg("focus_window", {"id": native_id})
            msg("minimize")
            wait_for(lambda: task(native_id)["is_minimized"], "native task minimized")
            rect = wait_for(lambda: controls("bottom", "task", native_id), "real task hit allocation")
            pointer(width / 2, height / 2)
            before_preview = capture("native-task-before-preview")
            pointer(rect[0] + rect[2] / 2, rect[1] + rect[3] / 2)
            time.sleep(0.6)
            preview = capture("native-task-preview")
            preview_pixels = changed_pixels(before_preview, preview, (100, max(50, height - 400), width - 100, height - 100))
            assert preview_pixels > 5000, ("native minimized preview did not render actual surface pixels", preview_pixels)
            result["preview_changed_pixels"] = preview_pixels
            run("xdotool", "click", "1")
            wait_for(lambda: not task(native_id)["is_minimized"] and task(native_id)["is_focused"], "native task restored through Dock")
            record("native xdg task preview and Dock restore use actual panel anchors")
            fullscreen = spawn(args.client_bin, "--fullscreen", extra_env={"WAYLAND_DISPLAY": wayland})
            wait_for(lambda: any(row["name"] == "SharedShellNativeFullscreen" and row["is_fullscreen"] for row in msg("get_windows")), "native xdg fullscreen request")
            wait_for(lambda: not state()["outputs"][0]["visible"], "native fullscreen hides shell input")
            capture("native-fullscreen")
            fullscreen.terminate()
            fullscreen.wait(timeout=5)
            wait_for(lambda: state()["outputs"][0]["visible"], "fullscreen exit restores shell")
            assert state()["host"]["pid"] == host_pid
            record("real xdg fullscreen hides and restores the same host")
            left = next(row for row in inspected_controls()
                        if row["output"] == 0 and row["edge"] == "left")
            # Apps, Files, Terminal are the first three generic controls in
            # the shared production Painter. The private PATH wrapper opens a
            # harmless real application through the native pointer action.
            terminal_hit = [row for row in left["controls"] if row["kind"] == "control"][2]["rect"]
            pointer(terminal_hit[0] + terminal_hit[2] / 2, terminal_hit[1] + terminal_hit[3] / 2, True)
            launched_pid = int(wait_for(lambda: (work / "launched-application.pid").read_text().strip()
                                       if (work / "launched-application.pid").is_file() else None,
                                       "native Terminal action launches the private application"))
            launched_application = process_identity(launched_pid)
            launch_error = work / "launched-application.pid.stderr"
            assert launched_application, ("shell-launched application exited", launch_error.read_text() if launch_error.exists() else "no stderr")
            launched_window = wait_for(lambda: next((row for row in msg("get_windows")
                                                     if row["name"] == "SharedNativeLaunchedTerminal"), None),
                                      "shell-launched application window")["id"]
            result["launched_application"] = {"pid": launched_pid, "window": launched_window}
            record("native panel Terminal control launches an independent real application")
            for edge in ("left", "right", "bottom"):
                set_config("desktop_shell." + edge, "hover")
            pointer(width / 2, height / 2)
            wait_for(lambda: msg("get_monitors")[0]["wx"] == 0 and msg("get_monitors")[0]["ww"] == width, "hover withdraws native exclusive zones")
            time.sleep(0.6)
            hidden = capture("native-hover-hidden")
            reveal_left()
            shown = capture("native-hover-left")
            changed = changed_pixels(hidden, shown, (0, 40, 90, height - 40))
            assert changed > 5000, ("native edge sensor did not reveal panel pixels", changed)
            record("native hover sensors reveal panel pixels while exclusive zones remain empty")
            set_config("status_bar.name", args.second_bar)
            wait_for(lambda: any(row.get("pid") and Path(f'/proc/{row["pid"]}/exe').resolve() == second for row in state()["host"]["top_bars"]), "replacement top bar")
            assert state()["host"]["pid"] == host_pid
            record("top frontend replacement preserves native shared host PID")
            os.kill(host_pid, signal.SIGKILL)
            recovered = wait_for(lambda: (current := ready()) and current["host"]["pid"] != host_pid and current, "native host crash recovery", timeout=45)
            result["recovered_host_pid"] = recovered["host"]["pid"]
            assert native.poll() is None and any(row["id"] == native_id for row in msg("get_windows"))
            assert process_identity(launched_pid) == launched_application and task(launched_window)
            record("native host crash recovers exactly one shell and retains native and shell-launched applications")
            set_config("desktop_shell.enabled", False)
            wait_for(lambda: state()["host"]["pid"] is None, "disable reaps native host")
            wait_for(lambda: not any(row["name"].startswith("jwm-shell-") for row in msg("get_windows")), "disable removes native surfaces and sensors")
            wait_for(lambda: msg("get_monitors")[0]["wx"] == 0 and msg("get_monitors")[0]["ww"] == width, "disable releases native workspace")
            assert process_identity(launched_pid) == launched_application and task(launched_window)
            record("rollback removes native panels, trigger surfaces and reservations")
            msg("focus_window", {"id": native_id})
            wait_for(lambda: task(native_id)["is_focused"], "native client focus after rollback")
            msg("killclient")
            result["native_exit"] = native.wait(timeout=8)
            assert result["native_exit"] == 0, ("native close failed", result["native_exit"])
            wait_for(lambda: all(row["id"] != native_id for row in msg("get_windows")), "closed native client removed")
            record("native client accepts xdg close after shell rollback")
            if args.backend == "wayland-winit":
                # Readback can produce a valid PNG yet detach the host surface
                # before swap. Check the compositor after all capture requests.
                session = (evidence / "session.log").read_text(errors="replace")
                assert "[wayland-winit] host window created" in session, "missing winit diagnostics"
                failures = [line for line in session.splitlines() if "[wayland-winit] submit failed:" in line]
                assert not failures, ("winit frame submission failed during capture tests", len(failures), failures[:2])
                record("winit keeps presenting frames across compositor screenshots")
            finish_session()
            result["status"] = "passed"
        except BaseException as error:
            result["status"] = "failed"
            result["error"] = repr(error)
            if isinstance(error, subprocess.CalledProcessError):
                result["command_output"] = str(error.output)[-4000:]
            raise
        finally:
            result["elapsed_seconds"] = round(time.monotonic() - started, 3)
            (evidence / "result.json").write_text(json.dumps(result, indent=2) + "\n")
            if launched_application and process_identity(launched_application[0]) == launched_application:
                try:
                    os.kill(launched_application[0], signal.SIGTERM)
                except ProcessLookupError:
                    pass
            # Let JWM release its nested Xwayland listener before the fallback
            # process-group cleanup. Only contact this fixture's private socket.
            ipc = work / "runtime/jwm-ipc.sock"
            if session_process is not None and session_process.poll() is None and ipc.is_socket():
                try:
                    FIXTURE.command(ipc, "quit", {})
                    session_process.wait(timeout=4)
                except (OSError, RuntimeError, ValueError, subprocess.TimeoutExpired) as error:
                    print(f"Private session needed process cleanup ({error})", file=log)
            for child in reversed(children):
                if child.poll() is None:
                    try:
                        os.killpg(child.pid, signal.SIGTERM)
                        child.wait(timeout=3)
                    except (ProcessLookupError, subprocess.TimeoutExpired):
                        try:
                            os.killpg(child.pid, signal.SIGKILL)
                        except ProcessLookupError:
                            pass
                        child.wait(timeout=3)
            host.close()
            log.close()
    print(json.dumps({"status": result["status"], "evidence": str(evidence)}))


if __name__ == "__main__":
    main()
