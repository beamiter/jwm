# Music private prior snapshot path index build — 2026-12-30

Baseline c087900ad91f6a17f3c435a8e59316ce50bdbfc2.
The scan's initial INSERT SELECT materializes the prior catalog into a
connection-local TEMP table. The existing rowid order and unique path
lookup are preserved. When the exact shipped root index exists, sample
at most 64 paths at offset 4032 in rowid order; admit bulk path-index
creation only if there are at least sixteen ascending and sixteen
descending adjacent pairs. Other roots keep incremental indexing.
This is a performance hint only; it neither validates nor changes
catalog identity. Missing/non-text/oversize sample paths and legacy
index definitions use the original incremental path.

Every path index is still UNIQUE before a walker can query it. No
persistent main-catalog schema/index changes, no writer-lock upgrade,
same INSERT SELECT and rowid, same staging/publication, FTS, queue,
identity, cancellation and rollback gates. A canceled private index
build cannot bypass lookup validation; the next invocation recreates
the private index if necessary.

## Paired real SQLite stage

Run the ignored test in a fresh private directory:

    JWM_PRIOR_INDEX_FIXTURE=$(mktemp -d) cargo test --manifest-path crates/jwm_music/Cargo.toml --locked --release --lib benchmark_prior_index_build -- --ignored --nocapture --test-threads=1

Actual production helper and original SQL baseline in the same Rust
1.92 release test binary, actual SQLite WAL, separate scanner
connections, same synthetic committed catalog: 1,000 random or 100,000
ordered/reverse/modularly permuted paths with a distinct second root.
No media decode in the timed interval. Each of 192 pairs verifies full
root counts, exact path/identity/rowid joins, unchanged read witnesses
and empty stage. 24 raw pairs per group per CPU (2 and 6), alternating
order and AB/AA; first four warmup pairs excluded, leaving ten AB and
ten AA per group. All exact. Timing includes admission, private
table resets, INSERT SELECT and index creation; excludes filesystem
traversal, read verification, catalog publication and GUI.

Retained AB P50 (ms):

| workload | CPU 2 old → new | CPU 6 old → new |
|---|---:|---:|
| 1K random (incremental) | 0.957 → 0.917 | 1.434 → 2.711 |
| 100K ordered (incremental) | 86.481 → 93.098 | 94.424 → 92.961 |
| 100K reverse (incremental) | 120.743 → 117.312 | 206.075 → 224.579 |
| 100K random (bulk) | 311.154 → 120.954 | 275.547 → 164.820 |

All twenty retained AB unordered 100K pairs faster, ~2.57× and 1.67×
median. A/A controls and incremental workloads show machine noise and
small overhead; no improvement claim for them. Ten retained pairs
per group are insufficient to generalize tail latency. Occupied TEMP
pages (not process RSS) in the random group: 11,788,288 → 11,427,840
bytes. Peak sorting memory and whole scan/GUI latency are not measured.

Earlier SQLite 3.55 Python pilot without admission showed large
ordered 500K regression (retained median 842→1327 ms), hence the
guard. That oversized synthetic root exceeds the current 100K
filesystem visit budget; no product million-track scan claim.

Rust reduced crate uses exact production lib.rs, lyrics, gapless,
search_performance and SQL recipes, plus 23 selected registry entries
matching the original lock. The new regressions prove exact unique
lookup and recovery of absent private index, actual 4,200-file unchanged
rescan and one-file deletion, queue ID/cursor/paused checkpoint,
FTS integrity, and TEMP build while an independent WAL writer owns the
main lock. Synthetic file metadata fixture, not media playback or GUI.
Native acceptance is separate.
Final reduced release test suite: 41 passed, 18 ignored; both new tests
passed, including the independent WAL writer control. The paired benchmark
was recorded before adding the WAL-writer assertion to the separate
nonignored test; the timed code and benchmark body are unchanged.
