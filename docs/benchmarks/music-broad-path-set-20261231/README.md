# Music broad-removal private path set (2026-12-31 local)

Base: `ebac16d0a57f660f723699df0844f9b68c2641af` (Music source SHA-256
`30154af920cf9c750b92efc1c4adba65e30a8fb7aec4707a3af94ff37cd60a07`).
Candidate source SHA-256 `baacaaac17b75033c2f78c049be8121bf5d2330da6e2ddcd22e58a1f717655c5`.
Both use the shipped Music Cargo.lock SHA-256
`ff174397b3d4e0a7b0f09b331233bcdd1644eec968d58df056ed56ca7e7ded1e`,
Rust 1.92.0, release mode, bundled SQLite, without GTK or audio features.

The broad fallback restores a path-only membership set in a connection-private
WITHOUT ROWID TEMP table, rather than copying unchanged paths and identities
into scan_seen. The publication still deletes by exact path under the existing
catalog identity, writer, cancellation and transaction checks. Changed/new
staging row order and the small missing-path branch are unchanged.

## Real product-path results

100,000 synthetic file identities seeded via the existing scan_identity_pair
fixture (injected metadata probe, no audio decoding). Identical copies of that
catalog are used with the real library CLI for each timed scan. CPU affinity
2 and 6, 8 pairs per group, 4 AB/BA and 4 AA; 96 total runs. Every row and ID,
queue item, paused checkpoint, queue state, removal count, and FTS integrity
check matched exactly. The queued source was preserved.

| Removed | CPU | Baseline median ms | Candidate median ms | Baseline AA median absolute difference ms |
|---:|---:|---:|---:|---:|
| 0 | 2 | 1380.627 | 1253.862 | 404.783 |
| 0 | 6 | 1143.697 | 1140.989 | 239.820 |
| 257 | 2 | 2197.047 | 1680.507 | 213.971 |
| 257 | 6 | 1855.635 | 1898.916 | 321.281 |
| 20000 | 2 | 2081.943 | 2075.495 | 43.354 |
| 20000 | 6 | 2152.435 | 2000.760 | 422.057 |

The separate appended test calls the actual scan_with_probe path with the
same original catalog and 20,000 removed files. Eight AB/BA pairs (16 scans),
each verifies exact tracks, IDs/order, queue, paused checkpoint and FTS.
Occupied TEMP bytes = (page_count - freelist_count) * page_size after scan:
**33,554,432 -> 23,703,552 bytes (32.000 -> 22.605 MiB, -29.36%)** in every
pair. This is occupied SQLite TEMP pages, not peak RSS, allocated pages or
whole-app memory. CPU2 median scan time 2093.136 -> 1810.944 ms; CPU6
2002.968 -> 1871.925 ms. The small-sample CLI timings above and AA variation
do not establish a stable end-to-end latency improvement. The system SQLite
pilot is a separate SQL-only experiment, not the shipped benchmark or writer
contention measurement. No GTK, audio playback or physical device acceptance.

## Reproduction

Only in fresh private scratch directories. Preserve the source SHA/lock for
both arms. Build each arm with `cargo build --locked --release --bin
jwm-music-library` from crates/jwm_music and copy the executable to
`/tmp/music-broad-bins/{baseline,candidate}-cli`. Create the owned fixture:

```python
from pathlib import Path
import random
base = Path('/tmp/music-broad-path-fixture')
base.mkdir()  # fail if already exists
(base / '.jwm-scan-benchmark').write_bytes(b'owned synthetic scan fixture\n')
root = base / 'music'
root.mkdir()
order = list(range(100000))
random.Random(372).shuffle(order)
for i in order:
    (root / f'track-{i:06}.wav').write_bytes(b'owned fixture')
```

Seed once with the existing test in the candidate checkout:
`JWM_SCAN_PAIR_FIXTURE=/tmp/music-broad-path-fixture JWM_SCAN_PAIR_COUNT=100000
cargo test --locked --release --lib scan_identity_pair -- --ignored --nocapture`.
Run paired-cli.py before the page probe; it progressively removes owned
synthetic files, preserving the queued source and the original database.
For each arm append broad-pages-test.rs to an otherwise exact temporary lib.rs,
build `cargo test --locked --release --lib --no-run`, copy the resulting
test binary as `/tmp/music-broad-bins/{baseline,candidate}-pages`; run
paired-pages.py against the final 80,000 remaining files. These test-only
instrumented binaries are not shipping code. Both real-product fixtures
are checked by the scripts, which assume Linux CPUs 2 and 6 are available.
Run the existing lib suite separately: 43 passed, 18 ignored.
