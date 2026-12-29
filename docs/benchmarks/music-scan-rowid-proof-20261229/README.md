# Music scan publication: exact integer-key positive witness

Baseline: `711d56518d03e44647c5402efdc9d46576eede75`.
The candidate keeps the complete original path/identity equality check as
the fallback. The private TEMP snapshot stores the original integer track ID
plus a unique path and identity. Equal counts and an exact path/identity
match for every current ID prove that the path/identity sets are equal even
though the ID itself is **not** part of the catalog equality rule.
If that proof is inconclusive, the original path-keyed comparison runs in
the same transaction. A count mismatch rejects immediately. Re-keying or
swapping IDs alone remains accepted, but a changed identity/path, count,
or root is rejected. No persistent schema, lock mode, source metadata or
symlink check, cancellation, FTS, insertion order, queue IDs, cursor,
checkpoint or publication semantics changed.

## Controlled paired measurements

Rust 1.101.0, locked bundled rusqlite 0.43.0, release, one logical CPU (2),
warm disposable files on tmpfs and a shared host. Two real SQLite
connections in the lock experiment, independent of any user library.
The fixture creates 100K tracks per root (200K total); paths are either
increasing with track ID or permuted. Each trial creates the private
snapshot outside the main writer lock. The foreground writer first
witnesses SQLITE_BUSY against the actual held immediate transaction,
then uses the original 5-second busy budget while the scan compares and
updates one metadata field and commits. The appended track is in the
surviving other root. Queue IDs are consecutive; every trial preserves
the original paused cursor/epoch/position. Each layout ends with an
exact FTS integrity check.
The test times the compare and synthetic one-field transaction, not an
entire production scan publication or an interactive GTK click.

[Raw lock CSV](lock-pairs.csv): 8 pairs per AB and AA group, discard
the first two as warmup; six samples per arm. P95 is nearest-rank (max).

| Path order | Metric | A P50/P95 ms | B P50/P95 ms |
|---|---|---:|---:|
| Permuted | Snapshot staging | 233.28/419.08 | 224.24/377.73 |
| Permuted | Exact validation | 204.04/255.15 | 29.44/45.15 |
| Permuted | Validation + publication | 204.19/255.28 | 29.58/45.28 |
| Permuted | Independent writer admission + append | 232.09/331.14 | 34.08/56.83 |
| Increasing | Snapshot staging | 48.81/69.48 | 77.41/161.79 |
| Increasing | Exact validation | 56.92/78.31 | 46.77/55.40 |
| Increasing | Validation + publication | 57.09/78.45 | 46.90/55.65 |
| Increasing | Independent writer admission + append | 67.07/80.72 | 55.55/78.89 |

Permuted writer median falls 6.81×; increasing order has a much smaller
writer gain and staging is slower. Busy retries, concurrency and scheduler
noise are included. Permuted A/A writer P50/P95 234.24/342.08 versus
205.41/432.51; increasing A/A 79.13/231.08 versus 80.41/107.47.
TEMP used pages increased 4,984,832 → 8,708,096 bytes for permuted and
5,185,536 → 8,806,400 for increasing; this is temporary SQLite page
space, not process RSS or permanent cache migration. Ambiguous ID
comparisons incur the old comparison; no conflict-path speedup claimed.

## Complete unchanged traversal, not media decoding

[Permuted creation](shuffled-scan-pairs.csv) and
[increasing creation](ordered-scan-pairs.csv): real 30K regular synthetic
files on tmpfs. First scan extracts deterministic stub metadata; each
measured second scan uses the actual product traversal, descriptor
identity, private staging, SQLite catalog validation and transaction.
Re-probing any unchanged file fails the test. Each run verifies all
30,000 complete rows unchanged, queue and paused checkpoint exactly
unchanged, and FTS integrity. No audio decoding, cold disk I/O, GTK or
physical input timing. 12 AB and 12 AA pairs; first two warmups excluded.
P95 is nearest-rank (max of 10).

| Creation order | Metric | A P50/P95 ms | B P50/P95 ms | B faster |
|---|---|---:|---:|---:|
| Permuted | Overall unchanged scan | 511.799/935.901 | 432.854/542.819 | 9/10 |
| Increasing | Overall unchanged scan | 347.749/514.559 | 334.574/553.992 | 5/10 |
| Permuted | A/A | 552.434/685.229 | 551.351/1031.954 | 4/10 |
| Increasing | A/A | 320.797/477.397 | 300.063/441.793 | 5/10 |

The permuted median decrease is ~15.4%, not a whole-app 6.81× gain.
Increasing creation order does **not** establish a stable speedup;
its P95 increased, and A/A tails are noisy. The intended gain is shorter
write-lock exposure, particularly when the catalog's physical row order
differs from path ordering. The [rejected alternate](rejected-format-pairs.csv)
compared numeric metadata fields directly and reused a formatted identity
buffer; wall median 524.148 → 520.309 ms, 7/10 faster, with noisy A/A.
It is not part of this patch. We retain all results rather than cherry
pick this route.

## Reproduce

Build both release test executables with the same toolchain and lock.
For the baseline only, append the `#[cfg(test)] mod scan_identity_pair`
module from the candidate's `crates/jwm_music/src/lib.rs` (stop before
`mod rowid_lock_pair`). It does not change baseline production functions.
Run `cargo test --locked --release --manifest-path crates/jwm_music/Cargo.toml --lib --no-run`
and use the printed executable, copying it before building the other arm.
`measure.py` creates a private temporary directory and marker; use
`--ordered` for the second workload.

```sh
python3 docs/benchmarks/music-scan-rowid-proof-20261229/measure.py BEFORE_TEST AFTER_TEST pairs.csv
python3 docs/benchmarks/music-scan-rowid-proof-20261229/measure.py BEFORE_TEST AFTER_TEST ordered.csv --ordered
fixture=$(mktemp -d)
JWM_ROWID_LOCK_FIXTURE="$fixture" taskset -c 2 AFTER_TEST --ignored --exact rowid_lock_pair::rowid_lock_pair --nocapture --test-threads=1
```

Actual binary SHA256 before/after in the first paired measurements:
`4c4b17ee94d4f9d5cb14afe3eb80078e1ba962be7eeeccbde10a391497d3d15d` /
`381d19b79334a97526c21e7e632f63e8fdc0be1e46909474f569af2fbe4d3ce0`.
Lock-benchmark executable:
`838bba08397013e012a645eecd0256385d6ce3dc22fd7e38648458ca3df89bba`.
The reproduction adds an owned-fixture marker/empty-directory
preflight outside the timing interval. New unit regression compares
both paths against the prior two-way EXCEPT oracle (including an ID
permutation). Native GTK acceptance remains separate.
