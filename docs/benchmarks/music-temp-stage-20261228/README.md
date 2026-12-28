# Music: batch private scan staging, not the main catalog

Baseline: 059c9d41ee9edaa111067fb63274379ead5c999d. Candidate: this
change. Rust 1.92.0 release, locked rusqlite 0.43.0 (bundled SQLite),
same AMD EPYC 9V74 runner, CPU 0 affinity. Timings are local synthetic
fixtures and actual CLI processes, not GUI or physical input latency.

The file walk previously executed each private TEMP insert in a separate
autocommit transaction. Use one deferred transaction **only** for TEMP
staging. The prior main-catalog read occurs before it and the existing
catalog revalidation/publication transaction occurs after it.
Preserve path/identity comparison, rowid insertion order, main transaction
mode, cancellation, rejected metadata handling, root identity checks and
FTS publication. No new persistent schema or dependency. An error drops
the staging transaction; cancellation cannot publish a partial catalog.

## Results

P50 is the median, P95 nearest rank (maximum for these small samples).
Two warmup pairs per case excluded. All measured pairs were faster.
The SQL bench keeps the original prepared statements and compares all
100,000 staged rows in insertion order, including nullable metadata and
identity, on every pair. Each of 288 separate-connection main queue
inserts succeeds while staging is active; queue IDs and order checked.
A baseline CLI compilation occurred during part of the SQL experiment;
this is not a dedicated hardware latency qualification.

| Workload | measured pairs | old P50 / P95 (ms) | new P50 / P95 (ms) |
| --- | ---: | ---: | ---: |
| 100K TEMP, unchanged | 10 | 693.383 / 790.789 | 348.649 / 385.340 |
| 100K TEMP, 10% changed | 10 | 705.599 / 770.323 | 349.552 / 520.035 |
| 100K TEMP, all changed | 10 | 644.527 / 780.525 | 403.737 / 482.151 |
| 10K complete unchanged CLI scan | 8 | 146.129 / 234.018 | 128.628 / 136.522 |
| 100K complete unchanged CLI scan | 8 | 867.356 / 899.971 | 719.175 / 859.336 |

The complete CLI scan really walks and checks every file on the same
fixture, with the same committed catalog and an uncommitted queue insertion
held by another SQLite connection until each scanner exits. Both versions
must preserve the catalog digest, exact search result, queue IDs, order,
identity and all summary counters; 40 scans and 40 queue commits pass.
The 100K median improves about 17%, but the tail only about 4.5%; the
SQLite staging improvement is not the whole scan improvement. No claim
for cold metadata extraction, GTK responsiveness, peak RSS or physical input.

Local 21 library and one CLI integration tests pass, four other ignored
benchmarks not run; the new normally-ignored paired benchmark passes.
Strict release Clippy all targets and rustfmt pass. Real scan regression
also checks cancellation after a prior changed row is staged, zero-timeout
main queue write, no partial TEMP rows, retry, exact FTS result, competing
catalog publication and root removal. Existing Native GTK content
workflow covers real unchanged scans, 10K/100K queue input, parked scan and
changed 100K metadata gate; native results remain separate.

Reproduce using the pinned toolchain and two independently built release
CLI binaries (baseline and candidate):

```sh
cargo test --locked --release --manifest-path crates/jwm_music/Cargo.toml
cargo clippy --locked --release --manifest-path crates/jwm_music/Cargo.toml --all-targets -- -D warnings
taskset -c 0 cargo test --locked --release --manifest-path crates/jwm_music/Cargo.toml scan_temp_transaction_latency -- --ignored --nocapture
taskset -c 0 python crates/jwm_music/tests/scan_staging_pair.py --before /path/to/baseline --after /path/to/candidate --pairs 8
```

Raw local receipts: [staging.csv](staging.csv), [full-scan.jsonl](full-scan.jsonl).
