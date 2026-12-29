# Music catalog removal, writer contention and playback

The target is an interactive, consistent catalog while a folder is being
unregistered. All timings below are milliseconds. No source media is removed.
Run the commands from the repository root. [check.py](check.py) recomputes the
tables and exercises SQL boundaries on a disposable catalog.

## What remains after the queue FK index

The [original description](../music-queue-cascade-20261228/README.md) and
[raw CSV](../music-queue-cascade-20261228/raw.csv) match commit
[9f9f35e](https://github.com/beamiter/jwm/commit/9f9f35e5dc0fbffce2c7e666dce4939036d19ff3).
The release Rust measurement used fresh copies of a checkpointed WAL database
without the child index. A ran the old statement. B included the conditional
index creation, deletion and commit. There are 120 pair records, six workloads
times two comparisons times ten trials. Exclude trials 0 and 1 in each group.
P50 is the median and nearest-rank P95 is the largest of eight. Keep the
exploratory trace separate.

| 50,000 removed | A P50 / P95 | B P50 / P95 | Median of paired A minus B | B faster |
|---|---:|---:|---:|---:|
| All 512 retained | 1846.589 / 2129.068 | 253.479 / 320.412 | 1579.193 | 8/8 |
| 16 of 512 retained | 1393.971 / 1470.122 | 290.617 / 355.481 | 1073.462 | 8/8 |
| Empty legacy queue | 281.908 / 310.499 | 278.533 / 286.492 | 4.522 | 4/8 |

The all-retained P50 ratio is 7.285 and the decrease is 86.27%. All 512
entries point to **one surviving track**. A/A P50s were 2186.381 and
2148.147. The mixed and empty results are separate experiments. Subtracting
them cannot price a cursor update or isolate FTS. The 253.479 ms total
does not identify lock wait, FK lookup, B-tree updates, tokenization, WAL
sync or automatic checkpoint time individually.

After root lookup SQLite enumerates the root's tracks, maintains the path
and root indexes, checks the indexed child key per track, cascades victim
queue entries and runs the external-content FTS5 delete trigger. Removing the
current entry clears the cursor, increments the session epoch and removes the
playback checkpoint. The WAL writer remains exclusive through publication.
A reader can still see its previous snapshot. An independent queue writer
has to wait even when its track survives. The application playback checkpoint
is a row in queue_playback, separate from a SQLite WAL checkpoint.

Two subsequent changes already exist on master and must stay in the baseline.

* [Scan deletion plus enqueue](../music-scan-delete-writer-20261228/README.md)
  and [CSV](../music-scan-delete-writer-20261228/raw.csv) measured 511
  retained entries and an actual appended ID 512. With 50K removals, indexed
  scan publication P50/P95 was 305.438/392.260 and enqueue was
  331.583/434.132. Each has six measured samples. That publication starts
  with the lock held and includes validation. It differs from remove_root.
* [Scan cancellation](../music-scan-cancel-20261228/README.md) at
  [9f9e78d](https://github.com/beamiter/jwm/commit/9f9e78d03d596d151a39b5ae31040d040dbec68b)
  already has per-request tokens and a progress handler. Its 50K
  cancellation-to-return P50/P95 was 1.052/2.579 from the first actual
  track deletion. No part of that timing bounds a wait for the first write
  lock, ffprobe startup, UI response or audio output.

## Independent WAL diagnostics

[locks.jsonl](locks.jsonl) contains eight raw trials using Python 3.12.16
and SQLite 3.55.0, WAL, synchronous=2, wal_autocheckpoint=1000. This is a
SQL reproduction of the indexed trigger path on the 25d05c3 schema with
the index present. It uses synthetic flat roots, a pinned old reader, an
independent zero-timeout SQLITE_BUSY witness and then a blocking writer
with a five-second timeout. The second writer checks cursor, epoch and
database identities and advances a retained checkpoint from 1.4s paused to
1.5s playing, or rejects a deleted session. It does not open a file or run
the Rust player. The writer wait includes SQLite retry backoff. Rendezvous
time is recorded separately. Both FTS reads match the broad term catalog,
ranked by rank then path, with an exact top-50 oracle.

| Total / removed | Queue left | n | DELETE | COMMIT | Second writer wait | Old / new FTS |
|---|---:|---:|---:|---:|---:|---:|
| 100K / 50K | 512 | 3 | 187.077 | 6.435 | 229.112 | 55.802 / 33.233 |
| 100K / 50K | 16 | 3 | 201.077 | 6.164 | 229.209 | 68.837 / 32.333 |
| 800K / 100K | 512 | 1 | 411.479 | 34.747 | 529.926 | 481.883 / 617.090 |
| 1M / 100K | 512 | 1 | 409.751 | 19.213 | 429.460 | 532.177 / 577.314 |

Each column is the median when n=3 and a single observation otherwise.
No warmup, no tail estimate and no throughput trend inferred from the two
large points. In the 100K all-retained case DELETE accounted for
94.58–96.87% of preflight + DELETE + COMMIT on each sample. This is time
inside that statement, including all cascades and trigger work. It does
not establish an FTS percentage for the historical Rust run. Old and new
read times are different snapshots and different contention conditions.

## Bounded FTS strategy

[6a39485](https://github.com/beamiter/jwm/commit/6a3948557926268e725d9731e62ecd3e23564364)
keeps the original BEGIN IMMEDIATE and DELETE FROM roots. The
[schema check](../../../crates/jwm_music/src/rebuild_schema.sql) requires
the shipped root index, exact external-content FTS definition and all four
known trigger definitions with no additional main or TEMP triggers.
The [budget](../../../crates/jwm_music/src/rebuild_budget.sql) probes the
two index ranges around the victim root, stops at the 513th survivor and
checks at most 8192 victim index entries. The fast path requires at least
8192 victims, at most 512 surviving tracks and at most 2 MiB of surviving
indexed text in total. These are conservative eligibility limits chosen
for this patch. They are not measured crossover points or memory limits.
A legacy catalog without tracks_by_root stays on the old path.

On eligible libraries only, drop the exact tracks_ad trigger inside the
transaction, let SQLite cascade the original root delete with foreign keys
on, use [FTS5 rebuild](https://www.sqlite.org/fts5.html#the_rebuild_command)
on the remaining content, recreate the constant trigger and commit. Failure
rolls back DDL, tracks, queue, playback and FTS together. No stored SQL from
the database is executed as code by the application. Other connections
can see only a prior or a committed snapshot. SQLite may have to reprepare
statements across the schema change. No new permanent schema, index, global
FTS optimize, disabled constraints, reduced sync setting or partial commits.

[fts-pairs.jsonl](fts-pairs.jsonl) contains 48 alternating pairs, 96
independent database copies. Same Python and SQLite versions as above, one
writer, no GUI. A and B have both indexes. A uses the row trigger. B includes
the two production SQL guards, the conditional trigger change, rebuild and
commit. A/A reuses A. Two warmup pairs per comparison are recorded and
excluded. Nearest-rank P95 is the max of six. All arms check the exact
trigger definitions, ordered queue IDs and track references, identity,
cursor, epoch, checkpoint, FTS hits, external-content integrity and FKs.

| 50K removed, tracks left / queue left | A P50 / P95 | B P50 / P95 | AA P50s | B faster |
|---|---:|---:|---:|---:|
| 1 / 512 | 176.788 / 191.302 | 64.162 / 109.026 | 164.326 / 165.237 | 6/6 |
| 1 / 16 | 167.610 / 175.252 | 65.999 / 67.973 | 168.668 / 170.483 | 6/6 |
| 50K / 512, fallback | 189.720 / 227.637 | 188.823 / 196.007 | 187.219 / 188.546 | 3/6 |

For one surviving track and all queue entries retained the SQL median
decreased 63.7%. There is no consistent gain with 50K tracks left. The
paired difference captures a change of maintenance strategy, including the
cost of rebuilding and schema changes. Do not chain this ratio onto the
earlier Rust binary or claim a change in audio or input latency.

[fts-scale.jsonl](fts-scale.jsonl) repeats the same protocol on 48 more
pairs with 99,999 victims. The first two workloads contain 100,000 tracks
in total. The last one contains 199,998. Warmups and A/A are retained.

| 99,999 removed, tracks left / queue left | A P50 / P95 | B P50 / P95 | AA P50s | B faster |
|---|---:|---:|---:|---:|
| 1 / 512 | 406.395 / 530.981 | 139.008 / 152.103 | 390.671 / 383.786 | 6/6 |
| 1 / 16 | 373.837 / 420.792 | 134.452 / 157.944 | 426.702 / 375.189 | 6/6 |
| 99,999 / 512, fallback | 390.740 / 495.577 | 384.964 / 412.769 | 389.488 / 384.793 | 3/6 |

The checked SQL contracts ran on SQLite 3.46.1 and 3.55.0. They include
8191/8192 victims, 512/513 survivors across both index ranges, oversized
text, missing root index, extra and TEMP triggers, a missing delete trigger,
an identical and a changed checkpoint observed across two connections, a
real abort at the session epoch limit after dropping the trigger, and a
reader held through commit. An FTS5 integrity-check with rank=1 also
checks the external content. The Rust fixture separately checks that the
restored trigger works on the next deletion.

## Contention, cancellation and playback

* Staged successful replacements now count toward exact prior path coverage.
  The existing uniqueness constraints on scan_prior and scan_seen, followed
  by catalog revalidation, prove that the full anti-join DELETE is redundant
  when unchanged + successfully replaced equals the original count. Changed
  identities still upsert. Rejected probes and additions do not count as
  replacements. No change to the existing private TEMP batching or the
  read-only validation of an unchanged root.
* The scanner polls the existing cancel flag during ffprobe preflight,
  kills and reaps the child on cancellation, and retries only BEGIN IMMEDIATE
  in slices of at most 25 ms against the original busy deadline. Once admitted
  it rechecks cancellation and root/catalog identity before publishing. The
  token and SQL progress callback already on master remain authoritative.
  A 25 ms busy slice is not a bound on OS scheduling, metadata IO or rollback.
  A pending final save now also cancels outstanding scans on close.
* A periodic playback sample tries the writer with no busy sleep. If busy,
  the next tick samples current state. The worker does not replay an obsolete
  position after a stall. An identical UPSERT makes no row change after
  cursor, epoch and opened-file validation, avoiding needless search revision
  invalidation. No relaxation of data_version or total_changes checks.
  A crash during sustained contention can leave an older saved position.
  The final save still uses the full five-second budget and the same FIFO
  as gapless commit. An uncommitted handover cannot infer a new epoch.
  The final save can still time out and must report failure. Explicit queue
  edits and automatic next still serialize as writers.
* The existing pinned source can keep playing independently of catalog IO.
  A removed or replaced entry cannot authorize a fresh open or a stale
  checkpoint. A gapless validation that cannot prove both files and the
  session must keep the existing fallback. There is no measured claim here
  about underruns, transport continuity or audible gaps.

## Reproduction and native acceptance

The reproduction scripts create disposable databases. Do not point them at
a personal catalog. The locks harness intentionally models the indexed
row-trigger baseline and blocking writer across all scales. The FTS pair
harness runs both strategies without a competing writer. The Python fixtures
read schema and checkpoint SQL from the Music crate. The captured blocking
writer samples used the original UPSERT, which always changes the position
in retained cases. The new identical-value guard has no effect on that change.

```sh
d=docs/benchmarks/music-catalog-scale-20261229
python3 "$d/check.py"
python3 scripts/bench-music-catalog-locks.py --trials 3
python3 scripts/bench-music-catalog-locks.py --trials 3 --mixed
python3 scripts/bench-music-catalog-locks.py --tracks 800000 --remove 100000
python3 scripts/bench-music-catalog-locks.py --tracks 1000000 --remove 100000 --oversize-sql
python3 scripts/bench-music-fts-removal.py
python3 scripts/bench-music-fts-removal.py --remove 99999

export RUSTUP_TOOLCHAIN=1.92.0
manifest=crates/jwm_music/Cargo.toml
cargo fmt --manifest-path "$manifest" -- --check
cargo clippy --locked --manifest-path "$manifest" --all-targets --features gtk-app -- -D warnings
cargo test --locked --release --manifest-path "$manifest"
cargo test --locked --release --manifest-path "$manifest" --lib search_performance::compare_indexed_root_fts \
  -- --exact --ignored --nocapture --test-threads=1
```

The Rust FTS comparison preinstalls both indexes for both arms, selects
the original trigger strategy or production remove_root and verifies the
same receipt in every arm including the small and empty-queue controls.
The historical compare_queue_cascade_index benchmark keeps the FTS strategy
fixed so it continues to isolate the FK index. Use the original commit
for an exact historical binary.

[Native workflow](../../../.github/workflows/music-catalog-gtk.yml) and
[driver](../../../scripts/test-music-catalog-gtk.py) use a private X11
display and session bus. The application is the actual GTK binary built
with GStreamer. A real silent WAV is queued 512 times. The other catalog
rows are synthetic. No synthetic write hold or edit delay is added to the
application. CI runs 100K debug trials in both layouts and a separate
release Rust benchmark. For matched release runs use the following setup.

```sh
set -eu
export CARGO_TARGET_DIR="$PWD/target/content-media"
cargo build --locked --release --manifest-path crates/jwm_music/Cargo.toml --features gtk-app
out=$(mktemp -d)
for tracks in 100000 1000000; do
  for layout in near-empty balanced; do
    G_DEBUG=fatal-criticals dbus-run-session -- xvfb-run -a /usr/bin/python3 \
      scripts/test-music-catalog-gtk.py --bin-dir "$CARGO_TARGET_DIR/release" \
      --tracks "$tracks" --layout "$layout" --receipt "$out/$tracks-$layout.json"
  done
done
dbus-run-session -- xvfb-run -a /usr/bin/python3 crates/jwm_music/tests/gtk-unchanged-scan.py \
  --bin-dir "$CARGO_TARGET_DIR/release" --metadata-scan --tracks 100000
```

1. Require ownership of the MPRIS name by the launched PID and the exact
   queued URI, visible current marker, cursor, epoch and advancing playback.
   Invoke Remove folder through GTK. A second connection must receive BUSY
   and gain the writer only after the root disappears. Its observation is
   SQL contention, not an actual enqueue.
2. During the write, edit the real search entry. Require the victim-only
   hit to be selected, showing and sensitive while another fresh reader
   still sees the root. After publication the old query must be empty and
   a retained hit actionable. Keep missed overlaps as failed, explicitly
   invalid receipts. Record every failed or timed-out trial. Do not silently
   retry or substitute an artificial lock for natural overlap.
3. Require the same track ID and nondecreasing MPRIS positions, including
   progress during overlap. Require all ordered queue IDs and file identities,
   the same session, a later persisted position, graceful close, paused
   reopen and position within 300 ms of the close receipt. A showing AT-SPI
   result is not a GTK after-paint timestamp. MPRIS cannot prove PCM output.
4. For latency qualification use same-run A/B and A/A, alternating order,
   two warmups and at least 30 measured pairs per backend and layout. Keep
   hardware, renderer, cache policy, display size, build profile, revision,
   lock witness and all raw timestamps. Evaluate missed-overlap rates before
   comparing conditional medians and P95. Fail on any identity, integrity
   or stale-result error. Block a performance claim if the change is within
   A/A variation or moves delay into playback, memory or WAL growth.
5. Follow up on nested Wayland and a physical output device. Instrument
   query generation through the first matching frame clock after-paint,
   main-loop gaps and input-to-transport acknowledgement. For non-silent
   PCM use a deterministic generated test signal, capture sink buffer PTS,
   discontinuity flags, sample counts, QoS and device XRUN counters. Require
   no unexpected lost samples, gapless double advance or wrong-session save.
   Repeat current-victim, duplicate-path re-add, replacement, queue clear,
   concurrent next, close during handover and cancel while waiting for a
   writer. These additional measurements are proposed, not recorded here.

## Scaling limits and next decision

The scanner still accepts at most eight non-overlapping roots and visits
100,000 entries per root, counting directories and non-audio files. 800K is
an ideal flat upper bound. The 1M cases explicitly exceed scanner budgets
and qualify SQL or synthetic catalog loads only. Increasing the number alone
would also increase staging, fsync and cancellation risk.

For a supported million-track import, first add an explicit opt-in budget
with separate limits on entries, staged bytes, free disk and probe work.
Stage bounded batches under a private scan generation. Publish only after
rechecking the root lease, prior identities and complete traversal. If a
large **partial** removal still monopolizes the writer, prototype a durable
retired generation and bounded cleanup transactions. In the same logical
retirement commit remove all matching queue IDs, invalidate a victim cursor
once and preserve any surviving checkpoint. All readers, FTS ranking,
enqueue, navigation and open paths must exclude retired rows immediately.
Use immutable generation keys for deletion and re-add, prevent stale
workers from touching new paths and make cleanup restartable. Reject the
design until it preserves exact ranking including corpus statistics,
path uniqueness, crash recovery and the old-client contract. Splitting
today's live DELETE into separate commits would expose partial state.

For broad FTS reads, profile tokenizer, rank, tie sort, row materialization,
cache misses after actual playback writes and GTK publication separately.
Test rare terms, ties, CJK, deep paths, and broad-to-rare supersession.
Keep ORDER BY rank,path and the current generation fence. Do not truncate
candidates before tie resolution. Record WAL bytes, passive checkpoint
progress, peak RSS and TEMP use alongside end-to-end writer and reader
times before changing checkpoint policy.
