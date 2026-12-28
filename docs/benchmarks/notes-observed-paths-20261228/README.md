# Notes incremental reconciliation: observed-path TEMP table

The per-reconciliation `observed` table stores only non-null path bytes,
never a rowid. SQLite's original rowid table maintained both the rowid
B-tree and a unique primary-key B-tree. `WITHOUT ROWID` stores the path
once. The table is transaction-local and discarded with the connection;
no persistent schema/version, migration, file identity, cancellation,
ordering, query, or source access policy is changed.

## Matched real backend measurement

* Baseline: the original DDL from 7be78d6; candidate: the new DDL.
  The same locked release test executable calls the actual Notes
  `indexed_with_observed_layout` reconciliation implementation, varying
  only this DDL. It uses the same directory and cache for both arms.
* AMD EPYC 9V74, CPU 0 affinity, Linux 6.18.64, Rust 1.92.0,
  Cargo.lock bundled SQLite, warm filesystem and SQLite cache. No other
  build was running during these four invocations.
* Each invocation creates its own 10,000-file synthetic UTF-8 notebook
  in a temporary directory, inserts the initial cache and alternates
  legacy/candidate order. The first two pairs of each invocation are
  included in the raw receipt but excluded from the statistics.
* Each arm must return the original 40 exact rows in order, including
  their opened-file versions, report 10,000 observed/reused and zero
  file-body reads, and complete without an index fallback.
* Timing is elapsed backend reconciliation through the committed,
  validated result, not GUI paint, keystroke latency, or full app
  startup. This is a small synthetic notebook, not any user's content.
  No separate A/A control; large outliers in the first legacy run
  are retained. P95 is nearest-rank and per-run samples are small.

| Independent fixture | Measured pairs | Candidate faster | Legacy P50/P95 ms | Candidate P50/P95 ms |
| --- | ---: | ---: | ---: | ---: |
| 1 | 12 | 12 | 52.356 / 219.535 | 47.412 / 64.955 |
| 2 | 12 | 10 | 53.861 / 64.669 | 49.326 / 68.629 |
| 3 | 12 | 11 | 47.806 / 56.282 | 45.495 / 63.533 |
| 4 | 12 | 10 | 50.072 / 55.117 | 46.070 / 56.981 |
| Pooled | 48 | 43 | 50.218 / 64.669 | 46.521 / 63.533 |

Every fixture's median improved, pooled median by 7.4%. The pooled
tail is essentially unchanged and three individual fixture tails
regressed; there is no established P95 speedup or whole-GUI claim.
The 56 pairs (112 actual reconciliation calls) are in [samples.csv](samples.csv).
The Rust test executable measured here had SHA-256
`781de830a67aac0e07d88ba233b55c2ead381266fe7eb63b356f4a278aa6e6e5`.

## Reproduce

```sh
cargo test --release --locked --manifest-path crates/jwm_apps/Cargo.toml \
  --lib notes::search::tests:: -- --test-threads=1
taskset -c 0 cargo test --release --locked --manifest-path crates/jwm_apps/Cargo.toml \
  --lib notes::search::tests::benchmark_observed_path_layout -- --ignored --nocapture --test-threads=1
```

18 Notes search regressions passed, four benchmarks ignored in the
normal suite. The explicitly run benchmark includes exact result
identity/ordering checks. The new deletion/replacement test verifies
the current and legacy layout return the same results and versions;
the existing reconciliation cancellation, corrupt-cache, and
provisional-result tests also run. Native GUI acceptance remains
separate.
