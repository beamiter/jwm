#!/usr/bin/env python3
"""Verify opt-in FileManager1 activation and release on a private X11 bus."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
from xml.sax.saxutils import escape


ROOT = Path(__file__).resolve().parents[1]
NAME = "org.freedesktop.FileManager1"
OBJECT = "/org/freedesktop/FileManager1"


def run(*args, timeout=12):
    result = subprocess.run(args, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                            text=True, timeout=timeout, check=False)
    if result.returncode:
        raise RuntimeError(f"{args}: {result.stdout}\n{result.stderr}")
    return result.stdout.strip()


def call(name, path, method, *args):
    return run("gdbus", "call", "--session", "--dest", name, "--object-path", path,
               "--method", method, "--timeout", "8", *args)


def bus(method, *args):
    return call("org.freedesktop.DBus", "/org/freedesktop/DBus",
                "org.freedesktop.DBus." + method, *args)


def has_owner(name):
    return bus("NameHasOwner", name) == "(true,)"


def wait_for(predicate):
    deadline = time.monotonic() + 8
    while time.monotonic() < deadline:
        if predicate():
            return
        time.sleep(0.04)
    raise RuntimeError("private service did not reach its expected state")


def inside(binary):
    root = Path(os.environ["JWM_FILES_SERVICE_FIXTURE"])
    apps = Path(os.environ["XDG_DATA_HOME"]) / "applications"
    apps.mkdir()
    shutil.copyfile(ROOT / "data/org.jwm.Files.desktop", apps / "org.jwm.Files.desktop")
    (apps / "org.jwm.Previous.desktop").write_text(
        "[Desktop Entry]\nType=Application\nName=Previous test manager\n"
        "Exec=/bin/true %f\nMimeType=inode/directory;\n")
    config = Path(os.environ["XDG_CONFIG_HOME"]) / "mimeapps.list"
    original = b"[Default Applications]\ninode/directory=org.jwm.Previous.desktop;\n"
    config.write_bytes(original)
    (root / "bin/jwm-files").symlink_to(binary)
    service = Path(os.environ["XDG_DATA_HOME"]) / "dbus-1/services" / (NAME + ".service")
    run("update-desktop-database", str(apps))
    run("dbus-update-activation-environment", "DISPLAY", "XAUTHORITY")
    target = root / "desktop 空格 %"
    target.mkdir()
    item = target / ".hidden.txt"
    item.write_bytes(b"FileManager1 hidden reveal")
    helper = [sys.executable, str(ROOT / "scripts/jwm-files-default")]
    processes = []
    try:
        assert not has_owner(NAME)
        enabled = json.loads(run(*helper, "enable", "--json"))
        assert enabled["state"] == "enabled", enabled
        assert service.exists()
        assert not has_owner(NAME), "opt-in service activates on the first folder request"
        call(NAME, OBJECT, NAME + ".ShowItems", repr([item.as_uri()]), "")
        owner = bus("GetNameOwner", NAME).split("'")[1]
        pid = int(bus("GetConnectionUnixProcessID", owner).replace("(uint32 ", "").replace(",)", ""))
        assert Path(f"/proc/{pid}/exe").resolve() == binary
        processes.append(pid)
        assert has_owner("org.jwm.Files.DefaultService")
        windows = run("xdotool", "search", "--onlyvisible", "--pid", str(pid), "--name", "^JWM Files · ").splitlines()
        assert len(windows) == 1, windows
        assert run("xdotool", "getwindowname", windows[0]) == "JWM Files · " + str(target)
        json.loads(run(*helper, "disable", "--json"))
        wait_for(lambda: not has_owner(NAME))
        assert not service.exists()
        assert config.read_bytes() == original
        assert run("xdotool", "getwindowname", windows[0]) == "JWM Files · " + str(target)
        print("FileManager1 activation: exact hidden item revealed without a blank initial window")
        print("FileManager1 release: restored preferences and service file, retained the user's open window")

        manual = subprocess.Popen([str(binary), "--file-manager-service", str(target)],
                                  stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        processes.append(manual.pid)
        wait_for(lambda: has_owner(NAME))
        previous_owner = bus("GetNameOwner", NAME)
        run(*helper, "enable", "--json")
        call(NAME, OBJECT, NAME + ".ShowFolders", repr([target.as_uri()]), "")
        assert bus("GetNameOwner", NAME) == previous_owner
        run(*helper, "disable", "--json")
        assert bus("GetNameOwner", NAME) == previous_owner
        print("FileManager1 existing owner: opt-in and restore kept the manually started owner")
    finally:
        for pid in processes:
            try:
                os.kill(pid, 15)
            except ProcessLookupError:
                pass


def main():
    if len(sys.argv) == 3 and sys.argv[1] == "--inside":
        inside(Path(sys.argv[2]).resolve(strict=True))
        return
    binary = (Path(sys.argv[1]) if len(sys.argv) > 1 else ROOT / "target/debug/jwm-files").resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="jwm-files-service-") as directory:
        fixture = Path(directory)
        env = os.environ.copy()
        env["JWM_FILES_SERVICE_FIXTURE"] = directory
        for key, name in [("HOME", "home"), ("XDG_CONFIG_HOME", "config"),
                          ("XDG_DATA_HOME", "data"), ("XDG_STATE_HOME", "state"),
                          ("XDG_RUNTIME_DIR", "runtime"), ("XDG_CONFIG_DIRS", "system-config"),
                          ("XDG_DATA_DIRS", "system-data")]:
            path = fixture / name
            path.mkdir(mode=0o700)
            env[key] = str(path)
        (fixture / "bin").mkdir(mode=0o700)
        env.update(PATH=str(fixture / "bin") + ":/usr/bin:/bin", XDG_CURRENT_DESKTOP="",
                   GTK_A11Y="none", GDK_BACKEND="x11", GSK_RENDERER="cairo",
                   GIO_USE_VFS="local", GIO_USE_VOLUME_MONITOR="unix",
                   GSETTINGS_SCHEMA_DIR="/usr/share/glib-2.0/schemas")
        env.pop("DBUS_SESSION_BUS_ADDRESS", None)
        env.pop("WAYLAND_DISPLAY", None)
        bus_config = fixture / "session.conf"
        bus_config.write_text(
            "<busconfig><type>session</type><listen>unix:tmpdir=/tmp</listen>"
            "<auth>EXTERNAL</auth><policy context='default'><allow own='*'/>"
            "<allow send_destination='*'/><allow receive_sender='*'/></policy>"
            "<servicedir>" + escape(str(fixture / "data/dbus-1/services"))
            + "</servicedir></busconfig>")
        result = subprocess.run(["dbus-run-session", "--config-file", str(bus_config), "--", "xvfb-run", "-a", "-s",
                                 "-screen 0 1280x800x24 -nolisten tcp -noreset",
                                 sys.executable, str(Path(__file__).resolve()), "--inside", str(binary)],
                                env=env, timeout=45, check=False)
        if result.returncode:
            raise SystemExit(result.returncode)


if __name__ == "__main__":
    main()
