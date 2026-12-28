# Queue writes during Music scan deletion publication

Tested master: `aa596c1d806c1dbf0677ed76450ffdea958a9c7c`.
Publication parent: c239d776d4347f3de9a91e8b976f553e74e84117 (independent iOS changes only).
This is additional measurement of the queue foreign-key index from
`9f9f35e5dc0fbffce2c7e666dce4939036d19ff3`, not a new product optimization.

Both arms begin at the scan publication boundary, with the same copied
checkpointed WAL database, an empty staged scan result, full prior snapshot,
and an already held IMMEDIATE transaction. They run the actual
`scan_catalog_changed` check and unchanged production deletion SQL.
A omits the added index helper, B runs it in that transaction.
An independent connection must receive SQLITE_BUSY from a zero-timeout
IMMEDIATE transaction before the foreground writer is admitted. The
foreground calls production `Library::enqueue` (including file version
check, queue cap, transaction and commit) with the existing five-second busy
timeout. Its call is admitted before the scanner validates; receipt must be
after entry to the scanner's commit. The witness proves that the main writer
lock was already held, not exact scheduling of the subsequent busy handler
or time spent in individual SQLite calls.

The fixture has 511 initially queued entries, an actual retained local file,
current ID 1 paused at 1.4s, and a separate root of 10K or 50K catalog rows
that must disappear. Mixed queues retain 16 entries; all-retained queues keep
511. Every arm requires exact surviving ordered IDs, newly appended ID 512,
current identity, checkpoint/epoch, original retained file bytes, FTS
integrity, foreign-key check, and absence of deleted catalog results. No
actual Music files are removed. This deliberately isolates publication,
not directory traversal, metadata extraction, native GUI action or playback
latency. The timed publication includes validation, index creation if
applicable, deletion and commit, beginning after lock acquisition.

Actual locked release Rust 1.92.0, bundled SQLite, CPU 2; test binary SHA256
`7499114c1f0b002735593ff3cfc8aae5b91b243af545f25b4e2d7970e56eafde`.
8 AB and 8 AA pairs per workload, AB/BA alternating, first 2 pairs warm.
64 paired outcomes verified (128 operations), 24 AB and 24 AA measured.
P95 nearest rank is maximum of six measured observations, not a broad
population estimate. All raw samples are retained.

| Removed tracks | Queue | Publication A P50/P95 ms | Publication B P50/P95 ms | Enqueue A P50/P95 ms | Enqueue B P50/P95 ms | Enqueue AA P50 ms | B faster |
|---:|---|---:|---:|---:|---:|---:|---:|
| 10000 | Mixed | 211.710 / 278.040 | 52.998 / 86.634 | 229.471 / 331.051 | 54.594 / 107.050 | 331.700 → 330.615 | 6/6 |
| 10000 | All retained | 413.822 / 451.455 | 57.534 / 92.588 | 437.228 / 532.194 | 79.287 / 116.897 | 430.249 → 429.774 | 6/6 |
| 50000 | Mixed | 1161.487 / 1293.546 | 301.713 / 324.837 | 1230.877 / 1334.895 | 329.921 / 330.295 | 1139.417 → 1136.417 | 6/6 |
| 50000 | All retained | 1960.218 / 2173.763 | 305.438 / 392.260 | 2041.786 / 2234.767 | 331.583 / 434.132 | 1988.127 → 1982.637 | 6/6 |

The 50K all-retained foreground median is 6.16x faster, with all
24 measured AB foreground calls faster. The remaining 0.3–0.4s tail is
still materially longer than an ordinary interactive queue write. No
timeout or admission limit was changed. A/A variability is visible in
raw.csv.

Exploratory run (exploratory.csv) stopped when a foreground return was
observed before the scanner recorded its post-commit return timestamp.
That timestamp is not a reliable ordering boundary: the database lock may
already have been released while the scanner thread is descheduled.
The corrected test verifies the independent lock witness and receipt after
entry to commit, not order between the two callers' return timestamps.
All previous identity, count, checkpoint, and integrity assertions remain.
The incomplete exploratory run is not included in final results.

Reproduce:

```sh
cargo test --locked --release --manifest-path crates/jwm_music/Cargo.toml \
  --lib search_performance::compare_scan_delete_queue_writer -- --exact --ignored --nocapture --test-threads=1
```

The original indexed product revision's native GTK content-app suite
([run 52394357442](https://github.com/beamiter/jwm/actions/runs/52394357442))
passed exact library removal and scan removal tests, real 10K and 100K
queue input during preflight, and 100K during pinned-file metadata extraction
(64.0ms with exact identity, visible row, post-scan playback and checkpoint).
That is separate integration coverage, not a matched native GUI deletion
latency experiment.
