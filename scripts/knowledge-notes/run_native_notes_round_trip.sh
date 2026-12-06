#!/usr/bin/env bash
# Run only on a development/CI host that permits creating a private X display.
set -euo pipefail
if [[ $# != 2 ]]; then
    printf 'usage: %s CHECKOUT NEW_EVIDENCE_FILE\n' "$0" >&2
    exit 2
fi
driver=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
repo=$(cd -- "$1" && pwd)
evidence=$(realpath -m -- "$2")
[[ ! -e "$evidence" ]] || { echo 'Evidence file already exists' >&2; exit 2; }
cd -- "$repo"
export JWM_EDITOR_CHECKOUT=$(git rev-parse HEAD)
work=$(mktemp -d /tmp/jwm-knowledge-notes.XXXXXXXX)
trap 'rm -rf -- "$work"' EXIT
mkdir -m 700 -- "$work/runtime"
unset DBUS_SESSION_BUS_ADDRESS AT_SPI_BUS_ADDRESS DISPLAY XAUTHORITY WAYLAND_DISPLAY WAYLAND_SOCKET
export XDG_RUNTIME_DIR="$work/runtime"
export XDG_DATA_HOME="$work/data"
export TMPDIR=/tmp
export CARGO_PROFILE_DEV_DEBUG=0
export JWM_EDITOR_PRIVATE_X11=1
for tool in cargo dbus-run-session xvfb-run xdotool xprop; do
    command -v "$tool" >/dev/null || { echo "Missing $tool" >&2; exit 2; }
done
/usr/bin/python3 -c 'import gi; gi.require_version("Atspi", "2.0"); from gi.repository import Atspi'
cargo build --locked --manifest-path crates/jwm_files/Cargo.toml \
    --target-dir "$work/build" --bin jwm-files
cargo build --locked --manifest-path crates/jwm_apps/Cargo.toml \
    --target-dir "$work/build" --bin jwm-notes --no-default-features --features accessibility
cargo test --locked --manifest-path crates/jwm_knowledge/Cargo.toml \
    --target-dir "$work/build" --features local --test native_editor_seed -- \
    seed_native_editor_round_trip --exact --ignored
timeout --kill-after=5s 100s dbus-run-session -- \
    xvfb-run -a -s '-screen 0 1280x900x24 -nolisten tcp -noreset' \
    /usr/bin/python3 "$driver/native_notes_round_trip.py" \
    --bin-dir "$work/build/debug" --fixture "$work/data/editor-fixture.json" \
    --evidence "$evidence"
