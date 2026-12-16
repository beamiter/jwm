#!/usr/bin/env bash
# No downloads or installs: verify opt-in mirror setup preserves Cargo config.
set -euo pipefail
ROOT=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)
TEST_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/jwm-bootstrap-test.XXXXXXXX")
trap 'rm -rf -- "$TEST_ROOT"' EXIT
fail() { printf 'test-bootstrap-deps: FAIL: %s\n' "$*" >&2; exit 1; }
mkdir -p "$TEST_ROOT/bin" "$TEST_ROOT/home/.cargo"
# No real system or network commands may be invoked by these options.
for command in sudo apt-get curl rustup; do
    printf '#!/bin/sh\necho unexpected-system-command >&2\nexit 99\n' > "$TEST_ROOT/bin/$command"
    chmod +x "$TEST_ROOT/bin/$command"
done
run() {
    HOME="$TEST_ROOT/home" CARGO_HOME="$TEST_ROOT/home/.cargo" PATH="$TEST_ROOT/bin:$PATH" \
        bash "$ROOT/scripts/bootstrap_deps.sh" --no-apt --no-rust --cn > "$TEST_ROOT/output.log" 2>&1
}
cfg="$TEST_ROOT/home/.cargo/config.toml"
run
grep -Fq 'replace-with = "rsproxy-sparse"' "$cfg" || fail 'fresh mirror configuration missing'
printf '\n[build]\njobs = 2\n' >> "$cfg"
cp "$cfg" "$TEST_ROOT/expected"
run
cmp "$cfg" "$TEST_ROOT/expected" || fail 'existing mirror configuration was overwritten'
printf '[build]\njobs = 3\n' > "$cfg"
cp "$cfg" "$TEST_ROOT/expected"
run
cmp "$cfg" "$TEST_ROOT/expected" || fail 'unrelated configuration was overwritten'
mv "$cfg" "$TEST_ROOT/symlink-target"
ln -s "$TEST_ROOT/symlink-target" "$cfg"
run
[[ -L $cfg ]] || fail 'config symlink was replaced'
cmp "$TEST_ROOT/symlink-target" "$TEST_ROOT/expected" || fail 'config symlink target changed'
rm "$cfg"
ln -s "$TEST_ROOT/missing-target" "$cfg"
run
[[ -L $cfg && ! -e $TEST_ROOT/missing-target ]] || fail 'dangling config symlink was followed'
mkdir -p "$TEST_ROOT/custom cargo"
HOME="$TEST_ROOT/home" CARGO_HOME="$TEST_ROOT/custom cargo" PATH="$TEST_ROOT/bin:$PATH" \
    bash "$ROOT/scripts/bootstrap_deps.sh" --no-apt --no-rust --cn > "$TEST_ROOT/custom.log" 2>&1
[[ -f $TEST_ROOT/custom\ cargo/config.toml ]] || fail 'CARGO_HOME was ignored'
# Record the requested packages without contacting apt or requiring privileges.
cat > "$TEST_ROOT/bin/id" <<'STUB'
#!/bin/sh
printf '0\n'
STUB
cat > "$TEST_ROOT/bin/apt-get" <<'STUB'
#!/bin/sh
printf '%s\n' "$@" >> "$BOOTSTRAP_TEST_APT_LOG"
STUB
cat > "$TEST_ROOT/bin/apt-cache" <<'STUB'
#!/bin/sh
test "$*" = 'show libgtk4-layer-shell-dev'
STUB
chmod +x "$TEST_ROOT/bin/id" "$TEST_ROOT/bin/apt-get" "$TEST_ROOT/bin/apt-cache"
HOME="$TEST_ROOT/home" CARGO_HOME="$TEST_ROOT/home/.cargo" JWM_CN_MIRROR=0 \
    BOOTSTRAP_TEST_APT_LOG="$TEST_ROOT/apt.log" PATH="$TEST_ROOT/bin:$PATH" \
    bash "$ROOT/scripts/bootstrap_deps.sh" --no-rust > "$TEST_ROOT/apt-output.log" 2>&1
grep -Fxq mpv "$TEST_ROOT/apt.log" || fail 'player runtime omitted from bootstrap'
grep -Fxq ffmpeg "$TEST_ROOT/apt.log" || fail 'recording runtime omitted from bootstrap'
grep -Fxq libgtk-4-dev "$TEST_ROOT/apt.log" || fail 'native application build dependency omitted from bootstrap'
grep -Fxq libicu-dev "$TEST_ROOT/apt.log" || fail 'clock ICU dependency omitted from bootstrap'
grep -Fxq libjson-glib-dev "$TEST_ROOT/apt.log" || fail "clock theme dependency omitted from bootstrap"
grep -Fxq libgtk4-layer-shell-dev "$TEST_ROOT/apt.log" || fail 'available clock layer shell dependency omitted from bootstrap'
grep -Fxq libjpeg-dev "$TEST_ROOT/apt.log" || fail 'JPEG preview build dependency omitted from bootstrap'
for package in libgtk-4-media-gstreamer libwebkitgtk-6.0-4 libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev gstreamer1.0-plugins-base \
    gstreamer1.0-plugins-good gstreamer1.0-libav gstreamer1.0-x gstreamer1.0-gl poppler-utils qpdf; do
    grep -Fxq "$package" "$TEST_ROOT/apt.log" || fail "Files or native Video dependency omitted from bootstrap: $package"
done
for package in brightnessctl brightness-udev; do
    grep -Fxq "$package" "$TEST_ROOT/apt.log" || fail "backlight runtime omitted from bootstrap: $package"
done
for package in libpulse-dev libpipewire-0.3-dev libspa-0.2-dev meson; do
    grep -Fxq "$package" "$TEST_ROOT/apt.log" || fail "Eva build dependency omitted from bootstrap: $package"
done
printf 'test-bootstrap-deps: PASS\n'
