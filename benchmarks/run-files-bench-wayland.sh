#!/usr/bin/env bash
set -euo pipefail

if [[ "$#" == 0 || -z "${DISPLAY:-}" ]]; then
  echo 'Run this wrapper with a client command and a private Xvfb display.' >&2
  exit 2
fi

runtime_parent=${JWM_FILES_BENCH_WAYLAND_RUNTIME_PARENT:-/tmp}
runtime=$(mktemp -d -- "$runtime_parent/jwm-wayland.XXXXXX")
compositor=
log="$runtime/sway.log"
cleanup() {
  local result=$?
  if [[ -n "$compositor" ]]; then
    kill "$compositor" 2>/dev/null || true
    wait "$compositor" 2>/dev/null || true
  fi
  if [[ "$result" != 0 && -f "$log" ]]; then
    tail -n 80 "$log" >&2
  fi
  rm -rf --one-file-system -- "$runtime"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

export XDG_RUNTIME_DIR="$runtime"
cat > "$runtime/sway.conf" <<'EOF'
xwayland disable
output * resolution 1280x800
EOF

env -u WAYLAND_DISPLAY -u WAYLAND_SOCKET -u SWAYSOCK \
  WLR_BACKENDS=x11 WLR_RENDERER=pixman WLR_RENDERER_ALLOW_SOFTWARE=1 \
  sway --unsupported-gpu -c "$runtime/sway.conf" > "$log" 2>&1 &
compositor=$!
socket=
for _ in {1..100}; do
  for candidate in "$runtime"/wayland-*; do
    if [[ -S "$candidate" ]]; then
      socket=${candidate##*/}
      break 2
    fi
  done
  kill -0 "$compositor" 2>/dev/null || break
  sleep 0.1
done
if [[ -z "$socket" ]]; then
  echo 'Private Sway did not open a Wayland socket.' >&2
  exit 1
fi

env -u DISPLAY -u WAYLAND_SOCKET -u SWAYSOCK \
  GDK_BACKEND=wayland WAYLAND_DISPLAY="$socket" "$@"
kill -0 "$compositor"
