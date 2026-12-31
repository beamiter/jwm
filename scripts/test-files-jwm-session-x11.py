#!/usr/bin/env python3
"""Run staged JWM + Files session integration on an owned private X11 display."""
import argparse
import json
import os
from pathlib import Path
import re
import selectors
import shlex
import shutil
import signal
import subprocess
import tempfile
import time
import urllib.parse
from xml.sax.saxutils import escape


APP = "org.jwm.Files.desktop"
PREVIOUS = "org.jwm.PreviousTest.desktop"
NAME = "org.freedesktop.FileManager1"


def wait(predicate, label, timeout=15):
    deadline, last = time.monotonic() + timeout, None
    while time.monotonic() < deadline:
        try:
            value = predicate()
            if value:
                return value
        except (OSError, ValueError, subprocess.SubprocessError) as error:
            last = error
        time.sleep(0.05)
    raise AssertionError(f"Timed out waiting for {label}: {last}")


def bounded_line(stream, process, label):
    """Do not hang forever if Xvfb or D-Bus fails before publishing its address."""
    deadline, data = time.monotonic() + 10, bytearray()
    with selectors.DefaultSelector() as selector:
        selector.register(stream, selectors.EVENT_READ)
        while time.monotonic() < deadline:
            if not selector.select(min(0.2, max(0, deadline - time.monotonic()))):
                assert process.poll() is None, f"{label} exited before startup"
                continue
            value = os.read(stream.fileno(), 1)
            assert value, f"{label} closed its startup pipe"
            if value == b"\n":
                return data.decode("utf-8")
            data.extend(value)
            assert len(data) < 4096, f"{label} startup line is too long"
    raise AssertionError(f"{label} did not publish its address")


def identity(pid):
    # starttime remains stable across exec and guards cleanup against PID reuse.
    text = Path(f"/proc/{pid}/stat").read_text()
    return text.rsplit(")", 1)[1].split()[19]


def run_case(prefix, work):
    children, logs, owner_pid, owner_identity, owner_fd = [], [], None, None, None
    env = {}
    for key, leaf in (("HOME", "home"), ("XDG_CONFIG_HOME", "config"),
                      ("XDG_DATA_HOME", "data"), ("XDG_STATE_HOME", "state"),
                      ("XDG_RUNTIME_DIR", "runtime"), ("XDG_CACHE_HOME", "cache"),
                      ("XDG_CONFIG_DIRS", "system-config")):
        (work / leaf).mkdir(mode=0o700)
        env[key] = str(work / leaf)
    (work / "system-data").mkdir()
    (work / "system-data/mime").symlink_to("/usr/share/mime", target_is_directory=True)
    (work / "bin").mkdir()
    env.update(PATH=f"{work / 'bin'}:{prefix / 'bin'}:/usr/bin:/bin",
               JWM_X11_GESTURE_FALLBACK="0", JWM_LOG_DIR="",
               XDG_DATA_DIRS=f"{prefix / 'share'}:{work / 'system-data'}",
               XDG_CURRENT_DESKTOP="jwm", DESKTOP_SESSION="jwm", XDG_SESSION_DESKTOP="jwm",
               XDG_SESSION_TYPE="x11", GDK_BACKEND="x11", GSK_RENDERER="cairo", GTK_A11Y="none",
               GTK_THEME="Adwaita", GIO_USE_VFS="local", GIO_USE_VOLUME_MONITOR="unix",
               LANG="C.UTF-8", LC_ALL="C.UTF-8", LIBGL_ALWAYS_SOFTWARE="1",
               DBUS_SYSTEM_BUS_ADDRESS=f"unix:path={work / 'no-system-bus'}")
    for name in ("jwm-files-default",):
        script = "#!/bin/sh\nprintf '%s\\n' \"$*\" >> " + shlex.quote(str(work / (name + ".argv"))) + "\n"
        command = shlex.quote(str(prefix / "bin" / name)) + ' "$@"'
        script += command + "\ncode=$?\nprintf '%s\\n' \"$code\" > " + shlex.quote(str(work / "helper.exit")) + '\nexit "$code"\n'
        launcher = work / "bin" / name
        launcher.write_text(script)
        launcher.chmod(0o755)

    def run(*argv, check=True):
        return subprocess.run(list(map(str, argv)), env=env, text=True, stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE, timeout=8, check=check)

    def spawn(argv, name, **kwargs):
        log = (work / name).open("wb")
        logs.append(log)
        process = subprocess.Popen(list(map(str, argv)), env=env, stderr=log,
                                   stdout=kwargs.pop("stdout", log), **kwargs)
        children.append(process)
        return process

    def dbus(method, *arguments):
        return run("gdbus", "call", "--session", "--dest", "org.freedesktop.DBus",
                   "--object-path", "/org/freedesktop/DBus", "--method",
                   "org.freedesktop.DBus." + method, *arguments, check=False)

    def owner():
        response = dbus("GetConnectionUnixProcessID", NAME)
        match = re.fullmatch(r"\(uint32 (\d+),\)\s*", response.stdout)
        return int(match[1]) if match else None

    try:
        read_fd, write_fd = os.pipe()
        try:
            server = spawn(["Xvfb", "-displayfd", str(write_fd), "-screen", "0", "1280x800x24",
                            "-nolisten", "tcp", "-noreset"], "xvfb.log", pass_fds=(write_fd,))
        finally:
            os.close(write_fd)
        with os.fdopen(read_fd, "rb", buffering=0) as display_pipe:
            display = bounded_line(display_pipe, server, "Xvfb")
        assert display.isdecimal(), display
        env["DISPLAY"] = ":" + display
        config = work / "bus.conf"
        config.write_text("<busconfig><type>session</type><listen>unix:tmpdir=/tmp</listen>"
                          "<auth>EXTERNAL</auth><policy context='default'><allow own='*'/>"
                          "<allow send_destination='*'/><allow receive_sender='*'/></policy>"
                          "<servicedir>" + escape(str(work / "data/dbus-1/services")) +
                          "</servicedir></busconfig>")
        bus = spawn(["dbus-daemon", "--nofork", "--config-file=" + str(config), "--print-address=1"],
                    "bus.log", stdout=subprocess.PIPE)
        env["DBUS_SESSION_BUS_ADDRESS"] = bounded_line(bus.stdout, bus, "D-Bus")
        applications = work / "data/applications"
        applications.mkdir()
        (applications / PREVIOUS).write_text("[Desktop Entry]\nType=Application\nName=Private previous handler\n"
                                             "Exec=/bin/true %f\nMimeType=inode/directory;\nNoDisplay=true\n")
        (applications / "mimeinfo.cache").write_text(f"[MIME Cache]\ninode/directory={PREVIOUS};\n")
        # Exercise the automatic policy with a system fallback. The helper
        # preserves an explicit folder choice in the user's config directory.
        generic = work / "system-config/mimeapps.list"
        before = f"[Default Applications]\ninode/directory={PREVIOUS};\n"
        generic.write_text(before)
        assert PREVIOUS in run("gio", "mime", "inode/directory").stdout.splitlines()[0]
        run(prefix / "bin/jwm", "--gen-config")
        configs = list((work / "config/jwm").glob("config_*.toml"))
        assert configs, "WM did not generate a private configuration"
        for config in configs:
            text = config.read_text()
            for section, key, value in (("behavior", "compositor", "false"),
                                        ("status_bar", "show_bar", "false"),
                                        ("status_bar", "name", '"/bin/true"'),
                                        ("animation", "enabled", "false")):
                pattern = rf"(?ms)(^\[{section}\]\n(?:(?!^\[).)*?^{key}[ \t]*=[ \t]*)[^\n]+"
                text, count = re.subn(pattern, lambda match: match[1] + value, text)
                assert count == 1, (section, key)
            if "[desktop_shell]" in text:
                text, count = re.subn(r"(?ms)(^\[desktop_shell\]\n(?:(?!^\[).)*?^enabled[ \t]*=[ \t]*)[^\n]+",
                                      lambda match: match[1] + "false", text)
                assert count == 1
            else:
                text += "\n[desktop_shell]\nenabled = false\n"
            config.write_text(text)
        wm = spawn([prefix / "bin/jwm", "--backend", "x11rb"], "wm.log")
        candidate = wait(owner, "session Files owner")
        candidate_identity = identity(candidate)
        arguments = Path(f"/proc/{candidate}/cmdline").read_bytes().split(b"\0")[:-1]
        assert arguments[1:] == [b"--file-manager-service", b"--jwm-session", str(wm.pid).encode()], arguments
        assert Path(f"/proc/{candidate}/exe").resolve() == (prefix / "bin/jwm-files").resolve()
        assert identity(candidate) == candidate_identity
        if hasattr(os, "pidfd_open"):
            owner_fd = os.pidfd_open(candidate)
            assert identity(candidate) == candidate_identity
        owner_pid, owner_identity = candidate, candidate_identity
        wait(lambda: (work / "helper.exit").exists(), "default helper completion")
        assert (work / "helper.exit").read_text().strip() == "0"
        assert (work / "jwm-files-default.argv").read_text().splitlines() == ["enable-jwm-session"]
        scoped = work / "config/jwm-mimeapps.list"
        assert f"inode/directory={APP};" in scoped.read_text()
        journal = json.loads((work / "state/jwm-files/jwm-session-default-v1/state.json").read_text())
        assert journal["phase"] == "enabled"
        assert generic.read_text() == before
        assert APP in run("gio", "mime", "inode/directory").stdout.splitlines()[0]
        print(f"WM {wm.pid}: helper exited 0, session defaults enabled; system fallback preserved", flush=True)
        source = work / "exact parent"
        source.mkdir()
        filename = b"native%\x80.txt"
        native = os.fsencode(source) + b"/" + filename
        with open(native, "wb") as target:
            target.write(b"private WM session reveal\n")
        uri = "file://" + urllib.parse.quote_from_bytes(native)
        reply = run("gdbus", "call", "--session", "--dest", NAME, "--object-path",
                    "/org/freedesktop/FileManager1", "--method", NAME + ".ShowItems", json.dumps([uri]), "")
        assert reply.stdout.strip() == "()", reply.stdout

        def revealed():
            value = json.loads(run(prefix / "bin/jwm-tool", "msg", "get_windows", "--raw").stdout)
            if isinstance(value, dict):
                assert value.get("success", True), value
                value = value["data"]
            (work / "windows.log").write_text(json.dumps(value, ensure_ascii=False))
            return next((window for window in value if window["name"] == f"JWM Files · {source}"), None)

        window = wait(revealed, "WM-managed exact parent window after ShowItems committed selection")
        assert owner() == owner_pid
        print(f"Files {owner_pid}: ShowItems selected {filename!r}, managed parent window {window['id']}", flush=True)
        wm.terminate()
        wm.wait(timeout=8)
        wait(lambda: dbus("NameHasOwner", NAME).stdout.strip() == "(false,)", "session owner release")
        assert bus.poll() is None and server.poll() is None
        assert dbus("ListNames").returncode == 0
        print("PASS: actual staged JWM/Files defaults, native reveal and WM-exit ownership release", flush=True)
    except BaseException:
        # Optional failure diagnostics only; xprop is not a test dependency.
        if "DISPLAY" in env and shutil.which("xprop", path=env["PATH"]):
            try:
                clients = run("xprop", "-root", "_NET_CLIENT_LIST", check=False)
                detail = [clients.stdout, clients.stderr]
                for xid in re.findall(r"0x[0-9a-fA-F]+", clients.stdout):
                    properties = run("xprop", "-id", xid, "_NET_WM_NAME", "WM_NAME", "_NET_WM_PID", check=False)
                    detail.extend((f"window {xid}\n", properties.stdout, properties.stderr))
                (work / "xproperties.log").write_text("".join(detail))
            except (OSError, subprocess.SubprocessError):
                pass
        raise
    finally:
        if owner_pid is not None:
            try:
                if owner_fd is not None and hasattr(signal, "pidfd_send_signal"):
                    signal.pidfd_send_signal(owner_fd, signal.SIGTERM)
                elif identity(owner_pid) == owner_identity:
                    os.kill(owner_pid, signal.SIGTERM)
            except (OSError, ValueError):
                pass
        if owner_fd is not None:
            os.close(owner_fd)
        for process in reversed(children):
            if process.poll() is None:
                process.terminate()
        for process in reversed(children):
            try:
                process.wait(timeout=4)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=4)
            if process.stdout:
                process.stdout.close()
        for log in logs:
            log.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--prefix", required=True, type=Path, help="absolute staged usr/local prefix")
    args = parser.parse_args()
    assert args.prefix.is_absolute(), "--prefix must be absolute"
    for name in ("jwm", "jwm-tool", "jwm-files", "jwm-files-default"):
        binary = args.prefix / "bin" / name
        assert binary.is_file() and os.access(binary, os.X_OK), binary
    for name in ("Xvfb", "dbus-daemon", "gdbus", "gio"):
        assert shutil.which(name), f"missing integration dependency: {name}"
    os.umask(0o022)
    with tempfile.TemporaryDirectory(prefix="jwm-files-wm-session-") as directory:
        work = Path(directory)
        try:
            run_case(args.prefix, work)
        except BaseException:
            for path in sorted(work.glob("*.log")):
                print(f"\n--- {path.name} ---\n{path.read_text(errors='replace')[-14000:]}", flush=True)
            raise


if __name__ == "__main__":
    main()
