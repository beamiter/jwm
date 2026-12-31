# Music: bounded two-file metadata extraction

Exact before source `d4c90b9ee4e046dbef155b5a080149b7b62f3905`; locked Rust 1.92.0 (official hashes). Production selects a two-entry probe group only with at least four reported CPUs; otherwise it retains the serial path. An isolated group holds at most two pinned input descriptors and two probe processes. The existing per-process 512 MiB address-space / two CPU seconds, three wall-clock seconds, output cap and file-only input argument are unchanged; aggregate process memory can be higher and was not measured. Workers are joined before the main writer or next group, and all results are staged in traversal order. Both source authorities are rechecked, cancellation rolls back the entire scan, and original sparse/broad deletion and FTS semantics remain. A single changed file is still probed directly.

## Reproducible local measurements

The prototype `metadata_pilot.py` (real ffprobe 7.1.6, synthetic 24 WAV/FLAC/MP3/Ogg, four rounds at 1/2/4 workers pinned CPUs 2,3,6,7) measured median 3.263 / 1.545 / 0.845 seconds for a batch (288 exact ordered metadata hashes). It is a subprocess-only pilot, not product code; four workers were **not** adopted.

Build the exact before and after CLI from their original lock with `cargo build --locked --release --no-default-features --bin jwm-music-library`. Run `taskset -c 2,3,6,7 python3 scan_pair.py --base /path/to/old --candidate /path/to/new` in a private writable directory. Eight ABBAABBA runs per workload, same 24 synthetic files and fresh DB (or cloned original database for the two-file change). Every catalog row/identity/order, FTS result, queue ID/cursor/paused checkpoint and scan count matched. The original binaries' digests and raw runs are included.

| Workload | Before median s | After median s |
|---|---:|---:|
| Cold catalog scan (warm synthetic source files) | 3.785 | 2.408 |
| Unchanged scan | 0.159 | 0.133 |
| Two changed files | 0.538 | 0.318 |

Four observations per version: first scan all four after runs faster than all before runs; unchanged and two-change tails mixed. No claim of stable P95, physical disk cold starts, whole-app speedup, or real GUI latency.

## Correctness

Actual locked Music library 47 passed, 18 original ignored; added two deterministic concurrent cases confirm at most two active probes, ordered stage/IDs despite out-of-order completion, both joins, and rollback on cancellation/replaced file with original queue preserved. An additional explicitly invoked ignored test uses two real pinned child processes held in an owned, finite ffprobe gate, exercises a real independent foreground SQLite enqueue/open/paused checkpoint under zero busy timeout, cancels and verifies both processes are reaped and old catalog/foreground state preserved. The gate emits no fabricated metadata. Local wrapper passed; wired into the existing GTK content workflow without removing its original gates. Strict all-target no-default Clippy and formatting passed. Native GTK and resource-pressure acceptance still required; all source data synthetic.
