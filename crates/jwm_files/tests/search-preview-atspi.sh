#!/usr/bin/env bash
# Launch stock GTK and Files under a private authenticated Xvfb and D-Bus.
set -Eeuo pipefail
if [[ $# == 0 ]]; then
  exec env -u DISPLAY -u WAYLAND_DISPLAY -u WAYLAND_SOCKET \
    -u DBUS_SESSION_BUS_ADDRESS -u AT_SPI_BUS_ADDRESS -u GTK_MODULES -u NO_AT_BRIDGE \
    dbus-run-session -- xvfb-run -a -s '-screen 0 1280x800x24 -nolisten tcp -noreset' \
    bash -ec 'exec bash "$0" --private "$DISPLAY"' "$0"
fi
case "$1" in
  --private)
    [[ $# == 2 && $2 == "$DISPLAY" ]]
    export GDK_BACKEND=x11
    ;;
  --private-weston)
    [[ $# == 1 && -z "${DISPLAY:-}" && "$GDK_BACKEND" == wayland ]]
    [[ "$WAYLAND_DISPLAY" == jwm-files-test && -S "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY" ]]
    [[ "${JWM_FILE_SEARCH_PRIVATE_WESTON_WINDOW:-}" =~ ^[0-9]+$ ]]
    ;;
  *) exit 2 ;;
esac
[[ -n "$DBUS_SESSION_BUS_ADDRESS" && -f "$XAUTHORITY" ]]
fixture=$(mktemp -d)
control=
cleanup() {
  if [[ -n "$control" ]]; then
    kill "$control" 2>/dev/null || true
    wait "$control" 2>/dev/null || true
  fi
  rm -rf -- "$fixture"
}
trap cleanup EXIT
if [[ "$GDK_BACKEND" == x11 ]]; then
  export XDG_CONFIG_HOME="$fixture/config" XDG_DATA_HOME="$fixture/data" XDG_STATE_HOME="$fixture/state"
  export XDG_RUNTIME_DIR="$fixture/run"
  mkdir -m 700 -- "$XDG_RUNTIME_DIR"
fi
export XDG_CACHE_HOME="$fixture/cache" GSK_RENDERER=cairo GTK_A11Y=atspi
export GIO_USE_VFS=local GIO_USE_VOLUME_MONITOR=unix
timeout 5s gdbus call --session --dest org.a11y.Bus --object-path /org/a11y/bus \
  --method org.freedesktop.DBus.Properties.Set \
  org.a11y.Status ScreenReaderEnabled '<true>' >/dev/null
status=$(timeout 5s gdbus call --session --dest org.a11y.Bus --object-path /org/a11y/bus \
  --method org.freedesktop.DBus.Properties.Get org.a11y.Status ScreenReaderEnabled)
[[ "$status" == '(<true>,)' ]]
/usr/bin/python3 tests/search-preview-atspi.py target >"$fixture/control.log" 2>&1 &
control=$!
if [[ "$GDK_BACKEND" == x11 ]]; then
  if ! window=$(timeout 8s xdotool search --sync --all --onlyvisible --pid "$control" \
    --name '^Files AT-SPI stock control$'); then
    cat "$fixture/control.log" >&2
    echo 'BLOCKED: the stock GTK4 fixture did not map' >&2
    exit 1
  fi
  [[ "$window" =~ ^[0-9]+$ && $(xdotool getwindowpid "$window") == "$control" ]]
  timeout 5s xdotool windowfocus --sync "$window"
fi
if ! timeout 7s /usr/bin/python3 tests/search-preview-atspi.py control "$control" "" \
  "stock GtkTextView positive control"; then
  cat "$fixture/control.log" >&2
  echo 'BLOCKED: the private AT-SPI bus did not expose stock GTK4 focus and text' >&2
  exit 1
fi
kill "$control"
wait "$control" || true
control=
if [[ "$GDK_BACKEND" == x11 ]]; then
  export JWM_FILE_SEARCH_PRIVATE_DISPLAY="$DISPLAY"
fi
export JWM_FILE_SEARCH_PREVIEW_ATSPI=1
cargo test --locked index_native_name_acceptance::native_recursive_search_distinguishes_escaped_names_and_reveals_renamed_inode \
  -- --exact --ignored --nocapture
