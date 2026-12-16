#!/bin/sh
# Exercise JWM's real startup hook with a private X server, bus and preferences.
set -eu
jwm=$(realpath "$1")
test -x "$jwm"
test -x "$(dirname "$jwm")/jwm-tool"
case "$2" in xcb|x11rb) ;; *) exit 2 ;; esac
state=$(mktemp -d)
trap 'rm -rf "$state"' EXIT
cat > "$state/bus.conf" <<'XML'
<busconfig>
  <type>session</type><listen>unix:tmpdir=/tmp</listen>
  <policy context="default">
    <allow own="*"/><allow send_destination="*"/><allow receive_sender="*"/>
  </policy>
</busconfig>
XML
env -i HOME="$state" XDG_RUNTIME_DIR="$state" XDG_CONFIG_HOME="$state/config" \
    DBUS_SYSTEM_BUS_ADDRESS="unix:path=$state/no-system-bus" PATH="$PWD:/usr/bin:/bin" \
    LANG=C.UTF-8 GTK_A11Y=none GIO_USE_VFS=local \
    xvfb-run -a -s '-screen 0 1280x800x24 -noreset -nolisten tcp' \
    dbus-run-session --config-file="$state/bus.conf" -- sh -eu -s "$jwm" "$2" "${3:-single}" <<'TEST'
cd "$HOME"
"$1" --gen-config
config="$XDG_CONFIG_HOME/jwm/config_x11.toml"
sed -i -e 's/^compositor = true/compositor = false/' \
    -e 's/^show_bar = true/show_bar = false/' \
    -e 's/^eva_companion_enabled = true/eva_companion_enabled = false/' "$config"
printf '\n[desktop_shell]\nenabled = false\n' >> "$config"
add_right() {
    xrandr --setmonitor JWM-right 640/170x720/192+640+80 none
}
if [ "$3" = multi ]; then
    xrandr --setmonitor JWM-left 640/170x800/212+0+0 screen
    add_right
fi
"$1" --backend "$2" >wm.log 2>&1 &
wm=$!
trap 'kill "$wm" 2>/dev/null || true; wait "$wm" 2>/dev/null || true' EXIT

wait_clock() {
    # GIO's file monitor can take several seconds in polling mode.
    for i in $(seq 1 120); do
        kill -0 "$wm" || break
        xid=$(xwininfo -root -tree | awk '/"JWM 桌面时钟"/ {print $1}')
        if [ "$1" = disabled ]; then
            [ -n "$xid" ] || return 0
        elif [ -n "$xid" ] && xwininfo -id "$xid" | grep -q 'Map State: IsViewable'; then
            props=$(xprop -id "$xid" _NET_WM_WINDOW_TYPE _NET_WM_STATE WM_HINTS WM_CLASS)
            if echo "$props" | grep -q "jwm-desktop-clock-$1" &&
               echo "$props" | grep -q '_NET_WM_WINDOW_TYPE_DESKTOP' &&
               echo "$props" | grep -q '_NET_WM_STATE_BELOW' &&
               echo "$props" | grep -q 'input focus: False'; then
                return 0
            fi
        fi
        sleep 0.1
    done
    cat wm.log >&2
    echo "Timed out waiting for clock ($1)" >&2
    exit 1
}
cfg="$XDG_CONFIG_HOME/jwm/desktop-clock/clock.ini"
click_clock() {
    # Let mapping settle and keep consecutive actions out of GTK's
    # multi-click interval. The clock ignores the second press of a double-click.
    sleep 0.5
    xdotool mousemove --window "$xid" "$1" 207 click 1
}
wait_setting() {
    for i in $(seq 1 40); do
        if grep -q "^$1=" "$cfg" 2>/dev/null; then return; fi
        sleep 0.1
    done
    echo "Missing clock setting $1" >&2
    exit 1
}
if [ "$3" = multi ]; then
    tool="$(dirname "$1")/jwm-tool"
    # A logical RandR head need not produce an event or own a connector.
    # Allow one fallback refresh. Neither clock may displace the other.
    wait_layout() {
        for i in $(seq 1 190); do
            tree=$(xwininfo -root -tree | grep '"JWM 桌面时钟"' || true)
            count=$(printf '%s' "$tree" | grep -c 'JWM 桌面时钟' || true)
            left=$(echo "$tree" | awk '/460x261[+]92[+]76 / {print $1}')
            right=$(echo "$tree" | awk '/460x261[+]732[+]156 / {print $1}')
            if [ "$count" = "$1" ] && [ -n "$left" ] && { [ "$1" = 1 ] || [ -n "$right" ]; }; then
                return
            fi
            sleep .1
        done
        echo "$tree" >&2
        exit 1
    }
    wait_layout 2
    original=$left
    test "$(xprop -id "$left" _NET_WM_PID)" = "$(xprop -id "$right" _NET_WM_PID)"
    xid=$left
    click_clock 199
    wait_setting TimerEndUs
    xid=$right
    click_clock 199
    wait_setting TimerPausedUs
    paused=$(grep '^TimerPausedUs=' "$cfg")
    "$tool" msg view --args '{"value":4}' --raw
    sleep .6
    wait_layout 2
    click_clock 104
    panel=$(timeout 5 xdotool search --sync --onlyvisible --name '^时钟设置$')
    sleep .4
    test "$(xwininfo -id "$panel" | awk '/Absolute upper-left X/ {print $NF}')" -ge 640
    xdotool key Escape
    xrandr --delmonitor JWM-right
    wait_layout 1
    test "$left" = "$original"
    add_right
    wait_layout 2
    test "$left" = "$original"
    grep -Fxq "$paused" "$cfg"
    xdotool mousemove --window "$right" 230 100 click 3
    sleep .5
    for id in "$left" "$right"; do
        xprop -id "$id" WM_CLASS | grep -q 'jwm-desktop-clock-glass'
        xprop -id "$id" _NET_WM_STATE | grep -q _NET_WM_STATE_BELOW
    done
    echo "PASS JWM $2 two outputs, shared countdown, tag switch, editor, removal and reconnect"
    exit 0
fi
wait_clock transparent
original=$xid
# Only the editor accepts keyboard focus. Exercise the actual three hit
# targets and use the quick action to persist a paused countdown across exec.
for x in 104 244 356; do
    click_clock "$x"
    panel=$(timeout 5 xdotool search --sync --onlyvisible --name '^时钟设置$')
    test "$panel" != "$xid"
    xdotool key Escape
    for i in $(seq 1 40); do
        if ! xdotool search --onlyvisible --name '^时钟设置$' >/dev/null; then break; fi
        sleep 0.1
    done
    ! xdotool search --onlyvisible --name '^时钟设置$' >/dev/null
done
click_clock 199
wait_setting TimerEndUs
click_clock 199
wait_setting TimerPausedUs
paused=$(grep '^TimerPausedUs=' "$cfg")
jwm-desktop-clock --desktop-background liquid-glass
wait_clock glass
test "$xid" = "$original"
# A JWM-owned widget must survive preflight, then be replaced by the new WM.
tool="$(dirname "$1")/jwm-tool"
before=$("$tool" msg get_execution_context --raw | grep -o '"wm_instance_id":"[^"]*"')
"$tool" msg restart --raw
for i in $(seq 1 120); do
    after=$("$tool" msg get_execution_context --raw 2>/dev/null | grep -o '"wm_instance_id":"[^"]*"' || true)
    if [ -n "$after" ] && [ "$before" != "$after" ]; then break; fi
    sleep 0.1
done
if [ -z "$after" ] || [ "$before" = "$after" ]; then
    cat wm.log >&2
    exit 1
fi
wait_clock glass
grep -Fxq "$paused" "$cfg"
click_clock 199
wait_setting TimerEndUs
jwm-desktop-clock --desktop-disable
wait_clock disabled
! grep -q '^TimerEndUs=' "$cfg"
jwm-desktop-clock --desktop-enable
wait_clock glass
jwm-desktop-clock --desktop-background transparent
wait_clock transparent
echo "PASS JWM $2 clock startup, desktop layer, editors, quick controls, settings and restart"
TEST
