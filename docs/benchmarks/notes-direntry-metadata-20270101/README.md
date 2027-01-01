# Notes descriptor-relative entry metadata (2027-01-01)

Product baseline `fda670db41d0ab163bdaeecd462520ae073ea8f3`.
Notes already reads directory entries through a pinned descriptor and
retains ancillary source/root validation. On Linux GNU, the standard
library's DirEntry::metadata obtains the iterator's directory FD and
uses statx/fstatat with no-follow semantics. Verified upstream Rust
[1.92.0 source](https://github.com/rust-lang/rust/blob/1.92.0/library/std/src/sys/fs/unix.rs)
and [1.101.0 source](https://github.com/rust-lang/rust/blob/4fe83d837/library/std/src/sys/fs/unix.rs).
The scan can use that instead of traversing /proc/self/fd anew per entry.
The anchored path is unchanged for file and child-directory opens.
Rust's path fallback on other supported Unix targets keeps no-follow.
No extra filesystem trust, skipped metadata, schema, result ordering,
version proof, or cancellation change. Local syscall tracing was not
available (ptrace denied); no syscall count is inferred from timing.

## Correctness

Official SHA256-verified Rust 1.101.0 and the same locked isolated Notes
module harness as the observed-ID benchmark (rusqlite 0.43.0 bundled
SQLite). Candidate exact notes_search.rs, notes_scope.rs, markdown and
FileVersion; the minimal Notes shim only supplies the unchanged bounded
read and title functions. Release 38 tests passed, 11 ignored; strict
all-target Clippy passed. New test holds DirEntry values across a
directory rename/replacement, verifies metadata against original
descriptor, symlink never followed, and rejects the replaced root.
Existing raw non-UTF8 path, no-follow, cancellation, stale index, root
and exact source regressions also passed.

## Matched local real file results

20,000 real files in an eight-level nested directory, long names,
2,000 initial matches. 6 AB/BA and 6 AA pairs per mode/CPU, 48 total
paired module observations. Warm reuses 20,000 entries, reads zero;
sparse each round changes 8, deletes 8, adds 8, reads 16. Both variants
use the same current integer observed-row table. Exact ordered rows,
file-version maps, observed/read/reuse counts and FTS flags in every
pair; no fixture or safety gate weakened. A/A uses the old metadata
path for both arms. Durations in milliseconds, P95 highest of 6.

| CPU | Mode | Whole module P50 old → new | P95 old → new | Reconcile P50 old → new | AA whole P50 |
| --- | --- | ---: | ---: | ---: | ---: |
| 2 | warm | 371.414 → 248.469 | 516.302 → 504.206 | 275.876 → 179.410 | 288.381 → 286.389 |
| 2 | sparse | 299.391 → 259.709 | 487.043 → 480.540 | 249.085 → 208.247 | 304.123 → 302.094 |
| 6 | warm | 400.677 → 308.054 | 618.885 → 456.825 | 310.231 → 251.485 | 306.340 → 318.957 |
| 6 | sparse | 402.952 → 258.470 | 497.289 → 336.989 | 338.384 → 213.530 | 244.090 → 273.341 |

20/24 AB full module and reconciliation pairs faster, noisy A/A.
Separate stage-only benchmark on real 20,000-file fixture: 24 AB/BA
+12 AA pairs per CPU, all 72 exact sorted stat records (path, dev, inode,
size and both timestamps). CPU2 median 53.071→29.617 ms; CPU6
54.092→28.765 ms; 46/48 AB faster. A/A medians CPU2
53.052→59.611, CPU6 57.744→50.989. This measures the iterator and
metadata collection, not SQL, UI, cold disk or physical inputs.

The dedicated paired private X11 workflow uses the pre-existing
20K-note fixture with 17,952 nested nonmatches and exact ordered
results, body and stale-row refusal. It builds separate Release
binaries for the parent and this exact SHA using Rust1.92 and runs
the production Rust directory safety regression. Local display
unavailable; neither native outcome nor end-to-end speed claimed
until that workflow/artifact is verified.

## Reproduce

From a checkout, run the provided prepare-probe.sh with a new empty
directory. Run the probe crate with the locked dependency graph:

```sh
bash docs/benchmarks/notes-direntry-metadata-20270101/prepare-probe.sh /tmp/notes-metadata-probe
cd /tmp/notes-metadata-probe/crates/probe
cargo test --locked --release --lib
taskset -c 2 cargo test --locked --release --lib benchmark_direntry_metadata -- --ignored --nocapture
JWM_NOTES_METADATA_AA=1 taskset -c 2 cargo test --locked --release --lib benchmark_direntry_metadata -- --ignored --nocapture
```

Repeat on CPU6. For direct stat stage, compile stat.rs with rustc
--edition 2024 -O, invoke with an unused new fixture path and pin
one CPU. CSV columns: pair index, executed order, first and second
elapsed ns. Module log columns: mode, trial, baseline/new total ms,
baseline/new reconcile ms, observed, read, exact match count.
