# Notes snapshot enumeration: descriptor-relative metadata

Baseline: 85ba138989a8abe487235d67d37a9e0328b98258. The only production
change is the metadata call inside `Store::all()`. On Linux the Rust
standard library uses the live directory entry's directory descriptor to
obtain non-following metadata, avoiding a new path allocation and
resolution of `/proc/self/fd/<fd>` per enumerated file. No global scan,
visibility, validation, order, pending snapshot, retention, digest,
file-identity, locking or crash-recovery rule is removed.

## Measured scope

Warm synthetic private tmpfs data, 2048 snapshots in either 128 groups
of 16 or 2048 groups of one. Actual Rust `Store::all()` and its
unchanged predecessor, within the same optimized test binary. The
complete production history/storage modules and content-core crate
were compiled in an isolated harness using the production
`read_limited` implementation and 8 MiB limit. Rust 1.101.0; all ten
registry dependency versions and checksums matched the application's
lockfile. Each scan is checked against the complete sorted prior
metadata tuple (group, name, timestamp, length, FileVersion, pending).
The benchmark does not time fixture creation or the comparison. CPU
affinity 2 and 6; 32 AB/BA pairs and 32 A/A control pairs per CPU and
layout. All 256 pairs had equal results. Raw per-scan timings are in
`pairs.csv` (SHA256 0387c3fae5a77132e7727bc8c96bc422473d18bd10684787e62e057fdd1f2639).
The nearest-rank P95 is sample 31 of 32.

| CPU | Shape | P50 old/new ms | P95 old/new ms | faster pairs |
|---|---|---|---|---|
| 2 | 128×16 | 7.378 / 4.236 | 10.105 / 6.554 | 30/32 |
| 6 | 128×16 | 7.132 / 4.063 | 12.477 / 7.318 | 29/32 |
| 2 | 2048×1 | 29.070 / 23.850 | 49.695 / 50.724 | 25/32 |
| 6 | 2048×1 | 29.112 / 24.709 | 79.070 / 64.868 | 21/32 |

The medians improved in the four groups; the sparse-group tail on CPU 2
did not improve. A/A data also shows variability. These timings are
enumeration only, not save/restore latency or native GUI time.
`probe.rs` contains the private test-only comparison and prior method
for reproducing the measurement in an isolated copy. Insert the old
method into `impl Store`, append the test module, build the same history
and storage modules with their locked dependencies and run
`cargo test --release --locked paired_history_scan -- --ignored --nocapture --test-threads=1`
on each pinned CPU. The production regression and four existing active
history tests passed in the extracted harness, including pending
budget, snapshot substitution, process death and lock release.
The new regression checks exact order, pending status, FileVersion,
symlink/hardlink rejection and oversized files. The full application
and actual native Notes interaction were not exercised locally because
the machine lacks native GLib/Pango/Cairo development packages.
