#!/usr/bin/env bash
# Run from a checkout containing the candidate. All writes go into a new
# user-chosen disposable directory; no system dependencies or installs.
set -euo pipefail
source_root=$(git rev-parse --show-toplevel)
bench="$source_root/docs/benchmarks/notes-direntry-metadata-20270101"
out=$(realpath -m "${1:?provide an empty probe directory}")
if test -e "$out"; then
  test -d "$out" && test -z "$(ls -A "$out")"
fi
mkdir -p "$out/crates/jwm_knowledge/src" "$out/crates/probe/src"
for crate in jwm_content_core jwm_markdown; do
  mkdir -p "$out/crates/$crate"
  cp "$source_root/crates/$crate/Cargo.toml" "$out/crates/$crate/"
  cp -R "$source_root/crates/$crate/src" "$out/crates/$crate/"
done
cp "$source_root/crates/jwm_knowledge/src/markdown.rs" "$out/crates/jwm_knowledge/src/"
printf 'pub mod markdown;\n' > "$out/crates/jwm_knowledge/src/lib.rs"
cat > "$out/crates/jwm_knowledge/Cargo.toml" <<'EOF'
[package]
name = "jwm_knowledge"
version = "0.1.0"
edition = "2024"
[dependencies]
jwm_markdown = {path="../jwm_markdown"}
EOF
for file in notes_search.rs notes_scope.rs notes.rs; do
  cp "$source_root/crates/jwm_apps/src/$file" "$out/crates/probe/src/"
done
cp "$bench/probe-Cargo.toml" "$out/crates/probe/Cargo.toml"
cp "$bench/probe-Cargo.lock" "$out/crates/probe/Cargo.lock"
cp "$bench/probe-notes-shim.rs" "$out/crates/probe/src/notes_shim.rs"
cp "$bench/probe-lib.rs" "$out/crates/probe/src/lib.rs"
