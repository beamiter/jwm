# Music cancellation while waiting for an existing SQLite writer

The native GTK content job on `1d2d53ff2553fc5a92401113525636cd6b108a15`
([run 52430456297](https://github.com/beamiter/jwm/actions/runs/52430456297))
failed before the application tests: rusqlite 0.43.0 does not implement
`FromSql` for `u64`. The newly introduced shared `busy_budget` helper
read `PRAGMA busy_timeout` into that unsupported type. SQLite stores a
nonnegative signed 32-bit number of milliseconds. The fix reads it
through checked `u32` conversion and losslessly widens to `u64` for
Duration. It does not alter the existing scan cancellation, publication,
or periodic checkpoint policies.

## Verification and timing

Tested base `749cda2fbf66ab0a89d7247eb1940b0915872dff`, verified Rust 1.92.0,
locked bundled SQLite, release build. Three new regressions:

- Exact busy-timeout round trips for 0, 1, 24, 25, 26, 250, 5000 and
  signed 32-bit maximum milliseconds.
- Actual independent WAL writer held during a zero-budget or 35 ms wait,
  cancellation with 5 s budget, and successful retry. The original
  writer remains active, data is unchanged on cancellation, and the
  exact timeout is restored on each exit. One local 5 s-budget control
  returned 73.074 ms after entry (cancel requested after 50 ms);
  this is not a general latency guarantee.
- Actual periodic playback checkpoint refusal under an independent
  writer, old queue ID/epoch/path/paused position preserved, then
  correct explicit retry and exact busy budget restored.

The separate ignored benchmark compares the original pre-slicing
`BEGIN IMMEDIATE` wait and current cancellable wait using the same
250 ms original timeout, same held writer, and cancellation flag after
50 ms. The old arm returns SQLITE_BUSY; the new arm returns the explicit
cancellation result. Neither begins a transaction or changes the
catalog while the writer is held. Both must leave the caller's budget
intact, then the original writer commits and a fresh scan succeeds.
This isolates cancellation-to-return while waiting for writer admission,
not entire scan throughput, actual user click, or native GTK.

12 AB and 12 AA alternating-order pairs, first two per group warmup
(excluded from summary), 48 actual observations, pinned CPU 2 shared
host, dependency downloads active. Nearest-rank P95 is the maximum of
10 measured pairs. All ten AB cancellation-to-return comparisons faster.
A/A control has no clear gain.

| Timing (ms) | Baseline P50/P95 | Current P50/P95 |
|---|---:|---:|
| AB entry → return |251.906/269.425|51.429/56.360|
| AB cancel → return |201.510/219.193|1.157/5.139|
| AA cancel → return |201.740/208.374|201.829/212.796|

The approximately 174× median gain is only this controlled wait
interval. It is not a whole-player or real desktop speedup. The
new compile fix makes the prior cancellable path executable; it does
not introduce the previous slicing optimization again.

Reproduce:

```sh
cargo test --locked --release --manifest-path crates/jwm_music/Cargo.toml -- --test-threads=1
cargo test --locked --release --manifest-path crates/jwm_music/Cargo.toml --lib --no-run
# Run the exact printed test binary pinned to one CPU, or:
taskset -c 2 cargo test --locked --release --manifest-path crates/jwm_music/Cargo.toml --lib benchmark_scan_busy_cancellation -- --ignored --nocapture --test-threads=1
```

32 release library tests passed, ten ignored benchmarks (the new one
was run explicitly), one independent CLI test passed, default
all-target Clippy passed. With 317 SHA-verified signed Debian trixie
development packages in a private sysroot, the same locked Rust 1.92
all-target Clippy with `--features gtk-app` also passed (GTK 4.18.6,
GStreamer 1.26.2). Native GTK content CI still needs to run; no display
or physical input was used for these tests.
