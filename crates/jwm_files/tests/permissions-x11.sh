#!/usr/bin/env bash
# Only a disposable profile and private X11/DBus session are used.
set -euo pipefail

root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
python3 - <<'PY'
import os
from pathlib import Path

status = dict(line.split(":", 1) for line in Path("/proc/self/status").read_text().splitlines())
if os.geteuid() == 0 or int(status["CapEff"].strip(), 16):
    raise SystemExit("GTK permission acceptance requires non-root uid and zero effective capabilities.")
PY

fixture=$(mktemp -d "${TMPDIR:-/tmp}/jwm-permission-ui.XXXXXXXX")
trap 'rm -rf -- "$fixture"' EXIT
export TMPDIR="$fixture"
export XDG_CONFIG_HOME="$fixture/config"
export XDG_CACHE_HOME="$fixture/cache"
export XDG_STATE_HOME="$fixture/state"
export XDG_DATA_HOME="$fixture/data"
export XDG_RUNTIME_DIR="$fixture/runtime"
mkdir -m 700 "$XDG_CONFIG_HOME" "$XDG_CACHE_HOME" "$XDG_STATE_HOME" "$XDG_DATA_HOME" "$XDG_RUNTIME_DIR"
export GDK_BACKEND=x11 GSK_RENDERER=cairo GTK_A11Y=none
export GIO_USE_VFS=local GIO_USE_VOLUME_MONITOR=unix GSETTINGS_BACKEND=memory

# Properties uses local GIO metadata. Keep the disposable bus from activating
# desktop and document portals, which can mount a FUSE filesystem in runtime/.
cat > "$fixture/session.conf" <<'XML'
<busconfig>
  <type>session</type>
  <listen>unix:tmpdir=/tmp</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow own="*"/>
    <allow send_destination="*"/>
    <allow receive_sender="*"/>
  </policy>
</busconfig>
XML

test_name=permissions_ui::tests::native_properties_permissions_restore_zero_reject_stale_and_links_and_close_safely
cargo test --manifest-path "$root/Cargo.toml" --locked --bin jwm-files "$test_name" \
    -- --ignored --list > "$fixture/tests.txt"
grep -Fx "$test_name: test" "$fixture/tests.txt"
dbus-run-session --config-file "$fixture/session.conf" -- \
    xvfb-run -a -s '-screen 0 1280x800x24 -nolisten tcp -noreset' \
    cargo test --manifest-path "$root/Cargo.toml" --locked --bin jwm-files "$test_name" \
    -- --exact --ignored --nocapture
