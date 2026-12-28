# Music catalog deletion: index the child foreign key

Tested parent: `0eb1ca343e5cf6f8c9c4242379c605de618e2ee8`.
Publication parent: d09ee071be79ea89c910adc6d8fd9dae26e9ee9f (only independent Remote Wayland changes).

SQLite checks `queue_items.track_id REFERENCES tracks(id) ON DELETE CASCADE`
for each deleted track. Previously the child table had no index on that key.
A full queue (at most 512 entries) can therefore repeatedly be scanned even
when all queued songs belong to a different root. The index is created on a
fresh catalog, or for an existing nonempty bounded queue inside the already
required catalog deletion transaction. No populated catalog migration during
open, no new schema version, and no upgrade for an empty or externally enlarged
legacy queue. The original FTS triggers, foreign-key actions, scan validation,
root identity checks, rollback, cursor/session and playback rules are retained.
Only catalog rows are affected; source audio files are not deleted.

## Measurement

Actual locked Rust 1.92.0 release, bundled SQLite in jwm_music, CPU 2,
disposable copied WAL databases. A is the previous exact DELETE FROM roots
statement; B is the production Library::remove_root including its bounded
legacy index creation and commit. A/A repeats A. Both arms start from
the same checkpointed source with the index absent, and each new database is
removed after verifying final catalog, queue and FTS/foreign-key integrity.
Copy/setup/checks are outside the timed interval. Alternating AB/BA order,
10 pairs per scenario and control, first two warm, all samples retained in
raw.csv (including A/A). Queue contents are synthetic; no user files or
real desktop operations. The mixed queue has 16 surviving entries and 496
victims spread across the removed root; current item is a victim. The
all-retained queue has 512 duplicate entries for the other root and must
keep its exact paused 1.4s checkpoint, cursor ID, session epoch and order.
Empty legacy queues are a negative control.

The timed result is catalog deletion + commit, not file removal, scanning,
queue write latency, GTK display latency, or whole-application speed.
The initial exploratory trace (exploratory.csv) deleted mostly early queue
IDs and originally created the index even for empty old queues; it is not
the final comparison.

## Results

All 120 paired outcomes passed the exact receipt assertions. 48 measured
AB and 48 AA pairs after warmup; P95 is the maximum of eight observations.
Final benchmark release test binary SHA256
`9b99c001279f6385a1aae46b8ec3a79ded0f7cec4dd868eeda082f7b0a279d39`
(the subsequently strengthened scan checkpoint assertion does not affect
the benchmark or product code).

| Removed tracks | Queue size | All retained | A P50/P95 ms | B P50/P95 ms | AA P50 ms | B faster |
|---:|---:|---|---:|---:|---:|---:|
| 1000 | 512 | false | 23.917 / 26.657 | 7.536 / 11.513 | 26.178 → 22.905 | 8/8 |
| 10000 | 512 | false | 227.571 / 463.485 | 54.843 / 73.234 | 223.097 → 219.138 | 8/8 |
| 50000 | 512 | false | 1393.971 / 1470.122 | 290.617 / 355.481 | 1212.144 → 1235.095 | 8/8 |
| 10000 | 512 | true | 368.797 / 415.486 | 52.291 / 62.945 | 384.362 → 396.839 | 8/8 |
| 50000 | 512 | true | 1846.589 / 2129.068 | 253.479 / 320.412 | 2186.381 → 2148.147 | 8/8 |
| 50000 | 0 | false | 281.908 / 310.499 | 278.533 / 286.492 | 269.855 → 262.834 | 4/8 |

The populated-queue cases benefit consistently. The empty-queue control
is not a performance claim. A/A variability remains visible in raw data.
No concurrent writer or GUI latency was measured.

## Reproduce

```sh
cargo test --locked --release --manifest-path crates/jwm_music/Cargo.toml
cargo clippy --locked --manifest-path crates/jwm_music/Cargo.toml --all-targets -- -D warnings
cargo test --locked --release --manifest-path crates/jwm_music/Cargo.toml --lib search_performance::compare_queue_cascade_index -- --exact --ignored --nocapture --test-threads=1
```

GTK is not installed in the measurement environment; the regular native
content application workflow is a separate integration check.
