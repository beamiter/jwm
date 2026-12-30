# Sparse scan removal writer segment, 2026-12-30

Parent: a34ad6a7b8eab9569c88d2819a8472885199105c. This experiment moves the
missing-path set construction into the existing private TEMP staging
transaction for roots with at least 4096 previous tracks and 1–256 missing
paths. The main writer still checks the complete catalog/root witness
(including the same path/identity fallback); it resolves current IDs by
unique path, scoped to the current root, rather than trusting stale IDs.
Other scans retain the original delete statement. Count mismatch falls back.

Actual production Rust modules, Rust 1.92.0, bundled SQLite rusqlite 0.43.0;
23 registry package name/version/source/checksum identities matched the
checked-in Music lock. Reduced headless library build (no GUI/audio), 39
nonignored tests passed including two new sparse-removal tests, one real
4096-file scan with synthetic metadata extraction and one SQL rowid-change
case. No physical desktop or ffprobe measurement.

For each CPU (2, 6) and each deletion count (1, 16, 256), 16 pairs
were run in alternating order, interleaving A/A controls. First four pairs
are warmup; six A/B and six A/A per cell retained. Actual SQLite catalog
100,000 generated tracks, 512 queue entries, independent transactions
rolled back after each attempt. Each arm checks exact removed count and
IDs, remaining count, queue identity/order, FTS hit count, and rollback
queue/cursor. All 96 pairs passed, all 36 retained A/B deletion segments
faster. The timer covers only the DELETE statement while holding the
writer, not complete publication, I/O, concurrent queue wait, or GUI.
The extra private TEMP construction is timed separately, including its
commit in the benchmark (production uses the already open TEMP transaction).

| CPU | Missing | old DELETE P50/max ms | new DELETE P50/max ms | extra private staging P50 ms |
|---|---:|---:|---:|---:|
| 2 | 1 | 49.298 / 61.349 | 0.959 / 3.966 | 40.370 |
| 2 | 16 | 49.879 / 102.717 | 0.307 / 3.252 | 39.867 |
| 2 | 256 | 49.977 / 105.607 | 2.312 / 3.062 | 49.362 |
| 6 | 1 | 42.823 / 52.658 | 0.265 / 0.350 | 30.806 |
| 6 | 16 | 39.803 / 49.755 | 0.327 / 0.523 | 32.691 |
| 6 | 256 | 46.644 / 53.655 | 1.795 / 3.422 | 36.753 |

Six retained samples per cell: nearest-rank P95 is max, not robust tail
estimation. A/A controls show scheduler noise. This is a writer-lock
segment improvement, not a claim of entire-scan acceleration: private
staging has a cost, particularly the 256 case on CPU2. No claim of measured
GUI input latency or whole-app speedup. Native queue while scanning and
cancellation/replacement acceptance remain required.

Reproduce via the exact library test:
`cargo test --manifest-path crates/jwm_music/Cargo.toml --locked --release --lib compare_sparse_removal_writer_latency -- --ignored --nocapture`
on a suitably isolated Linux CPU. Raw logs retain every pair.
