# Notes: compact observed-document reconciliation

Baseline fb191fde621b7729fb9333af3605588c07bc1389. Current Notes persistent
catalog reconciliation copies each observed filesystem path into a temporary
BLOB primary-key table. Instead, when the exact documents and FTS table
definitions and complete known trigger set are present in the current
transaction, the unique path/stamp lookup also returns its integer primary
key. An insert/update returns its id after the original bounded read and
version validation; only then is the id marked observed. Missing rows are
removed by id. Unknown schema/trigger definitions keep the original path
table, including because SQLite RETURNING precedes AFTER triggers.

The index, persistent schema, FTS query, sort, cancellation, root/source
witnesses, read budget, transaction, and publication are unchanged. New
tests compare independent caches, real non-UTF8 paths, changed/deleted/new
files, cancellation, ordered rows and versions, complete catalog rows, FTS
integrity, and fallback with unknown triggers.

## Actual extracted production Notes module, paired real files

Exact production modules (notes_search, notes_scope, title and bounded read,
knowledge markdown) and actual content_core / markdown crates, on a reduced
headless harness. Rust 1.101.0, all 34 registry package versions and checksums
match the application lock, bundled SQLite 3.54.1. Strict Clippy, rustfmt,
37 tests passed / 10 ignored (one new correctness regression), no full local
GTK/Cairo app build. The harness only permits dead-code warnings for missing
UI callers.

20,000 real synthetic Markdown files with eight nested long directories,
independent A/B catalog files for the same source directory; each candidate
pair checks the exact ordered returned rows, file versions and scan metrics.
Warm case rereads no source body. Sparse case each trial changes eight files,
deletes eight and adds eight, with exactly 16 body reads and 20,000 observed.
Actual query matches 80 initial notes, then 95–175 after sparse edits.
Separate CPU 2 and CPU 6 affinity, six alternating AB/BA pairs per mode and
CPU, six A/A pairs per mode and CPU, same Release test executable SHA256
c7bdfdf8dab6d97bc40086a250a3272c04fa6adb52039beb97aa2cf7c5c5c7ea.
The A arm uses the existing path layout; B uses the integer layout. Timers
include real filesystem walk, SQLite reconciliation, exact returned result,
commit and root check; file creation/edits and verification outside timers.
No outliers discarded, tmpfs with warm catalogs, no GUI or physical latency.

| CPU | Scenario | Total P50 ms A → B | P95 ms A → B |
|---:|---|---:|---:|
| 2 | warm | 475.00 → 229.64 | 612.21 → 294.26 |
| 2 | sparse | 556.50 → 243.13 | 750.39 → 313.35 |
| 6 | warm | 662.16 → 391.41 | 961.82 → 662.33 |
| 6 | sparse | 813.92 → 353.21 | 1365.65 → 694.50 |

All 24 A/B pairs faster. Six observations per group, P95 nearest-rank max.
A/A is noisy (CPU 6 warm median 395.32 vs 623.91 ms); do not infer precise
generalizable ratios from these small groups. Raw logs and CSV retained.

## Independent SQL-only exploration (not full Notes)

Python system SQLite 3.55.0, 100,000 synthetic rows with long non-UTF8-capable
paths and real trigram FTS. In-memory catalog, private TEMP table page count
times page size is logical allocation, not process RSS or disk I/O.
Initial per-scenario proof compared entire ordered document rows and three
FTS row-id sets; 6 AB/BA and 4 AA pairs per scenario measured afterward.
Warm logical TEMP 24.81 → 0.84 MiB, sparse 24.77 → 0.84 MiB, 10% changed
24.76 → 0.83 MiB. Median SQL-only warm 2401.1 → 1211.4 ms, sparse
2736.5 → 1810.8 ms, changed 4149.3 → 3277.4 ms. This initial pilot was
not pinned and overlapped build activity late, so it is evidence of the
temporary table footprint and a directional signal, not native performance.

## Reproduction

Use actual app tests on a machine with native dependencies, or the
included reduced harness on a Linux machine with Rust and compiler tools:

```sh
bash docs/benchmarks/notes-observed-row-id-20270101/prepare-probe.sh /tmp/notes-id-probe
cd /tmp/notes-id-probe/crates/probe
cargo test --locked --lib
cargo clippy --locked --all-targets -- -D warnings
for cpu in 2 6; do
  taskset -c "$cpu" cargo test --locked --release --lib benchmark_observed_id_layout -- --ignored --nocapture
  JWM_NOTES_ID_AA=1 taskset -c "$cpu" cargo test --locked --release --lib benchmark_observed_id_layout -- --ignored --nocapture
done
```

Original native desktop acceptance remains required. No claim of full-app
100×, full cold insertion performance, physical timing or whole-app memory.
