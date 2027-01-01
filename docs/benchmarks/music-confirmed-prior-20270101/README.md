# Music dense prior confirmations, 2027-01-01

Exact measured production baseline: `4acc977d390303221818c9d3e0dad1f619a88ae1`.
This change uses an exact dense `INTEGER PRIMARY KEY` interval proof; only
4,096 through 1,250,000 prior rows are admitted, with bounded bitset allocation
(rounded up to 64 bits; at most 156,256 bytes). Holes, overflow, small/large
intervals and allocation failure retain the original SQL marker path. Duplicate
confirmation still fails the transaction. The original catalog/path/identity
proof, writer transaction, cancellation, queue IDs, checkpoints, FTS triggers,
changed/new visit order, and 256/257 sparse/broad threshold remain unchanged.
On a complete scan the private marker table need not be materialized. Sparse
omissions resolve exact *prior* IDs to paths; current row IDs are still resolved
inside the writer after the unchanged catalog check. Unexpected counts revert
to the original membership proof. Broad removals reconstruct the marker set in
ascending bounded batches (single-row fallback).

## Reproduction and scope

Official Rust 1.101.0, manifest and every installed component checked against
SHA-256; locked `rusqlite=0.43.0`, bundled SQLite 3.54.1 (`libsqlite3-sys=0.40.0`).
Unmodified Music Cargo.lock SHA-256:
`ff174397b3d4e0a7b0f09b331233bcdd1644eec968d58df056ed56ca7e7ded1e`.
`cargo test --locked --release --lib --no-default-features -- --test-threads=1`:
56 passed, 21 explicitly ignored. `cargo test --locked --release --no-default-features --test cli`: 1 passed.
`cargo clippy --locked --all-targets --no-default-features -- -D warnings` and `cargo fmt -- --check` passed.

With the same manifest, compile the test binary and run the ignored
`confirmed_prior_tests::dense_confirmations_paired` with `--exact --ignored --nocapture`
on CPUs `0-1` and `0-5` separately. The old prepared per-ID insert and new
production `ConfirmedPrior` run against the same actual SQLite private staging
and removal queries. Ordered exact path sets and sparse decisions must match.
Eight AB/BA pairs and four AA controls per order/missing-count/affinity; 192 total
pairs. This times the confirmation and private removal-set staging only, not
prior lookup, file reads, transaction publication, or GUI latency.

For the 20,000-file full production traversal, independently build the exact
parent and candidate test binaries, appending only the candidate's
`confirmed_full_scan_probe` module to the parent's lib.rs (no production change).
Use `cargo test --locked --release --lib --no-default-features --no-run`
and pass both resulting test executables to `run-full.py BASE CAND OUT.csv`.
The executed baseline/candidate test binary SHA-256 receipts were
`21e0fe4015ff3cc80da2d8f7b9b1d13b76c2904e59984cfb42119a593bc457d5` and
`50fde76f0f8622baabce12fe9e5b0d6cee55a79bf71019e388dd3e070b8ff427`.
The driver creates one temporary actual filesystem fixture and a seed catalog,
then clones the same closed database for each scan. Seed metadata is synthetic;
all measured scans must perform zero metadata probes. The test checks every
remaining path, metadata version, title, artist, album and duration against the
actual fixture, exact queue and paused checkpoint, FTS integrity and counts.
Six AB/BA pairs and four AA controls per mode/affinity (60 total). Sparse removes
16 actual files; broad removes 500. This is warm local filesystem and real SQLite,
not a cold media scan, actual ffprobe collection, physical display, or GUI test.

## Stage benchmark (milliseconds)

P95 uses nearest rank; for 8 observations it is the maximum. The retained raw
logs include all AA controls and outliers, not only faster observations.

| CPUs | Order | Missing | Old P50 | New P50 | Old P95 | New P95 | Faster pairs |
|---|---|---:|---:|---:|---:|---:|---:|
| 2 | sorted | 0 | 33.481 | 1.908 | 103.147 | 46.855 | 7/8 |
| 2 | sorted | 16 | 29.369 | 0.428 | 45.454 | 2.218 | 8/8 |
| 2 | sorted | 256 | 41.579 | 0.873 | 58.660 | 1.573 | 8/8 |
| 2 | sorted | 5000 | 90.111 | 71.530 | 161.498 | 199.951 | 7/8 |
| 2 | shuffled | 0 | 74.839 | 0.355 | 77.820 | 0.409 | 8/8 |
| 2 | shuffled | 16 | 81.281 | 0.443 | 286.506 | 0.604 | 8/8 |
| 2 | shuffled | 256 | 74.871 | 0.800 | 97.362 | 1.172 | 8/8 |
| 2 | shuffled | 5000 | 164.262 | 98.392 | 402.440 | 211.486 | 6/8 |
| 6 | sorted | 0 | 27.833 | 0.399 | 33.503 | 2.227 | 8/8 |
| 6 | sorted | 16 | 36.381 | 0.444 | 54.168 | 1.062 | 8/8 |
| 6 | sorted | 256 | 32.396 | 0.663 | 37.422 | 0.876 | 8/8 |
| 6 | sorted | 5000 | 75.470 | 70.784 | 195.578 | 77.166 | 6/8 |
| 6 | shuffled | 0 | 76.884 | 0.438 | 96.284 | 0.617 | 8/8 |
| 6 | shuffled | 16 | 90.633 | 0.501 | 337.074 | 1.074 | 8/8 |
| 6 | shuffled | 256 | 79.439 | 0.687 | 165.157 | 3.520 | 8/8 |
| 6 | shuffled | 5000 | 143.581 | 76.552 | 348.726 | 112.441 | 8/8 |

122 of 128 AB pairs improved; 100K shuffled no-op and sparse staging are
above 100x at the median, but the full scan is not. The first sorted CPU2 no-op
has a large candidate outlier and broad CPU2 P95 is worse; nothing discarded.
Earlier direct unordered multi-row insertion was rejected because it regressed
shuffled IDs; broad reconstruction now uses sorted bounded insert batches only.

## Full scan benchmark (milliseconds)

| CPUs | Mode | Old P50 | New P50 | Old P95 | New P95 | Faster pairs |
|---|---|---:|---:|---:|---:|---:|
| 2 | warm | 176.496 | 165.917 | 271.509 | 353.471 | 4/6 |
| 6 | warm | 193.206 | 165.210 | 301.358 | 223.960 | 4/6 |
| 2 | sparse | 221.196 | 175.540 | 265.765 | 209.919 | 5/6 |
| 6 | sparse | 167.079 | 145.589 | 304.496 | 318.148 | 4/6 |
| 2 | broad | 192.774 | 225.340 | 285.147 | 316.334 | 3/6 |
| 6 | broad | 220.217 | 189.923 | 283.821 | 363.259 | 4/6 |

All 60 full-scan pairs passed the exact correctness gates. Full-scan timings
are noisy (AA controls vary similarly); warm/sparse medians fall, but broad
2-CPU median and several tails regress. Do not claim a uniform latency win.
The deliberately narrow dense confirmation bottleneck is improved; native
GTK 10K/100K no-op and 16/256/257-removal cancellation/retry/queue tests remain
required on the exact pushed revision. No memory RSS or physical desktop
improvement is asserted.
