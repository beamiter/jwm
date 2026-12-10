#!/usr/bin/env bash
# Native startup receipt for each GPUI bar. No access to an existing desktop.
set -euo pipefail
binary="$(realpath "$1")"
app="$(basename "$binary")"
case "$app" in gpui_bar|gpui_component_bar) ;; *) exit 2 ;; esac
scratch="$(mktemp -d)"
trap 'rm -rf "$scratch"' EXIT
mkdir -m 700 "$scratch"/{home,config,runtime}
export HOME="$scratch/home" XDG_CONFIG_HOME="$scratch/config" XDG_RUNTIME_DIR="$scratch/runtime"
unset DBUS_SESSION_BUS_ADDRESS WAYLAND_DISPLAY WAYLAND_SOCKET DISPLAY XAUTHORITY
export LIBGL_ALWAYS_SOFTWARE=1

xvfb-run -a -s '-screen 0 1280x720x24' bash -s -- "$binary" "$app" "$scratch" <<'X11'
set -euo pipefail
"$1" "$3/missing-ring" >"$3/x11.log" 2>&1 &
pid=$!
trap 'kill "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true; cat "$3/x11.log"' EXIT
for _ in $(seq 1 150); do
  kill -0 "$pid" 2>/dev/null || exit 1
  if xid="$(xdotool search --onlyvisible --class "^$2$" 2>/dev/null)"; then
    geometry="$(xdotool getwindowgeometry "$xid")"
    grep -Exq ' *Geometry: 1280x[1-9][0-9]?' <<<"$geometry" || { printf '%s\n' "$geometry" >&2; exit 1; }
    printf 'X11: %s visible, %s\n' "$2" "$(grep 'Geometry:' <<<"$geometry")"
    exit 0
  fi
  sleep .2
done
echo "No visible X11 window for $2" >&2
exit 1
X11

# GPUI requires wl_seat even if the smoke test never sends input.
# The Weston headless backend advertises none. Use an isolated Sway seat.
cat >"$scratch/sway.conf" <<'SWAY'
output * mode 1280x720
seat seat0 fallback true
SWAY
WLR_BACKENDS=headless WLR_HEADLESS_OUTPUTS=1 WLR_RENDERER=pixman \
  sway --config "$scratch/sway.conf" >"$scratch/sway.log" 2>&1 &
compositor=$!
client=""
cleanup_wayland() {
  if [[ -n "$client" ]]; then kill "$client" 2>/dev/null || true; wait "$client" 2>/dev/null || true; fi
  kill "$compositor" 2>/dev/null || true
  wait "$compositor" 2>/dev/null || true
  rm -rf "$scratch"
}
trap cleanup_wayland EXIT
display=""
for _ in $(seq 1 100); do
  for socket in "$XDG_RUNTIME_DIR"/wayland-*; do
    if [[ -S "$socket" ]]; then display="$(basename "$socket")"; break; fi
  done
  [[ -n "$display" ]] && break
  kill -0 "$compositor" 2>/dev/null || break
  sleep .1
done
if [[ -z "$display" ]]; then cat "$scratch/sway.log"; exit 1; fi
if ! WAYLAND_DISPLAY="$display" timeout 5s wayland-info >"$scratch/globals.log" ||
   ! grep -Fq "'wl_seat'" "$scratch/globals.log"; then
  cat "$scratch/sway.log" "$scratch/globals.log"
  exit 1
fi
WAYLAND_DISPLAY="$display" WAYLAND_DEBUG=client "$binary" "$scratch/missing-ring" >"$scratch/wayland.log" 2>&1 &
client=$!
for _ in $(seq 1 150); do
  kill -0 "$client" 2>/dev/null || break
  if python3 - "$scratch/wayland.log" "$app" <<'PY'
import re
import sys
from pathlib import Path

log = Path(sys.argv[1]).read_text(errors="replace")
# libwayland's newer debug logger uses # for wire object IDs.
log = re.sub(r"\b(wl_\w+|xdg_\w+)#(\d+)", r"\1@\2", log)
top = re.search(r'xdg_toplevel@(\d+)\.set_app_id\("' + re.escape(sys.argv[2]) + r'"\)', log)
if not top:
    sys.exit(1)
xdg = re.search(r'xdg_surface@(\d+)\.get_toplevel\(new id xdg_toplevel@' + top[1] + r'\)', log)
if not xdg:
    sys.exit(1)
surface = re.search(r'get_xdg_surface\(new id xdg_surface@' + xdg[1] + r', wl_surface@(\d+)\)', log)
if not surface:
    sys.exit(1)
name = r'wl_surface@' + surface[1]
# A null attachment or the initial empty xdg-shell commit is not a frame.
if not re.search(name + r'\.attach\(wl_buffer@\d+,[^\n]*\n.*?' + name + r'\.commit\(\)', log, re.S):
    sys.exit(1)
print(f"Wayland: {sys.argv[2]} attached a non-null buffer and committed on its xdg surface")
PY
  then exit 0; fi
  sleep .2
done
cat "$scratch/sway.log"
tail -n 120 "$scratch/wayland.log"
exit 1
 <<<"$geometry" || { printf '%s\n' "$geometry"; exit 1; }
    printf 'X11: %s visible, %s\n' "$2" "$(grep 'Geometry:' <<<"$geometry")"
    exit 0
  fi
  sleep .2
done
echo "No visible X11 window for $2" >&2
exit 1
X11

weston --no-config --backend=headless-backend.so --socket=gpui-ci \
  --width=1280 --height=720 --idle-time=0 --use-pixman >"$scratch/sway.log" 2>&1 &
compositor=$!
client=""
cleanup_wayland() {
  if [[ -n "$client" ]]; then kill "$client" 2>/dev/null || true; wait "$client" 2>/dev/null || true; fi
  kill "$compositor" 2>/dev/null || true
  wait "$compositor" 2>/dev/null || true
  rm -rf "$scratch"
}
trap cleanup_wayland EXIT
for _ in $(seq 1 100); do
  [[ -S "$XDG_RUNTIME_DIR/gpui-ci" ]] && break
  kill -0 "$compositor" 2>/dev/null || break
  sleep .1
done
if [[ ! -S "$XDG_RUNTIME_DIR/gpui-ci" ]]; then cat "$scratch/sway.log"; exit 1; fi
WAYLAND_DISPLAY=gpui-ci WAYLAND_DEBUG=client "$binary" "$scratch/missing-ring" >"$scratch/wayland.log" 2>&1 &
client=$!
for _ in $(seq 1 150); do
  kill -0 "$client" 2>/dev/null || break
  if python3 - "$scratch/wayland.log" "$app" <<'PY'
import re
import sys
from pathlib import Path

log = Path(sys.argv[1]).read_text(errors="replace")
top = re.search(r'xdg_toplevel@(\d+)\.set_app_id\("' + re.escape(sys.argv[2]) + r'"\)', log)
if not top:
    sys.exit(1)
xdg = re.search(r'xdg_surface@(\d+)\.get_toplevel\(new id xdg_toplevel@' + top[1] + r'\)', log)
if not xdg:
    sys.exit(1)
surface = re.search(r'get_xdg_surface\(new id xdg_surface@' + xdg[1] + r', wl_surface@(\d+)\)', log)
if not surface:
    sys.exit(1)
name = r'wl_surface@' + surface[1]
# A null attachment or the initial empty xdg-shell commit is not a frame.
if not re.search(name + r'\.attach\(wl_buffer@\d+,[^\n]*\n.*?' + name + r'\.commit\(\)', log, re.S):
    sys.exit(1)
print(f"Wayland: {sys.argv[2]} attached a non-null buffer and committed on its xdg surface")
PY
  then exit 0; fi
  sleep .2
done
cat "$scratch/sway.log"
tail -n 120 "$scratch/wayland.log"
exit 1
