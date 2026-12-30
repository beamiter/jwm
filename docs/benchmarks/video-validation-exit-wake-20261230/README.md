# Video validation child exit wake — 2026-12-30

Baseline `fc3334e22f8c14ceef3a0243f9c541ffa232776c`. A cached tile's
existing bounded source-validation child must finish successfully and
return the exact eight-byte status. A fixed five-ms sleep could dominate
this small validation request. For validation only, open a Linux pidfd
for the owned, unreaped child; wait for its exit readiness for at most
the original five-ms interval. The existing child status and packet
checks, file descriptor/path/version witness, limits, epoch and closure
checks, process-group cleanup and two-second deadline stay unchanged.
The added syscall occurs inside that existing deadline. Frame decoding
and pipe-draining policy are untouched. Unsupported or denied pidfd opens,
unexpected poll errors, and aborted workers retain the previous sleep.
No validation bypass and no early acceptance on pipe readiness.

## Actual subprocess evidence (not GUI)

Rust 1.92.0 Release, actual production run_child old/new, signal and
retire, actual production run_validation/input/validate/limits,
actual resume stamp and jwm_content_core FileVersion. The reduced parent
mailbox observer only records cancellation errors; no GTK or GStreamer
is initialized. One exact selected registry libc 0.2.191 identity from
the original lock. Both arms spawn the same actual Rust validation
worker executable against the same owned pinned file and check its
exact status packet. The final executable SHA256 is
9be3667f533879d1528f609d492a231e9ea98213b9676c9c3ac64000ed4e17bf.
Local owned-child pidfd readiness was available. Actual child controls
passed both sides: valid and changed source, five malformed/nonzero
outputs, correct packet with late exit, timeout with single notification,
epoch cancellation, close, and unchanged frame packet handling.
A separately injected private -1 pidfd result passed identical controls;
no system setting was changed. Actual added production test was also
compiled/executed in a reduced harness using the original mailbox and
process functions. 100 final successful validation requests kept the
same five open parent descriptors.

Use the provided source extractor with a repository containing both exact
commits; the candidate ref must be the product commit, not a moving branch.

    python3 prepare.py /path/to/jwm <exact-baseline-sha> <exact-candidate-sha> /tmp/owned-new-bench
    cd /tmp/owned-new-bench
    cargo build --release
    # During the initial reduced lock resolution verify selected libc
    # version/source/checksum against the production lock, then use --locked.
    target/release/video_validation_wake controls
    target/release/video_validation_wake fdcheck
    taskset -c 2 target/release/video_validation_wake
    taskset -c 6 target/release/video_validation_wake

Final exact source runs: 80 raw pairs, 72 retained after four warmup
pairs on each CPU, AB/AA alternating, 16 actual child calls per side,
2,560 exact packets overall. Timings are per-child milliseconds computed
from paired batch averages, not individual child tail samples.

| CPU | AB P50 old→new | AB P95 old→new | A/A P50 | AB faster |
|---|---:|---:|---:|---:|
| 2 | 6.574→2.247 | 9.811→11.097 | 6.675→6.568 | 16/18 |
| 6 | 6.275→1.771 | 8.968→3.309 | 6.505→6.373 | 18/18 |

34/36 retained final AB pairs faster (about 2.9–3.5× median);
CPU2 tail is noisy and worsens, so no general tail claim. Preliminary
pipe-readiness-only experiment regressed (6.423→8.091 and
5.877→7.172ms), rejected; do not replace this exit wait with pipe-only
wake. Earlier two separate exit-wait pilot pairs also favored exit
readiness, but the final exact source timings above are the acceptance
evidence. No physical UI or decode improvement is claimed; existing
native preview/revisit, source replacement, exact pixels, playback
continuity, child and Quit gates remain required.
