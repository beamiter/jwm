#!/usr/bin/env bash
# Isolated display for the native Music scan benchmark. Pass all remaining
# flags straight through to the driver. Neither backend uses the user's bus.
set -euo pipefail
backend=${1:?expected x11 or wayland}
shift
driver="$(dirname "$0")/adaptive_gtk.py"
unset DISPLAY WAYLAND_DISPLAY WAYLAND_SOCKET DBUS_SESSION_BUS_ADDRESS
export GSK_RENDERER=cairo G_DEBUG=fatal-criticals
runtime=$(mktemp -d)
export XDG_RUNTIME_DIR="$runtime"
compositor=
cleanup() {
    if [[ -n $compositor ]]; then
        kill "$compositor" 2>/dev/null || true
        wait "$compositor" || true
    fi
    rm -rf -- "$runtime"
}
trap cleanup EXIT
case "$backend" in
    x11)
        dbus-run-session -- xvfb-run -a -s "-screen 0 1440x1000x24" \
            /usr/bin/python3 "$driver" --backend x11 "$@"
        ;;
    wayland)
        export WAYLAND_DISPLAY=music-bench
        weston --backend=headless-backend.so --shell=kiosk-shell.so --no-config \
            --idle-time=0 --width=1440 --height=1000 --socket="$WAYLAND_DISPLAY" &
        compositor=$!
        for ((i=0; i<200; i++)); do
            kill -0 "$compositor"
            [[ -S "$runtime/$WAYLAND_DISPLAY" ]] && break
            sleep 0.05
        done
        [[ -S "$runtime/$WAYLAND_DISPLAY" ]]
        dbus-run-session -- /usr/bin/python3 "$driver" --backend wayland "$@"
        ;;
    *) echo "Expected x11 or wayland" >&2; exit 2 ;;
esac
