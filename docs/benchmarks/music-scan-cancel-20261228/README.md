# Cancel a Music scan inside SQLite, not just between statements

Tested parent: `25d05c333f2d267e768000e08b327be38791c6c6`.
Publication parent: d0b0389ecc6a73e47511e1d1cdebba0b548599d3 (independent launcher and workspace navigation changes).

The desktop worker previously checked the cancellation flag before and after
the main publication SQL. A cancellation mid-deletion waited for the entire
statement and rollback. The owned per-scan flag now also installs a bounded
SQLite progress callback (10,000 VM operations) on the owning connection.
The callback is removed before any remaining rollback or next job, including
on errors. The public synchronous borrowed API remains unchanged. The
original scan transaction, identity/conflict checks, FTS triggers, queue
foreign keys, limits and final cancellation check remain intact. A commit
that has already completed is not reported as cancelled. A SQLite busy
wait or an OS/codec call is not bounded by this VM callback.

Desktop requests now carry separate flags; a new or rejected scan cannot
clear the cancellation of a previously accepted scan. Cancel marks live
active and queued scan tokens, and completed/rejected requests are pruned
using weak references. No timeout, queue cap, or thread ownership changes.

## Measurement

Actual locked Rust 1.92.0 release, bundled SQLite, CPU 2, real scan entry
points including ffprobe preflight. Each independent fixture has an empty
registered root with 10K or 50K old catalog entries, a retained file in a
different root, two queued entries (retained current and one missing
victim), paused at 1.4s, and a legacy queue without the child index.
An SQLite update hook sets the same cancellation flag on the **first
actual track DELETE**. The hook counts subsequent callbacks.
A uses the former borrowed scan without a progress callback; B the new
owned scan. Both must return cancelled, preserve original committed tracks,
FTS and queue rows and checkpoint, expose no partial index migration, and
allow a distinct zero-timeout writer to save the original checkpoint.
The old cancellation flag remains set while a subsequent ordinary query
on the scanner succeeds; retry with a fresh flag publishes exact removal,
retains the original live queue identity and checkpoint, and leaves
retained file bytes unchanged.

Cancellation-to-return is measured from first track deletion to API return
including rollback. Scan-total includes preflight, staging and validation.
It is NOT physical mouse-to-status, normal uncancelled throughput,
or general whole-app speedup. No source media files are deleted.
8 alternating AB/BA and 8 AA pairs per size; first 2 pairs warm.
32 paired outcomes (64 arms), 12 measured AB and 12 AA. P95 nearest rank
is max of 6. All raw data retained. Release test binary SHA256
`d7d4f773523633e96da266940596a2fcc30c5bc38dcb2aaeb06a3e621c4cd209`
(before adding separate insert/weak-token regressions and equivalent callback lint formatting; measured scan
and cancellation code unchanged).

| Missing catalog rows | Delete callbacks A→B | Scan-total A P50/P95 ms | B P50/P95 ms | Cancel-to-return A P50/P95 ms | B P50/P95 ms | AA cancel P50 ms |
|---:|---:|---:|---:|---:|---:|---:|
| 10000 | 10000→195 | 134.039 / 140.247 | 96.505 / 111.622 | 34.571 / 37.053 | 0.962 / 1.451 | 31.475→28.731 |
| 50000 | 50000→195 | 515.670 / 585.819 | 163.676 / 177.633 | 305.468 / 376.915 | 1.052 / 2.579 | 191.353→187.294 |

A/A varies with runtime conditions; the main finding is the actual bounded
interruption (195 observed deletions before transactional rollback in each
B arm, rather than finishing all 10K or 50K), not a claimed 290x whole app.
The cancellation-to-return median of 50K improves 290x in this controlled
case; pre-cancellation staging and validation remain material.

A separate deterministic insert-publication test cancels on the first
actual track INSERT, requires interruption before all 1024 rows are
inserted, verifies zero committed tracks/FTS consistency and a fresh
transaction, then confirms exact retry with a different token.
A token lifecycle test covers two pending scans, cancel, 1000 dropped
requests and a new independent token. Local GTK/GStreamer development
packages are absent; desktop event wiring requires native CI and physical
input remains untested.

```sh
cargo test --locked --release --manifest-path crates/jwm_music/Cargo.toml
cargo clippy --locked --manifest-path crates/jwm_music/Cargo.toml --all-targets -- -D warnings
cargo test --locked --release --manifest-path crates/jwm_music/Cargo.toml \
  --lib search_performance::compare_scan_cancellation_latency -- --exact --ignored --nocapture --test-threads=1
```
