# Notes reconciliation: reusable path and stamp buffers (2026-12-28)

Baseline: `7b062718faf98a8293195d754a5210947a860279`.
The candidate avoids per-entry path buffer creation during descriptor-relative
enumeration and repeated allocation/copying of the exact seven-field metadata
stamp. The borrowed SQLite value is compared only while the row is live;
non-text or invalid UTF-8 keeps the old typed error. The path buffers are reset
to their exact original byte prefixes (not lexical parent normalization).
There is no persistent schema change, new source trust, reduced filesystem
validation, changed result ordering, or cancellation policy.

## Measured scope

Three disposable synthetic real-file notebooks, directories of 500 notes each,
two nested sizes (10,000 / 10,000 / 100,000). Every 250th body contains the
literal search token. A committed index is established before timing. Both
variants run in the same optimized, Cargo.lock-pinned Rust 1.92.0 application
test executable, pinned to CPU 0 (AMD EPYC 9V74) in the same cloud VM. The baseline functions
are extracted unmodified from the pinned commit except their names and
recursive call targets. AB/BA alternates 18 pairs per notebook, discarding only
the first two pairs as fixed warm-up. Each timed full indexed reconciliation
includes path validation, the actual SQLite queries and the opened-file
version checks, not just a synthetic allocation loop. All 54 pairs check
every result row (40 or 400), order, file versions, 100% reused notes, zero
body reads and no fallback. Binary SHA256:
`ebafdfcb19bbe11ef0e0ae9350981d46b2eb860277dc4b4f255d0b6b391b7e78`.

| Notebook | Baseline P50/P95 ms | Candidate P50/P95 ms | Faster pairs |
| --- | ---: | ---: | ---: |
| 10k #1 | 51.050 / 291.636 | 48.271 / 81.595 | 12/16 |
| 10k #2 | 48.182 / 496.151 | 46.466 / 62.737 | 14/16 |
| 100k | 663.220 / 791.616 | 608.342 / 729.555 | 12/16 |

The large 10k tails are noisy (nearest-rank P95 is the maximum of 16);
do not interpret them as a stable speedup. The 100k median improved 8.3%, tail
7.8%, with 4/16 slower pairs. No AA control. These are backend indexed
reconciliation times with warm filesystem caches, not input-to-visible
latency or physical display results. The native preview and final
search behavior still need separate validation.

## Reproduce

Use a disposable checkout with the baseline commit in its Git history.
The generator prints the exact benchmark-only source; it does not modify
the product checkout itself. Run these commands from that disposable
checkout's root; restore the original source afterwards.

```sh
src=crates/jwm_apps/src/notes_search.rs
scratch=$(mktemp -d)
cp "$src" "$scratch/product.rs"
trap 'cp "$scratch/product.rs" "$src"; rm -rf "$scratch"' EXIT
python docs/benchmarks/notes-walk-stamps-20261228/make-comparison.py >"$scratch/comparison.rs"
cp "$scratch/comparison.rs" "$src"
cargo fmt --manifest-path crates/jwm_apps/Cargo.toml
for dirs in 20 20 200; do
  WALK_BENCH_DIRS=$dirs taskset -c 0 cargo test --locked --release \
    --manifest-path crates/jwm_apps/Cargo.toml --lib \
    notes::search::tests::benchmark_walk_stamp -- --exact --ignored --nocapture
done
```

The source generator and recorded raw samples are included; no timing threshold
is added to ordinary CI. The actual product regression covers a nested
non-ASCII path, raw non-UTF-8 filenames, hidden subdirectories, symlinks,
ignored extensions, direct vs indexed exact results and file versions, cache
reuse, and malformed SQLite stamps.
