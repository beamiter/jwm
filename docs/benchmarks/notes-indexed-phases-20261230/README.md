# Notes indexed-worker phase diagnostic — 2026-12-30

This is not a product speedup. It profiles the actual Notes indexed reconciliation
and query code in a Rust test build; instrumentation is excluded from ordinary
binaries. The existing X11 worker/actionable receipt showed most of the time
inside the worker (2,048 notes, first-letter median 87.7 ms of 110.5 ms actionable
for the prior candidate). The remaining time is not isolated render time.

The new experiment uses the **same** 2,048 real generated files and warm index
for one-character x (2,047 hits), z (4 hits) and q (0 hits). Each note has the
same length, and each query must preserve exact ordered rows, versions, all
2,048 observed/reused files, zero rereads, and non-FTS admission. No cache or
file-version gate is changed. The setup, reconciliation, query, and final
root/scope verification and commit are whole-phase durations. Validation
samples are the first four matching rows, then every 32nd attempt: these
measure the real opened-file/stamp/path/title acceptance, but are **not** a
total or a causal subtraction from the query phase.

16 paired observations per query, alternating arm order and profiled/unprofiled
versus unprofiled/unprofiled controls. The first four are warmup, leaving six
of each control per query. The summary rejects absent/duplicate samples,
invalid timing, incorrect counts, and inconsistent phase bounds.

## Dot-owned local experiment

Rust 1.92.0, optimized Cargo test build of the exact `notes_search.rs`,
`notes_scope.rs`, original `note_title` and `read_limited` functions, real
`jwm_content_core`, `jwm_knowledge`, and `jwm_markdown` crates, and bundled
SQLite. All 34 registry package identities/checksums matched the product
Cargo.lock; only the reduced harness manifest/package graph differs. This is
not the full Notes GUI build. 32 non-ignored Rust tests passed (seven existing
or new opt-in benchmarks were skipped by the normal test run). Separate
phase benchmark passed with 48 pairs per CPU and 96 total exact pairs.
Two Python receipt-contract tests passed.

Observed P50 in ms (independent medians, not additive):

| CPU/query | Total profiled | Reconcile | Query | Commit | Validation samples |
|---|---:|---:|---:|---:|---:|
| 2/x | 75.23 | 21.41 | 54.45 | 0.048 | 67 |
| 2/z | 77.30 | 24.91 | 45.82 | 0.055 | 4 |
| 2/q | 80.88 | 23.09 | 55.50 | 0.070 | 0 |
| 6/x | 74.68 | 18.52 | 52.76 | 0.048 | 67 |
| 6/z | 62.46 | 20.13 | 39.81 | 0.046 | 4 |
| 6/q | 63.81 | 23.00 | 39.73 | 0.067 | 0 |

Both placements show query and reconciliation dominate; sparse/miss queries
still spend substantial time in the query despite few/no accepted rows.
Broad validation samples average 23–25 microseconds per sampled hit (median
of per-run means), not an estimate of total validated-row time. Paired A/A and
profiling-control tails are noisy; no low-overhead or performance improvement
claim is supported. The native X11 result cannot be inferred from this
backend fixture. Next compare a borrowed root descriptor with the same
per-hit identity/metadata checks and examine short-literal row iteration
separately. Do not trade away correctness for faster publication.

Raw `local-cpu2.log` and `local-cpu6.log` and validated JSON summaries are
included. The full crate can reproduce the experiment:

```sh
cargo test --locked --release --manifest-path crates/jwm_apps/Cargo.toml \
  --lib --no-default-features --features accessibility \
  benchmark_indexed_scan_phases -- --ignored --nocapture | tee phases.log
python3 docs/benchmarks/notes-indexed-phases-20261230/summarize.py phases.log
```

The dedicated workflow runs the full crate and correctness test independently
of the existing X11 native gates.
