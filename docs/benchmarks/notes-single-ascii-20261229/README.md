# Notes single ASCII letter search — 2026-12-29

Baseline: `ef3b49cddbcf34b06531c53a5c8bfc3461afd10c`. Candidate: the
single-letter branch in `crates/jwm_apps/src/notes_search.rs` in this change.
Both compile with official Rust 1.92.0, `-O`, edition 2024, on the same
AMD EPYC 9V74 host, pinned separately to logical CPUs 2 and 6. No changes
to FTS, SQLite query/order, source-version checks, cancellation, or GUI.

`bench.rs` invokes the exact before/after matching functions in isolated
modules. To reproduce, place `bench.rs` in a temporary directory; from
each respective Git revision extract the text from
`fn contains_folded_literal(` through immediately before
`fn matches_query(` into `old.rs` and `new.rs`, respectively, adding
`pub` to that function. Compile with
`rustc --edition 2024 -O bench.rs -o bench` and run
`taskset -c 2 ./bench > cpu2.csv` (then CPU 6).
The synthetic corpus is in memory, not a disk scan or GUI. Counts are
checked against whole-string Unicode lowercase for every timed arm.
There are 36 size/mode groups per CPU, 20 AB and 20 AA pairs per group
(alternating arm order), first four rounds warmup; 2,880 pairs total,
1,152 retained AB and 1,152 retained AA. Each group has 16 retained pairs;
nearest-rank P95 is the maximum of those 16. Separate instrumented runs
count Rust allocator requests, not resident memory or all process allocations.

| 128-byte mixed notes, 32,768 per arm | CPU 2 P50 before/after (ms) | CPU 6 P50 before/after (ms) |
|---|---:|---:|
| Uppercase early | 16.872 / 0.898 | 20.781 / 1.211 |
| Uppercase late | 19.225 / 1.246 | 17.018 / 1.270 |
| Miss | 18.807 / 1.377 | 20.389 / 1.427 |
| Kelvin sign | 20.632 / 1.781 | 19.034 / 1.709 |
| Dotted I | 23.229 / 1.518 | 24.473 / 2.006 |
| k miss | 17.149 / 1.389 | 19.752 / 2.032 |

For 1 MiB mixed notes (16 per arm), miss P50 4.054 / 2.445 ms on
CPU 2 and 6.764 / 4.186 ms on CPU 6. Across the larger mixed miss,
late-hit and Unicode mapping groups, the median improves, but some
tail observations fluctuate substantially. Already-lowercase and early
uppercase long-note positive proofs were already cheap; no general
speedup is claimed. In the 128-byte miss test, requested Rust bytes
fall from 4,194,304 to zero; in the 1 MiB miss test from 16,777,216 to zero.
No native GUI latency or physical input timing was measured.

Eight actual extracted production matcher regressions passed under
Rust 1.92, including the exhaustive scalar mapping guard and new
single-letter comparisons against the original Unicode lowercase.
Strict extracted Clippy and production rustfmt passed; the full app
requires unavailable local desktop development libraries. The new
index reconciliation test and both targeted tests are wired into
the existing private X11 search workflow; full build, index and native
acceptance are separate from this benchmark.

Broader overlapping-chunk and bounded-prefix candidates were tested
first but not adopted because late/miss tails did not reliably improve.
The final narrow one-character branch does not change those paths.
