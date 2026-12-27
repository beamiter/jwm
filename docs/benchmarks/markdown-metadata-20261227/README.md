# Markdown metadata delimiter scan, 2026-12-27

Baseline `95d1e16e73615cea252ced684894d85cf0abdb72` (metadata source
SHA-256 `c6c4f4014de60a1c969ed6a6a1c2a5ba166583877c9fbebd88148fa5602cce8f`).
Final candidate metadata source SHA-256
`c54f9e1107a873ed55bd293c1a83782fcf11467ce00e25c4ea7aa0c2bb550c74`.

The production scanner jumps to ASCII backtick/hash delimiters using
`str::find`, retaining the same fence, inline run, byte span, Unicode tag,
frontmatter, and limit logic. It also avoids counting leading repeats for
non-fence markers. No new dependency, cache format, or search ranking change.

## Reproduction

From the repository, with official Rust 1.92.0 installed:

```sh
root=$(pwd)
tmp=$(mktemp -d)
git show 95d1e16e73615cea252ced684894d85cf0abdb72:crates/jwm_markdown/src/metadata.rs > "$tmp/metadata-before.rs"
cp crates/jwm_markdown/src/metadata.rs "$tmp/metadata-after.rs"
cp docs/benchmarks/markdown-metadata-20261227/probe.rs "$tmp/"
rustc --edition=2024 -O "$tmp/probe.rs" -o "$tmp/probe"
taskset -c 0 "$tmp/probe"
cargo test --locked --release --manifest-path "$root/crates/jwm_markdown/Cargo.toml"
cargo clippy --locked --release --all-targets --manifest-path "$root/crates/jwm_markdown/Cargo.toml" -- -D warnings
```

Choose an allowed CPU if CPU 0 is unavailable. Run on an otherwise idle
machine. The probe compares exact byte ranges and normalized tag sets for
113,824 generated fragments/cases, then verifies every timed tag result. Each
workload has 2 warmup + 24 measured alternating candidate pairs and 2 warmup +
8 measured A/A control pairs per run. Raw CSV retains all pairs including
warmups. The first two runs used identical candidate production logic before
the explanatory comment and additional regression test were added; run 3 used
the exact final source. AMD EPYC 9V74, same host, pinned CPU 0, rustc 1.92.0.

## Final run (batch milliseconds)

| Workload | Repetitions/batch | P50 before → after | P95 before → after | Faster pairs |
|---|---:|---:|---:|---:|
| 66 KiB portable tag comment | 128 | 20.491 → 7.671 | 24.861 → 15.194 | 24/24 |
| 66 KiB sparse inline tags | 128 | 22.300 → 6.235 | 24.443 → 7.195 | 24/24 |
| Long no-tag | 128 | 0.814 → 0.844 | 1.013 → 1.030 | 11/24 |
| Long fenced code | 32 | 11.600 → 10.554 | 13.494 → 15.421 | 22/24 |
| Long delimiter-dense | 32 | 30.566 → 29.345 | 37.527 → 33.254 | 16/24 |
| Short mixed metadata | 2048 | 1.795 → 1.563 | 3.773 → 4.065 | 14/24 |

Long portable comments and sparse inline tags improved all 24 measured pairs
in all three runs. Dense cases, short notes, and A/A tails are noisy; there
is no claim of a stable improvement in every workload. P95 is nearest-rank.
The timing includes set construction and the equality assertion, not SQLite,
file walking, GTK, native input, or GUI paint. This is a parser-stage result,
not a complete Notes search or four-application speedup. Actual locked
`jwm_markdown` release tests: 17 passed; strict all-target Clippy and rustfmt
passed. Native product-level tag-query timing remains to be measured.
