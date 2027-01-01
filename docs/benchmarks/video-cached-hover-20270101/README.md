# Exact cached hover re-entry, 2027-01-01

Baseline 84992cfe900a2eee60546a0df6e707a29be57b66. Previously every
timeline hover re-entry waited the full 120ms before asking the worker,
even for a remembered exact tile. The new bounded advisory mirror
contains at most eight exact source-generation/time-bit keys from the
worker's private cache. Only re-entry (previous target absent) may ask
early; movement between in-range buckets retains the original 120ms
debounce. A stale key can only miss silently. The cache-only request
cannot start a decoder; the ordinary deadline remains as fallback.
The worker still checks the complete selected descriptor/path/version,
stamp, executable identity, successful bounded validation child exit and
exact packet. Epoch, one-child bound, cancellation, source/target
ownership, periodic revalidation, and paint-before-caption remain.
On confirmed early success the normal deadline is cancelled; a failed
validation does not issue an early cold decode.

## Local production mailbox and real validation subprocess

Official SHA256-verified Rust 1.101.0. The reduced harness extracts the
actual current Thumbnailer, FrameCache, mailbox, run_child, resume stamp,
input/validate/run_validation and four production tests. It uses a
minimal Engine fixture (source ID, owned descriptor, file version),
valid finite test times and **synthetic RGBA fixture packets** in place
of the GStreamer decoder. No GTK, real decoded pixels or physical input
are implied. The validation child is real production source validation;
both normal cached and early cached arms use the same real child and
successful exit gate. Original libc registry version/source/checksum
matched to the locked production graph (0.2.191). Reduced lock SHA256
0fe68e64f5fcee7d6461b1873d32de78efd8f3b07b315c9a7748e24a13a3bed7.
Release binary SHA256 599655f46621e69316e5fae732c55989a1187564f6e35f9e57e2835140416887.

Controls: initial cold miss launches no child; exact remembered hit uses
only validation, nonalias timestamp/new source miss, executable
replacement stale hint does not spawn a decoder or publish a packet;
ordinary fallback then exact hit; changed-source validation rejects.
Four extracted production tests passed, including bounded advisory keys,
cache eviction/identity, stale epoch notifications, and invalid/late
child exit/packet rejection. Strict Clippy passed. Three existing Python
native receipt contract tests passed; full GTK/GStreamer Rust build not
available locally.

Timing uses a synthetic 120ms admission delay in the normal arm
(the existing UI policy), no delay for the cache-only arm. Both use
the real background validator, exact same fixture data, alternating
AB/BA. 24 pairs per CPU (12 AB and 12 AA), all exact, 24/24 AB faster.
Milliseconds, nearest-rank P95 of 12 = maximum.

|CPU|normal/early P50|normal/early P95|A/A P50|
|---|---:|---:|---:|
|2|126.367/3.328|131.976/7.807|125.280/125.843|
|6|124.841/4.066|134.576/13.503|122.767/125.382|

This measures admission policy plus local validation, not native
pointer-to-visible latency or a decoder speedup. An exploratory
real-GStreamer VP8/VP9 worker experiment did not establish a consistent
benefit for overriding automatic decoder thread counts; no decoder
setting was changed. Long-GOP 4K accurate seek remains a separate
bottleneck. The new native workflow builds exact Release Rust1.92
revisions, exercises the unchanged strict 14-pair real decoder/cache
route check plus candidate cache-only controls, and 12 ABBA private X11
sessions with calibrated exact revisit, real caption and blue pixels,
continuous motion, source replacement, playback state and child cleanup.
Native result pending.

Reproduce from a checkout including the candidate:
```sh
python3 docs/benchmarks/video-cached-hover-20270101/prepare.py . crates/jwm_video/src/thumbnail.rs /tmp/video-cached-hover-probe
cd /tmp/video-cached-hover-probe
cargo test --locked --release
cargo clippy --locked --all-targets -- -D warnings
cargo build --locked --release
target/release/video-cached-hover-probe
taskset -c 2 target/release/video-cached-hover-probe bench
taskset -c 6 target/release/video-cached-hover-probe bench
```
