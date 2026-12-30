# Video playback history: single SQLite snapshot (2026-12-30)

Baseline: `88ea63609acb3382c74d9644af06613e0e0d3951`.
The production `ResumeStore::history` previously selected ordered paths,
then issued a separate joined state query for each path. The new single
ordered LEFT JOIN retains the same 128-entry limit, bytewise path tie-break,
position/pause/stamp/rate and legacy sequence witness. It also prevents
mixing state from different SQLite read snapshots or losing an entry between
the list query and its per-path query. No schema, journal, transaction,
checkpoint or open-version validation changes.

## Matched local evidence

Actual production resume.rs compiled in a reduced Rust 1.92.0 library
harness with bundled rusqlite 0.43.0 and libc; all 12 resolved registry
(name, version, source, checksum) identities match the original Video
Cargo.lock. Six tests passed, one benchmark ignored; new tests compare all
128 exact ordered fields (including non-UTF-8 paths, tied update sequence,
legacy rate invalidation, nonfinite position rejection), and read full
snapshots from an independent writer committing 64 changes on a private WAL
fixture. Product journal remains DELETE. This is not a GTK build.

Opt-in benchmark: `cargo test --release --locked --manifest-path crates/jwm_video/Cargo.toml --lib matched_history_read_benchmark -- --ignored --nocapture`.
Here the exact source was compiled as the reduced module above, then the
test executable was pinned separately to CPU 2 and CPU 6. Each pair contains
64 complete histories per side, including exact output comparisons and
destruction, on the same private real SQLite database with a warm cache.
AB = old/new, AA = old/old; alternating side order; first four pairs per
size excluded as warmup. Raw logs retained. Times below are ms per complete
history (elapsed/64), nearest-rank P95 across 18 retained AB pairs per cell.
AA controls are noisy; these are not GUI or physical display timings.

| CPU | records | Old P50 / P95 | New P50 / P95 | AB faster |
|---|---:|---:|---:|---:|
| 2 | 1 | 0.0290 / 1.2004 | 0.0148 / 0.0448 | 16/18 |
| 2 | 32 | 0.5183 / 2.2053 | 0.0416 / 0.1922 | 18/18 |
| 2 | 128 | 2.1665 / 3.3595 | 0.1721 / 0.3477 | 18/18 |
| 6 | 1 | 0.0287 / 0.0637 | 0.0149 / 0.0360 | 16/18 |
| 6 | 32 | 0.5845 / 1.0115 | 0.0440 / 0.1108 | 18/18 |
| 6 | 128 | 2.0934 / 4.4645 | 0.1810 / 0.4610 | 18/18 |

AA 128-row P50 CPU2 2.2865/2.9321, CPU6 2.0860/2.3647;
the direction and magnitude of the AB gain at 32 and 128 rows remain
distinct from the control. No stable whole-dialog gain is claimed:
GTK still has to construct and render the history buttons. The existing
native GTK queue/history test must still pass exact source, same-name
replacement refusal, paused state, and clean shutdown.
