# Video: exact revisited timeline frames (2026-12-28)

The timeline's existing 0.1-second bucket policy is unchanged. The worker
retains at most eight decoded 160×90 RGBA frames (460,800 retained pixel
bytes), only for the exact source generation, raw path, file version,
stamp, and worker executable metadata version. This is private in-memory
state, not a disk cache. The currently published frame and transient copies
are separate from that retained bound.

A repeated exact requested timestamp must still pass the existing
descriptor/path/stamp validation protocol in a bounded child before the
old decoded frame is published. No network preview, cross-source reuse,
extra concurrent decoder, weakened timeout, or correction of frame
timestamps is introduced. Cancellation, stale source and executable
generation handling remain guarded; the production executable is
`/proc/self/exe`. The executable metadata check is not a cryptographic
attestation. Source replacement is refused even on a cache hit.

## Paired measurements

Actual locked Rust 1.92.0 debug Video binary and real GStreamer 1.26.2
software H.264 decode, FFmpeg 7.1.6 fixture, CPU 0 (AMD EPYC 9V74). Four
independent fixture runs. Both arms use the same real binary via a private
wrapper which records the child's mode, then execs the product. Fresh arm
starts a fresh worker before timing and really decodes the same requested
timestamp; the warmed worker already has the exact frame and really runs
`--thumbnail-validate`. Timing is request to published result/wake and
poll, excludes setup and screenshot/GTK rendering. Alternating AB/BA order,
14 pairs per run, fixed first two warm-ups excluded.

All 56 pairs assert exact requested and actual timestamps and all 57,600
RGBA bytes, paused source/position unchanged, correct child mode and one
receipt per request. Every run checks eight-frame eviction, then refuses
a same-name source replacement via the validation path. The original
red/blue, latest request, source change, timeout, cancellation and
metadata/track/speed regressions also passed.

| Run | Fresh P50/P95 ms | Revisit P50/P95 ms | Faster |
| --- | ---: | ---: | ---: |
| 1 | 144.707 / 210.097 | 29.319 / 253.224 | 11/12 |
| 2 | 169.620 / 210.396 | 30.037 / 135.064 | 12/12 |
| 3 | 164.116 / 252.347 | 29.274 / 42.096 | 12/12 |
| 4 | 197.358 / 371.116 | 34.419 / 74.601 | 12/12 |
| Pooled | 167.705 / 252.347 | 30.613 / 74.601 | 47/48 |

Nearest-rank P95; individual 12-sample tails are noisy and one validation
outlier exceeds the fresh decode (run 1). No AA control or cold-path
old-binary comparison. These are exact repeated-frame worker results,
not an all-seeks speedup, first-time decode improvement, or GUI latency.

Product test executable SHA256:
`a5d3d7b19ee7eedfdfc44afa2530a70e2224bbc67945efd054147d2cae0bd7fe`.
Integration test binary SHA256:
`6d9acd56dba0cde362617508c303810d6d137ba48df579019c847c3d44a9a0a7`.

Reproduce with matching GStreamer plugins and FFmpeg, from the repo root:

```sh
for run in 1 2 3 4; do
  taskset -c 0 cargo test --locked --manifest-path crates/jwm_video/Cargo.toml \
    --test thumbnails exact_revisited_tiles_validate_before_reuse_and_match_fresh_decodes \
    -- --exact --ignored --nocapture --test-threads=1
done
```

The Native GTK content-app CI explicitly also tests returning to the
calibrated X11 timeline bucket and checks the displayed caption, original
pixel gate, paused state and existing one-child/source-replacement gates.
That is separate from the paired worker timing.
