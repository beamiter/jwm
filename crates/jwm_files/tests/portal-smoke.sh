#!/usr/bin/env bash
# Run under the workflow's private Xvfb display. Never reuse the desktop bus.
set -euo pipefail
binary=$1
broker=$2
chrome=${3:-}
here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
root=$(mktemp -d)
trap 'rm -rf -- "$root"' EXIT
read -r -a portal_cflags <<< "$(pkg-config --cflags --libs gio-unix-2.0)"
cc -std=c11 -Wall -Wextra -Werror -O2 "$here/portal-open-directory.c" \
  -o "$root/open-directory" "${portal_cflags[@]}"

export HOME="$root/home"
export XDG_DATA_HOME="$root/data" XDG_CONFIG_HOME="$root/config"
export XDG_CACHE_HOME="$root/cache" XDG_STATE_HOME="$root/state" XDG_RUNTIME_DIR="$root/run"
export XDG_CURRENT_DESKTOP=jwm GDK_BACKEND=x11 GSK_RENDERER=cairo
export GIO_USE_VFS=local GIO_USE_VOLUME_MONITOR=unix
mkdir -p "$HOME" "$XDG_DATA_HOME/applications" "$XDG_CONFIG_HOME/xdg-desktop-portal"
mkdir -m 0700 "$XDG_RUNTIME_DIR"
cat > "$XDG_CONFIG_HOME/xdg-desktop-portal/portals.conf" <<'CONF'
[preferred]
default=gtk
CONF

# A fallback that merely opens the parent does not meet the test.
cat > "$root/fallback.py" <<'PYTHON'
import pathlib
import sys
pathlib.Path(sys.argv[1]).write_text("portal fell back instead of revealing an item\n")
PYTHON
cat > "$XDG_DATA_HOME/applications/org.jwm.PortalNegative.desktop" <<DESKTOP
[Desktop Entry]
Name=Private portal fallback sentinel
Type=Application
Exec=/usr/bin/python3 $root/fallback.py $root/fallback.receipt %f
MimeType=inode/directory;
NoDisplay=true
DESKTOP
cat > "$XDG_CONFIG_HOME/mimeapps.list" <<'CONF'
[Default Applications]
inode/directory=org.jwm.PortalNegative.desktop;
CONF
update-desktop-database "$XDG_DATA_HOME/applications"

timeout 75s dbus-run-session -- bash -s -- "$root" "$binary" "$broker" "$chrome" "$here" <<'SESSION'
set -euo pipefail
root=$1 binary=$2 broker=$3 chrome=$4 here=$5
service= portal=
cleanup() {
  local code=$?
  if (( code != 0 )); then
    tail -n 60 "$root/portal.log" "$root/files.log" >&2 || true
  fi
  for pid in "$service" "$portal"; do
    if [[ -n "$pid" ]]; then
      kill "$pid" 2>/dev/null || true
      wait "$pid" 2>/dev/null || true
    fi
  done
  # Document portal is a package service on this private bus. Release only
  # its disposable mount before the outer trap removes the fixture.
  if mountpoint -q -- "$root/run/doc"; then
    timeout 3s fusermount3 -u -- "$root/run/doc" ||
      timeout 3s fusermount3 -uz -- "$root/run/doc" || code=1
  fi
  exit "$code"
}
trap cleanup EXIT
mkdir -p "$root/portal reveal" "$root/paste"
owner_pid() {
  timeout 2s gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
    --method org.freedesktop.DBus.GetConnectionUnixProcessID "$1" 2>/dev/null || true
}
broker_ready() {
  [[ $(owner_pid org.freedesktop.portal.Desktop) == "(uint32 $portal,)" ]] || return 1
  local portal_version
  portal_version=$(timeout 2s gdbus call --session --dest org.freedesktop.portal.Desktop \
    --object-path /org/freedesktop/portal/desktop --method org.freedesktop.DBus.Properties.Get \
    org.freedesktop.portal.OpenURI version 2>/dev/null) || return 1
  [[ "$portal_version" =~ ^\(\<uint32\ [0-9]+\>\,\)$ ]]
}
files_ready() {
  [[ $(owner_pid org.freedesktop.FileManager1) == "(uint32 $service,)" ]] || return 1
  local files_api
  files_api=$(timeout 2s gdbus introspect --session --dest org.freedesktop.FileManager1 \
    --object-path /org/freedesktop/FileManager1 2>/dev/null) || return 1
  [[ "$files_api" == *ShowItems* ]]
}
wait_ready() {
  local predicate=$1 failure=$2 deadline=$((SECONDS + 12))
  until "$predicate"; do
    if (( SECONDS >= deadline )); then
      echo "$failure" >&2
      return 1
    fi
    sleep 0.1
  done
}

# GTK can autoactivate a competing broker before the manual broker obtains
# its name. Wait for the chosen broker's exported interface before GTK starts.
"$broker" --verbose > "$root/portal.log" 2>&1 & portal=$!
wait_ready broker_ready 'the selected portal PID did not export OpenURI'
"$binary" --file-manager-service --jwm-session "$$" > "$root/files.log" 2>&1 & service=$!
wait_ready files_ready 'the selected JWM Files PID did not export FileManager1.ShowItems'
broker_ready
wait_window() {
  timeout 8s xdotool search --sync --onlyvisible --name "$1" | sed -n '1p'
}
reveal_and_prove() {
  local tag=$1 name=$2 expected_count=$3
  local file="$root/portal reveal/$name" win
  printf 'exact portal item: %s\n' "$tag" > "$file"
  "$root/open-directory" "$file"
  win=$(wait_window '^JWM Files · .*/portal reveal$')
  [[ $(xdotool getwindowpid "$win") == "$service" ]]
  [[ $(xdotool search --onlyvisible --name '^JWM Files · .*/portal reveal$' | wc -l) == 1 ]]
  if [[ -z $reveal_win ]]; then
    reveal_win=$win
  else
    [[ "$reveal_win" == "$win" ]]
  fi
  xdotool windowfocus --sync "$win"
  xdotool key --clearmodifiers ctrl+c
  xdotool windowfocus --sync "$paste_win"
  xdotool mousemove --window "$paste_win" 400 110 click 1
  xdotool key --clearmodifiers ctrl+v
  for i in {1..80}; do
    [[ ! -f "$root/paste/$name" ]] || break
    sleep 0.1
  done
  cmp "$file" "$root/paste/$name"
  [[ $(find "$root/paste" -maxdepth 1 -type f -printf '.' | wc -c) == "$expected_count" ]]
  [[ ! -e "$root/fallback.receipt" ]]
}
for i in {1..100}; do
  printf 'not the requested item\n' > "$root/portal reveal/a-$i.txt"
done
gdbus call --session --dest org.freedesktop.FileManager1 \
  --object-path /org/freedesktop/FileManager1 --method org.freedesktop.FileManager1.ShowFolders \
  "['file://$root/paste']" '' >/dev/null
paste_win=$(wait_window '^JWM Files · .*/paste$')
[[ $(xdotool getwindowpid "$paste_win") == "$service" ]]
reveal_win=
if [[ -n "$chrome" ]]; then
  owner=$(timeout 2s gdbus call --session --dest org.freedesktop.DBus \
    --object-path /org/freedesktop/DBus --method org.freedesktop.DBus.GetNameOwner \
    org.freedesktop.portal.Desktop)
  owner=$(sed -nE "s/^\('(:[0-9.]+)',\)$/\1/p" <<<"$owner")
  [[ -n "$owner" ]]
  PYTHONDONTWRITEBYTECODE=1 PYTHONPATH="$here" /usr/bin/python3 - "$chrome" "$root" "$owner" <<'PYTHON'
from pathlib import Path
import subprocess
import sys

from browser_download_filemanager1 import NAME, reveal_download, wait_for

chrome, raw_root, owner = sys.argv[1:]
root = Path(raw_root)
item = root / "portal reveal" / NAME
version = reveal_download(chrome, root, item, portal_owner=owner)
window = subprocess.check_output([
    "timeout", "8s", "xdotool", "search", "--sync", "--onlyvisible",
    "--name", r"^JWM Files · .*/portal reveal$",
], text=True, timeout=9).splitlines()
assert len(window) == 1, window
subprocess.run(["xdotool", "windowfocus", "--sync", window[0]], check=True, timeout=3)
subprocess.run(["xdotool", "key", "--clearmodifiers", "ctrl+c"], check=True, timeout=3)

def exact_clipboard():
    copied = subprocess.run(["xclip", "-selection", "clipboard", "-out", "-target", "text/uri-list"],
                            capture_output=True, timeout=2)
    return copied.returncode == 0 and copied.stdout.decode().splitlines() == [item.as_uri()]

wait_for(exact_clipboard, "GTK did not copy only the exact revealed download")
print(f"{version}: OpenDirectory → broker ShowItems → exact native selection")
PYTHON
  broker_ready
  files_ready
  [[ $(xdotool getwindowpid "$(wait_window '^JWM Files · .*/portal reveal$')") == "$service" ]]
  [[ ! -e "$root/fallback.receipt" ]]
  exit 0
fi
reveal_and_prove regular 'zz sent through FD % 你好.txt' 1
echo 'GTK4 X11 portal OpenDirectory: Unix FD selected the exact file without fallback'
reveal_and_prove hidden '.hidden sent through FD % 你好.txt' 2
echo 'GTK4 X11 portal OpenDirectory: hidden Unix FD selected the exact hidden file in the same window'
SESSION
