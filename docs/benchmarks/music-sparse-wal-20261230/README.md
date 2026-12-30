# Music sparse deletion: concurrent WAL queue admission

Parent 89861a6ac97f98f47d56de567b60b0a0f3acfce6; production sparse-path
change already in 87c5812. This batch adds an opt-in receipt, no product
change. The same actual Rust library / bundled SQLite (rusqlite 0.43.0)
runs both arms with original or optimized DELETE. Official Rust 1.92.0
components verified; 23 registry name/version/source/checksum identities
match the Music lock. Headless library test 39 passed, 17 ignored.

100,000 synthetic tracks, one real retained fixture file, 511 existing
queue entries, identity-bound paused checkpoint. An independent real
Library connection first attempts actual enqueue with zero busy budget;
the SQLITE_BUSY witness must be observed before beginning the timed
catalog validation + delete + commit. It then retries the same enqueue
with a bounded five-second budget. No scheduler-sleep inference of lock
overlap. Candidate TEMP construction occurs before scan writer admission.
The receipt measures first enqueue attempt through successful commit,
and the scan writer segment after the BUSY witness through commit, not
full scanning, GUI latency, audio or display. The forced first failed
attempt is test instrumentation, not a changed product retry policy.

Each arm checks exact removed IDs, count and FTS result count, all 511
original queue IDs/order, appended source/identity, all unchanged
identities, cursor, session epoch, pause position/state. The deleted
catalog rows and new queue row are restored outside timing. Each CPU
and deletion count runs 12 ABBA/AA pairs, first four warmup, four AB and
four AA retained. 72 pairs passed, 23/24 retained AB enqueue waits faster.
Four samples per cell means nearest-rank P95 is max; A/A is noisy.

| CPU | removed | queue admission P50/max ms before → after | writer P50 ms before → after | additional private stage P50 ms |
|---|---:|---:|---:|---:|
|2|1|79.660/83.173 → 33.900/55.173|70.487 → 28.462|33.447|
|2|16|105.319/131.382 → 58.708/82.657|90.112 → 45.998|38.986|
|2|256|96.062/185.774 → 55.738/81.849|83.679 → 44.881|58.045|
|6|1|106.185/234.233 → 55.797/56.415|85.911 → 51.307|40.008|
|6|16|105.681/106.140 → 69.357/104.989|86.416 → 49.896|35.996|
|6|256|122.552/180.209 → 68.030/80.511|114.925 → 47.056|35.634|

Extra staging cost and full-scan latency are not implied by this
experiment. Original catalog/identity proof remains in the timed
writer, and still consumes substantial time. No physical input or
native GTK claim; 87c5812 native 100K no-op/metadata scan queue checks
passed but an independent three-track explicit-open slider wait failed
before parked metadata; that remains separately diagnosed.

Reproduce:
`cargo test --manifest-path crates/jwm_music/Cargo.toml --locked --release --lib compare_sparse_removal_queue_admission -- --ignored --nocapture`.
