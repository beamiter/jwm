# Fixed square gray and gray-alpha PNG Fit (2026-12-28)

Shared product source baseline ebf698e258a9fa225806a408e4158f3d5c9c900a. The packed grayscale (L) and grayscale-alpha (LA) resampler selects a fixed square footprint for reductions of exactly 2–6 in both axes. Premultiplied luma and alpha are accumulated in u32 (maximum 36×255×255), with the exact old final half-up integer rounding, zero-alpha RGB, and per-output-row cancellation checks. Non-square/other ratios, original images, RGB/RGBA, PNG validation and ICC/tRNS normalization unchanged.

## Reproduction and scope

Rust 1.92.0, locked Release all features, AMD EPYC 9V74 CPU 0. Exact test binary SHA256:
`9e66e4357ef91a4e72936c613f89140a8febf17551f05db47595dab8bdc48429`.
Four real 3840×2160 PNG files generated exactly by [the previous fractional-gray recipe](../picture-fractional-gray-20261228/README.md), same hashes and lengths:
- gray bars: 56d8b9d9f66d4857895127f1ad92d513be3bd4647351faf1b92755dd774cda14 (13212 B)
- gray texture: 817c89b3491f6ab2653cd95efa52e9671214ad80eb604ca0fb4e3bdfc963af3a (1726688 B)
- LA bars: a458e73d78bbf8039ad73ea228e59b7405de5100c4a6a20a33be00f5c29acf78 (22498 B)
- LA texture: 7510f827ec405fe73f1ada24187c80d1eed1c8e2dc5fbb3a5629a8e97eb8ec87 (7423802 B)

Run `JWM_GRAY_BENCH_DIR=/absolute/gray-png taskset -c 0 cargo test --release --locked --all-features --lib compare_square_gray_fit_paths -- --ignored --nocapture --test-threads=1` in the image crate. Each input and geometry 14 AB/BA +6 AA; first two per series discarded. First run overlapped part of Python fixture tests; second after Clippy. Both raw runs retained. 960 pairs, 3840 exact output raster comparisons; 480 changed measured AB (460 faster Fit, 399 faster complete decode+Fit); 96 unchanged scale-8 and 192 AA controls. All changed group Fit medians faster across both runs; individual tails and decode+Fit medians can be worse. P50 median, P95 nearest rank (max of 12). This is the actual decode/resize shared library, not display latency, and no compression/quality/size gate changes.

| Run | Pattern | Channels | Fit output | Fit P50/P95 ms | Decode+Fit P50/P95 ms | Faster Fit/total (of 12) |
|---|---|---:|---|---|---|---|
| first | bars | 1 | 1920×1080 | 18.957/102.574 → 9.067/13.442 | 20.679/27.912 → 11.779/16.493 | 12/12 |
| first | bars | 1 | 1280×720 | 9.044/11.339 → 3.786/6.613 | 11.225/16.313 → 6.230/15.423 | 12/11 |
| first | bars | 1 | 960×540 | 8.250/13.873 → 3.588/6.161 | 10.890/15.153 → 6.603/8.740 | 12/12 |
| first | bars | 1 | 768×432 | 7.414/13.485 → 2.487/4.267 | 10.227/18.086 → 5.649/9.385 | 12/11 |
| first | bars | 1 | 640×360 | 5.292/9.846 → 1.912/7.322 | 7.338/13.647 → 4.020/9.999 | 11/11 |
| first | bars | 2 | 1920×1080 | 19.794/62.808 → 10.315/11.083 | 25.748/29.384 → 17.107/20.635 | 12/12 |
| first | bars | 2 | 1280×720 | 11.744/22.675 → 7.690/13.297 | 18.345/20.511 → 13.361/107.929 | 11/10 |
| first | bars | 2 | 960×540 | 9.263/10.502 → 5.763/8.026 | 15.026/17.142 → 11.631/16.638 | 12/11 |
| first | bars | 2 | 768×432 | 8.700/11.575 → 5.376/6.737 | 14.012/19.378 → 10.541/14.274 | 12/12 |
| first | bars | 2 | 640×360 | 7.546/11.539 → 4.460/5.608 | 15.226/18.416 → 9.583/12.449 | 12/12 |
| first | texture | 1 | 1920×1080 | 14.978/16.809 → 5.941/7.801 | 37.676/45.076 → 28.687/35.697 | 12/12 |
| first | texture | 1 | 1280×720 | 10.335/14.946 → 3.903/37.083 | 37.920/49.310 → 28.566/36.249 | 11/12 |
| first | texture | 1 | 960×540 | 8.879/47.492 → 4.444/7.590 | 37.294/71.513 → 31.065/39.474 | 12/11 |
| first | texture | 1 | 768×432 | 8.768/28.945 → 3.492/4.610 | 42.228/208.882 → 35.792/166.104 | 12/11 |
| first | texture | 1 | 640×360 | 6.126/8.245 → 2.048/126.111 | 34.791/45.986 → 33.454/37.828 | 10/9 |
| first | texture | 2 | 1920×1080 | 25.192/28.239 → 12.788/16.389 | 90.352/100.599 → 77.969/87.794 | 12/11 |
| first | texture | 2 | 1280×720 | 14.271/25.771 → 9.691/12.350 | 84.385/99.657 → 82.890/120.848 | 12/6 |
| first | texture | 2 | 960×540 | 9.852/17.011 → 6.658/15.404 | 81.565/164.833 → 79.311/95.277 | 11/8 |
| first | texture | 2 | 768×432 | 8.279/20.067 → 6.382/8.543 | 73.757/138.787 → 69.375/104.274 | 9/9 |
| first | texture | 2 | 640×360 | 8.382/43.972 → 4.521/10.223 | 78.061/167.498 → 81.288/110.470 | 11/5 |
| after-clippy | bars | 1 | 1920×1080 | 17.785/30.587 → 9.421/13.437 | 21.067/30.916 → 12.461/15.665 | 12/12 |
| after-clippy | bars | 1 | 1280×720 | 10.396/12.530 → 3.949/7.908 | 12.686/15.534 → 5.755/78.484 | 12/11 |
| after-clippy | bars | 1 | 960×540 | 7.590/34.731 → 3.434/13.018 | 10.826/14.359 → 7.710/16.949 | 10/8 |
| after-clippy | bars | 1 | 768×432 | 7.091/44.073 → 2.175/9.946 | 10.387/40.948 → 4.149/6.529 | 11/12 |
| after-clippy | bars | 1 | 640×360 | 6.150/26.466 → 1.937/3.666 | 8.505/115.745 → 4.490/5.913 | 12/12 |
| after-clippy | bars | 2 | 1920×1080 | 20.208/25.434 → 10.112/11.958 | 25.841/52.680 → 15.354/22.453 | 12/12 |
| after-clippy | bars | 2 | 1280×720 | 12.712/17.017 → 7.293/8.592 | 17.949/24.533 → 14.237/17.345 | 12/12 |
| after-clippy | bars | 2 | 960×540 | 9.008/116.939 → 6.470/7.904 | 15.515/25.828 → 12.673/16.731 | 12/11 |
| after-clippy | bars | 2 | 768×432 | 8.616/12.497 → 6.290/6.881 | 14.273/17.648 → 12.871/17.048 | 11/9 |
| after-clippy | bars | 2 | 640×360 | 9.548/14.928 → 6.077/10.280 | 16.158/194.475 → 12.815/16.825 | 10/10 |
| after-clippy | texture | 1 | 1920×1080 | 17.600/35.055 → 9.760/21.380 | 48.654/191.870 → 50.544/85.330 | 12/8 |
| after-clippy | texture | 1 | 1280×720 | 16.229/24.428 → 5.773/12.696 | 56.983/84.936 → 36.471/75.447 | 11/11 |
| after-clippy | texture | 1 | 960×540 | 11.075/15.630 → 6.298/8.320 | 50.606/77.891 → 40.832/55.996 | 12/9 |
| after-clippy | texture | 1 | 768×432 | 6.890/21.385 → 3.223/9.883 | 34.573/86.378 → 36.336/82.485 | 12/5 |
| after-clippy | texture | 1 | 640×360 | 5.260/10.154 → 2.118/4.891 | 33.553/38.997 → 29.036/33.578 | 12/10 |
| after-clippy | texture | 2 | 1920×1080 | 22.302/26.301 → 11.500/15.001 | 96.978/115.019 → 87.348/94.576 | 12/9 |
| after-clippy | texture | 2 | 1280×720 | 16.644/23.911 → 9.342/13.990 | 101.181/147.233 → 104.622/132.051 | 12/7 |
| after-clippy | texture | 2 | 960×540 | 13.820/27.077 → 7.506/23.802 | 90.180/177.857 → 86.634/151.876 | 12/9 |
| after-clippy | texture | 2 | 768×432 | 14.932/23.574 → 8.901/25.463 | 107.384/153.878 → 105.950/128.311 | 10/7 |
| after-clippy | texture | 2 | 640×360 | 11.871/27.036 → 5.767/10.671 | 93.370/124.202 → 91.263/104.767 | 11/7 |

## Acceptance

39 Rust tests passed, 11 normal ignored (new benchmark explicitly passed twice), strict all-feature/all-target Clippy and rustfmt, 31 Python fixture/observer/pixel/summarizer tests. Direct differential covers all supported scales and fallback scales 7–8, varied opacity and hidden luma, exact cancellation callback counts; real gray/tRNS/LA PNG with and without ICC through both shared consumers. New native paired X11 workflow uses the previously validated 3840×2160 gray and LA fixtures, demands exactly 768×432 for all twelve cold observations per layout, original marker/alpha/cache/trace and binary witnesses, four ABBA sessions per layout. Native pending; no physical-device claim.
