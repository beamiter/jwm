#!/usr/bin/env bash
# Drive one-shot application selection on a private display and user profile.
set -euo pipefail

if [[ $# != 1 || $1 != /* || ! -x $1 ]]; then
    printf 'Usage: %s /absolute/path/to/jwm-files\n' "$0" >&2
    exit 2
fi
binary=$1
for tool in python3 dbus-run-session xvfb-run xdotool gio update-desktop-database timeout; do
    command -v "$tool" >/dev/null
done
fixture=$(mktemp -d /tmp/jwm-files-open-with.XXXXXXXX)
cleanup() {
    local result=$?
    trap - EXIT
    if [[ $result != 0 && -f "$fixture/files.log" ]]; then
        tail -n 80 "$fixture/files.log" >&2
    fi
    python3 - "$fixture" <<'PY'
from pathlib import Path
import shutil
import sys

root = Path(sys.argv[1])
assert root.parent == Path("/tmp") and root.name.startswith("jwm-files-open-with.")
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
(root / "config/gtk-4.0").mkdir(mode=0o700)
(root / "config/gtk-4.0/settings.ini").write_text("[Settings]\ngtk-enable-animations=false\n")
(root / "system-data/mime").symlink_to("/usr/share/mime", target_is_directory=True)
(root / "session.conf").write_text(
    "<busconfig><type>session</type><listen>unix:tmpdir=/tmp</listen>"
    "<auth>EXTERNAL</auth><policy context='default'><allow own='*'/>"
    "<allow send_destination='*'/><allow receive_sender='*'/></policy>"
    "<servicedir>" + escape(str(root / "data/dbus-1/services")) + "</servicedir></busconfig>"
)
PY

dbus-run-session --config-file "$fixture/session.conf" -- \
    xvfb-run -a -s '-screen 0 1280x800x24 -nolisten tcp -noreset' \
    timeout --signal=INT --kill-after=5s 45s python3 - "$binary" "$fixture" <<'PY'
from pathlib import Path
import os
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
    GDK_SCALE="1", GDK_DPI_SCALE="1", GTK_THEME="Adwaita",
    GIO_USE_VFS="local", GIO_USE_VOLUME_MONITOR="unix", LANG="C.UTF-8", LC_ALL="C.UTF-8",
    GSETTINGS_SCHEMA_DIR="/usr/share/glib-2.0/schemas", XDG_CURRENT_DESKTOP="JwmFileWorkspaceTest",
)
for key in ("WAYLAND_DISPLAY", "WAYLAND_SOCKET", "DESKTOP_STARTUP_ID"):
    env.pop(key, None)
applications = root / "data/applications"
applications.mkdir()
recorder = root / "record.py"
recorder.write_text(
    "import os\nfrom pathlib import Path\nimport sys\n"
    "with Path(__file__).with_name('launch.receipt').open('ab') as output:\n"
    "    output.write(sys.argv[1].encode('ascii') + b'\\0' + os.fsencode(sys.argv[2]) + b'\\0')\n"
)
for identity, name in (("A", "A JWM Default"), ("B", "B JWM Alternative")):
    (applications / f"org.jwm.OpenWith{identity}.desktop").write_text(
        "[Desktop Entry]\nType=Application\n"
        f"Name={name}\nExec=/usr/bin/python3 {recorder} {identity} %f\n"
        "MimeType=text/plain;\nTerminal=false\n"
    )
mimeapps = root / "config/mimeapps.list"
original_defaults = (
    b"[Default Applications]\ntext/plain=org.jwm.OpenWithA.desktop;\n"
    b"[Added Associations]\ntext/plain=org.jwm.OpenWithA.desktop;org.jwm.OpenWithB.desktop;\n"
)
mimeapps.write_bytes(original_defaults)
directory = root / "documents"
directory.mkdir()
raw = os.fsencode(directory) + b"/sample space%\x80.txt"
lookalike = directory / "sample space%\ufffd.txt"
with open(raw, "wb") as output:
    output.write(b"exact native document\n")
lookalike.write_bytes(b"distinct replacement-character document\n")
receipt = root / "launch.receipt"

def run(*args, check=True):
    result = subprocess.run(args, env=env, capture_output=True, text=True,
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
    raise AssertionError(f"Open With timed out: {reason}")

def windows():
    result = run("xdotool", "search", "--onlyvisible", "--class", "^jwm-files$", check=False)
    return result.stdout.splitlines() if result.returncode == 0 else []

def exact_window(title):
    for window in windows():
        if run("xdotool", "getwindowname", window).stdout.rstrip("\n") == title:
            return window
    return None

def chooser():
    return exact_window("JWM Files · Open With")

def key(window, *keys):
    run("xdotool", "windowfocus", "--sync", window)
    run("xdotool", "key", "--clearmodifiers", *keys)

def open_chooser(browser, from_context=False):
    if from_context:
        run("xdotool", "windowfocus", "--sync", browser)
        run("xdotool", "mousemove", "--window", browser, "350", "72", "click", "3")
        time.sleep(0.1)
        run("xdotool", "mousemove", "--window", browser, "350", "135", "click", "1")
    else:
        key(browser, "ctrl+alt+o")
    return wait(chooser, "the application chooser opened for the selected native file")

def choose_alternative(dialog):
    # The chooser lists only the fixture's default A and alternative B.
    # Clicking the application list gives it keyboard focus. End selects B,
    # which follows the default application's group in this private profile.
    geometry = run("xdotool", "getwindowgeometry", "--shell", dialog).stdout
    dimensions = dict(line.split("=", 1) for line in geometry.splitlines() if "=" in line)
    width = int(dimensions["WIDTH"])
    run("xdotool", "mousemove", "--window", dialog, str(width // 2), "125", "click", "1")
    key(dialog, "End", "Return")

run("update-desktop-database", str(applications))
assert "org.jwm.OpenWithA.desktop" in run("gio", "mime", "text/plain").stdout.splitlines()[0]
process = None
with (root / "files.log").open("wb") as log:
    try:
        process = subprocess.Popen(
            [str(binary), "--", str(directory)], env=env,
            stdin=subprocess.DEVNULL, stdout=log, stderr=log, umask=0o022,
        )
        browser = wait(lambda: exact_window(f"JWM Files · {directory}"), "the document directory committed")
        time.sleep(0.2)
        run("xdotool", "mousemove", "--window", browser, "350", "72", "click", "1")
        dialog = open_chooser(browser)
        key(dialog, "Escape")
        wait(lambda: chooser() is None, "Cancel closed the chooser")
        assert not receipt.exists(), "cancelled application choice launched a handler"
        assert mimeapps.read_bytes() == original_defaults

        dialog = open_chooser(browser, from_context=True)
        choose_alternative(dialog)
        expected = b"B\0" + raw + b"\0"
        wait(lambda: receipt.exists() and receipt.read_bytes() == expected,
             "alternative B received the exact native-byte target")
        wait(lambda: chooser() is None, "accepted application choice closed")
        assert mimeapps.read_bytes() == original_defaults
        assert lookalike.read_bytes() == b"distinct replacement-character document\n"
        print("GTK4 Open With: row-menu alternative received the exact raw file path and kept the default association")

        dialog = open_chooser(browser)
        backup = os.fsencode(directory) + b"/held-original.txt"
        os.rename(raw, backup)
        with open(raw, "wb") as output:
            output.write(b"replacement must stay unopened\n")
        choose_alternative(dialog)
        wait(lambda: chooser() is None, "a replaced selection was refused")
        time.sleep(0.25)
        assert receipt.read_bytes() == expected, "a stale application choice launched the replacement"
        assert mimeapps.read_bytes() == original_defaults
        with open(raw, "rb") as replacement:
            assert replacement.read() == b"replacement must stay unopened\n"
        with open(backup, "rb") as original:
            assert original.read() == b"exact native document\n"
        assert process.poll() is None
        print("GTK4 Open With: cancellation and same-path replacement left both documents and associations intact")
    finally:
        if process is not None and process.poll() is None:
            process.terminate()
            try:
                process.wait(timeout=3)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=3)
PY
