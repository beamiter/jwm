# Music compact private scan confirmations — 2026-12-30

Baseline `e1337b8539216ffac8b6874d07557c1ca593c3c4`.
This targets the duplicate private path/identity staging for unchanged
tracks, not the main catalog, media decoder, or native display.

In the connection-local TEMP transaction, an integer primary key records
a successful observation of an original snapshot row. Unchanged paths no
longer duplicate their path and identity in scan_seen. Successfully
re-probed original paths use that same unique marker, preserving failure
on duplicate visits even across the unchanged/changed branches. New and
changed metadata remain in the original relative visit order in scan_seen.
Rejected probes are never marked. No prior snapshot ID participates in
main-catalog deletion; sparse missing paths are selected from the private
snapshot and resolved against currently validated paths. The original
1–256 missing-path admission/count gate remains. For broad removals,
rehydrate exactly the original seen path set before acquiring the main
writer, retaining the old path-based deletion and metadata publication.
An interrupted private staging transaction does not publish or advance
queue state. The next scan resets all three private tables.

No persistent-schema, source open/stat/re-observation, FTS trigger,
queue-ID, paused-checkpoint, writer deadline, or cancellation gate changes.
The original sparse row-ID churn fixture and its two ignored timing
fixtures retain their old path-set comparator; the added private markers
represent the very same set on the current candidate. New tests cover
duplicate markers, current-ID churn, 500 broad removals, a real 4,200-file
mixed 301-removal/rejected-probe/new-file retry, changed-ID and new-ID order,
queue checkpoint and FTS integrity. Full local reduced crate: 43 passed,
18 ignored (the exact optional GTK/GStreamer features were not available).
Actual Rust 1.92.0 release, all 23 resolved registry version/checksum
identities matched the production Music Cargo.lock. The reduced manifest
used the production rusqlite=0.43.0, default-features=false,
bundled/hooks features, serde/serde_json and libc.

## Actual locked Rust + SQLite + filesystem paired scans

The original ignored scan_identity_pair test still defaults to exactly
30,000 owned fixture files. It also accepts an explicit 100,000 count,
the existing traversal limit. It verifies every catalog field, queue
snapshot, paused checkpoint, exact scan counters, no re-probe on the
measured unchanged scan, and FTS integrity. For 100K the baseline used
only the identical test-only count/occupied-page instrumentation in
baseline-test-only.patch. Build both separately with the same Rust 1.92
release configuration and exact registry identities. The fixture is a
fresh private directory with marker .jwm-scan-benchmark containing
"owned synthetic scan fixture\n", a music/ directory containing exactly
30,000 or 100,000 empty generated .wav files, and a private catalog created
by the test. Initial metadata is synthetic; the measured scan performs
real filesystem metadata and actual SQLite work, no media decode.

    JWM_SCAN_PAIR_FIXTURE=/path/to/owned/fixture \
    JWM_SCAN_PAIR_COUNT=100000 \
    cargo test --manifest-path crates/jwm_music/Cargo.toml --locked --release \
      --lib scan_identity_pair -- --ignored --nocapture --test-threads=1

Use exactly the same fixture/catalog for both revisions, seed before timing,
alternate AB/BA/AA/AA pairs on CPU 2 and CPU 6, and discard pairs 0–3 in
each no-op group. Timing SCAN_IDENTITY_PAIR excludes the initial scan and
after-timing catalog/queue/FTS verification. SCAN_TEMP_OCCUPIED is
(page_count - freelist_count) × page_size for the private TEMP schema after
the timed scan, **not peak RSS**, heap, or disk usage. The actual
100K test executable SHA256 values are recorded here:
baseline 74582846064fabb6a61a7d363f06bcd6313581df551e3b56d0214e293d74aea9;
candidate dfdfe64f52905ee451c33477fc42a926ed20c075a905020c1466ccb0baa9c9cd.
Separate 30K binaries: baseline
3526c77d3ebec778356b9a5130641b2cbfec95660a569dc967728dd406d6dc7d;
candidate 36953c9514d169eca6f2d21f1a1b726e9e33d922e6ec8cfbdac8a2ac76f61b2c.

All 64 30K and 48 100K scans passed the exact oracle. Every 100K
baseline observation occupied 43,245,568 bytes; every candidate occupied
22,278,144 bytes: **19.996 MiB fewer occupied private SQLite pages
(48.48% lower)**. The actual process peak RSS is not measured here.
Retained no-op AB and A/A medians (ms; CPU affinity but not isolated CPUs):

| workload | CPU | AB old → new | A/A first → second | AB faster |
|---|---:|---:|---:|---:|
| 30K | 2 | 303.355 → 272.918 | 290.469 → 322.773 | 3/6 |
| 30K | 6 | 335.402 → 256.171 | 324.663 → 265.558 | 4/6 |
| 100K | 2 | 1034.230 → 1043.827 | 999.489 → 991.995 | 3/4 |
| 100K | 6 | 1010.574 → 815.108 | 1071.712 → 1233.140 | 3/4 |

Timing variability and the A/A controls rule out a stable end-to-end
latency gain claim. Four or six retained AB pairs per group are not
enough for a reliable P95. The stable result is the occupied-page reduction.

## Actual broad-removal fallback, no UI

The 100K fixture was reused only after the unchanged matrix completed.
An owned seed catalog was checkpointed, copied before every individual
trial, and the same synthetic files (excluding the queued track) were
removed once per workload: first 300, then a total of 50,000. Each trial
ran the actual Release jwm-music-library scan entry point, not the synthetic
probe callback; all remaining files were unchanged so no decoding was
necessary. After process exit, every retained row and all queue,
queue_state, queue_playback fields were compared with the original exact
catalog minus precisely the deleted paths, and FTS integrity checked.
All 64 actual CLI trials passed. Raw broad receipts include AB/BA/AA/AA
order, four AB and four AA pairs per group without exclusions.
Process wall time includes Library open and full scan/commit, not DB
copy or after-timing verification. CLI SHA256 baseline
be5416a7bb9407d2bd028e12182bbc618f4bbce4307f26e19ff12984623c7c54;
candidate a65d21b665158112b2a0f7c7d7b3e0ccadc4679925025a714936a37820f9179d.

| removed | CPU | AB old → new (ms) | A/A first → second (ms) |
|---|---:|---:|---:|
| 300 | 2 | 1411.551 → 1407.747 | 1194.767 → 1228.464 |
| 300 | 6 | 1304.639 → 1283.694 | 1186.553 → 1460.250 |
| 50,000 | 2 | 1194.152 → 1060.424 | 1264.047 → 1175.488 |
| 50,000 | 6 | 1265.157 → 1137.105 | 1165.568 → 1094.823 |

Each broad AB group is only 2/4 faster. No stable broad-deletion latency
claim, and the broad fallback may re-materialize the original seen rows,
so the unchanged TEMP page reduction does not apply to that fallback.
This is neither a whole-app speedup nor GTK/physical desktop acceptance.
Keep the original native scan, cancellation, retained queue, playback,
and subsequent correct actionable result checks intact.
