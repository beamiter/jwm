#!/usr/bin/env bash
# Run in a full local checkout. Work on private, throwaway copies of the pin.
set -euo pipefail
umask 077
unset DISPLAY WAYLAND_DISPLAY WAYLAND_SOCKET DBUS_SESSION_BUS_ADDRESS AT_SPI_BUS_ADDRESS
unset GSK_RENDERER GTK_A11Y NO_AT_BRIDGE PULSE_SERVER PIPEWIRE_REMOTE XAUTHORITY PYTHONOPTIMIZE
export GSETTINGS_BACKEND=memory G_DEBUG=fatal-criticals GDK_BACKEND=x11 PYTHONDONTWRITEBYTECODE=1
export RUSTUP_TOOLCHAIN=1.92.0 CARGO_PROFILE_RELEASE_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=1
tests=$(cd "$(dirname "$0")" && pwd -P)
repo=$(git -C "$tests" rev-parse --show-toplevel)
py=/usr/bin/python3
export PYTHONPATH="$tests"
tool="$tests/music_latency_pair.py"
base=$("$py" -c 'from music_latency_pair import BASE; print(BASE)')
sources=(crates/jwm_music/src/{lib,app}.rs)
out=$(realpath -m "${1:?provide a new output directory}")
arms=(baseline candidate)
experiment=observer
order_args=()
summary_args=()
case "${2:-}" in
    --observer|"") experiment=observer; arms=(baseline); summary_args=(--observer) ;;
    --profile) experiment=profile; arms=(baseline); order_args=(--profile) ;;
    --product) experiment=product ;;
    *) echo "Expected --observer, --profile or --product" >&2; exit 2 ;;
esac
mkdir "$out"
mkdir "$out/receipts"
for cmd in cargo rustc dbus-run-session xvfb-run Xvfb xauth xdotool ffmpeg ffprobe pkg-config gdb; do
    command -v "$cmd" >/dev/null || { echo "Missing $cmd" >&2; exit 1; }
done
"$py" -c 'import pyatspi; from gi.repository import GLib, Gio; assert __debug__'
git -C "$repo" cat-file -e "$base^{commit}"
git -C "$repo" cat-file -e '8f66608876021fa7f69d801789770d4d99ff2d97^{commit}'
temp=$(mktemp -d)
trap 'rm -rf -- "$temp"' EXIT
root=$(realpath "$temp")
unset XDG_CONFIG_HOME XDG_STATE_HOME XDG_CACHE_HOME XDG_DATA_HOME XDG_RUNTIME_DIR
export XDG_CONFIG_HOME="$root/config" XDG_STATE_HOME="$root/state" XDG_CACHE_HOME="$root/cache"
export XDG_DATA_HOME="$root/data" XDG_RUNTIME_DIR="$root/runtime"
mkdir -m 700 "$XDG_RUNTIME_DIR"
cd "$repo"

# No checkout, commit, worktree registration or branch update in the input repo.
# Only product mode overlays local source files on the pin.
for arm in "${arms[@]}"; do
    git clone --quiet --shared --no-checkout "$repo" "$root/$arm"
    git -C "$root/$arm" checkout --quiet --detach "$base"
done
measured=baseline
printf 'baseline %s\n' "$base" > "$out/revisions.txt"
if (( ${#arms[@]} == 2 )); then
    measured=candidate
    for file in "${sources[@]}"; do cp "$repo/$file" "$root/candidate/$file"; done
    git -C "$root/candidate" diff --check
    git -C "$root/candidate" diff -- "${sources[@]}" > "$out/product.patch"
    test -s "$out/product.patch"
    git -C "$root/candidate" -c user.name='Music local benchmark' -c user.email=benchmark@localhost \
        -c commit.gpgsign=false commit -qm 'Private measured Music query variant' -- "${sources[@]}"
    candidate=$(git -C "$root/candidate" rev-parse HEAD)
    printf 'baseline %s\ncandidate_private %s\n' "$base" "$candidate" > "$out/revisions.txt"
    git -C "$root/candidate" show --no-patch --format=raw HEAD > "$out/candidate-commit.txt"
    summary_args=("$candidate")
fi
sha256sum "$tool" "$tests/run_music_latency_pair.sh" > "$out/sources.txt"
for arm in "${arms[@]}"; do
    for file in "${sources[@]}"; do sha256sum "$root/$arm/$file" >> "$out/sources.txt"; done
done
{ rustc -Vv; cargo -V; "$py" -V; pkg-config --modversion gtk4 gstreamer-1.0; } > "$out/toolchain.txt"
"$py" -m unittest discover -s "$tests" -p "test_music_*pair.py" -v
"$py" -m unittest discover -s "$tests" -p test_music_render_probe.py -v
"$py" -m unittest discover -s "$tests" -p test_query_pair_receipt.py -v

private_x11() {
    local home
    home=$(mktemp -d "$root/session-XXXXXXXX")
    mkdir -m 700 "$home/run"
    HOME="$home" XDG_RUNTIME_DIR="$home/run" XDG_CONFIG_HOME="$home/config" \
      XDG_DATA_HOME="$home/data" XDG_CACHE_HOME="$home/cache" XDG_STATE_HOME="$home/state" \
      timeout --kill-after=5s 90s dbus-run-session -- xvfb-run -a -s '-screen 0 1280x800x24 -nolisten tcp' "$@" || return $?
    rm -rf -- "$home"
}

manifest="$root/$measured/crates/jwm_music/Cargo.toml"
flags=(--locked --manifest-path "$manifest" --target-dir "$root/test-target" --features gtk-app)
cargo test "${flags[@]}" --lib --bin jwm-music -- --test-threads=1 2>&1 | tee "$out/rust-tests.log"
cargo test "${flags[@]}" --bin jwm-music --no-run --message-format=json > "$root/build.jsonl"
bin=$("$py" - "$root/build.jsonl" <<'PY'
import json, sys
paths=[r["executable"] for line in open(sys.argv[1]) if (r:=json.loads(line)).get("reason")=="compiler-artifact"
       and r.get("executable") and r["target"]["name"]=="jwm-music" and r["profile"]["test"]]
assert len(paths)==1,paths
print(paths[0])
PY
)
# Separate test processes keep GTK ownership on the initializing thread.
failed=0
for renderer in default cairo; do
    render_env=(env -u GSK_RENDERER)
    if [[ "$renderer" == cairo ]]; then render_env=(env GSK_RENDERER=cairo); fi
    for test in native_library_reuses_only_top_identical_snapshot \
                native_queue_reuses_stable_rows_and_preserves_selected_identity \
                native_mapped_queue_at_capacity_keeps_scroll_selection_and_activation; do
        log="$out/$renderer-$test.log"
        debugger=()
        if [[ "$renderer" == default && "$test" == native_library_reuses_only_top_identical_snapshot ]]; then
            debugger=(gdb --batch --return-child-result -ex 'set disable-randomization off'
                -ex 'set debuginfod enabled off' -ex run
                -ex 'python gdb.execute("thread apply all bt 12") if gdb.selected_inferior().threads() else None'
                --args)
        fi
        if ! private_x11 "${render_env[@]}" "${debugger[@]}" "$bin" --ignored --exact "tests::$test" --nocapture \
            --test-threads=1 2>&1 | tee "$log" || ! grep -F '1 passed; 0 failed; 0 ignored' "$log"; then
            failed=1
        fi
    done
done
test "$failed" = 0
grep -F "MUSIC_LIBRARY_REUSE 50 stable rows" "$out/default-native_library_reuses_only_top_identical_snapshot.log"
grep -F "MUSIC_LIBRARY_REUSE 50 stable rows" "$out/cairo-native_library_reuses_only_top_identical_snapshot.log"

"$py" "$tool" driver "$out/driver.py"
for arm in "${arms[@]}"; do
    sha=$(git -C "$root/$arm" rev-parse HEAD)
    "$py" "$tool" instrument "$root/$arm" "$arm" "$sha"
    git -C "$root/$arm" diff --check
    git -C "$root/$arm" diff > "$out/$arm-observer.patch"
    cargo build --locked --release --manifest-path "$root/$arm/crates/jwm_music/Cargo.toml" \
       --target-dir "$root/$arm-target" --features gtk-app --bin jwm-music --bin jwm-music-library
    sha256sum "$root/$arm-target/release/"{jwm-music,jwm-music-library} >> "$out/binary-sha256.txt"
done
if [[ "$measured" == candidate ]] && cmp -s "$root/baseline-target/release/jwm-music" "$root/candidate-target/release/jwm-music"; then exit 1; fi
"$py" "$out/driver.py" seed "$root/baseline-target/release/jwm-music-library" \
    "$root/$measured-target/release/jwm-music-library" "$root/fixture"
"$py" "$tool" order "${order_args[@]}" > "$out/order.txt"
for renderer in default cairo; do
    slot=0
    while read -r arm; do
        slot=$((slot+1))
        build=$arm
        if [[ "$experiment" == observer ]]; then build=baseline; fi
        sha=$(git -C "$root/$build" rev-parse HEAD)
        receipt="$out/receipts/$renderer-$slot.json"
        printf '%s %s %s\n' "$renderer" "$slot" "$arm" >> "$out/attempts.txt"
        private_x11 env MUSIC_EXPERIMENT="$experiment" MUSIC_RENDERER="$renderer" MUSIC_SLOT="$slot" MUSIC_REVISION="$sha" \
            "$py" "$out/driver.py" trial "$root/$build-target/release/jwm-music" "$root/fixture" "$arm" "$receipt"
        "$py" - "$receipt" "$renderer" <<'PYTHON'
from pathlib import Path
import json, sys
from music_latency_pair import validate_trial
p = Path(sys.argv[1])
lines = p.with_suffix(".log").read_text(errors="replace").splitlines()
validate_trial(json.loads(p.read_text()), lines)
renderers = [line.split(" ", 1)[1] for line in lines if line.startswith("MUSIC_RENDERER ")]
if len(renderers) != 1 or (renderers[0] == "GskCairoRenderer") != (sys.argv[2] == "cairo"):
    raise ValueError(f"unexpected GTK renderer: {renderers}")
PYTHON
    done < "$out/order.txt"
done
sha256sum --check "$out/binary-sha256.txt"
"$py" "$tool" summary "$out/receipts" "${summary_args[@]}" > "$out/summary.tmp"
mv "$out/summary.tmp" "$out/summary.json"
cat "$out/summary.json"
