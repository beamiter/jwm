#!/usr/bin/env bash
# Run the same Rust static checks locally and in the corresponding CI jobs.
set -euo pipefail

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."

usage() {
    cat <<'HELP'
Usage: scripts/rust-preflight.sh [all|fmt|root|msrv|profiles|portal|bridge|native-apps|demo-client|softbuffer|files]
       scripts/rust-preflight.sh profile NAME
       scripts/rust-preflight.sh profile-matrix

Install stable and 1.92.0 with rustfmt and clippy, plus the 1.89.0 toolchain.
Build prerequisites for Ubuntu are listed in .github/workflows/{ci,file-workspace}.yml.
The default runs the static gates only. CI runs the native acceptance and runtime tests.
HELP
}

# Each profile name maps to the exact Cargo features used both here and in the CI matrix.
declare -A profile_features=(
    [x11rb]=backend-x11rb
    [xcb]=backend-xcb
    [remote-x11]=remote-x11
    [xcb-remote]='backend-xcb,remote-x11'
    [wayland-udev]=backend-wayland-udev
    [wayland-nested]=backend-wayland-nested
    [no-backends]=''
    [all-backends-no-media]='backend-x11rb,backend-xcb,backend-wayland-udev,backend-wayland-nested,alloc-counter'
)

check_profile() {
    local name=$1
    local -a args=(--locked --all-targets --no-default-features)
    [[ -z ${profile_features[$name]} ]] || args+=(--features "${profile_features[$name]}")
    printf 'Feature profile %s\n' "$name"
    RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-D warnings" cargo +stable check "${args[@]}"
}

show_toolchain() {
    rustc "+$1" --version --verbose
    cargo "+$1" --version
}

check_lane() {
    case "$1" in
        fmt)
            cargo +stable fmt --version
            cargo +stable fmt --all -- --check ;;
        root)
            cargo +stable clippy --version
            cargo +stable check --locked --all-targets
            cargo +stable clippy --locked --lib --bins --tests --no-deps -- -D warnings ;;
        msrv)
            show_toolchain 1.89.0
            cargo +1.89.0 check --locked --all-targets ;;
        profiles)
            local name
            for name in "${!profile_features[@]}"; do check_profile "$name"; done ;;
        profile)
            check_profile "$2" ;;
        portal)
            cargo +stable check --manifest-path portal/Cargo.toml --locked --all-targets
            cargo +stable clippy --manifest-path portal/Cargo.toml --locked --all-targets --no-deps -- -D warnings ;;
        bridge)
            cargo +stable fmt --manifest-path bridge/Cargo.toml --all -- --check
            cargo +stable clippy --manifest-path bridge/Cargo.toml --locked --all-targets --no-deps ;;
        native-apps)
            cargo +stable fmt --manifest-path crates/jwm_apps/Cargo.toml -- --check
            cargo +stable clippy --locked --manifest-path crates/jwm_apps/Cargo.toml \
                --target-dir target/native-apps --all-targets -- -D warnings
            cargo +stable fmt --manifest-path crates/jwm_knowledge/Cargo.toml -- --check
            CARGO_PROFILE_DEV_DEBUG=0 cargo +stable clippy --locked --manifest-path crates/jwm_knowledge/Cargo.toml \
                --target-dir target/native-apps --all-targets --all-features -- -D warnings
            cargo +stable fmt --manifest-path crates/jwm_tiff_region/Cargo.toml -- --check
            cargo +stable clippy --locked --manifest-path crates/jwm_tiff_region/Cargo.toml \
                --target-dir target/native-apps --all-targets -- -D warnings
            cargo +stable test --locked --manifest-path crates/jwm_tiff_region/Cargo.toml \
                --target-dir target/native-apps ;;
        demo-client)
            cargo +stable fmt --manifest-path video-demo/demo-client/Cargo.toml --all -- --check
            cargo +stable clippy --manifest-path video-demo/demo-client/Cargo.toml \
                --all-targets --locked -- -D warnings ;;
        softbuffer)
            cargo +stable check --locked --manifest-path bars/tao_softbuffer_bar/Cargo.toml ;;
        files)
            bash scripts/files-rust-preflight.sh ;;
    esac
}

lane=${1:-all}
case "$lane" in
    -h|--help) usage; exit 0 ;;
    profile)
        # Compare literal names before using caller input as an associative array subscript.
        valid=false
        for name in "${!profile_features[@]}"; do
            if [[ $name == "${2:-}" ]]; then valid=true; fi
        done
        if [[ $# != 2 || $valid != true ]]; then usage >&2; exit 2; fi ;;
    all|fmt|root|msrv|profiles|profile-matrix|portal|bridge|native-apps|demo-client|softbuffer|files)
        if (( $# > 1 )); then usage >&2; exit 2; fi ;;
    *) usage >&2; exit 2 ;;
esac

if [[ $lane == profile-matrix ]]; then
    python3 -c 'import json, sys; print(json.dumps(sorted(sys.argv[1:])))' "${!profile_features[@]}"
    exit 0
fi

sha=$(git rev-parse HEAD)
if [[ ${GITHUB_ACTIONS:-} == true && $sha != "${GITHUB_SHA:-}" ]]; then
    printf 'Checkout %s differs from workflow SHA %s\n' "$sha" "${GITHUB_SHA:-unset}" >&2
    exit 1
fi
printf 'Rust preflight %s at %s\n' "$lane" "$sha"
if [[ $lane != msrv && $lane != files ]]; then show_toolchain stable; fi
if [[ $lane == all ]]; then
    for lane in fmt root msrv profiles portal bridge native-apps demo-client softbuffer files; do
        check_lane "$lane"
    done
else
    check_lane "$@"
fi
