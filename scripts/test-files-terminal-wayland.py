#!/usr/bin/env python3
"""Drive the real Files shortcut and foot PTY inside private nested Wayland."""
import argparse
import json
import os
from pathlib import Path
import re
import select
import shutil
import signal
import subprocess
import sys
import tempfile
import time


def replace_setting(text, section, key, value, required=True):
    group = re.compile(r"(?ms)^\[" + re.escape(section) + r"\]\n(.*?)(?=^\[|\Z)")
    match = group.search(text)
    if match is None:
        if required:
            raise AssertionError(f"missing fixture section {section}")
        return text
    field = re.compile(r"(?m)^" + re.escape(key) + r"\s*=.*$")
    body, count = field.subn(lambda _: f"{key} = {value}", match[1])
    if count != 1 and required:
        raise AssertionError(f"expected one fixture field {section}.{key}, found {count}")
    return text[:match.start(1)] + body + text[match.end(1):]


def bounded(predicate, what, seconds=14):
    deadline, latest = time.monotonic() + seconds, None
    while time.monotonic() < deadline:
        try:
            if value := predicate():
                return value
        except (ValueError, OSError, subprocess.SubprocessError) as error:
            latest = repr(error)
        time.sleep(0.03)
    raise AssertionError(f"{what}: timeout, last error {latest}")


def identity(path):
    observed = path.stat()
    return f"{observed.st_dev}:{observed.st_ino}"


def matching_owned_window(rows, pid, name):
    # JWM's get_windows serializes WindowInfo.name, not an xdg-shell "title" key.
    found = [row for row in rows if row.get("pid") == pid]
    assert len(found) <= 1, found
    return found[0] if found and found[0].get("name") == name else None


def prepare_terminal_fixture(root, chosen, env, foot):
    shell = root / "proof-shell"
    shell.write_text('''#!/bin/sh
set -eu
test -t 0
test -z "${DISPLAY:-}"
test -n "$WAYLAND_DISPLAY"
/usr/bin/stat -c '%d:%i' . > "$JWM_WL_FILES_FIXTURE/shell.tmp"
mv -- "$JWM_WL_FILES_FIXTURE/shell.tmp" "$JWM_WL_FILES_FIXTURE/shell.receipt"
sleep 2
''')
    adapter = root / "terminal-adapter"
    adapter.write_text('''#!/bin/sh
set -eu
root=$JWM_WL_FILES_FIXTURE
exec 2>"$root/foot.log"
test "$1" = -e
shift
mv -- "$JWM_WL_FILES_CHOSEN" "$root/original"
mkdir -- "$JWM_WL_FILES_CHOSEN"
printf '%s\n' "$$" > "$root/adapter.receipt"
exec "$JWM_WL_FILES_FOOT" --title='JWM Files Native Foot Fixture' \
  --app-id=org.jwm.FilesFootFixture /usr/bin/env "SHELL=$root/proof-shell" "$@"
''')
    shell.chmod(0o700)
    adapter.chmod(0o700)
    env.update(JWM_WL_FILES_FIXTURE=str(root), JWM_WL_FILES_CHOSEN=str(chosen),
               JWM_WL_FILES_FOOT=foot)
    descriptor = "org.jwm.FilesFootFixture.desktop"
    data = Path(env["XDG_DATA_HOME"])
    for leaf in ["applications", "xdg-terminals"]:
        (data / leaf).mkdir(mode=0o700)
        (data / leaf / descriptor).write_text(
            "[Desktop Entry]\nType=Application\nName=Native Foot Fixture\n"
            f"Exec={adapter}\nTryExec={adapter}\nCategories=System;TerminalEmulator;\n"
            "Terminal=false\nX-TerminalArgExec=-e\nX-ExecArg=-e\n"
        )
    (Path(env["XDG_CONFIG_HOME"]) / "xdg-terminals.list").write_text(descriptor + "\n")


def run(args, root, log):
    env = {"PATH": "/usr/bin:/bin", "LANG": "C.UTF-8", "LC_ALL": "C.UTF-8",
           "LIBGL_ALWAYS_SOFTWARE": "1", "LP_NUM_THREADS": "2", "WINIT_X11_SCALE_FACTOR": "1",
           "DBUS_SYSTEM_BUS_ADDRESS": f"unix:path={root}/absent-system-bus"}
    for var, leaf in (("HOME", "home"), ("XDG_RUNTIME_DIR", "runtime"),
                      ("XDG_CONFIG_HOME", "config"), ("XDG_DATA_HOME", "data"),
                      ("XDG_CACHE_HOME", "cache"), ("XDG_STATE_HOME", "state")):
        folder = root / leaf
        folder.mkdir(mode=0o700)
        env[var] = str(folder)
    env["XDG_CONFIG_DIRS"] = str(root / "empty")
    env["XDG_DATA_DIRS"] = "/usr/share" if args.portal_probe else str(root / "empty")
    (root / "empty").mkdir()
    required = ["Xvfb", "xdotool", "dbus-daemon"]
    if not (args.drag_test or args.portal_probe or args.wheel_test):
        required.extend(["xdg-terminal-exec", "foot"])
    for tool in required:
        assert shutil.which(tool, path=env["PATH"]), tool
    chosen = root / os.fsdecode(b"held-%20-\x80")
    chosen.mkdir()
    expected = identity(chosen)
    if not (args.drag_test or args.portal_probe or args.wheel_test):
        prepare_terminal_fixture(root, chosen, env, shutil.which("foot", path=env["PATH"]))
    owned = []

    def spawn(argv, child_env=None, **kw):
        child = subprocess.Popen(list(map(str, argv)), env=child_env or env, stdout=log,
                                 stderr=log, start_new_session=True, umask=0o022, **kw)
        owned.append(child)
        return child

    def command(*argv):
        return subprocess.check_output(list(map(str, argv)), env=env, text=True,
                                       stderr=log, timeout=10)

    def jwm_query(name):
        answer = json.loads(command(args.jwm_tool, "msg", name, "--raw"))
        assert answer.get("success", True), answer
        return answer.get("data", answer)

    def exact_window(pid, name):
        return matching_owned_window(jwm_query("get_windows"), pid, name)

    try:
        # Give both JWM and the separate GTK client an explicit private bus;
        # neither may block on nor access an ambient desktop session.
        read, write = os.pipe()
        try:
            spawn(["dbus-daemon", "--session", "--nofork", f"--print-address={write}"],
                  pass_fds=(write,))
            os.close(write)
            write = None
            assert select.select([read], [], [], 10)[0], "private D-Bus not ready"
            address = os.read(read, 1024).decode().strip()
            assert address.startswith("unix:"), address
            env["DBUS_SESSION_BUS_ADDRESS"] = address
        finally:
            os.close(read)
            if write is not None:
                os.close(write)
        width, height = (1920, 1000) if args.drag_test or args.portal_probe or args.keyboard_test or args.wheel_test else (1280, 800)
        read, write = os.pipe()
        try:
            spawn(["Xvfb", "-displayfd", write, "-screen", "0", f"{width}x{height}x24",
                   "-nolisten", "tcp", "-noreset"], pass_fds=(write,))
            os.close(write)
            write = None
            assert select.select([read], [], [], 10)[0], "private Xvfb not ready"
            identifier = os.read(read, 32).decode().strip()
            assert identifier.isdecimal(), identifier
            env["DISPLAY"] = ":" + identifier
        finally:
            os.close(read)
            if write is not None:
                os.close(write)
        command(args.jwm, "--backend", "wayland-winit", "--gen-config")
        cfg = root / "config/jwm/config_wayland.toml"
        text = cfg.read_text()
        text = replace_setting(text, "status_bar", "show_bar", "false")
        text = replace_setting(text, "status_bar", "name", '"/bin/true"')
        text = replace_setting(text, "desktop_shell", "enabled", "false", required=False)
        cfg.write_text(text)
        command(args.jwm, "--backend", "wayland-winit", "--check-config")
        compositor_env = dict(env)
        if args.wheel_test and os.environ.get("JWM_FILES_WHEEL_PHASE_PROBE") == "1":
            compositor_env["JWM_DIAGNOSTIC_WHEEL_PHASE"] = "1"
            ab = os.environ.get("JWM_FILES_WHEEL_PHASE_AB")
            assert ab in (None, "control", "midpoint")
            if ab == "midpoint":
                compositor_env["JWM_DIAGNOSTIC_WHEEL_MIDPOLL"] = "1"
        compositor = spawn([args.jwm, "--backend", "wayland-winit"], compositor_env)
        outer = bounded(lambda: command("xdotool", "search", "--name", "JWM ").strip(),
                        "outer JWM output").splitlines()[0]
        command("xdotool", "windowsize", outer, width, height)
        command("xdotool", "windowfocus", outer)
        bounded(lambda: jwm_query("get_monitors"), "real nested output")
        runtime = Path(env["XDG_RUNTIME_DIR"])
        socket = bounded(lambda: next((p.name for p in runtime.glob("wayland-*")
                                       if p.is_socket()), None), "private native Wayland socket")
        native = dict(env, WAYLAND_DISPLAY=socket, GDK_BACKEND="wayland",
                      GSK_RENDERER="cairo", GTK_A11Y="none")
        del native["DISPLAY"]
        if args.wheel_test:
            run_wheel(args, root, log, native, env["DISPLAY"], outer, compositor.pid, spawn)
            return
        if args.keyboard_test:
            native.update(
                JWM_FILES_KEY_FIXTURE_ROOT=str(root),
                JWM_FILES_KEY_JWM_TOOL=str(args.jwm_tool),
                JWM_FILES_KEY_PARENT_WINDOW=outer,
                JWM_FILES_KEY_PARENT_DISPLAY=env["DISPLAY"],
                JWM_FILES_TWO_WINDOW_KEY_PRIVATE_DISPLAY=socket,
                JWM_FILES_TWO_WINDOW_KEY_PAIRS=os.environ.get("JWM_FILES_TWO_WINDOW_KEY_PAIRS", "8"),
            )
            keyboard = spawn([args.keyboard_test, "bench_ui::two_window::keyboard::concurrent_native_keyboard",
                              "--exact", "--ignored", "--nocapture"], native)
            assert keyboard.wait(timeout=120) == 0, "nested JWM keyboard fixture failed"
            log.flush()
            output = Path(log.name).read_text(errors="replace").splitlines()
            for marker in ("files-two-window-key-backend native-jwm-nested-wayland",
                           f"files-two-window-key-result pairs={native['JWM_FILES_TWO_WINDOW_KEY_PAIRS']} focused_controls=12"):
                assert output.count(marker) == 1, marker
            for line in output:
                if line.startswith("files-two-window-"):
                    print(line)
            return
        if args.portal_probe:
            import importlib.util
            from contextlib import contextmanager
            native.pop("GTK_A11Y", None)
            descriptors = root / "portal-descriptors"
            descriptors.mkdir(mode=0o700)
            native.update(XDG_DESKTOP_PORTAL_DIR=str(descriptors), XDG_CURRENT_DESKTOP="JWM",
                          XDG_DATA_DIRS="/usr/share", NO_AT_BRIDGE="0")
            config = Path(__file__).resolve().parents[1] / "portal/dist"
            for source in (Path("/usr/share/xdg-desktop-portal/portals/gtk.portal"),
                           config / "jwm.portal", config / "jwm-portals.conf"):
                shutil.copyfile(source, descriptors / source.name)
            desktop_config = Path(native["XDG_CONFIG_HOME"]) / "xdg-desktop-portal"
            desktop_config.mkdir()
            shutil.copyfile(config / "jwm-portals.conf", desktop_config / "jwm-portals.conf")
            native.pop("WAYLAND_DISPLAY")

            class Seat:
                wayland = runtime / socket
                owner = compositor

                def message(self, *argv):
                    assert argv == ("-t", "get_tree"), argv
                    return {"nodes": [
                        dict(row, app_id=row["class"], focused=row["is_focused"])
                        for row in jwm_query("get_windows") if row.get("pid")
                    ]}

                def screenshot(self, output):
                    command("import", "-window", outer, output)

                # Inject into the outer window, not directly into Chrome or its client surface.
                def key_after_browser_focus(self, key):
                    assert command("xdotool", "getwindowfocus").strip() == outer
                    command("xdotool", "key", "--clearmodifiers", key)

            @contextmanager
            def seat_context(_root, backend):
                assert _root == root and backend == "wayland"
                from unittest.mock import patch
                with patch.dict(os.environ, dict(native, WAYLAND_DISPLAY=socket), clear=True):
                    yield Seat()

            spec = importlib.util.spec_from_file_location("nested_chrome_probe", args.portal_probe)
            driver = importlib.util.module_from_spec(spec)
            sys.path.insert(0, str(args.portal_probe.parent))
            outer_env = dict(os.environ)
            try:
                os.environ.clear()
                os.environ.update(native)
                spec.loader.exec_module(driver)
                driver.main(root, args.evidence, args.broker, args.chrome, seat_context=seat_context)
            finally:
                os.environ.clear()
                os.environ.update(outer_env)
            return
        if args.drag_test:
            native.update(
                JWM_FILE_DND_FIXTURE=str(root),
                JWM_FILE_DND_POINTER_DRIVER=str(Path(__file__).resolve()),
                JWM_FILE_DND_X11_HOST_DISPLAY=env["DISPLAY"],
                JWM_FILE_DND_OUTER=outer,
                JWM_FILE_DND_JWM_TOOL=str(args.jwm_tool),
            )
            fixture = spawn([args.drag_test,
                             "wayland_acceptance::native_jwm_wayland_drop_copies_one_exact_file",
                             "--exact", "--ignored", "--nocapture"], native)
            assert fixture.wait(timeout=60) == 0, "native Files pointer fixture failed"
            output = Path(log.name).read_text(errors="replace").splitlines()
            for marker in (
                "GTK4 Wayland drag copy: hover and outside release wrote nothing; conflict retained exact target",
                "GTK4 Wayland drag copy: real inter-window pointer copied exact native bytes and kept source and clipboard",
                "GTK4 Wayland drag folder copy: physical drop kept existing tree, then copied exact nested bytes without moving source",
                "GTK4 Wayland row drag copy: rebound native-name twin copied exactly; stale row drop wrote nothing",
                "GTK4 Wayland folder row target: stationary rebound drop wrote nothing; fresh file and folder copies stayed inside the chosen directory",
                "GTK4 Wayland folder icon target: stationary rebound drop wrote nothing; fresh file and folder copies stayed inside the chosen directory",
                "GTK4 Wayland folder icon target: reflow of live tiles cleared acceptance, stale release wrote nothing",
                "GTK4 Wayland preview keyboard: Space toggled focused Markdown source; Escape and ordinary Space closed",
                "GTK4 Wayland image zoom: small fit stayed native; large fit upgraded to full size, scrolled both axes, and reset on the next file",
                "GTK4 Wayland preview siblings: real Ctrl+Page keys skipped a symlink, stayed at the boundary, and rejected a replaced entry; switching tabs closed the old preview",
                "GTK4 Wayland preview controls: pointer Next and Tab/Space Previous selected exact files; Escape closed",
                "GTK4 Wayland preview reveal: selected offscreen row and icon came into view without stealing popup focus",
                "GTK4 Wayland wheel preview: wheel alone kept selection, pointer and Space opened exact live row",
                "GTK4 Wayland cut as copy: explicit action copied across distinct devices, preserved source and conflict, and left no pending move",
            ):
                assert output.count(marker) == 1, marker
                print(marker)
            return
        browser = spawn([args.files, "--", chosen], native)
        displayed = os.fsencode(chosen).decode("utf-8", "backslashreplace")
        native_browser = bounded(lambda: exact_window(browser.pid, "JWM Files · " + displayed),
                                 "native GTK Files view and committed raw directory")
        assert native_browser.get("is_on_view"), native_browser
        print("GTK4 Wayland terminal: native Files PID and exact raw directory matched", flush=True)
        command("xdotool", "windowfocus", outer)
        command("xdotool", "key", "--clearmodifiers", "ctrl+shift+Return")
        adapter_receipt = root / "adapter.receipt"
        pid = int(bounded(lambda: adapter_receipt.read_text().strip(), "packaged selector receipt"))
        bounded(lambda: exact_window(pid, "JWM Files Native Foot Fixture"),
                "real foot Wayland toplevel")
        receipt = root / "shell.receipt"
        observed = bounded(lambda: receipt.read_text().strip(), "actual PTY directory identity")
        assert observed == expected
        assert identity(root / "original") == expected and identity(chosen) != expected
        print("GTK4 Wayland terminal: real nested JWM key launched native foot PTY in exact held directory")
    except BaseException:
        try:
            print("private compositor window rows:", jwm_query("get_windows"), flush=True)
        except (OSError, ValueError, subprocess.SubprocessError):
            pass
        for file in (root / "foot.log", Path(log.name)):
            if file.is_file():
                print(f"--- {file.name} ---")
                print("\n".join(file.read_text(errors="replace").splitlines()[-60:]))
        raise
    finally:
        for child in reversed(owned):
            try:
                os.killpg(child.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
        for child in reversed(owned):
            try:
                child.wait(timeout=2)
            except subprocess.TimeoutExpired:
                os.killpg(child.pid, signal.SIGKILL)
                child.wait(timeout=2)


def drag_pointer(root, tool, outer, host_display, window_pid, role, x, y):
    """Translate a fixture's native client point and inject into its private host."""
    assert host_display.startswith(":") and host_display[1:].isdecimal()
    assert role in ("source", "target", "preview")
    assert int(window_pid) > 1 and int(outer) > 1
    x, y = int(x), int(y)
    assert 0 <= x < 2400 and 0 <= y < 1200

    def command(argv, env):
        return subprocess.check_output(argv, env=env, text=True, timeout=5)

    client_env = dict(os.environ)
    assert "DISPLAY" not in client_env
    runtime = Path(client_env["XDG_RUNTIME_DIR"])
    assert runtime == root / "runtime" and runtime.is_dir()
    assert (runtime / client_env["WAYLAND_DISPLAY"]).is_socket()
    rows = json.loads(command([tool, "msg", "get_windows", "--raw"], client_env))
    assert rows.get("success", True), rows
    rows = [row for row in rows["data"] if row.get("pid") == int(window_pid)]
    assert len(rows) == (3 if role == "preview" else 2), rows

    if role == "source":
        title = f"JWM Files · {root / 'files-dnd-source'}"
        source = [row for row in rows if row.get("name") == title]
        assert len(source) == 1, rows
        source = source[0]
        if not source.get("is_focused"):
            # GTK 4.6 can use a keyboard-enter serial that arrived just after
            # the press when dragging from an unfocused window. Focus first,
            # so the subsequent physical press owns the implicit drag serial.
            response = json.loads(command(
                [tool, "msg", "focus_window", "--args", json.dumps({"id": source["id"]}), "--raw"],
                client_env,
            ))
            assert response.get("success", True), response

    def rect(kind):
        title = ("JWM Files · Preview" if kind == "preview"
                 else f"JWM Files · {root / ('files-dnd-' + kind)}")
        found = [row for row in rows if row.get("name") == title]
        assert len(found) == 1, rows
        row = found[0]
        return tuple(int(row[key]) for key in ("x", "y", "w", "h"))

    a, b = rect("source"), rect("target")
    assert all(w >= 250 and h >= 250 for _, _, w, h in (a, b)), (a, b)
    assert (a[0] + a[2] <= b[0] or b[0] + b[2] <= a[0]
            or a[1] + a[3] <= b[1] or b[1] + b[3] <= a[1]), (a, b)
    wx, wy, ww, wh = rect("preview") if role == "preview" else (a if role == "source" else b)
    assert x < ww and y < wh, (role, x, y, a, b)
    gx, gy = wx + x, wy + y
    assert 0 <= gx < 1920 and 0 <= gy < 1000, (gx, gy)
    host_env = dict(client_env, DISPLAY=host_display)
    del host_env["WAYLAND_DISPLAY"]
    command(["xdotool", "mousemove", "--window", outer, str(gx), str(gy)], host_env)


def wheel_xtest_helper():
    """Fixed Button5 injector, only on the private, already verified Xvfb host."""
    import ctypes as c
    assert os.environ.get("DISPLAY", "").startswith(":")
    assert os.environ["DISPLAY"][1:].isdecimal()
    assert Path(os.environ["XDG_RUNTIME_DIR"]).parent.name.startswith("jwm-files-wayland-")
    assert os.environ["JWM_FILE_WHEEL_PARENT_WINDOW"].isdecimal()
    assert os.environ["JWM_FILE_WHEEL_JWM_PID"].isdecimal()
    x = c.CDLL("libX11.so.6")
    t = c.CDLL("libXtst.so.6")
    x.XOpenDisplay.argtypes = [c.c_char_p]
    x.XOpenDisplay.restype = c.c_void_p
    x.XFlush.argtypes = [c.c_void_p]
    x.XSync.argtypes = [c.c_void_p, c.c_int]
    x.XCloseDisplay.argtypes = [c.c_void_p]
    t.XTestFakeButtonEvent.argtypes = [c.c_void_p, c.c_uint, c.c_int, c.c_ulong]
    display = x.XOpenDisplay(None)
    assert display, "cannot open the owned private Xvfb"
    def stamp():
        return time.clock_gettime_ns(time.CLOCK_MONOTONIC) // 1000

    try:
        x.XSync(display, 0)
        print("ready", flush=True)
        for line in sys.stdin:
            if line == "quit\n":
                return
            assert line == "wheel\n"
            before = stamp()
            assert t.XTestFakeButtonEvent(display, 5, 1, 0)
            assert t.XTestFakeButtonEvent(display, 5, 0, 0)
            x.XFlush(display)
            flushed = stamp()
            x.XSync(display, 0)
            print(before, flushed, stamp(), flush=True)
    finally:
        x.XCloseDisplay(display)


def main():
    if sys.argv[1:] == ["--wheel-xtest-helper"]:
        wheel_xtest_helper()
        return
    if len(sys.argv) == 5 and sys.argv[1] == "--fixture-pointer":
        drag_pointer(
            Path(os.environ["JWM_FILE_DND_FIXTURE"]),
            os.environ["JWM_FILE_DND_JWM_TOOL"],
            os.environ["JWM_FILE_DND_OUTER"],
            os.environ["JWM_FILE_DND_X11_HOST_DISPLAY"],
            os.getppid(), *sys.argv[2:],
        )
        return
    parser = argparse.ArgumentParser(description=__doc__)
    for option in ("jwm", "jwm-tool"):
        parser.add_argument("--" + option, type=lambda p: Path(p).resolve(), required=True)
    group = parser.add_mutually_exclusive_group(required=True)
    group.add_argument("--files", type=lambda p: Path(p).resolve())
    group.add_argument("--drag-test", type=lambda p: Path(p).resolve())
    group.add_argument("--keyboard-test", type=lambda p: Path(p).resolve(strict=True))
    group.add_argument("--wheel-test", type=lambda p: Path(p).resolve(strict=True))
    group.add_argument("--portal-probe", type=lambda p: Path(p).resolve(strict=True))
    for option in ("broker", "chrome", "evidence"):
        parser.add_argument("--" + option, type=lambda p: Path(p).resolve())
    args = parser.parse_args()
    if args.portal_probe:
        assert args.broker.is_file() and args.chrome.is_file() and args.evidence.is_dir()
    if args.keyboard_test or args.wheel_test:
        assert args.evidence.is_dir()
    with tempfile.TemporaryDirectory(prefix="jwm-files-wayland-") as directory:
        root = Path(directory)
        log_path = args.evidence / "jwm-session.log" if args.portal_probe or args.keyboard_test or args.wheel_test else root / "session.log"
        with log_path.open("w") as log:
            run(args, root, log)


def wheel_cpu_snapshot(pid):
    # comm may contain spaces or close-parentheses; numbered fields begin after
    # the last close-parenthesis. starttime guards against PID reuse.
    import time
    values = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
    return (int(values[19]), int(values[11]) + int(values[12]), time.monotonic_ns())


def wheel_cpu_delta(label, before, after):
    assert before[0] == after[0] and before[1] <= after[1] and before[2] < after[2]
    print(f"files-native-wheel-cpu phase={label} ticks={after[1]-before[1]} "
          f"elapsed_ns={after[2]-before[2]} ticks_per_second={os.sysconf('SC_CLK_TCK')}",
          flush=True)


def run_wheel(args, root, log, native, host_display, outer, jwm_pid, spawn):
    # The host X11 wheel goes through Winit, not zwlr_virtual_pointer axis.
    # GTK remains on the private Wayland socket and cannot use Xwayland.
    pairs = int(os.environ.get("JWM_FILES_NATIVE_WHEEL_PAIRS", "1"))
    assert pairs in (1, 32), "native wheel runs are bounded to one or 32 pairs"
    sizes = (10000, 100000) if pairs == 1 else (100000, 1000000)
    filesystem = subprocess.check_output(["stat", "-f", "--format=%T", root],
                                         text=True, timeout=5).strip()
    print(f"files-native-wheel-fixture pairs={pairs} filesystem={filesystem}", flush=True)
    for entries in sizes:
        directory = root / str(entries)
        directory.mkdir(mode=0o700)
        (directory / "00-fresh-window-probe").touch()
        fd = os.open(directory, os.O_DIRECTORY | os.O_RDONLY)
        try:
            for i in range(1, entries):
                os.close(os.open(f"entry-{i:06}", os.O_CREAT | os.O_EXCL | os.O_WRONLY,
                                 0o600, dir_fd=fd))
        finally:
            os.close(fd)
    order = [(pair, entries) for pair in range(1, pairs + 1)
             for entries in (sizes if pair % 2 else sizes[::-1])]
    ab = os.environ.get("JWM_FILES_WHEEL_PHASE_AB")
    if ab is not None:
        import time
        idle = wheel_cpu_snapshot(jwm_pid)
        time.sleep(2)
        before = wheel_cpu_snapshot(jwm_pid)
        wheel_cpu_delta("idle_before_clients", idle, before)
        print(f"files-native-wheel-cadence mode={ab}", flush=True)
    for block, (pair, entries) in enumerate(order, 1):
        print(f"files-native-wheel-block block={block} pair={pair} entries={entries}", flush=True)
        directory = root / str(entries)
        run_env = dict(native, JWM_FILE_FRESH_WINDOW_ROOT=str(directory),
                       JWM_FILE_FRESH_WINDOW_ENTRIES=str(entries),
                       JWM_FILE_MEASURE_FIRST_PAINT="1",
                       JWM_FILE_FRESH_NATIVE_WHEEL_DISPLAY=host_display,
                       JWM_FILE_WHEEL_PARENT_WINDOW=outer,
                       JWM_FILE_WHEEL_JWM_PID=str(jwm_pid),
                       JWM_FILE_WHEEL_JWM_TOOL=str(args.jwm_tool))
        if os.environ.get("JWM_FILES_WHEEL_XTEST_CONTROL") == "1":
            run_env["JWM_FILE_WHEEL_XTEST_HELPER"] = str(Path(__file__).resolve())
            run_env["JWM_FILE_WHEEL_XTEST_BLOCK"] = str(block)
        log.flush()
        start = Path(log.name).stat().st_size
        test = spawn([args.wheel_test, "--exact", "bench_ui::fresh_window_child",
                      "--ignored", "--nocapture"], run_env)
        assert test.wait(timeout=90) == 0, f"nested native wheel failed at {entries} entries"
        log.flush()
        with Path(log.name).open("rb") as output:
            output.seek(start)
            lines = output.read().decode(errors="replace").splitlines()
        for marker in ("JWM_FILES_FIRST_CORRECT_ROW_PAINTED", "JWM_FILES_FRESH_WINDOW_PAINTED",
                       "files-native-wheel-ingress backend=jwm-wayland-winit focus=exact hover=list",
                       f"files-native-wheel-control quiet_without_input entries={entries}",
                       f"files-native-wheel-result entries={entries} steps=12"):
            assert lines.count(marker) == 1, marker
        steps = [line for line in lines if line.startswith("files-native-wheel step=")]
        assert len(steps) == 12
        for index, line in enumerate(steps, 1):
            assert line.startswith(f"files-native-wheel step={index} entries={entries} ")
            assert float(line.rsplit("adjustment_delta=", 1)[1]) == 93.0, line
        arms = [line for line in lines if line.startswith("files-native-wheel-xtest-arm ")]
        if os.environ.get("JWM_FILES_WHEEL_XTEST_CONTROL") == "1":
            assert len(arms) == 12
            for step, line in enumerate(arms, 1):
                mode = "persistent" if (step + (block - 1) // 2) % 2 == 0 else "spawn"
                assert line.split()[:5] == ["files-native-wheel-xtest-arm", f"block={block}",
                    f"step={step}", f"entries={entries}", f"arm={mode}"]
        else:
            assert not arms
        if os.environ.get("JWM_FILES_WHEEL_PHASE_PROBE") == "1":
            phase = [line for line in lines if line.startswith("jwm-nested-wheel-phase ")]
            assert len(phase) == 12, (block, phase)
            for step, line in enumerate(phase, 1):
                assert line.startswith(f"jwm-nested-wheel-phase sequence={12 * (block - 1) + step} ")
        for line in lines:
            if line.startswith(("files-native-wheel", "JWM_FILES_", "jwm-nested-wheel-phase ")):
                print(line, flush=True)
    if ab is not None:
        wheel_cpu_delta("active_including_client_startup", before, wheel_cpu_snapshot(jwm_pid))
    print(f"files-native-wheel-complete pairs={pairs} blocks={len(order)} steps={12 * len(order)}", flush=True)


if __name__ == "__main__":
    main()

