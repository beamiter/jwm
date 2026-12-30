# Notes tagged case-free literal admission — 2026-12-30

Baseline: `4fd60a1c9e88b833c6ea95376db972aab9399c7b`.
For a validated tag query with a nonempty case-free ASCII literal of at most
64 bytes, and text of at least 1024 bytes, reject the exact literal miss
before parsing Markdown tags. ASCII digits and punctuation cannot be
introduced by Unicode lowercase mapping; for this restricted subset the
existing predicate already decides the same result by `text.contains`.
A hit still requires all original tags. All other queries keep tag-first
ordering and the same Unicode folding, including tag-only queries.
No change to SQL admission, indexes, source witness, result ordering,
cancellation, cache identity, or actual notebook contents.

## Reproduction and boundary

Run the ignored paired test and normal tests in the Notes app crate:

    cargo test --manifest-path crates/jwm_apps/Cargo.toml --locked --release --lib benchmark_tag_literal_first -- --ignored --nocapture --test-threads=1
    cargo test --manifest-path crates/jwm_apps/Cargo.toml --locked --release --lib notes::search::tests

Local results use Rust 1.92.0 release, original production notes_search,
notes_scope, read_limited and note_title logic, actual jwm_knowledge and
jwm_markdown (including prior tag span optimizations), and bundled SQLite
with 34 selected registry package/version/source/checksum identities
matching the product lock. The reduced crate omits GUI dependencies.
The test compares the previous tag-first path (test-only toggle) with
the new branch in the same binary. 512 Markdown notes have ~50 KiB of
mixed-language, code-containing text each. A warm index is reused, the
order index installed, each timed scan verifies all ordered rows,
file-version map, 512 reused documents and zero source-body reads.
Timing covers complete indexed scan/reconciliation/verification, not
input delivery, native painting or physical user input.

Two sequential CPU-affinity runs, CPU 2 and CPU 6, each contain 16
paired samples per query (alternating order and AB/AA). Exclude first
four pairs for warmup as prescribed by the test schedule; six AB and six
AA retained per group. All 160 raw pairs passed exact comparisons.
Raw logs include every pair, including warmup, A/A controls and tails.

Retained AB P50 (ms):

| query | matching rows | CPU 2 old → new | CPU 6 old → new |
|---|---:|---:|---:|
| tag:work 99 | 0 | 100.639 → 34.440 | 101.896 → 26.915 |
| tag:work 17 | 16 | 113.498 → 39.088 | 89.218 → 26.753 |
| tag:work . | 512 | 125.782 → 108.556 | 99.949 → 101.904 |
| tag:missing . | 0 | 105.262 → 101.008 | 102.307 → 105.991 |
| tag:work | 512 | 100.800 → 108.969 | 111.775 → 101.380 |

All 24 retained AB numeric-miss/sparse pairs were faster. Broad positive,
missing tag and tag-only groups are noisy, with A/A variation; no gain
claimed there. Six pairs per retained group are inadequate for general
tail-latency claims. The benchmark is synthetic, not a whole-app
or 100x claim. Native X11/Wayland UI-specific acceptance is separate.

Normal reduced crate release tests: 34 passed, 8 ignored. The two new
nonignored regressions include 420 predicate comparisons (six metadata
layouts, five tails, fourteen queries), followed by indexed result and
file-version equality on real SQLite. Original tests remain intact.
