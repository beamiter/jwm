#!/usr/bin/env bash
# Create a single disposable filesystem for X11 volume Trash acceptance.
set -euo pipefail
umask 022
export LC_ALL=C

for tool in sudo mkfs.ext4 mount umount losetup findmnt truncate python3 dbus-run-session xvfb-run xdotool; do
    command -v "$tool" >/dev/null
done
sudo -n true

fixture=$(mktemp -d /tmp/jwm-files-volume-trash.XXXXXXXX)
volume="$fixture/volume"
image="$fixture/device.ext4"
device=
cleanup() {
    local result=$?
    trap - EXIT
    if findmnt -rn -M "$volume" >/dev/null; then
        if [[ -z "$device" || $(findmnt -rn -M "$volume" -o SOURCE) != "$device" ]] ||
            [[ $(sudo -n losetup --list --noheadings --output BACK-FILE "$device") != "$image" ]] ||
            ! sudo -n umount -- "$volume"; then
            printf 'Retained mounted Trash test fixture at %s\n' "$fixture" >&2
            exit 1
        fi
    fi
    python3 - "$fixture" <<'PY'
from pathlib import Path
import shutil
import sys

root = Path(sys.argv[1])
assert root.parent == Path("/tmp") and root.name.startswith("jwm-files-volume-trash.")
shutil.rmtree(root)
PY
    exit "$result"
}
trap cleanup EXIT

mkdir -m700 "$volume" "$fixture/run" "$fixture/config" "$fixture/data" "$fixture/state"
truncate -s 64M -- "$image"
mkfs.ext4 -q -F "$image"
sudo -n mount -t ext4 -o loop,nodev,nosuid,noexec -- "$image" "$volume"
device=$(findmnt -rn -M "$volume" -o SOURCE)
[[ "$device" =~ ^/dev/loop[0-9]+$ ]]
[[ $(findmnt -rn -M "$volume" -o FSTYPE) == ext4 ]]
[[ $(sudo -n losetup --list --noheadings --output BACK-FILE "$device") == "$image" ]]
sudo -n chown -- "$(id -u):$(id -g)" "$volume"
[[ $(stat -c %d "$volume") != "$(stat -c %d "$fixture/data")" ]]

export XDG_RUNTIME_DIR="$fixture/run" XDG_CONFIG_HOME="$fixture/config"
export XDG_DATA_HOME="$fixture/data" XDG_STATE_HOME="$fixture/state"
export GDK_BACKEND=x11 GSK_RENDERER=cairo GTK_A11Y=none
export GIO_USE_VFS=local GIO_USE_VOLUME_MONITOR=unix JWM_FILE_VOLUME_TRASH_FIXTURE="$fixture"
cd "$(dirname "$0")/.."
# The nested shell must expand DISPLAY after xvfb-run has selected the server.
# shellcheck disable=SC2016
dbus-run-session -- xvfb-run -a -s '-screen 0 1280x800x24 -nolisten tcp -noreset' \
    bash -ec 'export JWM_FILE_VOLUME_TRASH_PRIVATE_DISPLAY="$DISPLAY"; exec cargo test --locked \
      wayland_acceptance::native_volume_trash_round_trip -- --exact --ignored --nocapture'
