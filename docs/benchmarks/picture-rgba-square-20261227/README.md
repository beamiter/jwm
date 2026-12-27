# Small square RGBA area filters (2026-12-27)

Exact baseline `247e0117672203da5525847afd8cd84e036c4006`. RGBA
Fit uses specialized fixed 2×–6× square reductions and u32
premultiplied sums (maximum 36 × 255 × 255 = 2,340,900). This
keeps the exact integer rounding, zero-alpha RGB, per-output-row
cancellation, straight RGBA representation, source orientation, and
color normalization. The known-opaque JPEG path, non-square,
fractional, larger footprints, Gray, RGB and GrayAlpha dispatch
remain unchanged. The initial specialization of known-opaque 5×/6×
was rejected on measured regression, not published.

## Real decode and Fit, not native display

Rust 1.92.0 release on AMD EPYC 9V74, CPU 0. The paired test
`fit::tests::compare_square_rgba_fit_paths` runs actual decoder and
old generic vs new product dispatch on 3840×2160 RGBA (8,294,400
pixels), with full equality to old filter for each measured output.
Fixtures:

* bars: `preview-png-paired.py --fixture rgba`, 4K color marker and
  six grayscale composition witnesses, SHA256
  `bcc57af066817389285ff77ddf71b94828122de820d5e8ffee837f96a5c7906c`.
* texture: Pillow RGBA 128×128 tile from Python
  `random.Random(1234)`, four independent 0–255 samples per pixel
  in row order, tiled at 128-pixel boundaries and cropped by the
  3840×2160 raster, saved with default PNG settings. SHA256
  `62257f91325bc47b3db0eda2d147192633c1434d35010f63fa86909ba961c011`.

Two independent runs per fixture, seven sizes (2×–6×, unchanged 8×,
unchanged fractional 999×562). Per run 26 AB and 10 AA pairs per
size, alternating order; first two warmups per group retained in
CSV but excluded from statistics. 1008 total pairs including warmups
(4032 identical full output comparisons); 672 actual and 224 A/A
measured pairs. 480 measured pairs in the changed paths, 466/480
faster in Fit alone and 443/480 in decode+Fit. Fit-only copies input
outside the timing; total times include decoder and RGBA conversion.
P50 median, P95 nearest rank. Shared CPU scheduling noise is retained.

| Fixture / output | Fit P50 old→new ms | Fit P95 old→new ms | Decode+Fit P50 old→new ms | Decode+Fit P95 old→new ms |
|---|---:|---:|---:|---:|
| bars 1920×1080 | 23.405→14.049 | 31.232→19.476 | 31.988→22.182 | 40.623→30.322 |
| bars 1280×720 | 17.151→12.356 | 23.309→17.318 | 25.191→20.310 | 38.270→25.741 |
| bars 960×540 | 13.601→11.309 | 18.926→15.235 | 21.816→19.304 | 29.252→25.706 |
| bars 768×432 | 12.665→8.835 | 20.608→12.299 | 20.651→16.845 | 28.331→25.340 |
| bars 640×360 | 12.243→8.965 | 15.180→12.949 | 19.495→16.271 | 23.405→21.958 |
| texture 1920×1080 | 23.722→14.101 | 33.955→18.752 | 41.190→30.232 | 55.992→37.834 |
| texture 1280×720 | 17.369→12.143 | 20.469→15.812 | 33.755→28.681 | 40.937→36.539 |
| texture 960×540 | 13.373→10.602 | 17.939→13.121 | 29.323→27.382 | 39.159→48.924 |
| texture 768×432 | 12.445→8.654 | 14.829→11.010 | 28.249→24.809 | 35.451→31.731 |
| texture 640×360 | 12.475→9.286 | 14.663→12.686 | 28.539→25.632 | 33.858→33.630 |

Texture 960×540 total P95 regressed despite faster filter; do not
claim uniform decode+Fit tail gain. At 768×432 A/A Fit P50 bars
12.581/12.788 and texture12.495/12.528; texture A/A P95 22.094/66.736
shows shared-host tail noise. Unchanged 8× and 999×562 controls show
similar medians and noisy tails; there is no proposed change in those
branches. Raw data in [samples.csv](samples.csv).

## Correctness and native comparison

Locked all-feature release tests (including native JPEG) and
strict all-target Clippy; exact old integral against the new path
across alpha 0/1/128/255 and mixed alpha, scales 2–8, varied sizes,
every cancellation boundary, ICC and tRNS normalization, both
Quick Preview and Viewer thumbnail consumers. The old expanded
reference remains the generic integral path. 24 Python fixture,
receipt and pixel contracts passed including RGBA witness negatives.
The new private X11 workflow compares exact source binaries, same
geometry and input, color marker and premultiplied alpha witnesses,
cache revisit and all existing receipt gates. Original Gray/RGB and
GrayAlpha workflows remain applicable. Native desktop gain is pending
actual paired runner evidence; nothing here measures physical scanout.
