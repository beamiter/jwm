# Streaming weighted PNG preview (2026-12-28)

Parent: `15203f5d51352f7c2fb525faf86e5e2054cc4026`.
The previous square streaming path is unchanged. Fractional Fit now streams
normalized noninterlaced LA/RGB/RGBA rows with both integer reduction ratios
at least 3. The source row is decoded and reduced horizontally once; an
overlapping row contributes its exact integer weight to both adjacent
destination rows. The weighted premultiplied sums use u32 horizontally
(max 8192*255*255) and u64 vertically. Only final unpremultiplication and
alpha rounding take place. Memory is bounded by the output raster, one
source row, and O(output width) column/accumulator scratch, not a full
source raster. No profile, interlace, animation, full-size decode, cache
identity or cancellation policy change. The full checksum/trailer is
validated before output is published. A late profile/frame still restarts
the old normalization path.

## Measurement

Dot-owned Linux CPU 2, release Rust 1.92.0, locked library with disk-cache
feature (native JPEG and GTK unavailable in this environment).
Final test binary SHA256
`c4c9496302836af0d4f7fa2617eb21e257ee66462fa2240369c5b0c738ec3bd3`.
Same compressed PNG fixture, same process, AB/BA pair order alternating,
14 pairs per layout/geometry/control, first two warm, no filtering.
A/A uses the former full decode+Fit twice. All 252 paired full RGBA byte
arrays exactly equal, 108 retained AB measurements, 93 faster. 108 retained
AA samples expose scheduling noise.

| Layout | Source / max Fit | Full P50/P95 ms | Stream P50/P95 ms | A/A P50 ms |
|---|---|---:|---:|---:|
| LA | 3839×2159 / 768×432 | 27.538 / 30.628 | 24.290 / 28.819 | 28.044 → 27.777 |
| LA | 3839×2159 / 223×448 | 19.667 / 157.534 | 16.716 / 23.196 | 19.180 → 17.120 |
| LA | 2047×4095 / 223×448 | 19.980 / 23.889 | 19.015 / 35.372 | 20.972 → 19.845 |
| RGB | 3839×2159 / 768×432 | 33.528 / 124.368 | 28.916 / 61.192 | 37.132 → 35.042 |
| RGB | 3839×2159 / 223×448 | 24.042 / 36.661 | 18.308 / 54.670 | 22.704 → 22.987 |
| RGB | 2047×4095 / 223×448 | 28.119 / 37.112 | 22.046 / 30.733 | 25.673 → 26.811 |
| RGBA | 3839×2159 / 768×432 | 62.384 / 115.901 | 37.510 / 49.871 | 56.338 → 54.722 |
| RGBA | 3839×2159 / 223×448 | 33.396 / 105.864 | 25.803 / 38.740 | 32.387 → 34.178 |
| RGBA | 2047×4095 / 223×448 | 42.604 / 73.611 | 28.949 / 34.722 | 44.468 → 44.991 |

These numbers include decode and fit, not the GUI, I/O or display.
Some P95s regress, and A/A tails fluctuate; do not infer a universal
latency benefit. The reason to adopt is independently consistent memory
reduction, with medians improving more clearly for RGBA. The earlier
exploration (`exploratory.csv`: 336 pairs, includes grayscale and 2x)
found a loss at the common grayscale 5x path. It is not adopted, nor is
the smaller-footprint route. No user data used.

## Isolated memory

Separate process wait4 peak RSS, 3839×2159 → 768×431, 8 alternating
pairs per normalized layout, exact output witness for every pair, 24
independent pairs. Full byte equality separately checked by the paired
library benchmark. `memory.jsonl` contains the unfiltered receipts.
Not application-wide memory.

| Channels | Full median/max KiB | Stream median/max KiB |
|---|---:|---:|
| 2 | 20618 / 20720 | 9856 / 9856 |
| 3 | 28778 / 28824 | 9856 / 9856 |
| 4 | 36924 / 37044 | 9856 / 9856 |

## Reproduction

```sh
cargo test --locked --release --manifest-path crates/jwm_content_image/Cargo.toml --features disk-cache --lib
cargo clippy --locked --manifest-path crates/jwm_content_image/Cargo.toml --features disk-cache --all-targets -- -D warnings
cargo test --locked --release --manifest-path crates/jwm_content_image/Cargo.toml --features disk-cache --lib streaming_png_probe::compare_fractional_streaming -- --exact --ignored --nocapture --test-threads=1
# Set VP to an empty directory and PNG_BENCH_EXE to the actual release test binary.
python docs/benchmarks/picture-fractional-streaming-20261228/memory-fixtures.py
python docs/benchmarks/picture-fractional-streaming-20261228/memory.py
```

44 normal Rust tests passed, 14 ignored; strict Clippy passed. Added
168 small geometry/layout pairs, malformed/truncated trailer, cancellation
and fractional ICC fallback checks, plus 21+4+11 Python native-receipt
contracts. New exact-parent private X11 ABBA workflow exercises three
fractional layouts with the original pixel, alpha, cold/revisit and
geometry witnesses and the streamed-path assertion on candidate only.
Native GTK/Wayland/physical display timing is pending.

Previous square streaming f04647b had its dedicated workflow
52374625268 canceled before checkout finished; separately completed
legacy runs 52374625334, 52374625188 and 52374625121 confirm all four
layouts streamed with 768×432 output, 24 candidate cold and 24 revisits,
strict native pixel and alpha witnesses. Their historical baselines
differ, so they do not isolate the square streaming change alone.
