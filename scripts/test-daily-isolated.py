#!/usr/bin/env python3
"""Exercise the two isolated daily-drive cases without using the login session.

Run only on private Xvfb, Wayland and session bus endpoints. No sharing stream,
physical output, live configuration or installed portal is used by this test.
"""
import argparse
import importlib.util
import json
from pathlib import Path
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time

from PIL import Image

from acceptance_evidence import daily_gate


ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location("native_fixture", ROOT / "scripts/test-terminal-exit-wayland.py")
NATIVE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(NATIVE)
F = NATIVE.X11.FIXTURE


def require(condition, reason):
    if not condition:
        raise RuntimeError(reason)


def interrupt(signum, frame):
    raise KeyboardInterrupt


def wait_for(probe, label, timeout=15):
    until = time.monotonic() + timeout
    last = None
    while time.monotonic() < until:
        try:
            result = probe()
            if result:
                return result
        except (OSError, ValueError, subprocess.SubprocessError) as error:
            last = error
        time.sleep(0.04)
    raise RuntimeError(f"timeout waiting for {label}, last error {last}")


def run(env, *argv):
    return subprocess.check_output(argv, env=env, text=True, timeout=15).strip()


def blue_points(image):
    """Sample away from the pointer, screen corners and notification area."""
    width, height = image.size
    points = [image.getpixel((width * i // 7, height * j // 7)) for i in (2, 3, 5) for j in (2, 3, 5)]
    return sum(r < 65 and g < 65 and b > 195 for r, g, b, *_ in points)


def stable_tag(capture, tag, mask, current):
    """Wait for settled output. A single black frame during a transition is inconclusive."""
    expected = 9 if tag == 1 else 0
    consecutive = 0
    since = None

    def observe():
        nonlocal consecutive, since
        frame = capture.grab()
        if (blue_points(frame) != expected or mask() != tag
                or bool(current().get("is_focused")) != (tag == 1)):
            consecutive, since = 0, None
            return None
        now = time.monotonic()
        if since is None:
            since = now
        consecutive += 1
        if consecutive >= 3 and now - since >= 0.3:
            return frame, {"mask": tag, "focused": tag == 1, "blue_points": expected,
                           "stable_samples": consecutive, "stable_ms": round(1000 * (now - since))}
        return None

    return wait_for(observe, f"tag {tag}, focus and visible pixels")


def portal_case(children, binary, env, out):
    """A synthetic picker dismisses an actual list from this compositor."""
    picker = out / "dismiss-picker"
    picker.write_text('#!/bin/sh\ncat > "$JWM_TEST_CHOICES"\nexit 1\n')
    picker.chmod(0o700)
    choices = out / "choices.log"
    env = dict(env, JWM_PORTAL_PICKER=str(picker), JWM_TEST_CHOICES=str(choices))
    log = out / "portal.log"
    portal = children.spawn([binary], env, log)
    service = "org.freedesktop.impl.portal.desktop.jwm"
    root = "/org/freedesktop/portal/desktop"
    session = root + "/session/jwm_fixture/one"
    request = root + "/request/jwm_fixture/one"
    run(env, "gdbus", "wait", "--session", "--timeout", "10", service)
    wait_for(lambda: "bound globals" in log.read_text(), "portal Wayland connection")
    calls = []

    def call(method, code=None):
        close = method == "Close"
        interface = "Session" if close else "ScreenCast"
        arguments = [] if close else [request, session, "test.jwm", "{}"]
        reply = run(env, "gdbus", "call", "--session", "--dest", service,
                    "--object-path", session if close else root,
                    "--method", f"org.freedesktop.impl.portal.{interface}.{method}", *arguments)
        calls.append({"method": method, "reply": reply})
        if close:
            require(reply == "()", f"session did not close: {reply}")
        else:
            require(re.match(rf"^\(uint32 {code},", reply), f"{method} returned {reply}")

    call("CreateSession", 0)
    call("SelectSources", 1)
    require(choices.is_file() and "[Monitor] winit" in choices.read_text(),
            "picker never saw the private output")
    call("Close")
    # Both the D-Bus object and the session table entry have to be gone.
    call("CreateSession", 0)
    call("Close")
    require(portal.poll() is None, "private portal exited unexpectedly")
    return calls


def exercise(args, children, work, out):
    env = F.isolated_environment()
    for variable in ("HOME", "XDG_CONFIG_HOME", "XDG_RUNTIME_DIR", "XDG_PICTURES_DIR",
                     "XDG_CACHE_HOME", "XDG_STATE_HOME", "XDG_DATA_HOME"):
        location = work / variable
        location.mkdir(mode=0o700)
        env[variable] = str(location)
    env.update(LIBGL_ALWAYS_SOFTWARE="1", WINIT_X11_SCALE_FACTOR="1", RUST_LOG="info",
               JWM_NESTED_XWAYLAND="0",
               DBUS_SYSTEM_BUS_ADDRESS="unix:path=" + str(work / "absent-system"))
    env["DISPLAY"] = children.display("Xvfb", env, out)
    binary = args.jwm.resolve()
    start = [binary, "--backend", "wayland-winit"]
    run(env, *start, "--gen-config")
    config = work / "XDG_CONFIG_HOME/jwm/config_wayland.toml"
    text = F.disable_desktop_shell(config.read_text())
    text = F.edit_setting(text, "status_bar", "show_bar", "false")
    text = F.edit_setting(text, "status_bar", "name", '"/bin/true"')
    config.write_text(text)
    shutil.copyfile(config, out / config.name)
    run(env, *start, "--check-config")
    bus = work / "bus"
    wm = children.spawn(["dbus-run-session", "--", sys.executable, "-c", F.PRIVATE_BUS_WRAPPER,
                         bus, *start], env, out / "nested.log")
    outer = wait_for(lambda: run(env, "xdotool", "search", "--name", "JWM ").partition("\n")[0],
                     "nested window")
    run(env, "xdotool", "windowsize", outer, "1280", "800")
    run(env, "xdotool", "windowfocus", outer)
    runtime = work / "XDG_RUNTIME_DIR"
    ipc = runtime / "jwm-ipc.sock"
    wait_for(lambda: any(m["w"] == 1280 and m["h"] == 800
                         for m in F.query(ipc, "get_monitors")), "nested geometry")
    outputs = F.query(ipc, "get_wayland_status")["outputs"]
    require(len(outputs) == 1, "expected a single private winit output")
    refresh = {k: outputs[0][k] for k in ("refresh_mhz", "refresh_rate_hz")}
    require(refresh == {"refresh_mhz": 60000, "refresh_rate_hz": 60},
            f"unexpected winit refresh units {refresh}")
    shell = F.query(ipc, "get_desktop_shell")
    require(shell["host"].get("pid") is None, "unexpected Shell in private session")
    socket = wait_for(lambda: next((p.name for p in runtime.glob("wayland-*") if p.is_socket()), None),
                      "private Wayland socket")
    native = dict(env, WAYLAND_DISPLAY=socket, DBUS_SESSION_BUS_ADDRESS=bus.read_text().strip())
    del native["DISPLAY"]
    events = out / "client.events"
    child = children.spawn([args.client.resolve(), "--fullscreen", "--title", "JwmDaily",
                            "--color", "2020ef"], dict(native, JWM_TEST_EVENT_LOG=str(events)),
                           out / "client.log")

    def current():
        return NATIVE.native_row(F.query(ipc, "get_windows"), child.pid) or {}

    def mask():
        return F.query(ipc, "get_execution_context")["monitors"][0]["visible_tag_mask"]

    wait_for(lambda: current().get("is_focused") and current().get("is_fullscreen"), "native focus")
    first = mask()
    require(first == 1, f"unexpected initial tag {first}")
    def verify_key(name, code):
        before = len(NATIVE.events(events))
        run(env, "xdotool", "key", "--clearmodifiers", name)
        wait_for(lambda: NATIVE.key_received(NATIVE.events(events)[before:], code),
                 f"focused native key {name}")

    verify_key("d", 32)
    capture = NATIVE.X11.RootCapture(env["DISPLAY"])
    capture.root = int(outer)
    observations = []
    try:
        for index, tag in enumerate((1, 2, 1)):
            if index:
                F.command(ipc, "view", {"value": tag})
            frame, observation = stable_tag(capture, tag, mask, current)
            frame.save(out / f"tag-{index}.png")
            observations.append(observation)
        verify_key("b", 48)

        def complete_png():
            path = next((work / "XDG_PICTURES_DIR").rglob("screenshot-*.png"), None)
            if path:
                # The encoder may still be writing when the path first appears.
                with Image.open(path) as image:
                    image.load()
                    require(image.size == (1280, 800) and blue_points(image.convert("RGB")) == 9,
                            "native screenshot differs from restored window")
                return path
            return None

        F.command(ipc, "screenshot_fullscreen", {})
        screenshot = wait_for(complete_png, "native compositor PNG")
        shutil.copyfile(screenshot, out / "compositor.png")
    finally:
        capture.close()

    calls = portal_case(children, args.portal.resolve(), native, out)
    require(current().get("is_focused"), "portal did not preserve native focus")
    verify_key("c", 46)
    F.command(ipc, "killclient", {})
    require(child.wait(timeout=8) == 0, "xdg close did not retire the client")
    wait_for(lambda: not current(), "client removal")
    F.command(ipc, "quit", {})
    require(wm.wait(timeout=10) == 0, "nested session exited uncleanly")
    return {"tags": observations, "refresh": refresh, "client_exit": child.returncode,
            "session_exit": wm.returncode, "portal": calls}


def record(args, out, case, backend, files):
    command = [sys.executable, ROOT / "scripts/acceptance_evidence.py", "record",
               "--case", case, "--level", "isolated", "--status", "pass", "--backend", backend,
               "--config", out / "config_wayland.toml", "--binary", args.jwm.resolve(),
               "--binary", args.client.resolve()]
    dependencies = ["src", "Cargo.toml", "Cargo.lock", "vendor/smithay/src",
                    "vendor/smithay/Cargo.toml", "vendor/smithay/build.rs", "crates/jwm_shell/Cargo.toml",
                    "crates/jwm_shell/examples/native_shell_client.rs", "crates/jwm_shell/Cargo.lock",
                    "scripts/test-daily-isolated.py", "scripts/test-terminal-exit-wayland.py",
                    "scripts/test-terminal-exit-x11.py", "scripts/acceptance_evidence.py",
                    "eva/tests/desktop-ipc.py"]
    if backend == "host":
        command.extend(["--binary", args.portal.resolve(), "--config", out / "dismiss-picker"])
        dependencies.extend(["portal/src", "portal/Cargo.toml", "portal/build.rs",
                             "crates/jwm_ipc_transport/src", "crates/jwm_ipc_transport/Cargo.toml"])
    for dep in dependencies:
        command.extend(["--dependency", dep])
    for name in ["observations.json", *files]:
        command.extend(["--evidence", out / name])
    path = out / f"{case}.json"
    subprocess.run([*command, "--output", path], check=True)
    return json.loads(path.read_text())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--jwm", type=Path, default=ROOT / "target/release/jwm")
    parser.add_argument("--client", type=Path,
                        default=ROOT / "crates/jwm_shell/target/debug/examples/native_shell_client")
    parser.add_argument("--portal", type=Path, default=ROOT / "target/debug/jwm-portal")
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    for signum in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(signum, interrupt)
    for exe in (args.jwm, args.client, args.portal, "gdbus", "xdotool", "Xvfb", "dbus-run-session"):
        require(shutil.which(str(exe)), f"missing executable {exe}")
    out = args.output.resolve()
    out.mkdir(mode=0o700, parents=True, exist_ok=False)
    children = F.Children()
    with tempfile.TemporaryDirectory(prefix="jwm-daily-") as directory:
        try:
            observations = exercise(args, children, Path(directory), out)
        finally:
            children.close()
    (out / "observations.json").write_text(json.dumps(observations, indent=2) + "\n")
    records = [
        record(args, out, "compositor-isolated", "wayland-nested",
               ["nested.log", "client.events", "compositor.png", "tag-0.png", "tag-1.png", "tag-2.png"]),
        record(args, out, "session-host-isolated", "host", ["portal.log", "choices.log"]),
    ]
    report = daily_gate(records)
    (out / "daily.json").write_text(json.dumps(report, indent=2) + "\n")
    require(report["isolated_ready"], "isolated evidence rejected, see daily.json")
    print("Both isolated daily-drive cases passed. Physical cases remain separate.")


if __name__ == "__main__":
    main()
