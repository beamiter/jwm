# Notes case-free ASCII literal search, 2026-12-29

The previous matcher first tested an exact ASCII literal and, on a miss,
could lower-case the whole note. For queries containing no letters (for
example dates, numeric labels or punctuation), Unicode lowercase cannot
introduce a case-free ASCII byte or remove an intervening scalar. The
existing literal lookup alone therefore decides the result. Keep all
letter-containing and non-ASCII queries on the existing paths, including
the contextual sigma fallback and the Kelvin/dotted-I mappings. The
catalog, FTS candidate admission, ordering, version checks, tags, caps and
result publication are unchanged.

## Matched production-function benchmark

Baseline exact source e79b1644733a757acff22b3993662dc3891caf66. The two
production functions were extracted verbatim apart from names and compiled
together with Rust 1.101.0 `-C opt-level=3`, pinned to one CPU on the
same Linux sandbox. The fixture body and query are synthetic, not real
user notes. The same inputs were used in both arms, with alternating
execution order. There are 14 A/B and 14 A/A pairs per workload, each
averaging 128 calls, first two pairs warm-up. All rows are retained in
`pairs.csv`. The harness compared the candidate to whole-string Unicode
lowercasing for 7,954,448 scalar/phrase checks before timing; all passed.
Five extracted production pure-function tests also passed, including the
new exhaustive scalar check. The new indexed case-free regression checks
direct and indexed rows and file-version witnesses.

P50 and nearest-rank P95 (maximum of 12 measured pairs), microseconds per
match. These are predicate times only, not full query / GUI / file IO.
| Workload | A P50 / P95 | B P50 / P95 | B faster | A/A P50 |
|---|---:|---:|---:|---:|
| mixed-date-miss | 5.724 / 13.502 | 2.026 / 4.759 | 12/12 | 5.749 → 6.193 |
| mixed-numeric-miss | 6.995 / 8.522 | 2.001 / 2.774 | 12/12 | 7.758 → 7.198 |
| mixed-punct-miss | 144.556 / 295.690 | 77.147 / 353.539 | 11/12 | 144.341 → 153.055 |
| ascii-date-miss | 8.527 / 31.931 | 2.387 / 18.604 | 11/12 | 8.370 → 8.543 |
| ascii-prefix-mixed-miss | 904.845 / 1087.185 | 3.140 / 28.308 | 12/12 | 884.153 → 946.349 |
| mixed-numerical-hit | 2.404 / 9.601 | 2.603 / 7.863 | 5/12 | 2.470 → 2.528 |
| mixed-letter-miss | 175.853 / 248.411 | 185.043 / 278.587 | 6/12 | 180.470 → 196.737 |
| mixed-letter-hit | 14.224 / 24.767 | 10.696 / 35.807 | 7/12 | 13.853 → 11.863 |
| unicode-miss | 763.312 / 1062.200 | 805.690 / 1390.959 | 4/12 | 783.520 → 745.968 |
| short-case-free-miss | 0.120 / 0.287 | 0.034 / 0.035 | 12/12 | 0.121 → 0.121 |

The long mixed-body fixture with an ASCII heading previously forced a full
Unicode fold: median 904.845 → 3.140 µs (about 288× for this specific
negative predicate). The ordinary mixed date and numeric misses were
approximately 2.8× and 3.5×. The punctuation-only workload had noisy tail
latency, and old unaffected controls do not establish a gain. This is not
a whole-app speedup; end-to-end native validation remains separate.

Reproduce from a checkout containing the exact baseline commit:

```sh
taskset -c 2 python3 docs/benchmarks/notes-case-free-query-20261229/measure.py > pairs-new.csv
```

## Full headless indexed-scan path

A second harness compiled the actual production `notes_search.rs` and
`notes_scope.rs` modules together with the exact application
`read_limited`, `note_title` and type/size definitions. It linked real
`jwm_content_core`, `jwm_knowledge` and bundled SQLite/rusqlite, not mocks;
all 34 selected registry dependency identities matched the product lock.
The independent module suite passed **29 tests**, with seven ignored
benchmarks (one of those run separately here). The new indexed test actually
ran. The harness does not instantiate the GUI.

The same 512 synthetic long notes and warm persistent index were used for
both exact source variants, pinned to one CPU. All 80 alternating
A/B and A/A trial pairs retained identical ordered results and file-version
witnesses, reused all 512 files without reading note bodies from the source,
and had identical FTS admission status. The short queries use the
non-FTS path; the longer controls use FTS. First two pairs per group are
warm-up; eight are measured (nearest-rank P95 is maximum).

| Query | A P50 / P95 ms | B P50 / P95 ms | B faster | A/A P50 ms |
|---|---:|---:|---:|---:|
| 17 (23 hits) | 506.667 / 622.807 | 121.401 / 204.180 | 8/8 | 510.435 → 486.366 |
| 99 (zero hits) | 487.032 / 951.893 | 140.030 / 214.208 | 8/8 | 574.557 → 508.018 |
| 2026-12-29 (23 hits) | 10.715 / 16.534 | 11.323 / 17.613 | 3/8 | 13.609 → 10.735 |
| missing (zero hits) | 7.279 / 10.051 | 8.219 / 13.333 | 4/8 | 6.312 → 7.103 |

Short numeric query median speedup ~4.17× and ~3.48×, respectively;
the FTS controls do not show a speedup. This is an actual warm indexed
headless scan including reconciliation and exact result checks, not
keyboard-to-display latency. No GUI claim, full desktop verification
remains in CI. Raw `scan-pairs.csv` retains all observations.

Run with Rust 1.101 and a checkout containing baseline history and all
crate dependencies:

```sh
taskset -c 2 python3 docs/benchmarks/notes-case-free-query-20261229/module.py
```
