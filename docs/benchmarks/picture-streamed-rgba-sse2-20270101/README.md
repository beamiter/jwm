# SSE2 accumulation for already-streamed RGBA PNG fits

Baseline source: bcb052e35e51768ae66d9e4cf8e5e6962bb44db7. The previous path already streams PNG rows; this change does not compare against full raster decode. Only the existing x86-64, four-channel, exact 8x and 12x streamed reductions use SSE2, with unsigned 16-bit products and exact 32-bit accumulation. Admission, source/trailer/CRC validation, ICC/animation fallback, allocation bounds, per-source-row cancellation and final integer rounding are unchanged. Other factors, layouts and architectures retain the previous implementation.

## Local measured scope

Official Rust 1.101.0 components verified against the downloaded manifest and SHA256, locked image crate (Cargo.lock SHA256 dd3d2df026e6340e70f72b84d2c4c5ee5c361d2569ded08a3daafe289c76bbec), native-jpeg feature, optimized test binary SHA256 fe519417b059ce882339f49debbc90994752cbad6f1e350915d2caa55aaf73c8. Reproduce from the image crate with:

```sh
cargo test --locked --release --features native-jpeg --lib
cargo clippy --locked --all-targets --features native-jpeg -- -D warnings
cargo fmt --all -- --check
taskset -c 2 cargo test --locked --release --features native-jpeg --lib -- --ignored --exact streaming_png_probe::compare_simd_stream_rgba --nocapture
taskset -c 6 cargo test --locked --release --features native-jpeg --lib -- --ignored --exact streaming_png_probe::compare_simd_stream_rgba --nocapture
```

4K (3840x2160) patterned RGBA PNG; matched existing streamed scalar vs SSE2, alternating AB/BA, 12 pairs per scale and CPU plus 12 scalar/scalar controls per scale and CPU. All 96 paired complete images byte-identical. 44/48 AB pairs faster. Wall time and accumulated resize time (milliseconds), median / nearest-rank P95 (12 observations, so P95 is maximum):

| CPU | scale | wall P50 old/new | wall P95 old/new | resize P50 old/new | resize P95 old/new |
|---|---:|---:|---:|---:|---:|
| 2 | 8 | 21.628/15.213 | 25.268/21.469 | 10.419/5.311 | 14.485/6.321 |
| 2 | 12 | 20.161/15.681 | 51.848/27.138 | 10.478/4.696 | 23.697/10.528 |
| 6 | 8 | 24.965/18.329 | 100.025/30.171 | 9.975/6.373 | 33.110/9.264 |
| 6 | 12 | 23.754/16.781 | 26.354/21.237 | 11.422/4.896 | 15.136/8.519 |

The A/A controls have noisy tails. This is a single synthetic compressed PNG pattern, not a whole application or display latency gain. An exploratory C reduction pilot on random bytes showed no sufficiently consistent benefit at 16x or 20x, so these are not enabled.

51 Rust tests passed, 21 benchmark tests ignored in the ordinary suite; exact independent integer oracle at 16 byte offsets with transparent, opaque, all-255 and varied alpha, exact scalar/cancellation checks, actual Viewer thumbnail and full-raster reference comparison, strict Clippy and formatting. 39 Python fixture/receipt/negative controls passed. Native X11 workflow compares separately compiled exact revisions and both streamed witnesses at 8x/12x with native fitted geometry, alpha and marker pixels, cold and cache-revisit verification. No local GTK display; native workflow result pending, not a physical display or scan-out benchmark.
