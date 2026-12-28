# Fractional packed gray PNG Fit, 2026-12-28

Scope: the shared Rust downsampler used by Files Quick Preview and Picture's
shared thumbnail route. This is not a GUI/input-to-visible benchmark. Preserve
all normalized colors, straight-alpha results, hidden-color handling, ICC,
PNG tRNS, validation, integer and smaller-ratio paths, and cancellation.
Only fractional reductions with horizontal ratio at least 3 change.
Horizontal interior samples share one weight; the two partial edges retain
their individual weights. Premultiplied gray sums are bounded by
8192 × 255 × 255 in u32, vertical accumulation in u64, with one final round.

## Reproduction

Rust 1.92.0, all features, locked Release, AMD EPYC 9V74, CPU 0.
Exact test binary SHA-256:
`af7087b0f446d823ef9f43304a2a9dcdefefe1273734a09e75f3f6c001aa38e4`.
Generate four 3840×2160 PNGs using NumPy/Pillow (local test fixtures):
```python
import numpy as np
from PIL import Image
from pathlib import Path
root = Path("gray-png")
root.mkdir(exist_ok=True)
y, x = np.ogrid[:2160, :3840]
for label in ["bars", "texture"]:
    if label == "bars":
        l = ((x//137*41+y//173*19)%256).astype(np.uint8)
        a = ((x//173*53+y//241*17)%256).astype(np.uint8)
    else:
        l = ((x*31+y*19+(x*y)%251)%256).astype(np.uint8)
        a = (((x*17+y*29+(x*y)%239)%256//64)*85).astype(np.uint8)
    Image.fromarray(l, "L").save(root/f"gray-{label}.png")
    Image.fromarray(np.stack([l,a],axis=-1), "LA").save(root/f"la-{label}.png")
```
The first exploratory LA texture exceeded the real 8 MiB compressed input
limit and was rejected as expected. The final quantized-alpha texture is
7,423,802 bytes; no limit was changed. Final fixture SHA256:
- gray-bars: 56d8b9d9f66d4857895127f1ad92d513be3bd4647351faf1b92755dd774cda14
- gray-texture: 817c89b3491f6ab2653cd95efa52e9671214ad80eb604ca0fb4e3bdfc963af3a
- la-bars: a458e73d78bbf8039ad73ea228e59b7405de5100c4a6a20a33be00f5c29acf78
- la-texture: 7510f827ec405fe73f1ada24187c80d1eed1c8e2dc5fbb3a5629a8e97eb8ec87

From crates/jwm_content_image:
```sh
JWM_GRAY_BENCH_DIR=/absolute/path/gray-png taskset -c 0 cargo test --release --locked --all-features --lib compare_fractional_gray_fit_paths -- --ignored --nocapture --test-threads=1
```
400 pairs including warmups and AA; 1,600 exact output rasters (two per arm).
Each input/layout/geometry: 14 alternating AB/BA and 6 AA, discard first
2 per series; P95 nearest rank, 12 measured AB pairs per group. Fit alone
uses the already-normalized packed raster, total measures real PNG decode
plus Fit. Unchanged ratio-2 control 48 measured pairs, AA 80; 192 changed
pairs, 189 Fit and 184 total faster. All changed group medians improve;
individual P95 outliers are retained, not all group tails improve.
Raw measurements in samples.csv.

| Pattern | Channels | Fit raster | Fit P50/P95 ms | Total P50/P95 ms | Faster Fit/total of 12 |
|---|---:|---|---|---|---|
| bars | 1 | 999×562 | 29.599/128.447 → 14.341/35.171 | 32.741/44.575 → 16.544/21.022 | 11/12 |
| bars | 1 | 776×437 | 25.044/31.280 → 12.460/85.926 | 30.810/57.337 → 15.315/21.471 | 11/12 |
| bars | 1 | 478×268 | 21.798/165.871 → 8.290/11.372 | 24.357/38.046 → 9.952/17.204 | 12/12 |
| bars | 1 | 300×169 | 22.248/402.972 → 5.388/14.562 | 28.487/44.514 → 9.889/14.165 | 12/12 |
| bars | 2 | 999×562 | 31.148/38.348 → 20.947/24.846 | 38.623/52.921 → 25.772/123.058 | 12/11 |
| bars | 2 | 776×437 | 27.452/43.404 → 15.579/20.689 | 32.359/43.784 → 21.222/137.820 | 12/11 |
| bars | 2 | 478×268 | 22.517/33.011 → 13.151/17.574 | 31.225/102.469 → 17.212/23.069 | 12/12 |
| bars | 2 | 300×169 | 24.801/31.684 → 10.384/13.297 | 32.057/156.114 → 17.107/22.587 | 12/12 |
| texture | 1 | 999×562 | 32.997/48.793 → 17.320/75.580 | 63.873/95.488 → 41.860/67.555 | 11/12 |
| texture | 1 | 776×437 | 25.542/47.053 → 10.635/13.877 | 46.589/63.684 → 36.449/57.132 | 12/11 |
| texture | 1 | 478×268 | 19.682/31.480 → 7.068/9.046 | 43.221/60.606 → 29.968/42.368 | 12/12 |
| texture | 1 | 300×169 | 18.367/20.380 → 4.141/9.546 | 47.264/99.059 → 28.184/40.493 | 12/12 |
| texture | 2 | 999×562 | 37.988/43.940 → 23.358/34.590 | 112.143/139.462 → 87.489/92.886 | 12/12 |
| texture | 2 | 776×437 | 29.576/31.816 → 17.529/20.218 | 91.260/148.816 → 77.691/95.902 | 12/12 |
| texture | 2 | 478×268 | 27.159/36.069 → 13.338/14.767 | 97.684/128.058 → 82.435/108.043 | 12/10 |
| texture | 2 | 300×169 | 21.903/28.574 → 9.848/15.068 | 84.095/156.054 → 73.141/152.437 | 12/9 |

37 Rust tests passed, 10 ignored by the normal suite (the new benchmark
then executed explicitly), all-feature/all-target Clippy -D warnings,
rustfmt, and 30 Python contracts passed. New tests compare integer
premultiplication and alpha rounding, cancellation counts at tall/axis
limits and real gray/tRNS/LA PNG with/without ICC through both shared
consumers. The native paired X11 workflow uses the same old strict pixel
and cache witnesses, exact 2047×4095 source and >=8 fractional Fit, two
layouts, four ABBA sessions each. Its results are separate; the local
benchmark is neither native GUI nor physical-device acceptance.
