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
jwm_pid= seat_pid=
cleanup() {
    if [[ -n $jwm_pid ]]; then kill "$jwm_pid" 2>/dev/null || :; wait "$jwm_pid" 2>/dev/null || :; fi
    if [[ -n $seat_pid ]]; then kill "$seat_pid" 2>/dev/null || :; wait "$seat_pid" 2>/dev/null || :; fi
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
# Same VKMS dev_t, but a fresh inode inside this mount namespace only.
# This control compares normal direct DRM access with the prior seatd-only
# run, without chmod/chown of the bound host device or exposing any other card.
read -r major_hex minor_hex < <(stat -c '%t %T' "$target")
[[ $major_hex =~ ^[[:xdigit:]]+$ && $minor_hex =~ ^[[:xdigit:]]+$ ]]
mknod -m 0600 "$card" c "$((16#$major_hex))" "$((16#$minor_hex))"
chown "$runner" "$card"
[[ $(stat -c '%d:%i' "$card") != "$(stat -c '%d:%i' "$target")" ]]
[[ $(stat -c '%t:%T' "$card") == "$(stat -c '%t:%T' "$target")" ]]
shopt -s nullglob
input_nodes=(/dev/input/*)
(("${#input_nodes[@]}" == 0))
visible=(/dev/dri/*)
(("${#visible[@]}" == 1))
[[ ${visible[0]} == "$card" && -c "$card" ]]
printf 'isolated device: %s (private inode with direct fixture owner access)\n' "$card" | tee "$proof/isolated-device.txt"

runtime=$scratch/runtime
home=$scratch/home
group=$(id -gn "$runner")
chmod 0755 "$scratch"
install -d -o "$runner" -g "$group" -m 0700 "$runtime" "$home" "$home/config" "$home/cache" "$home/data" "$home/state"
# seatd 0.8 uses /run/seatd.sock even through seatd-launch on this
# image. Keep that path private and preserve only read-only udev metadata.
had_udev=0
if [[ -d /run/udev ]]; then
    mkdir "$scratch/udev-source"
    mount --bind /run/udev "$scratch/udev-source"
    had_udev=1
fi
mount -t tmpfs -o mode=0755,nosuid,nodev tmpfs /run
if ((had_udev)); then
    mkdir /run/udev
    mount --bind "$scratch/udev-source" /run/udev
    mount -o remount,bind,ro /run/udev
fi
[[ ! -e /run/seatd.sock ]]
SEATD_VTBOUND=0 seatd -g "$group" >"$proof/seatd.log" 2>&1 &
seat_pid=$!
for i in {1..100}; do [[ -S /run/seatd.sock ]] && break; kill -0 "$seat_pid"; sleep .05; done
[[ -S /run/seatd.sock ]]
context=(env -i "PATH=/usr/bin:/bin" "HOME=$home" "XDG_RUNTIME_DIR=$runtime"
         "XDG_CONFIG_HOME=$home/config" "XDG_CACHE_HOME=$home/cache"
         "XDG_DATA_HOME=$home/data" "XDG_STATE_HOME=$home/state"
         "JWM_DRM_DEVICE=$card" "LIBSEAT_BACKEND=seatd" "SEATD_SOCK=/run/seatd.sock"
         "LIBGL_ALWAYS_SOFTWARE=1" "XDG_SESSION_TYPE=wayland" "RUST_LOG=info,ui_frame_trace=debug")
runuser -u "$runner" -- "${context[@]}" "$binary" --backend wayland-udev --gen-config >"$proof/generate-config.log" 2>&1
runuser -u "$runner" -- "${context[@]}" "$binary" --backend wayland-udev >"$proof/jwm.log" 2>&1 &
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
# This stage opens the existing system UI through IPC (not keyboard
# impersonation). Capture through the compositor's real Wayland output.
out=$home/glass-proof
install -d -o "$runner" -g "$group" -m 0700 "$out"
install -o "$runner" -g "$group" -m 0600 /dev/null "$home/jwm-frame.trace"
# Copy only the expected daemon trace into a pipe the authorized private
# GUI user can read; output artefacts stay private to this fixture.
tail -F -n +1 -- "$proof/jwm.log" > "$home/jwm-frame.trace" 2>/dev/null &
trace_reader=$!
trap 'kill "$trace_reader" 2>/dev/null || :; wait "$trace_reader" 2>/dev/null || :; cp -a "$out/." "$proof/glass/"; cleanup' EXIT
mkdir -p "$proof/glass"
runuser -u "$runner" -- "${context[@]}" WAYLAND_DISPLAY="$display" /usr/bin/python3 \
  "$PWD/scripts/probe-native-vkms-glass-pixels.py" "$runtime/jwm-ipc.sock" "$home/jwm-frame.trace" "$out" "$proof/wayland-info.txt"

