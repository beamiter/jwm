# Matched native prior-index acceptance

The original 4bfff15 native GTK job 52787179401 / 163390782673 ran
both new Rust regressions, real 100K no-op scan under a held WAL
writer, sparse cancel/retry, metadata and queue/playback gates. Its
default seed inserts fixed-width ascending paths after the target.
That first scan cannot admit the new bulk-index path. Its one-head
timings do not measure the new optimisation. The stable-result
publication workflow also compares a different baseline.

The separate `music-prior-index-pair-x11.yml` builds the exact immediate
parent c087900 and 4bfff15, both with Rust 1.92 and otherwise the same
Release features. Small private-worktree patches only read the actual
admission counts and measure the prior snapshot interval; the old
sparse-removal stdout observer is available for the separate correctness
control. No observer changes the admission predicate, DB operations,
queue semantics or cancellation gates. The exact patch, binary and
source hashes, original stage trace and receipt are captured.

One owned 100,000-file fixture is seeded, then copied into sorted and
deterministically permuted catalog templates. The target retains ID 1;
file/path/identity/title/artist/album/duration payload is byte-exact
between layouts. Each of 16 private X11 sessions uses a new DB backup,
the same real files and exact expected layout digest. Sorted and
permuted layouts each get two ABBA blocks, four samples per revision.
The actual candidate admission counts must agree with the independent
fixture sample, and the sorted control must not enter the bulk path.

A genuine separate WAL writer remains held throughout the native
no-op scan; the UI must report the exact no-op summary, correct visible
selected library row and current queue row. Original queue identity,
paused checkpoint, playback source, catalog digest and clean Quit
assertions remain. Stage duration is from the instrumented production
snapshot boundary. Scan duration is gate release to exact UI status;
actionable duration additionally requires the correct retained visible
selection/queue row before the benchmark's independent full digest
verification. The early queue-input observation is during the parked
preflight, not an effect of the index optimisation. These are private
X11/AT-SPI observations, not physical scanout, GUI-render-only timing,
or a guarantee for arbitrary catalogs.

After the paired trials, a fresh private permuted fixture exercises
the unchanged sparse cancellation and retry gates with real pointer
input, two queue IDs, same paused checkpoint, exact 16 removals, FTS
and no-op barrier. It requires actual bulk-branch receipts for all
three scans. This is a correctness control, not part of the paired timing
matrix. No existing sorted/native workload is removed.

## Local preflight (no GUI)

Both instrumented exact source variants built as reduced Rust 1.92
CLI binaries against the original lock (23 registry identities and
checksums matched). On the very same owned 100K files, four real CLI
no-op scans under a held independent WAL writer passed: both layouts
and both revisions. Every catalog digest, exact 100K unchanged
summary, uncommitted queue visibility and subsequent queue commit were
checked. The observed candidate sorted sample was 64/63 ascending/0
descending, bulk=false; the permuted sample was 64/32/31, bulk=true.
The baseline always used its original incremental index path.
These are single-run branch/admission controls, not a comparative
latency claim. Three new Python fixture/receipt/source contracts and
three existing sparse removal receipt contracts passed. Full
GTK/GStreamer display was not available locally; the dedicated workflow
must establish actual native paired results.
