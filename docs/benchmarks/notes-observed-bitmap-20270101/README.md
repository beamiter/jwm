# Notes bounded observed-ID bitmap (2027-01-01)

Baseline 6082972c1ee83df46467a613cde73b2eef70ef67. Existing indexed Notes
reconciliation already uses the exact integer observed-ID temp table only
when the schema and triggers match. This change bounds initial min/max ID
extent to 4,096–1,250,000 IDs, allocating at most 156,256 bytes. The two
rowid endpoint lookups use the same transaction. Each resolved observed ID
sets an exact bit; IDs outside the initial extent still use the original
table. The original SQLite uniqueness failure is retained. At most 256
missing bits are resolved by primary-key DELETE (pre-existing holes are
zero-row deletes); beyond that threshold the original observed table is
reconstructed in ascending ID order and original anti-join used. Unknown
schema, small/huge or overflowing extents and allocation failure retain
the prior path. No file metadata/anchored open, stamp, reconciliation
scope, FTS schema, transaction, source identity or result validation gate
is removed. Cancellation is checked during reconstruction and deletion.

## Real-file indexed module benchmark

Official SHA256-verified Rust 1.101.0, locked isolated actual
notes_search/notes_scope/markdown/FileVersion harness, rusqlite 0.43.0
bundled SQLite. Lock SHA256 f200be5a08ec7567d2f456384ff8f424fd9c873f9badd2e9ebc278e6f30f2127.
Release test binary for full scan bd9e95c3af8d9b823a6769a72863330efd98bbf23751892288f0f4c196a06756.
20,000 actual files at depth eight, 2,000 initial matches; six AB/BA and
six AA pairs for each mode and CPU (72 pairs total). Warm reads zero
bodies; sparse changes8, deletes8, adds8 each trial (16 reads); broad
deletes300/adds300 each trial (300 reads). Every pair matches ordered rows,
file versions, observed/read/reuse counts and FTS admission. Exactly matched
catalog/storage/FTS integrity also checked by the 4,608-file regression,
including complete extent, 256 interior holes, 257 reconstruction, new
ID and repeated no-change. Low/high signed ID, overflow, duplicate,
partial final word are checked separately. Both variants use descriptor
metadata and integer observed layout, only the bitmap is toggled.

Milliseconds, six observations per group, nearest-rank P95 = maximum.

| CPU | mode | whole P50 old/new | whole P95 old/new | reconcile P50 old/new | A/A whole P50 |
|---|---|---:|---:|---:|---:|
|2|warm|214.286/185.049|349.566/221.987|177.376/152.319|222.955/229.104|
|2|sparse|348.767/234.878|422.363/433.156|293.802/182.454|244.731/264.046|
|2|broad|250.974/224.916|353.769/259.684|195.637/167.745|285.399/288.389|
|6|warm|173.264/159.296|450.336/319.300|134.092/120.192|291.585/280.013|
|6|sparse|184.061/178.711|204.017/198.270|141.759/136.367|268.149/210.010|
|6|broad|228.243/208.174|374.966/243.954|165.745/146.847|279.772/337.984|

28/36 AB/BA whole pairs faster. Controls and tails are noisy; the CPU2
sparse tail regresses. This is a real-file module test, not GUI timing.

## Isolated 100K shuffled-ID bookkeeping

A separate narrow ID-only SQLite table, same bundled SQLite and observed
table DDL; explicit private transaction for both arms, including staging
and enumerating missing IDs, excluding file/path lookup, actual deletion,
body/FTS work, commit, and GTK. 12 AB/BA and 12 AA per CPU and missing
count, 144 paired exact missing-ID vectors, 72/72 AB faster. Final
binary SHA256 93c6dc9bfee9cdfeedb237f51e0613a1dd92cbf8b087ea711e791baf84fa4a0f.
An earlier nontransactional pilot was discarded, because autocommit
did not match production. Corrected P50/P95 (ms):

|CPU|missing|P50 old/new|P95 old/new|
|---|---:|---:|---:|
|2|0|83.191/0.210|107.359/5.607|
|2|16|82.290/0.208|136.736/1.399|
|2|256|79.174/0.208|129.295/0.694|
|6|0|75.771/0.206|95.084/0.816|
|6|16|74.550/0.286|178.672/0.851|
|6|256|76.969/0.221|125.136/3.066|

Do not interpret the bookkeeping ratio as a full scan or app speedup.

40 release module tests passed, 13 ignored in the regular suite, strict
all-target Clippy and formatting passed, 96 Python fixture/receipt tests
passed. Dedicated native workflow builds exact revisions with Rust 1.92,
runs the two Rust regressions and uses the existing private X11 20K-note
warm/metadata-only sparse fixture, preserving exact result order,
clipboard body and stale-source rejection. Native result pending;
no local display or physical machine validation claimed.

Reproduce from a checkout in a new isolated directory:
```sh
bash docs/benchmarks/notes-observed-bitmap-20270101/prepare-probe.sh /tmp/notes-bitmap-probe
cd /tmp/notes-bitmap-probe/crates/probe
cargo test --locked --release --lib
cargo clippy --locked --all-targets -- -D warnings
taskset -c 2 cargo test --locked --release --lib -- --ignored --exact notes::notes_search::tests::benchmark_observed_bitmap --nocapture
JWM_NOTES_BITMAP_AA=1 taskset -c 2 cargo test --locked --release --lib -- --ignored --exact notes::notes_search::tests::benchmark_observed_bitmap --nocapture
taskset -c 2 cargo test --locked --release --lib -- --ignored --exact notes::notes_search::tests::benchmark_observed_bitmap_stage --nocapture
```
