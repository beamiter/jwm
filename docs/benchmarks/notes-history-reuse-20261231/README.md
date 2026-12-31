# Reuse the validated snapshot list in one history view

Baseline: e8f4b1455542cde4a2f657ae0860b6c5d4804866. The prior
descriptor-relative metadata change remains intact. Its first native
X11 comparison (artifact 18348933185) passed exact restore and
pixel checks but measured 16.964 vs 16.816 ms median opening time
(eight observations each, not evidence of a GUI speedup).

History view used to scan all snapshot groups once when deciding
whether to import a legacy backup, then again to get the display
list. If the first list is nonempty, the import does not modify
the store. Return and reuse that exact validated list under the
same lock. If initially empty, retain the original import path
and fresh list after import or absence. Save and restore continue
their existing capture flow. No cross-view cache, limit, order,
file-version verification, digest, lock, legacy import, or
current-source restore guard is eliminated. Selection still
reopens the store and verifies the saved snapshot.

## Local measurements

Actual old/new legacy import methods and the corresponding list
branch from Notes, compiled with exact production Store, storage,
content-core, read_limited and descriptor-relative open_member
code in an isolated harness. Rust 1.101.0, all ten registry
dependencies match production lock versions and checksums.
The app UI, dirty-buffer persistence and history modal are not
part of this timing. The test uses one locked Store per layout,
2048 real synthetic snapshot files on warm tmpfs, 128 groups of
16 or 2048 groups of one. Each timed call returns the complete
sorted Version vector; equality of all Debug fields including
FileVersion, reason, pending, name and digest and exact scan count
(two vs one) is checked outside timing. CPU affinity 2 and 6,
32 AB/BA +32 AA pairs per layout/CPU. All 256 pairs exact.

| CPU | Shape | Old/new P50 ms | Old/new P95 ms | Faster pairs |
|---|---|---|---|---|
| 2 | 128x16 | 10.481 / 4.687 | 16.738 / 9.154 | 32/32 |
| 6 | 128x16 | 8.625 / 4.738 | 13.187 / 7.683 | 31/32 |
| 2 | 2048x1 | 38.983 / 22.252 | 56.853 / 35.517 | 31/32 |
| 6 | 2048x1 | 46.631 / 23.352 | 108.699 / 55.456 | 30/32 |

P95 is nearest-rank sample 31/32. Raw paired measurements in
pairs.csv (SHA256 23977e37d020f684c5db79850f8a6ecb478e34f9ba5e40c23a1d5fd5ec7e402a);
A/A controls show substantial environmental variation. This is
not full-app save or restore latency. The actual native X11
ABBA workflow is re-anchored to the immediate preceding source
for independent GUI comparison.

Seven active extracted Rust tests passed, including original
store tests, actual legacy import with empty/nonempty list,
legacy symlink and corrupt snapshot refusal. One existing
SIGKILL child entry was ignored by default but exercised by
its parent; the explicit benchmark was also run. Clippy in
the extracted crate passed with only dead_code suppression
for missing application callers. The two new full Notes tests
are included in production tests but await application CI.
No local native display or complete app build is claimed.

Reproduce the harness by saving probe.rs as src/notes.rs
with mod notes; in src/lib.rs; use unchanged production
notes_history.rs as src/notes/history.rs, notes_storage.rs
as src/notes/storage.rs and extract directory, check_root,
open_member and open_member_from from notes_search.rs into
src/notes/search.rs, using std::fs, std::os::fd::AsRawFd,
std::os::unix::{ffi::OsStrExt,fs::OpenOptionsExt},
std::path::{Path,Component} and jwm_content_core::FileVersion.
Use the production content-core path crate and locked libc
0.2.191, sha2 0.10.9; compare registry package checksums
to the production lock. Run
cargo test --release --locked paired_list_reuse -- --ignored --nocapture --test-threads=1
under each CPU affinity. The probe is a private component
benchmark, not an alternative application entry point.
