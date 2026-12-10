#!/usr/bin/env bash
# Only a private mount namespace may expose a display to this diagnostic.
set -euo pipefail
test "${RUNNER_ENVIRONMENT:-}" = github-hosted
test "$(id -u)" = 0
if (($# != 4)); then
    echo 'usage: probe-jwm-vkms-session.sh <vkms-card> <runner-user> <jwm> <proof>' >&2
    exit 2
fi
card=$1 runner=$2 binary=$3 proof=$4
[[ $card =~ ^/dev/dri/card[0-9]+$ && -c "$card" && -x "$binary" ]]
# Refuse accidental execution in the caller's host mount namespace.
[[ -n ${JWM_DIAGNOSTIC_HOST_MNT:-} ]]
[[ $(readlink /proc/self/ns/mnt) != "$JWM_DIAGNOSTIC_HOST_MNT" ]]
[[ $runner != root ]]
scratch=$(mktemp -d /tmp/jwm-vkms-session.XXXXXX)
jwm_pid=
cleanup() {
    if [[ -n $jwm_pid ]]; then kill "$jwm_pid" 2>/dev/null || :; wait "$jwm_pid" 2>/dev/null || :; fi
    # All mounts belong to this namespace, which is destroyed at process exit.
}
trap cleanup EXIT
target=$scratch/vkms-card
touch "$target"
mount --bind "$card" "$target"
if [[ -d /dev/input ]]; then
    mount -t tmpfs -o mode=0755,nodev tmpfs /dev/input
fi
mount -t tmpfs -o mode=0755 tmpfs /dev/dri
touch "$card"
mount --bind "$target" "$card"
shopt -s nullglob
input_nodes=(/dev/input/*)
(("${#input_nodes[@]}" == 0))
visible=(/dev/dri/*)
(("${#visible[@]}" == 1))
[[ ${visible[0]} == "$card" && -c "$card" ]]
printf 'isolated device: %s\n' "$card" | tee "$proof/isolated-device.txt"

runtime=$scratch/runtime
home=$scratch/home
group=$(id -gn "$runner")
chmod 0755 "$scratch"
install -d -o "$runner" -g "$group" -m 0700 "$runtime" "$home" "$home/config" "$home/cache" "$home/data" "$home/state"
context=(env -i "PATH=/usr/bin:/bin" "HOME=$home" "XDG_RUNTIME_DIR=$runtime"
         "XDG_CONFIG_HOME=$home/config" "XDG_CACHE_HOME=$home/cache"
         "XDG_DATA_HOME=$home/data" "XDG_STATE_HOME=$home/state"
         "JWM_DRM_DEVICE=$card" "LIBSEAT_BACKEND=seatd"
         "LIBGL_ALWAYS_SOFTWARE=1" "XDG_SESSION_TYPE=wayland" "RUST_LOG=info")
runuser -u "$runner" -- "${context[@]}" "$binary" --backend wayland-udev --gen-config >"$proof/generate-config.log" 2>&1
# Ubuntu 24.04 seatd does not take -s. seatd-launch supplies a unique
# private socket; grant the unprivileged fixture runner access only to it.
SEATD_VTBOUND=0 seatd-launch -- bash -ceu '
    user=$1 group=$2 binary=$3
    shift 3
    socket=${SEATD_SOCK:?seatd-launch did not publish a socket}
    [[ $socket == /tmp/* && -S $socket && ! -L $socket && $(stat -c %u -- "$socket") == 0 ]]
    parent=${socket%/*}
    if [[ $parent != /tmp ]]; then
        [[ $parent == /tmp/seatd-* && ! -L $parent && $(stat -c %u -- "$parent") == 0 ]]
        chgrp -- "$group" "$parent"
        chmod g+x -- "$parent"
    fi
    chgrp -- "$group" "$socket"
    chmod 0660 -- "$socket"
    exec runuser -u "$user" -- "$@" "SEATD_SOCK=$socket" "$binary" --backend wayland-udev
' seat-launch "$runner" "$group" "$binary" "${context[@]}" >"$proof/jwm.log" 2>&1 &
jwm_pid=$!
display=
for i in {1..150}; do
    kill -0 "$jwm_pid"
    for socket in "$runtime"/wayland-*; do
        if [[ -S $socket ]]; then display=${socket##*/}; break; fi
    done
    if [[ -n $display ]] &&
       runuser -u "$runner" -- "${context[@]}" WAYLAND_DISPLAY="$display" timeout 2s wayland-info >"$proof/wayland-info.txt" 2>&1 &&
       grep -q "interface: 'wl_output'" "$proof/wayland-info.txt"; then
        break
    fi
    sleep .15
done
test "$(grep -c "interface: 'wl_output'" "$proof/wayland-info.txt")" -eq 1
grep -Eq 'Virtual-[0-9]+' "$proof/wayland-info.txt"
kill -0 "$jwm_pid"
printf 'NATIVE_UDEV_VIRTUAL_OUTPUT: one protocol output on exact private VKMS; no input or Glass pixel proof yet.\n' | tee "$proof/result.txt"
