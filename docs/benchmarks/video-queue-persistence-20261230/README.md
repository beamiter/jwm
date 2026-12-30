# Video queue persistence: reuse SQLite insert preparation (2026-12-30)

Baseline: `5153106c8cbc3240fc5a29af5a5cbdd20505a56b`. The production
`ResumeStore::save_queue` still deletes and reinserts the complete ordered
bounded queue in the same transaction, with the same schema, bound bytes,
validation, DELETE journal and FULL synchronous settings. Only statement
preparation changes from N times to once for a nonempty queue; the empty
queue path still only deletes. No incremental write, skipped durability,
or queue-identity change.

Reproduction: use Rust 1.92.0 with the repository's locked Video crate:
```sh
cargo test --locked --release --manifest-path crates/jwm_video/Cargo.toml --lib
# On the same machine, run the opt-in benchmark pinned to each available CPU:
TMPDIR=/tmp taskset -c 2 cargo test --locked --release --manifest-path crates/jwm_video/Cargo.toml --lib matched_queue_write_benchmark -- --ignored --nocapture
# Repeat with an owned directory on the filesystem of interest and CPU 6.
```

Local measurement compiled the exact production resume.rs (including the
benchmark) as a reduced standalone Rust library with bundled rusqlite 0.43.0
and libc. All 12 resolved registry versions, source IDs and checksums matched
the full Video Cargo.lock. Official Rust 1.92.0 components were SHA256
verified. 7 tests passed (2 opt-in benchmarks ignored), including duplicate
and non-UTF8 paths, order, length limit, late invalid stamp, injected last
insert failure and reopen. Native GStreamer/GTK dependencies are absent;
this is not whole-app/physical input acceptance.

Each cell uses 40 paired groups: AB (old/new) or AA (old/old) interleaved in
balanced order, first four warm-up groups discarded, 18 per kind retained.
Each side times 16 transactions alternating two different ordered queues;
every committed queue read back and compared to its exact input outside
the timed interval. Original code is retained in a test-only reference.
Two distinct private SQLite databases per cell; both created with the
production open method. CPU affinity 2 or 6, same Dot cloud machine, tmpfs
/tmp and owned ext4 workspace (virtual storage), no physical device claim.
480 raw pairs, 432 retained, all 15,360 timed committed snapshots checked.
Reported units are microseconds per write averaged over each 16-write
group, not individual input-to-display samples. P95 nearest rank of 18
groups equals the maximum; AA indicates substantial scheduling/storage noise.

| Medium / CPU | Slots | Pair | A P50 µs | B P50 µs | A P95 µs | B P95 µs | B faster |
|---|---:|---|---:|---:|---:|---:|---:|
| ext4-cpu2 | 1 | AB | 8620.59 | 11032.86 | 46463.93 | 41138.19 | 9/18 |
| ext4-cpu2 | 1 | AA | 9751.80 | 7794.11 | 19370.24 | 21986.28 | 13/18 |
| ext4-cpu2 | 32 | AB | 9643.81 | 8776.31 | 21595.06 | 22327.46 | 11/18 |
| ext4-cpu2 | 32 | AA | 8683.66 | 8840.79 | 35675.36 | 19272.07 | 7/18 |
| ext4-cpu2 | 128 | AB | 6102.30 | 5961.02 | 21010.10 | 12410.38 | 11/18 |
| ext4-cpu2 | 128 | AA | 7254.60 | 8470.21 | 15560.66 | 25446.24 | 8/18 |
| ext4-cpu6 | 1 | AB | 6950.78 | 6875.96 | 20940.19 | 14710.28 | 11/18 |
| ext4-cpu6 | 1 | AA | 5544.23 | 7852.29 | 28195.70 | 12472.35 | 7/18 |
| ext4-cpu6 | 32 | AB | 6404.63 | 6023.62 | 20066.84 | 18945.83 | 7/18 |
| ext4-cpu6 | 32 | AA | 6105.32 | 5983.15 | 12185.96 | 20013.59 | 8/18 |
| ext4-cpu6 | 128 | AB | 7333.15 | 4791.75 | 26064.23 | 13489.68 | 14/18 |
| ext4-cpu6 | 128 | AA | 6895.43 | 6454.37 | 20603.57 | 13655.15 | 11/18 |
| tmpfs-cpu2 | 1 | AB | 48.21 | 43.68 | 205.22 | 131.71 | 10/18 |
| tmpfs-cpu2 | 1 | AA | 43.01 | 40.20 | 305.13 | 522.52 | 10/18 |
| tmpfs-cpu2 | 32 | AB | 187.30 | 101.11 | 1723.85 | 252.24 | 16/18 |
| tmpfs-cpu2 | 32 | AA | 159.07 | 189.81 | 509.21 | 403.40 | 6/18 |
| tmpfs-cpu2 | 128 | AB | 581.86 | 135.09 | 1253.34 | 222.92 | 18/18 |
| tmpfs-cpu2 | 128 | AA | 585.39 | 603.69 | 1621.67 | 1126.47 | 8/18 |
| tmpfs-cpu6 | 1 | AB | 35.86 | 36.89 | 203.93 | 256.67 | 9/18 |
| tmpfs-cpu6 | 1 | AA | 44.97 | 34.81 | 221.55 | 187.76 | 12/18 |
| tmpfs-cpu6 | 32 | AB | 222.71 | 50.08 | 466.23 | 341.46 | 16/18 |
| tmpfs-cpu6 | 32 | AA | 227.85 | 198.79 | 484.70 | 589.49 | 9/18 |
| tmpfs-cpu6 | 128 | AB | 685.50 | 126.38 | 2779.48 | 452.69 | 18/18 |
| tmpfs-cpu6 | 128 | AA | 680.46 | 518.55 | 1666.47 | 3074.99 | 12/18 |

The 128-slot tmpfs AB pairs are faster in all 36 retained groups (CPU2
581.86 → 135.09 µs, CPU6 685.50 → 126.38 µs median: ~4.3–5.4×).
The durable ext4 timings are dominated by commit/storage variability,
including AA and mixed small queues; do not infer a durable end-to-end
latency improvement or a whole-app speedup. The technical gain is avoiding
127 redundant SQL parses per full queue. A Python executemany guarded
upsert/delete-tail pilot showed inconsistent gains and would change write
semantics; it was not selected.

Native CI should run the new exact regression plus the existing Video
queue, source replacement, resume, playback and Notes reference gates.
