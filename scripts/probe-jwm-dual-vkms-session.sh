#!/usr/bin/env bash
# Only a private mount namespace may expose a display to this diagnostic.
set -euo pipefail
test "${RUNNER_ENVIRONMENT:-}" = github-hosted
test "$(id -u)" = 0
if (($# != 5)); then
    echo 'usage: probe-jwm-vkms-session.sh <vkms-card> <runner-user> <jwm> <proof> baseline|candidate' >&2
    exit 2
fi
card=$1 runner=$2 binary=$3 proof=$4 arm=$5
[[ $arm == baseline || $arm == candidate ]]
[[ $card =~ ^/dev/dri/card[0-9]+$ && -c "$card" && -x "$binary" ]]
# Refuse accidental execution in the caller's host mount namespace.
[[ -n ${JWM_DIAGNOSTIC_HOST_MNT:-} ]]
[[ $(readlink /proc/self/ns/mnt) != "$JWM_DIAGNOSTIC_HOST_MNT" ]]
[[ $runner != root ]]
scratch=$(mktemp -d /tmp/jwm-vkms-session.XXXXXX)
jwm_pid= seat_pid= mouse_pid=
cleanup() {
    if [[ -n $jwm_pid ]]; then kill "$jwm_pid" 2>/dev/null || :; wait "$jwm_pid" 2>/dev/null || :; fi
    if [[ -n $seat_pid ]]; then kill "$seat_pid" 2>/dev/null || :; wait "$seat_pid" 2>/dev/null || :; fi
    if [[ -n $mouse_pid ]]; then kill "$mouse_pid" 2>/dev/null || :; wait "$mouse_pid" 2>/dev/null || :; fi
    # All mounts belong to this namespace, which is destroyed at process exit.
}
trap cleanup EXIT
chmod 0755 "$scratch"
[[ -c /dev/uinput && -d /dev/input ]]
mouse_socket=$scratch/input-control.sock
mouse_ready=$scratch/input-node
/usr/bin/python3 scripts/fixtures/private-glass-evdev.py "$mouse_socket" "$mouse_ready" \
    "$(id -u "$runner")" "$(id -g "$runner")" >"$proof/input-fixture.log" 2>&1 &
mouse_pid=$!
for i in {1..100}; do [[ -s $mouse_ready ]] && break; kill -0 "$mouse_pid"; sleep .10; done
read -r mouse_node < "$mouse_ready"
[[ $mouse_node =~ ^/dev/input/event[0-9]+$ && -c $mouse_node ]]
udevadm settle --timeout=10
udevadm info --query=property --name="$mouse_node" | tee "$proof/input-device.txt"
grep -qx ID_INPUT_MOUSE=1 "$proof/input-device.txt"
touch "$scratch/evdev-source"
mount --bind "$mouse_node" "$scratch/evdev-source"
target=$scratch/vkms-card
touch "$target"
mount --bind "$card" "$target"
mount -t tmpfs -o mode=0755,nosuid tmpfs /dev/input
touch "$mouse_node"
mount --bind "$scratch/evdev-source" "$mouse_node"
mount -t tmpfs -o mode=0755 tmpfs /dev/dri
touch "$card"
mount --bind "$target" "$card"
shopt -s nullglob
input_nodes=(/dev/input/*)
(("${#input_nodes[@]}" == 1))
[[ ${input_nodes[0]} == "$mouse_node" && -c "$mouse_node" ]]
visible=(/dev/dri/*)
(("${#visible[@]}" == 1))
[[ ${visible[0]} == "$card" && -c "$card" ]]
printf 'isolated device: %s\n' "$card" | tee "$proof/isolated-device.txt"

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
# The private, class-pinned fixture shadows brightnessctl before boot;
# only its local state file is writable and this pixel probe never sets it.
mock=$home/jwm-appearance-vkms/brightness-fixture
install -d -o "$runner" -g "$group" -m 0700 "$home/jwm-appearance-vkms" "$mock"
install -o "$runner" -g "$group" -m 0700 scripts/fixtures/private-brightnessctl.py "$mock/brightnessctl"
printf '{"raw":12,"writes":[]}\n' >"$mock/state.json"
chmod 0600 "$mock/state.json"
chown "$runner:$group" "$mock/state.json"
audio=$home/jwm-appearance-vkms/volume-fixture
install -d -o "$runner" -g "$group" -m 0700 "$audio"
for executable in wpctl pactl amixer; do
    install -o "$runner" -g "$group" -m 0700 scripts/fixtures/private-wpctl-volume.py "$audio/$executable"
done
printf '{"level":75,"muted":false,"writes":[]}\n' >"$audio/state.json"
chmod 0600 "$audio/state.json"
chown "$runner:$group" "$audio/state.json"
context=(env -i "PATH=$audio:$mock:/usr/bin:/bin" "JWM_BRIGHTNESS_FIXTURE_ROOT=$mock"
         "JWM_EXPECTED_VKMS_HEADS=$JWM_EXPECTED_VKMS_HEADS" "JWM_POINTER_FIXTURE_SOCKET=$mouse_socket" "JWM_VOLUME_FIXTURE_ROOT=$audio" "JWM_COMPACT_RAIL_ARM=$arm"
         "HOME=$home" "XDG_RUNTIME_DIR=$runtime"
         "XDG_CONFIG_HOME=$home/config" "XDG_CACHE_HOME=$home/cache"
         "XDG_DATA_HOME=$home/data" "XDG_STATE_HOME=$home/state"
         "JWM_DRM_DEVICE=$card" "LIBSEAT_BACKEND=seatd" "SEATD_SOCK=/run/seatd.sock"
         "LIBGL_ALWAYS_SOFTWARE=1" "XDG_SESSION_TYPE=wayland" "RUST_LOG=info,ui_frame_trace=debug")
runuser -u "$runner" -- "${context[@]}" "$binary" --backend wayland-udev --gen-config >"$proof/generate-config.log" 2>&1
# Only the generated config inside this isolated dual-output fixture opts in.
# The default policy's denial was independently observed; never modify it.
runuser -u "$runner" -- /usr/bin/python3 - "$home/config/jwm/config_wayland.toml" <<'PY'
import re, sys, tomllib
from pathlib import Path
path = Path(sys.argv[1])
text = path.read_text()
before = tomllib.loads(text)
assert before["behavior"]["wlr_output_mgmt_allow_modeset"] is False
updated, count = re.subn(r"(?m)^wlr_output_mgmt_allow_modeset\s*=\s*false\s*$",
                         "wlr_output_mgmt_allow_modeset = true", text)
assert count == 1
expected = tomllib.loads(text)
expected["behavior"]["wlr_output_mgmt_allow_modeset"] = True
assert tomllib.loads(updated) == expected
path.write_text(updated)
PY
printf 'Only isolated generated profile opts in for framebuffer envelope growth.\n' >"$proof/fixture-opt-in.txt"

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
test "$(grep -c "interface: 'wl_output'" "$proof/wayland-info.txt")" -eq 2
for head in $JWM_EXPECTED_VKMS_HEADS; do
    grep -Eq "^[[:space:]]+name: $head$" "$proof/wayland-info.txt"
done
kill -0 "$jwm_pid"
# The default broker-only fixture is unchanged. The unmodified-binary fixture
# explicitly supplies startup inventory access to its verified disposable node.
case "${JWM_DIAGNOSTIC_DRM_ACCESS:-broker-only}" in
    broker-only)
        if runuser -u "$runner" -- test -w "$card"; then
            echo 'Expected broker-only access to the private DRM device' >&2
            exit 1
        fi
        ;;
    private-node-acl)
        test "$(readlink -f "/sys/class/drm/$(basename -- "$card")")" = "$JWM_EXPECTED_PRIVATE_DRM_PATH"
        runuser -u "$runner" -- test -r "$card"
        runuser -u "$runner" -- test -w "$card"
        printf '%s\n' 'private-node-acl' > "$proof/drm-access-mode.txt"
        ;;
    *) echo 'Unknown diagnostic DRM access mode' >&2; exit 2 ;;
esac
# This stage opens the existing system UI through IPC (not keyboard
# impersonation). Capture through the compositor's real Wayland output.
out=$home/glass-proof
install -d -o "$runner" -g "$group" -m 0700 "$out"
trap 'cp -a "$out/." "$proof/glass/"; cleanup' EXIT
mkdir -p "$proof/glass"
runuser -u "$runner" -- "${context[@]}" WAYLAND_DISPLAY="$display" /usr/bin/python3 \
  "$PWD/scripts/probe-native-dual-glass.py" "$runtime/jwm-ipc.sock" "$out" "$proof/wayland-info.txt"

