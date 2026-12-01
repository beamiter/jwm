#!/usr/bin/env bash
# Run a single Files reveal/open pilot with a private text handler.
set -euo pipefail
if [[ $# != 1 || $1 != /* || ! -x $1 ]]; then
    printf 'Usage: %s /absolute/path/to/jwm-files-test-executable\n' "$0" >&2
    exit 2
fi
for tool in dbus-run-session xvfb-run xdotool gio update-desktop-database timeout; do
    command -v "$tool" >/dev/null
done
/usr/bin/python3 -c 'import gi; gi.require_version("Gtk", "4.0"); from gi.repository import Gtk'
binary=$1
here=$(cd -- "$(dirname -- "$0")" && pwd -P)
profile=$(mktemp -d /tmp/jwm-search-native.XXXXXXXX)
trap 'rm -rf -- "$profile"' EXIT
mkdir -m 700 "$profile"/{home,config,data,state,runtime,cache,system-config,system-data}
mkdir -m 700 "$profile/data/applications"
ln -s /usr/share/mime "$profile/system-data/mime"
/usr/bin/python3 "$here/make-search-benchmark-corpus.py" "$profile/corpus" \
    --files 10000 > "$profile/corpus-generation.json"
export HOME="$profile/home" XDG_CONFIG_HOME="$profile/config" XDG_DATA_HOME="$profile/data"
export XDG_STATE_HOME="$profile/state" XDG_RUNTIME_DIR="$profile/runtime" XDG_CACHE_HOME="$profile/cache"
export XDG_CONFIG_DIRS="$profile/system-config" XDG_DATA_DIRS="$profile/system-data"
export GDK_BACKEND=x11 GSK_RENDERER=cairo GTK_A11Y=none GIO_USE_VFS=local GIO_USE_VOLUME_MONITOR=unix
export LANG=C.UTF-8 LC_ALL=C.UTF-8 XDG_CURRENT_DESKTOP=JwmFileWorkspaceTest
export JWM_FILE_SEARCH_PILOT_ROOT="$profile/corpus/search-root"
export JWM_FILE_SEARCH_PILOT_VIEWER_RECEIPT="$profile/visible-proof"
unset WAYLAND_DISPLAY WAYLAND_SOCKET DESKTOP_STARTUP_ID
cat > "$profile/config/mimeapps.list" <<'MIME'
[Default Applications]
text/plain=org.jwm.SearchPilot.desktop;
MIME
cat > "$profile/data/applications/org.jwm.SearchPilot.desktop" <<DESKTOP
[Desktop Entry]
Type=Application
Name=Private Files search proof viewer
Exec=/usr/bin/python3 $profile/viewer.py %f
MimeType=text/plain;
Terminal=false
DESKTOP
cat > "$profile/viewer.py" <<'PY'
import os
from pathlib import Path
import sys

import gi
gi.require_version("Gtk", "4.0")
from gi.repository import GLib, Gtk
Gtk.init()

target = Path(sys.argv[1])
print(f"proof viewer launched for {target}", file=sys.stderr, flush=True)
root = Path(os.environ["JWM_FILE_SEARCH_PILOT_ROOT"])
# Also allow alpha so a wrong duplicate produces evidence that the caller rejects.
if target not in {root / f"projects/{group}/records/机房交接.txt" for group in ("alpha", "beta")}:
    sys.exit("proof viewer refused path outside the two disposable fixtures")
body = target.read_text(encoding="utf-8")
receipt = Path(os.environ["JWM_FILE_SEARCH_PILOT_VIEWER_RECEIPT"])
loop = GLib.MainLoop()
label = Gtk.Label(label=body)
window = Gtk.Window(title="JWM isolated search proof", default_width=380, default_height=180,
                    child=label)

def after_paint(_clock):
    if not label.get_mapped() or label.get_width() < 1:
        return
    if not receipt.exists():
        staging = receipt.with_suffix(".tmp")
        staging.write_text(f"{target}\n{body}", encoding="utf-8")
        staging.replace(receipt)
    GLib.timeout_add(600, loop.quit)

window.present()
clock = window.get_frame_clock()
if clock is None:
    sys.exit("proof viewer did not get a GTK frame clock")
clock.connect("after-paint", after_paint)
window.queue_draw()
GLib.timeout_add_seconds(5, loop.quit)
loop.run()
PY
cat > "$profile/session.conf" <<'BUS'
<busconfig><type>session</type><listen>unix:tmpdir=/tmp</listen>
<auth>EXTERNAL</auth><policy context="default"><allow own="*"/>
<allow send_destination="*"/><allow receive_sender="*"/></policy></busconfig>
BUS
update-desktop-database "$profile/data/applications"
gio mime text/plain | grep -m 1 '^Default application' | grep -F 'org.jwm.SearchPilot.desktop'
dbus-run-session --config-file "$profile/session.conf" -- \
    xvfb-run -a -s '-screen 0 1280x800x24 -nolisten tcp -noreset' \
    timeout --kill-after=5s 90s bash -eu -c '
        export JWM_FILE_SEARCH_PRIVATE_DISPLAY="$DISPLAY"
        expected="$JWM_FILE_SEARCH_PILOT_ROOT/projects/beta/records/机房交接.txt"
        preflight="${JWM_FILE_SEARCH_PILOT_VIEWER_RECEIPT}.preflight"
        JWM_FILE_SEARCH_PILOT_VIEWER_RECEIPT="$preflight" gio open "$expected"
        for ((attempt=0; attempt<100; attempt++)); do
            [[ -s "$preflight" ]] && break
            sleep 0.05
        done
        printf "%s\n%s\n" "$expected" beta-proof-7193 | cmp - "$preflight"
        echo "Private proof viewer preflight: GIO launched the exact fixture and GTK painted it"
        exec "$1" --exact --ignored --nocapture bench_ui::scoped_duplicate_search_pilot
    ' bash "$binary"
test -s "$JWM_FILE_SEARCH_PILOT_VIEWER_RECEIPT"
