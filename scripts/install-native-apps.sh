#!/usr/bin/env bash
# Install only the native applications for the current user, without sudo.
set -euo pipefail
ROOT=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)
mode=release
with_media=0
while (( $# )); do
    case "$1" in
        --debug) mode=debug ;;
        --with-media) with_media=1 ;;
        -h|--help)
            printf '%s\n' 'Usage: bash scripts/install-native-apps.sh [--debug] [--with-media]' \
                'Build and install native notes and image viewer for the current user.' \
                'Set text/image defaults only in JWM sessions.' \
                'With --with-media, also install GTK4 Music and Video as desktop entries.'
            exit 0 ;;
        *) printf 'Unexpected argument: %s\n' "$1" >&2; exit 2 ;;
    esac
    shift
done
pkg-config --exists cairo pangocairo gio-2.0 || {
    printf '%s\n' 'Cairo/Pango/GLib development files are required (libcairo2-dev libpango1.0-dev libglib2.0-dev).' >&2
    exit 1
}
if (( with_media )); then
    pkg-config --exists gtk4 'gstreamer-1.0 >= 1.20' gstreamer-app-1.0 gstreamer-video-1.0 || {
        printf '%s\n' 'GTK4 and GStreamer core/base development libraries are required for --with-media.' >&2
        exit 1
    }
    command -v ffprobe >/dev/null || {
        printf '%s\n' 'ffprobe is required to index tracks with Music.' >&2
        exit 1
    }
fi
target=${CARGO_TARGET_DIR:-$ROOT/target}
[[ $target == /* ]] || target="$ROOT/$target"
args=()
[[ $mode != release ]] || args+=(--release)
cargo build --locked --manifest-path "$ROOT/crates/jwm_apps/Cargo.toml" \
    --target-dir "$target/native-apps" "${args[@]}" --bins
if (( with_media )); then
    cargo build --locked --manifest-path "$ROOT/crates/jwm_music/Cargo.toml" \
        --target-dir "$target/content-media" "${args[@]}" --features gtk-app --bins
    cargo build --locked --manifest-path "$ROOT/crates/jwm_video/Cargo.toml" \
        --target-dir "$target/content-media" "${args[@]}" --bin jwm-video
fi
data_home=${XDG_DATA_HOME:-$HOME/.local/share}
[[ $data_home == /* ]] || data_home="$HOME/.local/share"
config_home=${XDG_CONFIG_HOME:-$HOME/.config}
[[ $config_home == /* ]] || config_home="$HOME/.config"
bin_dir="$HOME/.local/bin"
mkdir -p -- "$bin_dir" "$data_home/applications"
install_binary() {
    local binary=$1 build_dir=$2 temporary
    # Atomic replacement also works while an older application is running.
    temporary=$(mktemp "$bin_dir/.$binary.XXXXXXXX")
    if ! install -m755 "$build_dir/$binary" "$temporary"; then
        rm -- "$temporary"
        return 1
    fi
    mv -f -- "$temporary" "$bin_dir/$binary"
}
for binary in jwm-notes jwm-image-viewer; do
    install_binary "$binary" "$target/native-apps/$mode"
done
if (( with_media )); then
    for binary in jwm-music jwm-music-library jwm-video; do
        install_binary "$binary" "$target/content-media/$mode"
    done
fi
# Absolute Exec/TryExec paths work even when the desktop session's PATH lacks
# ~/.local/bin. Quote desktop Exec arguments using the desktop-entry grammar.
python3 - "$ROOT/crates" "$data_home/applications" "$bin_dir" "$with_media" <<'PY'
from pathlib import Path
import re
import sys
from tempfile import NamedTemporaryFile

source, destination, binary_dir = map(Path, sys.argv[1:4])
def quote(value):
    # Older xdg-utils parses the first word without removing quotes. Keep
    # simple paths bare so both GIO and that implementation find the binary.
    if re.fullmatch(r'[A-Za-z0-9_./+@-]+', value):
        return value
    escaped = ''.join('\\' + char if char in '\\"`$' else char for char in value)
    # The desktop file's string decoder runs before Exec argument parsing.
    return ('"' + escaped + '"').replace('\\', '\\\\').replace('%', '%%')

def key_string(value):
    return value.replace('\\', '\\\\').replace('\n', '\\n').replace('\r', '\\r').replace('\t', '\\t')

entries = [
    ("jwm_apps", "org.jwm.Notes.desktop", "jwm-notes"),
    ("jwm_apps", "org.jwm.ImageViewer.desktop", "jwm-image-viewer"),
]
if sys.argv[4] == "1":
    entries.extend([
        ("jwm_music", "org.jwm.Music.desktop", "jwm-music"),
        ("jwm_video", "org.jwm.Video.desktop", "jwm-video"),
    ])
for crate, desktop, binary in entries:
    path = str(binary_dir / binary)
    lines = []
    for line in (source / crate / "dist" / desktop).read_text().splitlines():
        if line.startswith("Exec="):
            executable, separator, arguments = line[5:].partition(" ")
            if executable != binary:
                raise ValueError(f"Unexpected Exec program in {desktop}")
            line = "Exec=" + quote(path) + separator + arguments
        elif line.startswith("TryExec="):
            line = "TryExec=" + key_string(path)
        lines.append(line)
    with NamedTemporaryFile(mode="w", dir=destination, prefix=f".{desktop}.", delete=False) as stage:
        pending = Path(stage.name)
        try:
            stage.write("\n".join(lines) + "\n")
            stage.flush()
            pending.chmod(0o644)
            pending.replace(destination / desktop)
        finally:
            pending.unlink(missing_ok=True)
PY
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$data_home/applications"
fi
python3 "$ROOT/scripts/set-jwm-defaults.py" "$config_home/jwm-mimeapps.list" \
    "$data_home/applications/org.jwm.Notes.desktop" "$data_home/applications/org.jwm.ImageViewer.desktop"
printf 'Installed jwm-notes and jwm-image-viewer to %s; JWM text/image defaults configured.\n' "$bin_dir"
if (( with_media )); then
    printf 'Installed jwm-music and jwm-video to %s with desktop entries.\n' "$bin_dir"
fi
