#!/usr/bin/env bash
# Verify command-line activation using a private display, bus and user profile.
set -euo pipefail

if [[ $# != 1 || $1 != /* || ! -x $1 ]]; then
    printf 'Usage: %s /absolute/path/to/jwm-files\n' "$0" >&2
    exit 2
fi
binary=$1
script_directory=$(cd -- "$(dirname -- "$0")" && pwd)
desktop_entry="$script_directory/../data/org.jwm.Files.desktop"
[[ -f "$desktop_entry" ]]
for tool in python3 dbus-run-session Xvfb xvfb-run xdotool xprop gio timeout; do
    command -v "$tool" >/dev/null
done
fixture=$(mktemp -d /tmp/jwm-files-shared-browser.XXXXXXXX)
cleanup() {
    local result=$?
    trap - EXIT
    if [[ $result != 0 ]]; then
        for log in "$fixture/primary.log" "$fixture/secondary.log"; do
            if [[ -f "$log" ]]; then tail -n 60 "$log" >&2; fi
        done
    fi
    python3 - "$fixture" <<'PY'
from pathlib import Path
import shutil
import sys

root = Path(sys.argv[1])
assert root.parent == Path("/tmp") and root.name.startswith("jwm-files-shared-browser.")
shutil.rmtree(root)
PY
    exit "$result"
}
trap cleanup EXIT
python3 - "$fixture" <<'PY'
from pathlib import Path
from xml.sax.saxutils import escape
import sys

root = Path(sys.argv[1])
for leaf in ("home", "config", "data", "state", "runtime", "cache", "system-config", "system-data"):
    (root / leaf).mkdir(mode=0o700)
(root / "session.conf").write_text(
    "<busconfig><type>session</type><listen>unix:tmpdir=/tmp</listen>"
    "<auth>EXTERNAL</auth><policy context='default'><allow own='*'/>"
    "<allow send_destination='*'/><allow receive_sender='*'/></policy>"
    "<servicedir>" + escape(str(root / "data/dbus-1/services")) + "</servicedir></busconfig>"
)
PY

dbus-run-session --config-file "$fixture/session.conf" -- \
    xvfb-run -a -s '-screen 0 1280x800x24 -nolisten tcp -noreset' \
    timeout --signal=INT --kill-after=5s 45s python3 - "$binary" "$fixture" "$desktop_entry" <<'PY'
from pathlib import Path
import os
import re
import select
import shutil
import subprocess
import sys
import time

binary = Path(sys.argv[1]).resolve()
root = Path(sys.argv[2])
env = os.environ.copy()
for key, leaf in (
    ("HOME", "home"), ("XDG_CONFIG_HOME", "config"), ("XDG_DATA_HOME", "data"),
    ("XDG_STATE_HOME", "state"), ("XDG_RUNTIME_DIR", "runtime"), ("XDG_CACHE_HOME", "cache"),
    ("XDG_CONFIG_DIRS", "system-config"), ("XDG_DATA_DIRS", "system-data"),
):
    env[key] = str(root / leaf)
env.update(
    GDK_BACKEND="x11", GSK_RENDERER="cairo", GTK_A11Y="none",
    GIO_USE_VFS="local", GIO_USE_VOLUME_MONITOR="unix", LANG="C.UTF-8", LC_ALL="C.UTF-8",
    GSETTINGS_SCHEMA_DIR="/usr/share/glib-2.0/schemas",
)
env.pop("WAYLAND_DISPLAY", None)
env.pop("WAYLAND_SOCKET", None)
env.pop("DESKTOP_STARTUP_ID", None)
bin_directory = root / "bin"
bin_directory.mkdir()
(bin_directory / "jwm-files").symlink_to(binary)
env["PATH"] = str(bin_directory) + ":/usr/bin:/bin"
applications = root / "data/applications"
applications.mkdir()
desktop = applications / "org.jwm.Files.desktop"
shutil.copyfile(Path(sys.argv[3]), desktop)
first_cwd = root / "primary-cwd"
second_cwd = root / "secondary-cwd"
first = first_cwd / "first folder 资料%"
raw_name = b"-raw \x80% space"
raw = os.fsencode(second_cwd) + b"/" + raw_name
lookalike = second_cwd / raw_name.decode("utf-8", errors="replace")
first.mkdir(parents=True)
second_cwd.mkdir()
os.mkdir(raw, 0o700)
lookalike.mkdir()
(first / "first.txt").write_bytes(b"primary directory")
with open(raw + b"/raw.txt", "wb") as output:
    output.write(b"secondary exact native directory")
(lookalike / "lookalike.txt").write_bytes(b"separate directory")

def run(*args, check=True, child_env=None):
    result = subprocess.run(args, env=child_env or env, capture_output=True, text=True,
                            encoding="utf-8", errors="replace", timeout=6, check=False)
    if check and result.returncode:
        raise AssertionError(f"{args}: {result.stdout}\n{result.stderr}")
    return result

def wait(predicate, reason):
    deadline = time.monotonic() + 8
    while time.monotonic() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(0.04)
    raise AssertionError(f"shared browser timed out: {reason}")

def title(window, child_env=None):
    return run("xdotool", "getwindowname", window, child_env=child_env).stdout.rstrip("\n")

def windows(child_env=None):
    result = run("xdotool", "search", "--onlyvisible", "--class", "^jwm-files$", check=False, child_env=child_env)
    return result.stdout.splitlines() if result.returncode == 0 else []

def exact_window(expected, exclude=(), child_env=None):
    return next((window for window in windows(child_env)
                 if window not in exclude and title(window, child_env) == expected), None)

def assert_primary_pid(window, primary, child_env=None):
    property_text = run("xprop", "-id", window, "_NET_WM_PID", child_env=child_env).stdout
    match = re.fullmatch(r"_NET_WM_PID\(CARDINAL\) = (\d+)\n", property_text)
    assert match and int(match[1]) == primary.pid, property_text
    assert int(run("xdotool", "getwindowpid", window, child_env=child_env).stdout.strip()) == primary.pid
    assert Path(f"/proc/{primary.pid}/exe").resolve() == binary

primary = secondary = other_browser = other_display = None
with (root / "primary.log").open("wb") as primary_log, (root / "secondary.log").open("wb") as secondary_log:
    try:
        primary = subprocess.Popen(
            [str(binary), "--", first.name], cwd=first_cwd, env=env,
            stdin=subprocess.DEVNULL, stdout=primary_log, stderr=primary_log, umask=0o022,
        )
        first_title = f"JWM Files · {first}"
        first_window = wait(lambda: exact_window(first_title), "primary relative directory")
        assert primary.poll() is None
        assert_primary_pid(first_window, primary)
        secondary = subprocess.Popen(
            [os.fsencode(binary), b"--", raw_name], cwd=os.fsencode(second_cwd), env=env,
            stdin=subprocess.DEVNULL, stdout=secondary_log, stderr=secondary_log, umask=0o022,
        )
        try:
            code = secondary.wait(timeout=6)
        except subprocess.TimeoutExpired as error:
            raise AssertionError("secondary launch kept a second process alive instead of activating the primary") from error
        assert code == 0, f"secondary exit code {code}"
        raw_title = "JWM Files · " + raw.decode("utf-8", errors="backslashreplace")
        second_window = wait(lambda: exact_window(raw_title, [first_window]), "secondary native directory")
        assert first_window != second_window
        assert_primary_pid(second_window, primary)
        assert primary.poll() is None
        assert title(first_window) == first_title
        assert len(windows()) == 2, "activation should create one additional browser window"

        # The exact title and a native mutation verify the original argument bytes.
        marker = "created in exact native directory"
        run("xdotool", "windowfocus", "--sync", second_window)
        run("xdotool", "key", "--clearmodifiers", "ctrl+shift+n")
        dialog = wait(lambda: exact_window("JWM Files · New Folder"), "secondary window New Folder dialog")
        assert_primary_pid(dialog, primary)
        run("xdotool", "windowfocus", "--sync", dialog)
        run("xdotool", "type", "--clearmodifiers", marker)
        run("xdotool", "key", "--clearmodifiers", "Return")
        wait(lambda: os.path.isdir(raw + b"/" + marker.encode()), "folder created under exact native argument")
        assert not (lookalike / marker).exists()
        assert not (first / marker).exists()
        assert primary.poll() is None
        assert title(first_window) == first_title
        assert (first / "first.txt").read_bytes() == b"primary directory"
        print("GTK4 shared browser: independent relative launches opened two exact directories in the original process")
        print("GTK4 shared browser: raw native argument bytes survived activation and secondary process exited")

        launch_folder = root / "desktop launch 资料%"
        launch_folder.mkdir()
        run("gio", "launch", str(desktop), str(launch_folder))
        launcher_title = f"JWM Files · {launch_folder}"
        launcher_window = wait(
            lambda: exact_window(launcher_title),
            "the packaged desktop launcher activated the original browser",
        )
        assert_primary_pid(launcher_window, primary)
        assert primary.poll() is None
        assert len(windows()) == 3
        print("GTK4 shared browser: the packaged desktop launcher reused the original process")

        read_fd, write_fd = os.pipe()
        try:
            other_display = subprocess.Popen(
                ["Xvfb", "-displayfd", str(write_fd), "-screen", "0", "1280x800x24",
                 "-nolisten", "tcp", "-noreset"],
                env=env, stdin=subprocess.DEVNULL, stdout=secondary_log, stderr=secondary_log,
                pass_fds=(write_fd,),
            )
            os.close(write_fd)
            write_fd = None
            assert select.select([read_fd], [], [], 6)[0], "second private display became ready"
            display_number = os.read(read_fd, 32).decode().strip()
            assert display_number.isdecimal()
        finally:
            os.close(read_fd)
            if write_fd is not None:
                os.close(write_fd)
        other_env = {**env, "DISPLAY": ":" + display_number}
        other_env.pop("XAUTHORITY", None)
        assert other_env["DISPLAY"] != env["DISPLAY"]
        display_folder = second_cwd / "other display"
        display_folder.mkdir()
        other_browser = subprocess.Popen(
            [str(binary), "--", display_folder.name], cwd=second_cwd, env=other_env,
            stdin=subprocess.DEVNULL, stdout=secondary_log, stderr=secondary_log, umask=0o022,
        )
        display_title = f"JWM Files · {display_folder}"
        separate_window = wait(
            lambda: exact_window(display_title, child_env=other_env),
            "same-bus launch opened on its requested display",
        )
        assert other_browser.poll() is None
        assert other_browser.pid != primary.pid
        assert_primary_pid(separate_window, other_browser, other_env)
        assert len(windows(other_env)) == 1
        assert len(windows()) == 3
        assert primary.poll() is None
        assert title(first_window) == first_title
        assert title(second_window) == raw_title
        assert title(launcher_window) == launcher_title
        print("GTK4 shared browser: a different display on the same bus retained its own browser process")
    finally:
        for process in (secondary, other_browser, primary, other_display):
            if process is not None and process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait(timeout=3)
PY
