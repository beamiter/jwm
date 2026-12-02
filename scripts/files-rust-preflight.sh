#!/usr/bin/env bash
set -euo pipefail

usage() {
    echo "Usage: $0 [all|1.92.0|stable] [all|jwm_file_core|jwm_file_index|jwm_file_ops|jwm_markdown|jwm_files]"
}

if [[ ${1:-} == --help ]]; then
    usage
    exit 0
fi
if (( $# > 2 )); then
    usage >&2
    exit 2
fi
case ${1-all} in
    all) toolchains=(1.92.0 stable) ;;
    1.92.0|stable) toolchains=("$1") ;;
    *) usage >&2; exit 2 ;;
esac
case ${2-all} in
    all) packages=(jwm_file_core jwm_file_index jwm_file_ops jwm_markdown jwm_files) ;;
    jwm_file_core|jwm_file_index|jwm_file_ops|jwm_markdown|jwm_files) packages=("$2") ;;
    *) usage >&2; exit 2 ;;
esac

cd "$(dirname "${BASH_SOURCE[0]}")/.."
commit=$(git rev-parse --verify HEAD)
if [[ -n ${GITHUB_SHA:-} && $commit != "$GITHUB_SHA" ]]; then
    echo "Expected checkout $GITHUB_SHA, found $commit" >&2
    exit 1
fi
echo "Files preflight checkout: $commit"
for toolchain in "${toolchains[@]}"; do
    rustc "+$toolchain" --version --verbose
    cargo "+$toolchain" --version
    rustfmt "+$toolchain" --version
    cargo "+$toolchain" clippy --version
    for package in "${packages[@]}"; do
        manifest="crates/$package/Cargo.toml"
        echo "Checking $manifest on $toolchain"
        cargo "+$toolchain" fmt --manifest-path "$manifest" --check
        cargo "+$toolchain" clippy --manifest-path "$manifest" --locked --all-targets -- -D warnings
    done
done
