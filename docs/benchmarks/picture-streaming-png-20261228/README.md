# Bounded PNG band decode and exact Fit reduction, 2026-12-28

For conventional noninterlaced static PNG Fit requests with exact square
reductions of 2–6, decode one band of source rows, then compute the same
integer area-weighted RGBA output. No full decoded source raster is needed.
The source byte/pixel/axis and decoder limits remain unchanged, each row
can be cancelled, and the final frame/chunk checks finish before a raster
is returned. Hidden color under zero alpha and premultiplied rounding
remain exact. Embedded ICC, Adam7, non-square reductions, Original and
viewer-original retain the full path; late profile or frame metadata
causes a complete fallback. The opt-in disk cache's original-sharing path
is unchanged, as are selected file identity/version and cache keys.

## Same-process decoder timings

Actual locked Rust 1.92.0 release test binary
`5c0c05009e39f5c1d0cb3fa2c1595aaa30f5e34342099c98338bb85c03f697c4`;
native-jpeg,disk-cache enabled, AMD EPYC 9V74, CPU 2. Baseline is the
existing full decode and packed/square fit algorithm, invoked through
the extracted shared helpers; candidate is production dispatch. No
disk, GTK, or physical display timing. Each layout/scale had 14 AB pairs
and 14 AA control pairs; first two of each excluded, alternating order.
All 560 paired pixel buffers were asserted byte-identical. 220/240
measured AB faster. Raw data includes warm-ups and outliers; nearest-rank
P95 with 12 samples is the maximum, so timing tails are noisy.

Selected 5x square reduction (3840x2160 → 768x432), milliseconds:

| Layout | Full P50/P95 | Stream P50/P95 | AA P50, arm 1→2 |
|---|---:|---:|---:|
| Gray | 7.441 / 10.961 | 4.595 / 10.311 | 5.735→5.713 |
| Gray-alpha | 13.893 / 18.521 | 9.618 / 19.325 | 13.074→14.053 |
| RGB | 18.195 / 44.827 | 12.214 / 22.703 | 17.291→18.777 |
| RGBA | 27.486 / 37.387 | 22.341 / 35.586 | 27.530→28.125 |

Do not claim uniform tail improvement. Gray 2x median was effectively
flat (19.041→19.095), and several P95s became worse due to outliers on
the shared host; raw.csv retains every sample.

## Individual process peak RSS

Eight independent AB/BA pairs per layout, separate processes with the
same release binary, CPU 2, no in-process fixture generation. Each reads
the same compressed synthetic PNG, decodes to 768x432, and verifies the
same checksum witness. The same-process experiment above independently
compares every RGBA byte. Linux wait4 per-child ru_maxrss, KiB:

| Channels | Full median/max | Stream median/max |
|---|---:|---:|
|1|12484 / 12484|9728 / 9728|
|2|20612 / 20712|9728 / 9728|
|3|28772 / 28868|9856 / 9856|
|4|36972 / 37036|9856 / 9856|

All 32 stream observations lower RSS. Largest tested drop ≈73.3%
(RGBA), not a whole-application RSS reduction. The separate process
test includes the same executable/compressed input/output allocations.

Fixture hashes SHA256:
1.png 16948447c96b7402ce8b51268dcb1adccd56dc5551400ee29612febb98db3689;
2.png c1ff84d66ec558da67c344a06b8039ae008f9fdee981e313021933ac1fcd13e6;
3.png 1b42742a74261a94f61505e267191edefef3558072775ffb585313ccbf0132e6;
4.png 8cc68bb997e360f0b492670c67fcd7f2bbcd0302594cfe7c9329350306dbb0be.

Reproduce with a private VP directory and the exact local release test
executable returned by cargo. From repository root:

```sh
export VP=/absolute/path/to/private/benchmark
mkdir -p "$VP"
cargo test --release --locked --manifest-path crates/jwm_content_image/Cargo.toml \
  --features native-jpeg,disk-cache --no-run
export PNG_BENCH_EXE=/absolute/path/to/compiled/unit-test-executable
taskset -c 2 "$PNG_BENCH_EXE" streaming_png_probe::compare_streaming \
  --exact --ignored --nocapture --test-threads=1
python3 docs/benchmarks/picture-streaming-png-20261228/memory-fixtures.py
taskset -c 2 python3 docs/benchmarks/picture-streaming-png-20261228/memory.py
```

Local validation: 43 passed, 13 ignored (including benchmarks);
strict core Clippy and Files binary cargo check passed. PNG tests
include all four layouts, all 2–6 factors, palette/tRNS, real Adam7,
16-bit Preview/Viewer boundary, ICC fallback, midstream cancellation,
truncation and CRC errors. Native paired X11 workflow separately requires
the same 768×432 fitted geometry, original pixel/cache gates, and a
candidate streamed=true cold decode witness for each of four layouts.
Native CI has not yet run at the time of authoring this report.
