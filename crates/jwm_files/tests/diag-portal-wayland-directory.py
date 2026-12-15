#!/usr/bin/env python3
"""Verify installed portal routing and a real GTK chooser in nested JWM Wayland."""
import argparse
import contextlib
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import shlex
import shutil
import signal
import socket
import struct
import subprocess
import time
import tomllib
import traceback

from gi.repository import Gio, GLib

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


def prepare_flatpak(work, env, log, source):
    sandbox = work / "flatpak-build"
    runtime = sandbox / "runtime"
    app = sandbox / "app"
    libraries = runtime / "usr/lib"
    for path in (libraries, runtime / "files", app / "files/bin", app / "export"):
        path.mkdir(parents=True, exist_ok=True)
    app_id = "org.jwm.FilesProbe"
    platform = app_id + ".Platform"

    def tool(*argv, timeout=20):
        result = subprocess.run(list(map(str, argv)), capture_output=True, text=True,
                                env=env, timeout=timeout)
        with log.open("a", encoding="utf-8") as f:
            f.write(f"{argv!r} rc={result.returncode}\n{result.stdout}{result.stderr}\n")
        require(result.returncode == 0,
                f"sandbox fixture command failed: {argv[:2]}: {result.stderr[-500:].strip()}")
        return result.stdout.strip()

    arch = tool("flatpak", "--default-arch")
    require(arch == "x86_64", "this isolated fixture packages the runner's x86_64 libraries")
    (runtime / "metadata").write_text(f"[Runtime]\nname={platform}\n")
    (app / "metadata").write_text(
        f"[Application]\nname={app_id}\nruntime={platform}/{arch}/probe\ncommand=chooser-probe\n")
    flags = shlex.split(tool("pkg-config", "--cflags", "--libs", "gio-2.0"))
    build = ("gcc", "-O2", "-Wall", "-Wextra", "-Werror", source)
    bootstrap = sandbox / "probe-host-abi"
    tool(*build, "-o", bootstrap, *flags)
    dependencies = tool("ldd", bootstrap)
    interpreter = re.search(r"Requesting program interpreter: ([^]]+)\]", tool("readelf", "-l", bootstrap))
    require(interpreter is not None and "not found" not in dependencies, "incomplete runtime bootstrap")
    loader = Path(interpreter[1])
    earlier = set()
    for line in dependencies.splitlines():
        dep = re.search(r"(?:=>\s*|^\s*)(/\S+)", line)
        if dep:
            path = Path(dep[1])
            require(path.name not in earlier, "duplicate runtime SONAME")
            earlier.add(path.name)
            shutil.copy2(path, libraries / path.name)
    require((libraries / loader.name).is_file(), "stock glibc loader was not included")
    binary = app / "files/bin/chooser-probe"
    tool(*build, "-o", binary, f"-Wl,--dynamic-linker=/usr/lib/{loader.name}",
         "-Wl,--disable-new-dtags,-rpath,/usr/lib", *flags)
    repo = sandbox / "repo"
    tool("flatpak", "build-export", "--runtime", repo, runtime, "probe")
    tool("flatpak", "build-export", repo, app, "probe")
    tool("flatpak", "remote-add", "--user", "--no-gpg-verify", "--no-enumerate", "fixture", repo.as_uri())
    tool("flatpak", "install", "--user", "--noninteractive", "--assumeyes",
         "fixture", f"runtime/{platform}/{arch}/probe")
    tool("flatpak", "install", "--user", "--noninteractive", "--assumeyes",
         "fixture", f"app/{app_id}/{arch}/probe")
    permissions = tool("flatpak", "info", "--user", "--show-permissions", app_id)
    require(not re.search(r"(^filesystems=|^shared=.*network|^sockets=.*(session-bus|system-bus))",
                          permissions, re.MULTILINE), "sandbox fixture unexpectedly gained broad permissions")
    return app_id, hashlib.sha256(binary.read_bytes()).hexdigest()


def run(args, out, report):
    with contextlib.nullcontext(args.root) as work:
        env = {"PATH": "/usr/bin:/bin", "LANG": "C.UTF-8", "LC_ALL": "C.UTF-8",
               "DBUS_SESSION_BUS_ADDRESS": os.environ["DBUS_SESSION_BUS_ADDRESS"],
               "DBUS_SYSTEM_BUS_ADDRESS": f"unix:path={work}/no-system-bus",
               "LIBGL_ALWAYS_SOFTWARE": "1", "WINIT_X11_SCALE_FACTOR": "1",
               "GSETTINGS_BACKEND": "memory", "RUST_LOG": "info"}
        runtime = Path(os.environ["XDG_RUNTIME_DIR"])
        env["XDG_RUNTIME_DIR"] = str(runtime)
        for key, leaf in (("HOME", "home"),
                          ("XDG_CONFIG_HOME", "config"), ("XDG_CACHE_HOME", "cache"),
                          ("XDG_DATA_HOME", "data"), ("XDG_STATE_HOME", "state")):
            (work / leaf).mkdir(mode=0o700, exist_ok=True)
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
                conn.connect(str(runtime / "jwm-ipc.sock"))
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
            paths = [p for p in runtime.glob("wayland-*") if p.is_socket()]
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
            ids = cmd("xdotool", "search", "--sync", "--all", "--onlyvisible", "--pid",
                      jwm.pid, "--name", r"^JWM \(wayland-winit\)$").splitlines()
            require(len(ids) == 1 and ids[0].isdigit(), "no unique owned JWM outer XID")
            xid = ids[0]
            cmd("xdotool", "windowfocus", "--sync", xid)
            require(cmd("xdotool", "getwindowfocus", "-f") == xid, "outer JWM window not focused")
            report["setup"] = {"backend": "wayland-winit", "outer_xid": xid,
                               "nested_peer_pid": jwm.pid, "socket": display,
                               "xvfb_peer_pid": xvfb.pid, "wrong_cookie_denied": True}
            native = {k: v for k, v in env.items() if k not in ("DISPLAY", "XAUTHORITY")}
            native.update(WAYLAND_DISPLAY=display, XDG_CURRENT_DESKTOP="JWM",
                          XDG_SESSION_TYPE="wayland", GDK_BACKEND="wayland",
                          G_MESSAGES_DEBUG="all")
            cmd("dbus-update-activation-environment", "WAYLAND_DISPLAY", "XDG_CURRENT_DESKTOP",
                "XDG_SESSION_TYPE", "GDK_BACKEND", e=native)
            report["phase"] = "installed-desktop-discovery"
            save()
            broker = launch("broker", args.broker, "--verbose", e=native)
            con = Gio.bus_get_sync(Gio.BusType.SESSION, None)

            def call(dest, path, interface, method, params, response):
                return con.call_sync(dest, path, interface, method, params,
                                     GLib.VariantType.new(response),
                                     Gio.DBusCallFlags.NONE, 3500, None).unpack()

            dbus = "org.freedesktop.DBus"
            desk = "org.freedesktop.portal.Desktop"
            gtk = "org.freedesktop.impl.portal.desktop.gtk"
            public = "/org/freedesktop/portal/desktop"
            chooser = "org.freedesktop.portal.FileChooser"
            request = "org.freedesktop.portal.Request"

            def lookup(method, name, response):
                return call(dbus, "/org/freedesktop/DBus", dbus, method,
                            GLib.Variant("(s)", (name,)), response)[0]

            def portal_ready():
                require(broker.poll() is None, "private broker exited")
                try:
                    return lookup("GetConnectionUnixProcessID", desk, "(u)") == broker.pid
                except GLib.Error:
                    return False

            wait(portal_ready, "private broker did not acquire the public name", 20)
            config_path = str(work / "config/xdg-desktop-portal/jwm-portals.conf")
            wait(lambda: config_path in read(out / "broker.log"),
                 "installed JWM config was not discovered by the broker")
            chooser_version = call(desk, public, "org.freedesktop.DBus.Properties", "Get",
                                   GLib.Variant("(ss)", (chooser, "version")), "(v)")[0]
            require(chooser_version >= 1, "public FileChooser not exported")
            owner = lookup("GetNameOwner", desk, "(s)")
            corpus = work / "chooser fixture"
            corpus.mkdir()
            protected = corpus / "机房 % file.txt"
            protected.write_bytes(b"not granted by an Esc dismissal\n")
            seen = {}
            ident = con.signal_subscribe(
                owner, request, "Response", None, None, Gio.DBusSignalFlags.NONE,
                lambda _c, _sender, path, _i, _s, result, _d:
                    seen.setdefault(path, []).append(result.unpack()), None,
            )
            title = "JWM installed Wayland chooser cancel"
            options = {"handle_token": GLib.Variant("s", "jwm_installed_wayland_idle"),
                       "current_folder": GLib.Variant("ay", os.fsencode(corpus) + b"\0")}
            handle, = call(desk, public, chooser, "OpenFile",
                           GLib.Variant("(ssa{sv})", ("", title, options)), "(o)")

            gtk_pid = lookup("GetConnectionUnixProcessID", gtk, "(u)")
            gtk_process = Path(f"/proc/{gtk_pid}")
            gtk_env = dict(row.split(b"=", 1) for row in
                           (gtk_process / "environ").read_bytes().split(b"\0") if b"=" in row)
            require((gtk_process / "exe").resolve() == args.gtk, "wrong chooser provider executable")
            require(gtk_env.get(b"WAYLAND_DISPLAY") == os.fsencode(display)
                    and gtk_env.get(b"GDK_BACKEND") == b"wayland"
                    and b"DISPLAY" not in gtk_env and b"XDG_DESKTOP_PORTAL_DIR" not in gtk_env,
                    "Gtk chooser did not launch with the owned Wayland-only environment")
            report["route"] = {"public_version": chooser_version, "broker_pid": broker.pid,
                               "config": config_path, "provider": gtk, "provider_pid": gtk_pid,
                               "native_wayland_socket": display, "descriptor_override": False}
            save()

            def current_dialog():
                rows = [row for row in ipc("query", "get_windows") if row.get("name") == title]
                require(len(rows) <= 1, "ambiguous native dialog title")
                if not rows:
                    return None
                row = rows[0]
                require(row.get("pid") == gtk_pid, "the real chooser provider did not own the Wayland surface")
                return row

            window = wait(current_dialog, "GTK chooser did not register as a native JWM window", 15)
            ipc("command", "focus_window", {"id": window["id"]})
            wait(lambda: (current_dialog() or {}).get("is_focused"),
                 "installed chooser did not receive native focus")
            cmd("import", "-window", xid, str(out / "wayland-chooser.png"), command_timeout=8)
            require(cmd("xdotool", "getwindowfocus", "-f") == xid, "outer input focus changed")
            cmd("xdotool", "key", "--clearmodifiers", "Escape")
            def response():
                ctx = GLib.MainContext.default()
                while ctx.pending():
                    ctx.iteration(False)
                return seen.get(handle)

            try:
                [(code, data)] = wait(response, "Esc did not receive one public chooser response")
                wait(lambda: current_dialog() is None, "cancelled dialog remained open")
                require(code in (1, 2) and not data.get("uris"), "dismissal unexpectedly granted a file")
                require(protected.read_bytes() == b"not granted by an Esc dismissal\n",
                        "cancel case unexpectedly changed its host fixture")
            finally:
                con.signal_unsubscribe(ident)
            report["phase"] = "flatpak-setup"
            save()
            # Stock Flatpak checks the runner's system bus before installing an
            # app. Keep the runtime app isolated using its permissions, not a
            # fictitious system bus address in the Flatpak CLI environment.
            flatpak_env = {key: value for key, value in native.items()
                           if key not in ("DBUS_SYSTEM_BUS_ADDRESS", "G_MESSAGES_DEBUG")}
            app_id, app_sha = prepare_flatpak(work, flatpak_env, out / "flatpak-build.log",
                                             args.flatpak_source)
            documents = "org.freedesktop.portal.Documents"
            document_path = "/org/freedesktop/portal/documents"
            call(documents, document_path, documents, "GetMountPoint", None, "(ay)")
            require(cmd("findmnt", "-n", "-o", "FSTYPE", "--mountpoint",
                        runtime / "doc", e=native).startswith("fuse."), "no real Documents FUSE mount")
            report["flatpak"] = {"app_id": app_id, "fixture_binary_sha256": app_sha, "cases": []}

            def lookup_document(path):
                return call(documents, document_path, documents, "Lookup",
                            GLib.Variant("(ay)", (os.fsencode(path) + b"\0",)), "(s)")[0]

            def app_documents():
                return call(documents, document_path, documents, "List",
                            GLib.Variant("(s)", (app_id,)), "(a{say})")[0]

            def app_case(mode):
                report["phase"] = "sandbox-" + mode
                save()
                folder = work / ("sandbox-fixture-" + mode)
                folder.mkdir()
                target = folder / ("别存 100% proof.txt" if mode == "save" else "机房 β 100% proof")
                decoy = folder / "机房 β 100% proof copy"
                decoy_payload = b"wrong directory remains ungranted\n"
                decoy.mkdir()
                (decoy / "identity.txt").write_bytes(decoy_payload)
                payload = (b"JWM Flatpak selected destination payload\n" if mode == "save"
                           else b"exact chooser content verified inside the sandbox\n")
                if mode != "save":
                    target.mkdir()
                    (target / "identity.txt").write_bytes(payload)
                require((mode == "save" and not target.exists() or mode != "save" and not lookup_document(target))
                        and not lookup_document(decoy),
                        "host fixtures unexpectedly already present in the document store")
                previous_grants = app_documents()
                title = "JWM Flatpak Wayland chooser " + mode
                client = launch("sandbox-" + mode, "flatpak", "run", "--user", app_id,
                                mode, folder, target.name, decoy.name, title, e=flatpak_env)
                client_log = out / ("sandbox-" + mode + ".log")
                def sandbox_denied():
                    require(client.poll() is None, "Flatpak client exited before consent: " + read(client_log)[-500:])
                    return "sandbox-preflight: exact-and-decoy-denied" in read(client_log)
                wait(sandbox_denied, "no sandbox denial receipt before user choice")

                def active():
                    matches = [row for row in ipc("query", "get_windows")
                               if row.get("name") == title]
                    require(len(matches) <= 1, "ambiguous Flatpak chooser window")
                    if not matches:
                        return None
                    require(matches[0].get("pid") == gtk_pid, "wrong owner of the Flatpak chooser dialog")
                    return matches[0]

                dlg = wait(active, "Flatpak request never created a native GTK chooser", 15)
                ipc("command", "focus_window", {"id": dlg["id"]})
                wait(lambda: (active() or {}).get("is_focused"), "sandbox chooser did not receive focus")
                cmd("import", "-window", xid, str(out / ("flatpak-" + mode + ".png")), command_timeout=8)

                def press(*keys):
                    require((active() or {}).get("is_focused"), "inner chooser focus changed")
                    require(cmd("xdotool", "getwindowfocus", "-f") == xid, "outer input focus changed")
                    cmd("xdotool", "key", "--clearmodifiers", *keys)

                if mode == "cancel":
                    press("Escape")
                elif mode == "save":
                    require(not target.exists(), "save target appeared before confirmation")
                    press("Return")
                else:
                    # Enter the literal path with GTK's Unicode input sequence on the
                    # Wayland surface, avoiding the unrelated outer X11 clipboard.
                    press("ctrl+l", "ctrl+a")
                    for part in re.findall(r"[\x20-\x7e]+|[^\x20-\x7e]", str(target)):
                        require((active() or {}).get("is_focused"), "inner path entry lost focus")
                        if part.isascii():
                            cmd("xdotool", "type", "--clearmodifiers", "--delay", "12", "--", part)
                        else:
                            press("ctrl+shift+u", *format(ord(part), "x"), "space")
                    press("Return")
                require(client.wait(timeout=25) == 0, "sandbox client failed: " + read(client_log)[-800:])
                wait(lambda: active() is None, "native sandbox chooser did not close")
                trace = read(client_log)
                require((decoy / "identity.txt").read_bytes() == decoy_payload and not lookup_document(decoy),
                        "same-name-like decoy changed or was granted")
                receipt = {"operation": mode, "window_id": dlg["id"], "direct_denial": True}
                if mode == "cancel":
                    require(re.search(r"^sandbox-cancel: status=[12] uris=0$", trace, re.MULTILINE)
                            and not lookup_document(target) and app_documents() == previous_grants
                            and (target / "identity.txt").read_bytes() == payload, "fresh cancellation granted or changed a file")
                    receipt["uris"] = 0
                else:
                    match = re.search(rf"^sandbox-document: mode={mode} id=([a-f0-9]+) sha256=([a-f0-9]{{64}})$",
                                      trace, re.MULTILINE)
                    require(match is not None and (target / "identity.txt").read_bytes() == payload
                            and match[2] == hashlib.sha256(payload).hexdigest(),
                            "sandbox content was not the exact expected byte stream")
                    grant, sha = match.groups()
                    raw_path, allowed = call(documents, document_path, documents, "Info",
                                             GLib.Variant("(s)", (grant,)), "(aya{sas})")
                    require(Path(os.fsdecode(bytes(raw_path).rstrip(b"\0"))) == target
                            and lookup_document(target) == grant and "read" in allowed.get(app_id, ())
                            and (mode != "save" or "write" in allowed.get(app_id, ())),
                            "document grant did not point to this exact host path/app")
                    receipt.update(document_id=grant, sha256=sha, host_path=str(target),
                                   application_permissions=allowed[app_id])
                report["flatpak"]["cases"].append(receipt)
                save()
                print("Flatpak Wayland " + json.dumps(receipt, ensure_ascii=False), flush=True)

            for mode in ("cancel", "open"):
                app_case(mode)
            report.update(phase="complete", cancel={"status": code, "uris": [], "native_window": window["id"]})
            save()
            print("installed Wayland chooser: GTK provider owned the native window; Escape granted no URI", flush=True)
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
    p.add_argument("--root", type=Path, required=True)
    p.add_argument("--out", type=Path, required=True)
    p.add_argument("--jwm", type=Path, required=True)
    p.add_argument("--broker", type=Path, required=True)
    p.add_argument("--gtk", type=Path, required=True)
    p.add_argument("--flatpak-source", type=Path, required=True)
    a = p.parse_args()
    a.flatpak_source = a.flatpak_source.resolve(strict=True)
    a.root, a.out, a.jwm, a.broker, a.gtk = (
        path.resolve() for path in (a.root, a.out, a.jwm, a.broker, a.gtk)
    )
    if (os.geteuid() == 0 or os.getenv("JWM_INSTALLED_PORTAL_ISOLATED") != "1"
            or not os.getenv("DBUS_SESSION_BUS_ADDRESS")
            or any(name in os.environ for name in ("DISPLAY", "XAUTHORITY", "WAYLAND_DISPLAY",
                                                   "WAYLAND_SOCKET", "XDG_DESKTOP_PORTAL_DIR"))
            or Path(os.environ["HOME"]).resolve() != a.root / "home"
            or Path(os.environ["XDG_DATA_HOME"]).resolve() != a.root / "data"
            or Path(os.environ["XDG_RUNTIME_DIR"]).resolve() != Path(f"/run/user/{os.getuid()}")):
        p.error("requires an owned CI workspace and a fresh private D-Bus session")
    runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    lease = runtime.stat()
    entries = sorted(entry.name for entry in runtime.iterdir())
    print(f"fixture runtime owner={lease.st_uid} mode={lease.st_mode & 0o777:o} startup entries={entries}", flush=True)
    # Shell already checked freshness before launching the private D-Bus.
    # That bus may create an owned socket in XDG_RUNTIME_DIR before Python starts.
    if (lease.st_uid != os.getuid() or lease.st_mode & 0o077
            or any(entry == "doc" or entry == "jwm-ipc.sock" or entry.startswith("wayland-")
                   for entry in entries)):
        p.error("requires an owner-only runtime without an existing compositor or document mount")
    a.out.mkdir(parents=True, exist_ok=True)
    with a.jwm.open("rb") as file:
        report = {"jwm_sha256": hashlib.file_digest(file, "sha256").hexdigest(),
                  "status": "failed", "phase": "startup",
                  "scope": "installed metadata, nested JWM Wayland, locked-down Flatpak fixture; not hardware"}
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
