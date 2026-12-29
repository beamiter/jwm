# Stream exact 8x, 12x and 16x static PNG Fit reductions

Tested parent: `b99d2015adfba155cbfaa6c4909a1593b904000e`.

Extend the existing band decoder from the previously verified 2–6
integer square factors to three additional common large reduction factors:
8, 12 and 16. For example, 3840×2160 yields 480×270, 320×180,
or 240×135. The same exact premultiplied weights, rounding, source size,
byte/pixel/axis limits, per-row cancellation and full PNG trailer validation
are retained. ICC/Adam7/frame metadata/Original/fractional policy and all
other integer factors follow their prior paths; the viewer's original-size
decode and opt-in original-sharing disk cache are unchanged.
For S=16, the largest per-channel premultiplied sum is
256×255×255 = 16,646,400, safely within the existing u32 accumulator.

## Same-process timings

Actual locked Rust 1.92.0 release with disk-cache, CPU 2, test binary SHA256
`18582c655d2b329ff993d69ca9009797125648b904adecc430c7e258db8226a8`.
3840×2160 synthetic PNG, four layouts, three factors, 10 AB and 10 AA
pairs each, alternating AB/BA, first 2 warm. All 240 paired full RGBA
buffers byte-identical. 94/96 measured AB faster. P95 nearest rank is
the maximum of eight samples; A/A drift and outliers are retained.
The full decode helper is the exact previous path at these factors,
candidate is production dispatch and requires a streamed=true witness.

| Layout | Factor | Full P50/P95 ms | Stream P50/P95 ms | AA P50 ms |
|---|---:|---:|---:|---:|
| Gray | 8 | 6.176/8.537 | 4.091/8.163 | 6.547→5.824 |
| Gray | 12 | 6.175/8.713 | 3.654/5.067 | 6.205→6.782 |
| Gray | 16 | 5.633/8.556 | 3.092/3.477 | 5.853→6.186 |
| LA | 8 | 15.111/19.025 | 8.812/12.317 | 13.473→13.339 |
| LA | 12 | 13.532/23.686 | 8.695/10.777 | 13.646→13.580 |
| LA | 16 | 14.994/181.206 | 8.163/22.523 | 14.474→14.017 |
| RGB | 8 | 22.556/28.103 | 15.985/18.721 | 18.533→17.047 |
| RGB | 12 | 18.339/21.111 | 11.642/12.535 | 16.139→16.854 |
| RGB | 16 | 15.964/71.573 | 10.104/12.974 | 14.887→15.360 |
| RGBA | 8 | 26.850/30.039 | 19.385/20.329 | 27.431→26.719 |
| RGBA | 12 | 23.314/24.963 | 18.197/18.764 | 25.644→25.197 |
| RGBA | 16 | 24.476/33.060 | 17.311/22.678 | 25.135→24.204 |

Not a physical display or whole-app latency measurement. All measured
medians improve, but individual tails and shared-host A/A drift vary.

## Isolated process peak RSS

4 AB/BA pairs per layout/factor, 48 exact digest pairs, identical compressed
source and output dimensions, wait4 per-child peak RSS. Every stream
sample lower. Median KiB; includes test process, compressed input and
output, not whole-app memory.

| Channels | 8x full→stream | 12x full→stream | 16x full→stream |
|---:|---:|---:|---:|
| 1 | 11754→9728 | 11328→9856 | 11390→9856 |
| 2 | 19930→9856 | 19536→9856 | 19516→9856 |
| 3 | 27916→9856 | 27656→9856 | 27672→9856 |
| 4 | 36162→9856 | 35892→9984 | 35900→9984 |

Largest demonstrated reduction 72.7% (RGBA 8x). Fixture generator is the
same as the previous square test; exact SHA256:
1.png 16948447c96b7402ce8b51268dcb1adccd56dc5551400ee29612febb98db3689;
2.png c1ff84d66ec558da67c344a06b8039ae008f9fdee981e313021933ac1fcd13e6;
3.png 1b42742a74261a94f61505e267191edefef3558072775ffb585313ccbf0132e6;
4.png 8cc68bb997e360f0b492670c67fcd7f2bbcd0302594cfe7c9329350306dbb0be.

## Reproduce and native acceptance

```sh
cargo test --locked --release --manifest-path crates/jwm_content_image/Cargo.toml --features disk-cache
cargo clippy --locked --manifest-path crates/jwm_content_image/Cargo.toml --features disk-cache --all-targets -- -D warnings
export VP=/absolute/private/benchmark
mkdir -p "$VP"
export PNG_BENCH_EXE=/absolute/path/to/release/unit-test-executable
taskset -c 2 "$PNG_BENCH_EXE" streaming_png_probe::compare_large_square_streaming --exact --ignored --nocapture --test-threads=1
python3 docs/benchmarks/picture-streaming-png-20261228/memory-fixtures.py
taskset -c 2 python3 docs/benchmarks/picture-large-square-streaming-20261229/memory.py
```

New X11 paired workflow uses 1792×3584 portrait fixtures (within production
pixel envelope), requires identical 224×448 decoded geometry, baseline
streamed=false / candidate streamed=true, separate owner/window pixel and
alpha witnesses, source identity and revisit cache. All previous parser
and geometry gates retained; new offline fixture/receipt negative controls.
This verifies 8x if native run passes, not 12/16 or Wayland/physical devices.
GTK and native JPEG libraries were absent locally; native workflow builds
exact before/after release binaries with pinned compiler and existing
dependencies. Local 44 Rust tests passed (16 ignored, benchmark separately
executed); strict Clippy and native driver offline tests.
