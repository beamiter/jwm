# Reject a proven Music catalog conflict without a second path scan

Baseline product source: 40f9f6e10013ba24eda7d1727b649b490cb5302e
(`crates/jwm_music/src/lib.rs` blob 3ea1559a194527ec17701db052a0db6e3820e50e).
The prior positive rowid proof is unchanged in meaning. A first mismatching
ID row with the same unique path and a different non-null identity constitutes
a sufficient negative proof. If the path differs or the ID is absent, the
result is ambiguous and invokes the original same-snapshot path comparison.
Metadata-only changes and ID-only rekeys are still allowed; a rekey plus an
identity change is rejected. Counts, root identity, cancellation, queue,
persistent schema, FTS and transaction boundaries are unchanged.

## Measurements (isolated Dot Linux, official Rust 1.101.0, locked rusqlite 0.43.0)

The actual release test builds the product library, SQLite and its normal
schema. In each layout a synthetic 100,000-track target root and 100,000
unrelated tracks are seeded; path order is either increasing with ID or a
permutation. An identity-only conflict is inserted at ID 1, 50,000 or
100,000. Controls are identical snapshots and ID-only rekeys. Every arm
checks the original answers. The WAL comparison takes an immediate
transaction, confirms a genuine SQLITE_BUSY from a second connection, lets
that connection attempt a real queue append, checks validation and rolls
back the validation transaction. The benchmark deliberately holds a writer
even for the equal and rekey controls: it isolates validation/lock exposure,
not the real no-op scan's read transaction. Same paused queue ID, epoch and
position remain unchanged across all trials; each append has the correct
next ID, and FTS integrity passes. This is not GUI or a whole scan benchmark.

The two initial WAL rounds used 8 AB and 8 AA pairs per layout/case,
dropping 2 warmups (320 observations each). Final WAL round uses the same
8+8 except equal snapshots get 24+24, dropping 2 (448 observations).
CPU-only pilot and final round use 24+24 pairs per layout/case, dropping 4
warmups (576 observations each). Pilot CPU used the restored synthetic WAL
fixture; the final CPU-only test seeds a separate fresh empty fixture.
Final WAL and final CPU both used taskset CPUs 2,3. The initial WAL ran
unpinned; second WAL used CPUs 2,3; pilot CPU unpinned. The candidate query
was identical in all rounds; final test-only refactor shares fixture and
baseline and increases equal-snapshot sample size. All raw samples, including
warmups and AA controls, are retained. CPU time is current thread time,
not end-to-end GUI latency. P95 is nearest rank; for six measured samples
it is the maximum. This is a shared machine, so tail noise is substantial.

Final release benchmark binary SHA256:
8da54bb7f22a73c0963e7fcbaec09ea96e2f5b93a3957b09aa99eff6dc6aa114.
Candidate source blob: 0e29e5382dea5ecd8d68ab816d050d923fafa0a4.

| final WAL case | validation P50/P95 ms old → new | queued writer P50/P95 ms old → new |
|---|---:|---:|
| ordered early conflict | 12.19/14.90 → 6.39/8.39 | 18.82/20.02 → 8.95/9.67 |
| ordered late conflict | 112.84/226.08 → 37.43/60.96 | 126.29/243.98 → 54.22/82.97 |
| permuted mid conflict | 112.86/221.53 → 22.19/26.87 | 130.88/244.48 → 33.78/34.66 |
| permuted late conflict | 274.38/374.79 → 35.78/47.37 | 331.33/432.58 → 44.37/55.47 |
| ordered equal | 45.46/81.06 → 38.93/83.51 | 55.41/106.26 → 54.85/90.24 |
| permuted equal | 47.64/118.67 → 53.11/151.34 | 56.30/133.66 → 70.94/189.80 |

All six permuted late-conflict pairs were faster in each of the three WAL
rounds; final late-conflict queue admission median ~7.47x faster. Both
CPU-only rounds show all 20 late-conflict pairs faster in each layout.
Final CPU late P50/P95: ordered 107.19/171.85 → 35.45/52.04 ms, permuted
212.21/350.89 → 32.69/44.41 ms. Equal and rekey controls vary across rounds;
no stable improvement claimed. In particular the final permuted equal
writer median and tail are worse, while its AA control goes the other way.
CPU-only final equal medians are ordered 37.30→35.78 and permuted
36.50→37.63 ms, with mixed tails, and final rekey medians are 113.28→114.49
and 240.65→237.02 ms. A separate Python SQLite 3.55 diagnostic observed
the same query plan and approximately 1.9M VM operations for both equal
queries, not a product timing. We adopt the conflict-specific negative
proof, not a general speedup or guarantee against normal-path latency
regression. The equal/rekey controls should remain in future comparisons.

Local: 36 library + 1 CLI tests passed (14 ignored on ordinary run;
two new ignored benchmarks explicitly passed), strict all-target default
feature Clippy and rustfmt passed. No GTK installed locally. Native
queue input during a conflict has not been measured; do not substitute
the prior native preflight/metadata controls or the existing native
result-publication comparison for this experiment.

## Reproduce final rounds

Run from the checkout, with a new empty private fixture for each command
and sufficient local disk. The tests create and mutate only the fixture;
do not point them at an existing library.

```sh
wal=$(mktemp -d)
cpu=$(mktemp -d)
JWM_ROWID_CONFLICT_FIXTURE="$wal" cargo test --locked --release \
  --manifest-path crates/jwm_music/Cargo.toml --lib rowid_conflict_pair \
  -- --ignored --nocapture --test-threads=1 | tee wal.log
JWM_ROWID_CONFLICT_FIXTURE="$cpu" cargo test --locked --release \
  --manifest-path crates/jwm_music/Cargo.toml --lib rowid_conflict_cpu_control \
  -- --ignored --nocapture --test-threads=1 | tee cpu.log
python3 docs/benchmarks/music-scan-conflict-proof-20261229/summarize.py WAL3 wal.log wal.csv
python3 docs/benchmarks/music-scan-conflict-proof-20261229/summarize.py CPU2 cpu.log cpu.csv
```

`summary.txt` is all original pairs summarized per round, with
P50/P95 and candidate-faster count for each column. AA is two baseline arms.
