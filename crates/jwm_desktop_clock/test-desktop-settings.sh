#!/bin/sh
# Do not read or write the caller's real desktop preferences.
set -eu
bin=${1:-./jwm-desktop-clock}
state=$(mktemp -d)
trap 'rm -rf "$state"' EXIT HUP INT TERM
export XDG_CONFIG_HOME="$state/config"
export XDG_CACHE_HOME="$state/cache"
cfg="$XDG_CONFIG_HOME/jwm/desktop-clock/clock.ini"
test "$("$bin" --desktop-status)" = enabled
test ! -e "$XDG_CONFIG_HOME"
mkdir -p "$(dirname "$cfg")"
if "$bin" --desktop-background invalid 2>/dev/null; then
    echo 'Clock accepted an unknown background' >&2
    exit 1
fi
test ! -e "$cfg"
printf '[Desktop]\nWidth=480\n' > "$cfg"
test "$("$bin" --desktop-status)" = enabled
printf '[Desktop]\nEnabled=invalid\n' > "$cfg"
test "$("$bin" --desktop-status)" = disabled
rm "$cfg"
"$bin" --desktop-enable
grep -Fx 'Enabled=true' "$cfg"
printf 'Width=560\nTop=70\nShowLunar=false\n' >> "$cfg"
"$bin" --desktop-disable
grep -Fx 'Enabled=false' "$cfg"
"$bin" --desktop-background liquid-glass
grep -Fx 'Background=liquid-glass' "$cfg"
test "$("$bin" --desktop-status)" = disabled
grep -Fx 'Width=560' "$cfg"
grep -Fx 'Top=70' "$cfg"
grep -Fx 'ShowLunar=false' "$cfg"
"$bin" --desktop-enable
grep -Fx 'Enabled=true' "$cfg"
grep -Fx 'Background=liquid-glass' "$cfg"
"$bin" --desktop-background transparent
grep -Fx 'Background=transparent' "$cfg"
if [ "$(stat -c '%a' "$cfg")" != 600 ]; then
    printf '%s\n' 'Clock settings permissions are not 0600' >&2
    exit 1
fi
printf 'invalid ini\n' > "$cfg"
if "$bin" --desktop-disable 2>"$state/error"; then
    printf '%s\n' 'Clock silently replaced invalid settings' >&2
    exit 1
fi
grep -Fx 'invalid ini' "$cfg"
test "$("$bin" --desktop-status)" = disabled
"$bin" --desktop --preview "$state/widget.png"
test -s "$state/widget.png"
"$bin" --desktop --background transparent --preview "$state/transparent.png"
cmp "$state/widget.png" "$state/transparent.png"
"$bin" --desktop --background liquid-glass --preview "$state/glass.png"
if cmp -s "$state/widget.png" "$state/glass.png"; then
    echo 'Liquid Glass preview did not change the clock' >&2
    exit 1
fi
printf '%s\n' 'PASS isolated clock settings, rollback, corrupt config preservation and desktop render'
