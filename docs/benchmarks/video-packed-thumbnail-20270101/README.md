# Video thumbnail packed-plane packet assembly (2027-01-01)

Baseline: `fb21db0eb7406ec77c1ff102acc507d224953f74`,
`crates/jwm_video/src/thumbnail.rs`. The worker already maps a readable
GStreamer frame. For a packed 160 x 90 RGBA plane (stride 640), its
row-copy loop allocates and copies 57,600 bytes before the packet write.
Borrow only the validated exact byte range while that same mapping is
alive. Padded planes still copy rows into the original packed layout.
Timestamp, source-version recheck, child exit, cancellation and packet
limits are unchanged; short or overflowing plane lengths are rejected.

## Local evidence

- Rust 1.101.0 official manifest/component SHA256 verified. The extracted
  candidate helper and its production pure regression compiled and passed.
  It covers 0/1/16/64/1024 byte padding, optional trailing bytes, one-byte
  truncation, undersized and overflowing stride, and pointer identity.
- Actual installed GStreamer playbin/appsink decoded 12 distinct accurate
  seek frames from a generated VP8 test clip, exactly 691,200 RGBA bytes,
  SHA256 `967687b713c44cdde64f9481050d405c5fac6ef9f4a63ba1321cbbae2c022776`.
  The benchmark copies these into packed and deliberately padded planes.
  Each of 48 source/layout combinations was checked against the decoded
  bytes with both implementations before measurement on each CPU.
- AB/BA interleaved with A/A controls; 24 pairs per layout and type per
  pinned CPU, each sample averages 10,000 packet assemblies into a reused
  Vec (includes the original 24-byte header). 384 raw pairs total.
  Units below are microseconds per packet; nearest-rank P95 across pairs.
  Timings measure only CPU packet packing, not decode, pipe, GUI or RSS.

| CPU | stride | AB P50 old → new | AB P95 old → new | A/A P50 first → second |
| -- | -- | -- | -- | -- |
| 2 | 640 | 5.150 → 2.198 | 6.844 → 2.985 | 4.766 → 4.400 |
| 6 | 640 | 3.602 → 1.758 | 6.842 → 3.831 | 3.553 → 3.592 |
| 2 | 656 | 3.753 → 4.388 | 5.077 → 5.073 | 3.879 → 3.942 |
| 6 | 656 | 3.484 → 3.278 | 7.678 → 5.730 | 3.525 → 3.380 |
| 2 | 704 | 3.665 → 3.941 | 5.748 → 5.746 | 3.648 → 3.901 |
| 6 | 704 | 4.030 → 3.643 | 6.933 → 6.883 | 3.874 → 3.320 |
| 2 | 1664 | 3.724 → 4.034 | 5.240 → 5.868 | 3.574 → 3.855 |
| 6 | 1664 | 4.781 → 4.713 | 11.811 → 12.115 | 4.861 → 4.807 |

Packed path: all 48 AB pairs faster; 1 allocation and 57,600 bytes of
extra copying eliminated by construction. Padded timings are mixed,
including a CPU2 slowdown, and do not establish a speedup. A/A variation
is substantial. No end-to-end latency gain claimed, since frame decode
and child lifetime dominate. Local GTK and GStreamer Rust development
libraries are unavailable. The new actual GStreamer mapped-buffer Rust
test and existing production thumbnail worker/native GTK gates require CI;
do not interpret the extracted helper or decoded-byte benchmark as full
application compilation or native GUI success.

## Reproduce

From this directory, with Rust, the GStreamer runtime, VP8 plugin and FFmpeg:

```sh
python3 capture.py
python3 extract.py ../../../crates/jwm_video/src/thumbnail.rs
rustc --edition 2024 --test helper.rs -o /tmp/packed-tests
/tmp/packed-tests
rustc --edition 2024 -O bench.rs -o /tmp/packed-bench
taskset -c 2 /tmp/packed-bench /tmp/jwm-thumbnail-gst.rgba
taskset -c 6 /tmp/packed-bench /tmp/jwm-thumbnail-gst.rgba
```

Raw CSV columns: padding, pair type, index, repetitions, first implementation
elapsed ns, second implementation elapsed ns (AB always old/new even when
executed BA). Fixture digest can depend on GStreamer/FFmpeg versions;
each run checks both implementations against the same source bytes.
