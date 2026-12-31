#!/usr/bin/env python3
"""Owned Xvfb host -> JWM wayland-winit -> real Fcitx/Pinyin -> native GTK Files."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import signal
import socket
import struct
import subprocess
import tempfile
import time
import traceback

try:
    import tomllib
except ModuleNotFoundError:  # Python 3.10
    import tomli as tomllib

EXPECTED = "你好"
KEYS = [49, 23, 35, 30, 24]  # Linux evdev n i h a o, US layout.
PROFILE = """[Groups/0]
Name=Default
Default Layout=us
DefaultIM=pinyin

[Groups/0/Items/0]
Name=keyboard-us
Layout=

[Groups/0/Items/1]
Name=pinyin
Layout=

[GroupOrder]
0=Default
"""


def read(path):
    return path.read_text(errors="replace") if path.exists() else ""


def require(value, label):
    if not value:
        raise AssertionError(label)
    return value


def wait(get, label, seconds=10):
    end = time.monotonic() + seconds
    while True:
        value = get()
        if value:
            return value
        require(time.monotonic() < end, label)
        time.sleep(0.05)


def config_flags(path):
    text = path.read_text()
    for section, key in (("status_bar", "show_bar"),
                         ("behavior", "eva_companion_enabled"),
                         ("animation", "enabled"),
                         ("desktop_shell", "enabled")):
        table = re.search(r"(?ms)^\[" + section + r"\]\n(.*?)(?=^\[|\Z)", text)
        if not table:
            require(section == "desktop_shell", f"missing [{section}]")
            text += f"\n[{section}]\n{key} = false\n"
        else:
            body, count = re.subn(r"(?m)^\s*" + key + r"\s*=.*$", f"{key} = false", table[1])
            require(count <= 1, f"duplicate {section}.{key}")
            if not count:
                body = f"{key} = false\n" + body
            text = text[:table.start(1)] + body + text[table.end(1):]
        require(tomllib.loads(text)[section][key] is False, f"cannot disable {section}.{key}")
    path.write_text(text)


def grabbed_presses(text):
    return [int(k) for k in re.findall(
        r"zwp_input_method_keyboard_grab_v2[@#]\d+\.key\(\s*\d+\s*,\s*\d+\s*,\s*(\d+)\s*,\s*1\s*\)",
        text)]


def check_result_shortcut(text):
    # Focusing the result ends Fcitx's keyboard grab during Alt+Down. The
    # releases can arrive in either order, but each must reach GTK once.
    keys = []
    depressed = None
    for event, args in re.findall(r"wl_keyboard[@#]\d+\.(key|modifiers)\(([^)]*)\)", text):
        fields = [int(value) for value in args.split(",")]
        if event == "modifiers":
            depressed = fields[1]
        elif fields[2:4] == [57, 1]:  # Space on the focused result
            require(keys[:2] == [(56, 1), (108, 1)] and sorted(keys[2:]) == [(56, 0), (108, 0)],
                    f"unbalanced Alt+Down at IME deactivation: {keys}")
            require(depressed == 0, f"modifiers still depressed before Space: {depressed}")
            return True
        elif fields[2] in (56, 108):
            keys.append((fields[2], fields[3]))
    return False


def events(text, object_name, event):
    return re.findall(rf'{object_name}[@#]\d+\.{event}\("([^"]*)"', text)


def after_done(text, event):
    markers = re.findall(r"zwp_text_input_v3[@#]\d+\.(preedit_string|commit_string|done)\(", text)
    return event in markers and "done" in markers[markers.index(event) + 1:]


def timeout_signal(*_):
    raise TimeoutError("fixture deadline reached")


def display_paths(number):
    return Path(f"/tmp/.X11-unix/X{number}"), Path(f"/tmp/.X{number}-lock")


def display_state(number):
    outer, lock = display_paths(number)
    names = {line.split()[-1] for line in Path("/proc/net/unix").read_text().splitlines()
             if line.split()}
    return {"filesystem_socket": os.path.lexists(outer), "lock": os.path.lexists(lock),
            "unix_socket": str(outer) in names, "abstract_socket": "@" + str(outer) in names}


def stop_xvfb(child):
    """Only signal the directly spawned child; Xvfb removes its own paths."""
    if child.poll() is not None:
        return "already-exited", child.returncode
    child.terminate()
    try:
        return "SIGTERM", child.wait(timeout=3)
    except subprocess.TimeoutExpired:
        child.kill()
        return "SIGKILL-fallback", child.wait(timeout=2)


def run(args, out, report):
    with tempfile.TemporaryDirectory(prefix="jwm-fcitx-") as temp:
        work = Path(temp)
        env = {"PATH": "/usr/bin:/bin", "LANG": "C.UTF-8", "LC_ALL": "C.UTF-8",
               "DBUS_SESSION_BUS_ADDRESS": os.environ["DBUS_SESSION_BUS_ADDRESS"],
               "DBUS_SYSTEM_BUS_ADDRESS": f"unix:path={work}/no-system-bus",
               "LIBGL_ALWAYS_SOFTWARE": "1", "WINIT_X11_SCALE_FACTOR": "1",
               "GSETTINGS_BACKEND": "memory", "RUST_LOG": "info", "TMPDIR": str(work),
               "JWM_NESTED_XWAYLAND": "0", "JWM_X11_GESTURE_FALLBACK": "0", "JWM_LOG_DIR": ""}
        for key, leaf in (("HOME", "home"), ("XDG_RUNTIME_DIR", "run"),
                          ("XDG_CONFIG_HOME", "config"), ("XDG_CACHE_HOME", "cache"),
                          ("XDG_DATA_HOME", "data"), ("XDG_STATE_HOME", "state")):
            (work / leaf).mkdir(mode=0o700)
            env[key] = str(work / leaf)
        procs = []
        xvfb = None
        display_number = 203
        outer_report = {"display": f":{display_number}", "owned_pid": None}
        report["outer_display"] = outer_report

        def verify_outer():
            require(xvfb is not None and xvfb.poll() is None, "owned Xvfb not live")
            require(Path(f"/proc/{xvfb.pid}/exe").resolve() == Path("/usr/bin/Xvfb").resolve(),
                    "wrong Xvfb executable")
            with socket.socket(socket.AF_UNIX) as conn:
                conn.settimeout(2)
                conn.connect("/tmp/.X11-unix/X" + env["DISPLAY"][1:])
                peer = struct.unpack("3i", conn.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
            require(peer[:2] == (xvfb.pid, os.getuid()), "wrong outer Xvfb peer")

        def cmd(*argv, e=env, command_timeout=8):
            if argv[0] in ("xdotool", "xdpyinfo"):
                verify_outer()
            completed = subprocess.run(list(map(str, argv)), env=e, text=True, capture_output=True,
                                       timeout=command_timeout)
            with (out / "commands.log").open("a") as log:
                log.write(f"{argv!r} rc={completed.returncode}\n{completed.stdout}{completed.stderr}\n")
            require(completed.returncode == 0, f"command failed: {argv[0]}")
            return completed.stdout.strip()

        def launch(label, *argv, e=env):
            with (out / (label + ".log")).open("wb") as log:
                p = subprocess.Popen(list(map(str, argv)), env=e, stdout=log, stderr=log,
                                     stdin=subprocess.DEVNULL, start_new_session=True)
            procs.append(p)
            return p

        def save():
            (out / "result.json").write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n")

        def ipc(key, name, args_=None):
            with socket.socket(socket.AF_UNIX) as conn:
                conn.settimeout(2)
                conn.connect(str(work / "run/jwm-ipc.sock"))
                peer = struct.unpack("3i", conn.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
                require(peer[:2] == (jwm.pid, os.getuid()), "wrong inner IPC peer")
                conn.sendall(json.dumps({key: name, "args": args_ or {}}).encode() + b"\n")
                with conn.makefile("rb") as stream:
                    message = json.loads(stream.readline(1024 * 1024))
                require(message.get("success") is True, f"IPC {name} failed")
                return message.get("data")

        def inner_ready():
            require(jwm.poll() is None, "JWM exited at startup")
            try:
                version = ipc("query", "get_version")
            except (OSError, ValueError):
                return None
            require(version["backend"] == "wayland-winit", "unexpected JWM backend")
            paths = [p for p in (work / "run").glob("wayland-*") if p.is_socket()]
            require(len(paths) <= 1, "ambiguous inner Wayland display")
            if paths:
                with socket.socket(socket.AF_UNIX) as check:
                    check.settimeout(2)
                    check.connect(str(paths[0]))
                    peer = struct.unpack("3i", check.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
                require(peer[:2] == (jwm.pid, os.getuid()), "wrong inner Wayland peer")
                return paths[0].name

        try:
            report["phase"] = "outer-and-nested-setup"
            save()
            auth = work / "authority"
            wrong = work / "wrong-authority"
            for path in (auth, wrong):
                parts = (b"", b"", b"MIT-MAGIC-COOKIE-1", secrets.token_bytes(16))
                with os.fdopen(os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "wb") as f:
                    f.write(struct.pack("!H", 65535)
                            + b"".join(struct.pack("!H", len(part)) + part for part in parts))
            env["XAUTHORITY"] = str(auth)
            # Explicit display gets a real native lock file. Xvfb -displayfd
            # can omit that lock, enabling nested XWayland to collide with it.
            outer_path, lock = display_paths(display_number)
            outer_report["preflight"] = display_state(display_number)
            save()
            require(not any(outer_report["preflight"].values()),
                    "fixed outer display/lock/socket not free; no foreign cleanup attempted")
            env["DISPLAY"] = f":{display_number}"
            xvfb = launch("xvfb", "/usr/bin/Xvfb", env["DISPLAY"], "-auth", auth,
                           "-screen", "0", "1280x900x24", "-nolisten", "tcp", "-noreset")
            outer_report["owned_pid"] = xvfb.pid

            def x_ready():
                require(xvfb.poll() is None, "owned Xvfb exited")
                return lock.is_file() and outer_path.is_socket()

            wait(x_ready, "owned outer Xvfb socket/lock not ready", 8)
            require(lock.read_text().strip() == str(xvfb.pid), "wrong outer Xvfb lock owner")
            verify_outer()
            outer_report["peer_and_lock_verified"] = True
            cmd("xdpyinfo")
            rejected = subprocess.run(["/usr/bin/xdpyinfo"], env={**env, "XAUTHORITY": str(wrong)},
                                      capture_output=True, timeout=5)
            require(rejected.returncode != 0, "wrong outer Xauthority admitted")
            cmd("xdpyinfo")
            cmd(args.jwm, "--backend", "wayland-winit", "--gen-config")
            cfg = work / "config/jwm/config_wayland.toml"
            config_flags(cfg)
            cmd(args.jwm, "--backend", "wayland-winit", "--check-config")
            jwm = launch("jwm", args.jwm, "--backend", "wayland-winit")
            display = wait(inner_ready, "nested IPC/Wayland did not start", 20)
            require("nested XWayland disabled by JWM_NESTED_XWAYLAND=0" in read(out / "jwm.log"),
                    "native-only session did not disable nested XWayland")
            ids = cmd("xdotool", "search", "--sync", "--all", "--onlyvisible", "--pid",
                      jwm.pid, "--name", r"^JWM \(wayland-winit\)$").splitlines()
            require(len(ids) == 1 and ids[0].isdigit(), "no unique owned JWM outer XID")
            xid = ids[0]
            cmd("xdotool", "windowfocus", "--sync", xid)
            require(cmd("xdotool", "getwindowfocus", "-f") == xid, "outer JWM window not focused")
            report["setup"] = {"backend": "wayland-winit", "outer_xid": xid,
                               "nested_peer_pid": jwm.pid, "socket": display,
                               "xvfb_peer_pid": xvfb.pid, "wrong_cookie_denied": True}
            report["phase"] = "native-input-method-setup"
            save()

            native = {k: v for k, v in env.items() if k not in ("DISPLAY", "XAUTHORITY")}
            native.update(WAYLAND_DISPLAY=display, XDG_SESSION_TYPE="wayland", WAYLAND_DEBUG="client")
            profile = work / "config/fcitx5/profile"
            profile.parent.mkdir()
            profile.write_text(PROFILE)
            receipt = work / "run/files-pinyin-acceptance"
            receipt.mkdir(mode=0o700)
            fcitx = launch("fcitx", "fcitx5", "--disable=cloudpinyin", e=native)
            app_env = {**native, "GDK_BACKEND": "wayland", "GIO_USE_VFS": "local",
                       "GIO_USE_VOLUME_MONITOR": "unix", "GTK_A11Y": "test"}
            if args.shortcuts:
                app_env["JWM_FILES_PINYIN_SHORTCUTS"] = "1"
            if args.preview:
                case = "preview_ui::find_acceptance::native_preview_find_accepts_real_pinyin_and_restores_focus"
                title = "JWM Files · Preview"
            else:
                case = "index_native_name_acceptance::native_fcitx_pinyin_commit_does_not_submit_filename_search"
                title = "JWM Files · 查找子目录文件名"
            files = launch("files", args.files, "--exact", case, "--ignored",
                           "--nocapture", "--test-threads=1", e=app_env)
            fcitx_log, files_log = out / "fcitx.log", out / "files.log"

            def tracked_panel():
                require(files.poll() is None and fcitx.poll() is None, "Files or Fcitx exited")
                rows = [r for r in ipc("query", "get_windows")
                        if r.get("pid") == files.pid and r.get("name") == title]
                require(len(rows) <= 1, f"ambiguous Files panel: {title}")
                return rows[0] if rows else None

            wait(lambda: (receipt / "ready").is_file() and files.poll() is None,
                 f"Files panel did not become ready: {title}", 20)
            app_id = wait(tracked_panel, f"no owned Files panel: {title}")["id"]
            ipc("command", "focus_window", {"id": app_id})

            def inner_focused():
                target = tracked_panel()
                return target and target["id"] == app_id and target["is_focused"]

            wait(inner_focused, f"Files panel not focused natively: {title}")

            def frontend():
                ln, lf = read(files_log), read(fcitx_log)
                return (re.search(r"zwp_text_input_v3[@#]\d+\.enable\(", ln)
                        and re.search(r"zwp_input_method_v2[@#]\d+\.activate\(", lf)
                        and re.search(r"zwp_input_method_v2[@#]\d+\.grab_keyboard\(", lf))

            wait(frontend, "GTK text-input activation or Fcitx keyboard grab missing")
            cmd("fcitx5-remote", "-s", "pinyin", e=native)
            cmd("fcitx5-remote", "-o", e=native)
            # Fcitx 5.0 lacks fcitx5-remote -n, but exposes the same method
            # on our private session bus.
            if Path("/usr/bin/gdbus").is_file():
                current = cmd("gdbus", "call", "--session", "--dest", "org.fcitx.Fcitx5",
                              "--object-path", "/controller",
                              "--method", "org.fcitx.Fcitx.Controller1.CurrentInputMethod", e=native)
                require(current == "('pinyin',)", "Pinyin not active")
            else:
                require(cmd("fcitx5-remote", "-n", e=native) == "pinyin", "Pinyin not active")
            require(cmd("fcitx5-remote", e=native) == "2", "Fcitx engine not active")
            report["frontend"] = {"files_pid": files.pid, "inner_window": app_id,
                                  "ime_pid": fcitx.pid, "pinyin_active": True}
            report["phase"] = "real-key-preedit"
            save()

            def key(*keys):
                require(inner_focused(), "inner Files search focus changed")
                require(cmd("xdotool", "getwindowfocus", "-f") == xid, "outer input focus changed")
                cmd("xdotool", "key", "--delay", "80", *keys)

            def preedit_done(trace, predicate, *, exact_object=None, allow_initial_empty=False):
                pending = {}
                for oid, name, params in re.findall(
                        r"zwp_text_input_v3[@#](\d+)\.(preedit_string|done)\(([^\n]*)\)", trace):
                    if exact_object is not None and oid != exact_object:
                        continue
                    if name == "preedit_string":
                        pending[oid] = params.split(",", 1)[0]
                    else:
                        # text-input-v3 resets pending preedit after each done,
                        # so a new done with no preedit event clears the text.
                        field = pending.pop(oid, '""' if allow_initial_empty else None)
                        if predicate(field):
                            return oid
                return None

            def compose_pinyin():
                fl, nl = len(read(fcitx_log)), len(read(files_log))
                key("n", "i", "h", "a", "o")
                wait(lambda: grabbed_presses(read(fcitx_log)[fl:]) == KEYS,
                     "real outer keys did not reach Fcitx grab exactly once")
                active = wait(lambda: preedit_done(read(files_log)[nl:], lambda value: value == '"ni hao"'),
                              "GTK did not receive complete 'ni hao' preedit")
                require(not events(read(files_log)[nl:], "zwp_text_input_v3", "commit_string"),
                        "text committed without candidate selection")
                return fl, nl, active

            fl, nl, active = compose_pinyin()
            if args.shortcuts or args.preview:
                report["phase"] = "escape-cancels-preedit"
                save()
                preedit_end = len(read(files_log))
                key("Escape")
                wait(lambda: preedit_done(read(files_log)[preedit_end:],
                                          lambda value: value in ('""', "nil", "null", "(null)"),
                                          exact_object=active, allow_initial_empty=True),
                     "GTK did not receive a cleared preedit after Escape")
                require(grabbed_presses(read(fcitx_log)[fl:]) == KEYS + [1],
                        "one real Escape must reach Fcitx's keyboard grab")
                for log, protocol, start in ((files_log, "zwp_text_input_v3", nl),
                                             (fcitx_log, "zwp_input_method_v2", fl)):
                    require(not events(read(log)[start:], protocol, "commit_string"),
                            "Escape committed text instead of cancelling composition")
                (receipt / "escape-delivered").touch(exist_ok=False)
                wait(lambda: (receipt / "escape-checked").is_file() and files.poll() is None,
                     "Files did not retain entry focus and remain query-free after Escape")
                fl, nl, _ = compose_pinyin()

            report["phase"] = "candidate-commit-find" if args.preview else "candidate-commit-no-query"
            save()
            # Fcitx's default Return may commit raw Pinyin, not the candidate.
            selection_key, selection_code = ("space", 57) if args.shortcuts or args.preview else ("1", 2)
            key(selection_key)
            wait(lambda: (receipt / "committed").is_file() and files.poll() is None,
                 "candidate did not settle in the Files entry")
            app_trace, ime_trace = read(files_log)[nl:], read(fcitx_log)[fl:]
            require(events(app_trace, "zwp_text_input_v3", "commit_string") == [EXPECTED]
                    and events(ime_trace, "zwp_input_method_v2", "commit_string") == [EXPECTED]
                    and after_done(app_trace, "commit_string"),
                    "exact Unicode commit was not passed once from Fcitx to GTK")
            require(grabbed_presses(ime_trace) == KEYS + [selection_code],
                    f"candidate was not selected by one real {selection_key} press")
            report["phase"] = "preview-find-navigation" if args.preview else "one-explicit-search"
            save()

            key("Return")
            if args.preview:
                for receipt_name, next_key in (("second-match", "shift+Return"),
                                               ("first-match", "Escape"),
                                               ("find-closed", "Escape")):
                    wait(lambda: (receipt / receipt_name).is_file() and files.poll() is None,
                         f"missing preview find receipt: {receipt_name}")
                    key(next_key)
            elif args.shortcuts:
                report["phase"] = "native-result-preview"
                save()
                wait(lambda: (receipt / "result-ready").is_file() and files.poll() is None,
                     "explicit Return did not yield the sole Unicode result")
                _, previous, _ = compose_pinyin()
                wait(lambda: (receipt / "result-preedit").is_file() and files.poll() is None,
                     "Files did not observe real preedit over the existing result")
                key("alt+Down")
                (receipt / "result-preedit-shortcut-sent").touch(exist_ok=False)
                wait(lambda: (receipt / "result-preedit-shortcut-checked").is_file() and files.poll() is None,
                     "Alt+Down disturbed composition or result selection")
                key("Escape")
                wait(lambda: (receipt / "result-preedit-cleared").is_file() and files.poll() is None,
                     "Escape did not cancel the second composition")
                require(not events(read(files_log)[previous:], "zwp_text_input_v3", "commit_string"),
                        "the results shortcut or Escape unexpectedly committed second preedit")
                focus_start = len(read(files_log))
                key("alt+Down")
                wait(lambda: (receipt / "result-focused").is_file() and files.poll() is None,
                     "native Alt+Down did not select and focus the exact Unicode result", seconds=2)
                key("space")
                wait(lambda: check_result_shortcut(read(files_log)[focus_start:]),
                     "native Space did not reach Files after Alt+Down")
                wait(lambda: (receipt / "preview-ready").is_file() and files.poll() is None,
                     "Space on the result did not open the exact read-only preview")
                key("Escape")
            require(files.wait(timeout=15) == 0, "Files search assertion failed")
            require(events(read(files_log)[nl:], "zwp_text_input_v3", "commit_string") == [EXPECTED],
                    "an extra IME commit occurred during explicit search")
            if args.preview:
                marker = ("files-pinyin-preview-v1 escape_cancel=true space_commit=true "
                          "next=true previous=true escape_focus=true")
            elif args.shortcuts:
                marker = ("files-pinyin-shortcuts-v1 escape_cancel=true space_commit_queries=0 "
                          "submit_queries=1 preview_exact=true escape_focus=true")
            else:
                marker = "files-pinyin-search-v1 commit_queries=0 submit_queries=1 unicode_exact=true"
            require(read(files_log).splitlines().count(marker) == 1, "exact Files receipt missing")
            report.update(phase="complete", receipt=marker)
            save()
            print(marker, flush=True)
        finally:
            cleanup_errors = []
            for p in reversed(procs):
                if p is xvfb:
                    continue
                try:
                    # No signal after poll() has reaped this direct child.
                    if p.returncode is None:
                        try:
                            os.killpg(p.pid, signal.SIGKILL)
                        except ProcessLookupError:
                            pass
                    p.wait(timeout=3)
                except Exception as error:
                    cleanup_errors.append(repr(error))
            if xvfb is not None:
                try:
                    method, code = stop_xvfb(xvfb)
                    outer_report["cleanup"] = {"method": method, "returncode": code,
                                               "paths": display_state(display_number)}
                except Exception as error:
                    cleanup_errors.append(repr(error))
            else:
                outer_report["cleanup"] = {"method": "not-started",
                                           "paths": display_state(display_number)}
            # Report any residue but never unlink X11 socket/lock paths.
            if xvfb is not None and any(outer_report.get("cleanup", {}).get("paths", {}).values()):
                cleanup_errors.append("owned display left socket or lock residue")
            if cleanup_errors:
                outer_report["cleanup_errors"] = cleanup_errors
                raise RuntimeError("owned fixture process cleanup failed")


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--jwm", type=Path, required=True)
    p.add_argument("--files", type=Path, required=True)
    p.add_argument("--out", type=Path, required=True)
    modes = p.add_mutually_exclusive_group()
    modes.add_argument("--shortcuts", action="store_true")
    modes.add_argument("--preview", action="store_true", help="exercise Quick Preview find")
    a = p.parse_args()
    a.jwm, a.files, a.out = (path.resolve() for path in (a.jwm, a.files, a.out))
    if (os.geteuid() == 0 or os.getenv("JWM_FCITX_ISOLATED") != "1"
            or os.getenv("DISPLAY") or os.getenv("XAUTHORITY")
            or not os.getenv("DBUS_SESSION_BUS_ADDRESS") or os.getenv("WAYLAND_DISPLAY")
            or os.getenv("WAYLAND_SOCKET") or os.getenv("GSETTINGS_BACKEND") != "memory"):
        p.error("requires owned Xvfb and private D-Bus session on an unprivileged runner")
    a.out.mkdir(parents=True, exist_ok=False)

    def digest(path):
        fingerprint = hashlib.sha256()
        with path.open("rb") as f:
            while chunk := f.read(1024 * 1024):
                fingerprint.update(chunk)
        return fingerprint.hexdigest()

    report = {"binary_sha256": {"jwm": digest(a.jwm), "files": digest(a.files)},
              "mode": "preview" if a.preview else "shortcuts" if a.shortcuts else "digit-1",
              "status": "failed", "phase": "startup",
              "scope": "nested JWM wayland-winit, not physical hardware or installed desktop"}
    signal.signal(signal.SIGTERM, timeout_signal)
    try:
        run(a, a.out, report)
        report["status"] = "passed"
        return 0
    except Exception:
        traceback.print_exc()
        (a.out / "error.log").write_text(traceback.format_exc())
        return 1
    finally:
        (a.out / "result.json").write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n")


if __name__ == "__main__":
    raise SystemExit(main())
