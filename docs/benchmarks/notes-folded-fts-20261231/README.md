# Skip redundant Notes trigram posting updates, 2026-12-31

Baseline: `3d48b75ba2dedfc4d5f52a5859493fde41aead27`. This is a shared content
catalog write optimization, not a faster filesystem walk, query, or GUI
claim. The original trigger unconditionally deleted and reinserted trigram
postings on every update of a document. The guarded trigger does so only if
the row id or folded text differs. File version, authorization, root
generation, reference/tag/name sets, Porter and Han indexes, insertion,
deletion, cancellation, and publication checks are unchanged.

New databases receive the guarded trigger; known identical existing legacy
trigger definitions are upgraded only inside normal writer transactions.
Read-only-style catalog opening does not rewrite the schema, and no full FTS
rebuild or separate version bump is required. An unknown trigger definition
is not overwritten. Rollback includes the schema change.

## Actual paired catalog publication

Rust 1.92.0, locked content-index crate, bundled SQLite 3.54.1. On a single
x86-64 Linux sandbox (separate affinity CPUs 2 and 6), each case used the
same 1,024 real synthetic UTF-8 Markdown files (ASCII and Chinese body), same
sources, production staging and publication, database per variant, both
warm catalogs initialized before measurement. The existing production
writer ran against the original trigger body for A (intentionally only
whitespace distinguishes the test baseline from the legacy migration
match), and against the new trigger for B. The final runs verified trigger
identity after every measured pair; the initial A/B runs preceded that
explicit check and are retained. A/A runs set both private catalogs to
the original trigger.

- same: all source files rewritten with identical text, new file version;
- mixed: all rewritten, about 10% also have changed folded text;
- unchanged: no rewrite, all 1,024 entries reused.
- Each session alternates A/B and B/A, six observations per case, no removed
  outliers. Timers include the real staged SQL and real publication
  including commit, separately. This excludes directory creation, initial
  scan, benchmark verification, GTK input and presentation. Each pair checks
  all ordered document rows (id, relative path, version, title, detail,
  folded text), four exact query row-id lists, and both trigram and Porter
  external-content integrity checks.

| Session | CPU | Case | Publication P50 ms (A → B) | P95 ms (A → B) | B faster |
|---|---:|---|---:|---:|---:|
| pilot-ab | 2 | same | 498.156 → 210.449 | 996.816 → 941.170 | 5/6 |
| pilot-ab | 2 | mixed | 455.628 → 211.879 | 868.917 → 266.205 | 6/6 |
| pilot-ab | 2 | unchanged | 9.777 → 10.643 | 66.526 → 18.316 | 2/6 |
| pilot-ab | 6 | same | 418.906 → 170.498 | 471.630 → 706.666 | 5/6 |
| pilot-ab | 6 | mixed | 489.534 → 224.310 | 649.135 → 504.563 | 5/6 |
| pilot-ab | 6 | unchanged | 8.922 → 10.566 | 11.955 → 55.121 | 2/6 |
| ab | 2 | same | 654.336 → 164.396 | 1061.121 → 578.907 | 5/6 |
| ab | 2 | mixed | 570.543 → 252.093 | 903.947 → 637.777 | 4/6 |
| ab | 2 | unchanged | 11.466 → 9.820 | 15.217 → 22.096 | 3/6 |
| aa | 2 | same | 437.715 → 500.306 | 823.769 → 700.845 | 3/6 |
| aa | 2 | mixed | 494.191 → 468.106 | 548.454 → 668.212 | 4/6 |
| aa | 2 | unchanged | 10.602 → 9.559 | 34.860 → 26.912 | 3/6 |
| ab | 6 | same | 548.928 → 160.990 | 593.476 → 304.041 | 6/6 |
| ab | 6 | mixed | 444.622 → 197.727 | 666.240 → 284.456 | 6/6 |
| ab | 6 | unchanged | 14.379 → 8.277 | 22.347 → 19.898 | 6/6 |
| aa | 6 | same | 597.486 → 452.815 | 750.462 → 630.341 | 6/6 |
| aa | 6 | mixed | 540.064 → 515.447 | 793.449 → 550.974 | 4/6 |
| aa | 6 | unchanged | 10.685 → 9.801 | 11.723 → 15.143 | 3/6 |

P95 is nearest-rank, the maximum at six samples. The same-content and
mixed rewrite publication medians improved on both CPUs in both A/B
sessions (42 of 48 paired timings faster); no consistent max or
unchanged-control improvement is claimed. A/A and early stage times show
substantial host noise, and the observed decrease is not a physical
desktop latency measurement. The full raw data includes all 108 pairs.

## Reproduce

From the repository checkout, with the benchmark source and lockfile:

```sh
cargo test --locked --manifest-path crates/jwm_content_index/Cargo.toml
cargo clippy --locked --manifest-path crates/jwm_content_index/Cargo.toml --all-targets -- -D warnings
for cpu in 2 6; do
  taskset -c "$cpu" cargo test --locked --release --manifest-path crates/jwm_content_index/Cargo.toml --lib compare_folded_fts_publication -- --ignored --nocapture
  JWM_CONTENT_FTS_AA=1 taskset -c "$cpu" cargo test --locked --release --manifest-path crates/jwm_content_index/Cargo.toml --lib compare_folded_fts_publication -- --ignored --nocapture
done
```

The non-ignored tests verify full research, incremental and ordinary
writers; old versions are not accepted as current, real same-byte file
replacement changes the witness, rejected publications preserve the old
trigger and prior snapshot, text changes/removals and indexed searches
remain correct. All 25 ordinary tests passed (4 ignored including the
benchmark and existing optional cases), strict Clippy passed. Native GTK
acceptance is a separate follow-up.
