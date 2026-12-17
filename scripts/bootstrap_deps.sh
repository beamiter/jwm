#!/usr/bin/env bash
# bootstrap_deps.sh - Install every system dependency and the Rust toolchain
# needed to build JWM (multi-backend X11 + Wayland window manager/compositor)
# from a clean machine.
#
# Idempotent: safe to re-run. Targets Debian/Ubuntu (apt). On other distros it
# prints the required library groups so you can map them to your package manager.
#
# Usage:
#   bash scripts/bootstrap_deps.sh                 # full bootstrap
#   bash scripts/bootstrap_deps.sh --no-rust       # skip Rust toolchain install
#   bash scripts/bootstrap_deps.sh --no-apt        # skip apt packages
#   bash scripts/bootstrap_deps.sh --with-portal  # also add PipeWire portal deps
#   bash scripts/bootstrap_deps.sh --with-tauri   # also add Tauri 2/WebKitGTK deps
#   JWM_CN_MIRROR=1 bash scripts/bootstrap_deps.sh     # use rsproxy.cn (China) for rustup + cargo
#
# After this succeeds, build/install JWM with:
#   bash scripts/install-jwm.sh
set -euo pipefail

# ------------------------------------------------------------------
# Coloured logging
# ------------------------------------------------------------------
RED='\033[0;31m'; GREEN='\033[0;32m'; YELLOW='\033[1;33m'; CYAN='\033[0;36m'; NC='\033[0m'
info()  { echo -e "${CYAN}[INFO]${NC}  $*"; }
ok()    { echo -e "${GREEN}[OK]${NC}    $*"; }
warn()  { echo -e "${YELLOW}[WARN]${NC}  $*"; }
err()   { echo -e "${RED}[ERROR]${NC} $*" >&2; }

# ------------------------------------------------------------------
# Options
# ------------------------------------------------------------------
DO_APT=true
DO_RUST=true
WITH_PORTAL="${JWM_WITH_PORTAL:-0}"
WITH_TAURI="${JWM_WITH_TAURI:-0}"

while [[ $# -gt 0 ]]; do
    case "$1" in
        --no-apt)  DO_APT=false; shift ;;
        --no-rust) DO_RUST=false; shift ;;
        --with-portal) WITH_PORTAL=1; shift ;;
        --with-tauri) WITH_TAURI=1; shift ;;
        --cn) JWM_CN_MIRROR=1; export JWM_CN_MIRROR; shift ;;
        -h|--help)
            grep '^#' "$0" | sed 's/^# \{0,1\}//'
            exit 0 ;;
        *) err "unknown option: $1"; exit 1 ;;
    esac
done

# ------------------------------------------------------------------
# sudo helper (works whether or not we are already root)
# ------------------------------------------------------------------
SUDO=""
if [[ "$DO_APT" == true && "$(id -u)" -ne 0 ]]; then
    if command -v sudo >/dev/null 2>&1; then
        SUDO="sudo"
    else
        err "not root and sudo not available; re-run as root or install sudo"
        exit 1
    fi
fi

# ------------------------------------------------------------------
# System build dependencies (Debian/Ubuntu package names)
# ------------------------------------------------------------------
# Toolchain / bindgen: build-essential + clang/libclang power the C shims and
# every bindgen-based crate (xkbcommon, drm-ffi, gbm, libseat, smithay's
# use_system_lib path). pkg-config locates the native libraries below.
APT_TOOLCHAIN=(
    build-essential pkg-config cmake ninja-build
    clang libclang-dev llvm-dev
    git curl ca-certificates python3 python3-tomli
)

# X11 side (the `x11` and `x11rb`/`xcb` crates). Feature set in Cargo.toml pulls
# glx, xlib_xcb, xcursor, xfixes, xinput, xrandr, xrender, dpms, xf86vmode.
APT_X11=(
    libx11-dev libx11-xcb-dev libxext-dev
    libxrandr-dev libxrender-dev libxfixes-dev libxcursor-dev
    libxi-dev libxxf86vm-dev libxinerama-dev libxft-dev
    libxkbcommon-dev libxkbcommon-x11-dev
    # XCB core + the extensions the `xcb` crate enables
    libxcb1-dev libxcb-composite0-dev libxcb-shape0-dev libxcb-randr0-dev
    libxcb-damage0-dev libxcb-present-dev libxcb-xfixes0-dev
    libxcb-render0-dev libxcb-render-util0-dev libxcb-shm0-dev
    libxcb-util-dev libxcb-keysyms1-dev libxcb-icccm4-dev
    libxcb-image0-dev libxcb-cursor-dev
)

# Wayland / DRM / GBM / EGL-GLES compositor stack (smithay udev backend).
APT_WAYLAND=(
    libwayland-dev wayland-protocols
    libdrm-dev libgbm-dev
    libegl1-mesa-dev libgles2-mesa-dev libgl1-mesa-dev
    libinput-dev libseat-dev libudev-dev
    libpixman-1-dev
    libvulkan-dev
    # libseat's built-in backend links libsystemd (logind session support).
    libsystemd-dev
)

# Audio (alsa crate) + D-Bus (portal / session integration) + fonts.
APT_MISC=(
    libasound2-dev
    libdbus-1-dev
    libfontconfig1-dev libfreetype-dev
    libssl-dev
    # File Workspace can decode large JPEG previews at reduced resolution.
    libjpeg-dev
    # Desktop Clock uses ICU for dates and JSON-GLib for Shell Hub themes.
    libicu-dev libjson-glib-dev
)

# Eva is included in the full source installation. Its native PulseAudio and
# PipeWire clients need these headers; an older PipeWire gets a private prefix.
APT_EVA=(
    libpulse-dev libpipewire-0.3-dev libspa-0.2-dev meson
)

# Status-bar rendering stack. The selectable bars (xcb_bar, gtk_bar, egui_bar,
# …) draw through glib/cairo/pango; cairo needs its XCB surface backend.
APT_BAR=(
    libglib2.0-dev libcairo2-dev libpango1.0-dev
    libgdk-pixbuf-2.0-dev libharfbuzz-dev libgtk-3-dev
    # GTK4 serves Files, native Video, and compatible bar frontends.
    libgtk-4-dev libadwaita-1-dev
)

# Files PDF and media previews, and the native Video build and playback dependencies.
APT_CONTENT=(
    libgtk-4-media-gstreamer libwebkitgtk-6.0-4
    libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev
    gstreamer1.0-plugins-base gstreamer1.0-plugins-good
    gstreamer1.0-libav gstreamer1.0-x gstreamer1.0-gl
    poppler-utils qpdf
)

# Runtime helpers useful for nested testing / running a session.
APT_RUNTIME=(
    # Native Dynamic Desktop HEIC import/playback and the graphical folder chooser.
    libheif1 zenity
    xwayland xserver-xephyr
    # jwm-display-preview requires the --json interface (wlr-randr>=0.5).
    wlr-randr
    # Shared sidebars and brightness keys use brightnessctl. Ubuntu splits
    # its device permission rules into brightness-udev; install them explicitly
    # because this bootstrap disables apt recommendations.
    brightnessctl brightness-udev
    # Built-in screen recording encodes and validates MP4 files through these
    # two executables (both are shipped by Debian/Ubuntu's ffmpeg package).
    ffmpeg
    # JWM's standalone music/video player uses mpv for decoding and display.
    # This is a runtime executable, not a compositor link-time dependency.
    mpv
)

# Optional: xdg-desktop-portal ScreenCast backend (PipeWire).
# The portal needs PipeWire >= 1.2 headers; when the distribution ships an
# older version, `scripts/ensure_pipewire.sh` builds a minimal private prefix
# and prints the PKG_CONFIG_PATH / JWM_PIPEWIRE_PREFIX environment to use.
APT_PORTAL=(
    libpipewire-0.3-dev libspa-0.2-dev meson
)

# Optional: Tauri 2 web bars. Keep this opt-in because WebKitGTK is a large
# dependency and native bars do not need it.
APT_TAURI=(
    libwebkit2gtk-4.1-dev
    wget file libxdo-dev
    libayatana-appindicator3-dev librsvg2-dev
)

install_apt() {
    local pkgs=("$@")
    info "apt-get install: ${#pkgs[@]} packages"
    $SUDO apt-get install -y --no-install-recommends "${pkgs[@]}"
}

if [[ "$DO_APT" == true ]]; then
    if ! command -v apt-get >/dev/null 2>&1; then
        warn "apt-get not found — this bootstrap targets Debian/Ubuntu."
        warn "Install the equivalents of these groups with your package manager:"
        warn "  toolchain: build-essential pkg-config cmake clang libclang"
        warn "  x11:       libx11 libxcb + extensions libxkbcommon"
        warn "  wayland:   libwayland libdrm libgbm libEGL libGLES libinput libseat libudev pixman"
        warn "  misc:      libasound2 libdbus-1 fontconfig freetype openssl"
        warn "  eva:       libpulse PipeWire/SPA development headers meson"
        warn "  relm_bar:  GTK 4.14+ and libadwaita development libraries"
        warn "  content:   GTK4 GStreamer 1.20+ development libraries and playback plugins, Poppler utils, qpdf"
        warn "  runtime:   brightnessctl (+ device permission rules) ffmpeg mpv xwayland"
        if [[ "$WITH_TAURI" == "1" ]]; then
            warn "  tauri:     WebKitGTK 4.1 libxdo Ayatana AppIndicator librsvg"
        fi
        exit 1
    fi

    info "Updating apt package index..."
    $SUDO apt-get update -qq

    ALL_PKGS=(
        "${APT_TOOLCHAIN[@]}"
        "${APT_X11[@]}"
        "${APT_WAYLAND[@]}"
        "${APT_MISC[@]}"
        "${APT_EVA[@]}"
        "${APT_BAR[@]}"
        "${APT_CONTENT[@]}"
        "${APT_RUNTIME[@]}"
    )
    if [[ "$WITH_PORTAL" == "1" ]]; then
        ALL_PKGS+=("${APT_PORTAL[@]}")
    fi
    if [[ "$WITH_TAURI" == "1" ]]; then
        ALL_PKGS+=("${APT_TAURI[@]}")
    fi

    # Some releases split HEVC codecs or package the GTK4 Wayland layer
    # shell library used by Desktop Clock separately.
    for package in libheif-plugin-libde265 libheif-plugin-x265 libgtk4-layer-shell-dev; do
        if apt-cache show "$package" >/dev/null 2>&1; then
            ALL_PKGS+=("$package")
        fi
    done
    install_apt "${ALL_PKGS[@]}"
    ok "System packages installed."
else
    info "Skipping apt packages (--no-apt)."
fi

# ------------------------------------------------------------------
# Optional China mirror (rsproxy.cn). Speeds up the rustup toolchain download
# AND the crates.io / git dependency fetches during the build, which are
# otherwise very slow from mainland China. Enable with JWM_CN_MIRROR=1.
#   - rustup gets RUSTUP_DIST_SERVER / RUSTUP_UPDATE_ROOT below.
#   - cargo gets a global ~/.cargo/config.toml source replacement (versions and
#     checksums still come from Cargo.lock; only the download host changes).
# The repo's own .cargo/config.toml is intentionally left untouched so the tree
# stays host-independent.
# ------------------------------------------------------------------
CN_MIRROR="${JWM_CN_MIRROR:-0}"
RUSTUP_INIT_URL="https://sh.rustup.rs"

setup_cn_cargo_mirror() {
    local cfg="${CARGO_HOME:-$HOME/.cargo}/config.toml"
    # Cargo configuration can contain unrelated registries, credentials helpers,
    # linker settings and build options. Never replace an existing document,
    # even when it already mentions this mirror. Shell text matching cannot
    # safely merge arbitrary TOML.
    if [[ -e "$cfg" || -L "$cfg" ]]; then
        warn "Existing Cargo configuration preserved at $cfg; crates.io mirror settings were not changed."
        warn "If needed, merge the rsproxy source replacement into that file manually."
        return 0
    fi
    mkdir -p "$(dirname -- "$cfg")"
    # Fail closed if another process creates the file after our existence check.
    if ! (set -o noclobber; cat > "$cfg" <<'EOF'
# China mirror (rsproxy.cn) for crates.io downloads.
# Source replacement keeps the exact versions/checksums from Cargo.lock.
[source.crates-io]
replace-with = "rsproxy-sparse"

[source.rsproxy-sparse]
registry = "sparse+https://rsproxy.cn/index/"

[net]
git-fetch-with-cli = true
EOF
    ); then
        err "Could not create Cargo mirror configuration without replacing an existing file: $cfg"
        return 1
    fi
    ok "Configured cargo mirror at $cfg"
}

if [[ "$CN_MIRROR" == "1" ]]; then
    info "China mirror enabled (rsproxy.cn)."
    export RUSTUP_DIST_SERVER="https://rsproxy.cn"
    export RUSTUP_UPDATE_ROOT="https://rsproxy.cn/rustup"
    RUSTUP_INIT_URL="https://rsproxy.cn/rustup-init.sh"
    setup_cn_cargo_mirror
fi

# ------------------------------------------------------------------
# Rust toolchain (rustup). rust-toolchain.toml pins the stable channel with
# clippy + rustfmt; rustup installs that toolchain (with those components)
# automatically the first time cargo runs inside the repo — so we do not pass
# --component here (rustup-init wants a comma-separated list, and the pinned
# file is the source of truth anyway).
# ------------------------------------------------------------------
if [[ "$DO_RUST" == true ]]; then
    if command -v cargo >/dev/null 2>&1; then
        ok "cargo already present: $(cargo --version)"
    elif [[ -f "$HOME/.cargo/env" ]]; then
        # shellcheck source=/dev/null
        source "$HOME/.cargo/env"
        ok "cargo found via ~/.cargo/env: $(cargo --version)"
    else
        info "Installing Rust toolchain via rustup..."
        curl --proto '=https' --tlsv1.2 -sSf "$RUSTUP_INIT_URL" \
            | sh -s -- -y --profile minimal
        # shellcheck source=/dev/null
        source "$HOME/.cargo/env"
        ok "Rust installed: $(cargo --version)"
    fi
else
    info "Skipping Rust toolchain (--no-rust)."
fi

echo ""
ok "Bootstrap complete. Next:"
echo "    bash scripts/install-jwm.sh          # build + install jwm, Eva and a status bar"
echo "    cargo build --locked --release               # or just build in-tree"
