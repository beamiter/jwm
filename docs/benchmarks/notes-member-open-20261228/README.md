# Notes descriptor-relative member opening (2026-12-28)

Baseline `d32c79c82f7bc56b71811d242973117d7cb2ca83`.
The retained root identity and normal-component checks are unchanged.
The read-only local opener resolves each component with `openat` on the
live directory descriptor rather than allocating a /proc/self/fd magic-link
path and traversing it. Intermediate opens still require directories;
all opens retain O_NOFOLLOW, O_NONBLOCK and O_CLOEXEC. Final ordinary-file
and named-root identity checks remain. Invalid NUL names remain refused.
This does not reuse a descriptor across separate rows or skip a file
version check, change scope handling, or affect the SSH sync protocol.

The test-local former procfs implementation is retained verbatim for
a paired comparison. Actual read-only files, native names including
invalid UTF-8, symlinked file and intermediate paths, outside link,
FIFO, missing file, parent traversal, wrong root, NUL and replacement
of the root are covered. Existing indexed/provisional/final query and
editor tests keep their own original gates.

## Paired real opened-file version benchmark

Rust 1.92.0 locked release, AMD EPYC 9V74, CPU 0. Two independent runs of 10,000 actual notes per directory depth, 14 AB and 6 AA comparisons each, alternating order. First two warmups excluded per group. Each arm opens every path from its named root, checks identities, and compares its complete metadata version tuple to the expected reference; 2,400,000 exact path-version observations. No simulated filesystem, no skipped validation. Timing includes collecting the result vector, excludes creating fixtures and assertions. Raw samples in samples.csv; P95 nearest rank.

| Depth | Arm | P50 old→new ms | P95 old→new ms | faster pairs |
|---|---|---:|---:|---:|
| 0 | AB | 51.351→36.873 | 65.839→48.902 | 23/24 |
| 0 | AA | 63.401→56.900 | 78.969→203.777 | 3/8 |
| 2 | AB | 103.895→60.373 | 221.682→83.768 | 23/24 |
| 2 | AA | 101.003→92.492 | 120.255→101.651 | 7/8 |
| 4 | AB | 120.950→66.222 | 140.694→218.943 | 21/24 |
| 4 | AA | 127.698→125.376 | 263.025→405.456 | 4/8 |

These timings concern member-open verification, not the entire search or GUI. Shared-host scheduling outliers are retained, including any tail regression.

67 of 72 measured AB pairs are faster. The four-directory median is
45.2% lower but the P95 is worse; A/A also has large tail spikes. Do
not infer a uniform tail gain. The source remains unchanged for
the final-path stamp comparison, including the post-open metadata
read. The new private X11 ABBA workflow pins pre-change master
431329f297c2ded8d5200730ee3af9f8cc1d8838 (same Notes source as the
local baseline) and uses the existing exact 2048-note broad-filter
actionability/order/editor/replacement gates. This will establish
native performance separately from the backend result.

76 Notes tests passed, 7 ignored benchmarks; the new test includes
nonblocking, read-only and close-on-exec flag checks. 50 Python
native-probe contract tests pass; actual GUI has not run locally.

Strict locked release all-target Clippy and cargo fmt --check passed.
