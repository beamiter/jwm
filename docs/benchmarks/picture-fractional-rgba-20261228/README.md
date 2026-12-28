# Large fractional RGBA Fit (2026-12-28)

Baseline `8cae4017e02ed68016bb346f8a4558e6d92253c6`. The common Preview
and Viewer thumbnail filter preserves straight RGBA output, integer
premultiplied accumulation, alpha zero handling and cancellation boundaries.
At most 8192 × 255 × 255 fits into the horizontal u32 sum. The vertical
weighted accumulation and final rounding still use u64. No intermediate
rounding or alternate color transform. Integer reductions, smaller
fractional footprints, packed Gray/GrayAlpha/RGB and known-opaque JPEG
remain on their existing paths; the candidate is selected only for
fractional RGBA with horizontal source/output ratio at least eight.

An exploratory ratio-three dispatch had worse fit median at 1278×719
and inconsistent tails at 999×562 and 776×437, so those paths were not
changed. The following repeated final trials measure the restricted
production dispatch, not the wider exploratory candidate.

## Real decode + Fit backend benchmark

Rust 1.92.0 release, locked all features, AMD EPYC 9V74, CPU 0. Run
`fit::tests::compare_fractional_rgba_fit_paths` with
`JWM_PNG_RGBA_BENCH` pointing to either 3840×2160 fixture:

* RGBA bars fixture via `preview-png-paired.py ROOT --fixture rgba`,
  SHA256 bcc57af066817389285ff77ddf71b94828122de820d5e8ffee837f96a5c7906c.
* RGBA texture: Pillow 128×128 tile filled row-major with four bytes
  per pixel from Python random.Random(1234).randrange(256), repeated
  and cropped to 3840×2160, saved as PNG with default settings;
  SHA256 62257f91325bc47b3db0eda2d147192633c1434d35010f63fa86909ba961c011.

Two runs per fixture; 14 AB and 6 AA alternating pairs per fitted
size, first two warmups excluded per group. Input copy is not timed in
Fit-only; total includes actual PNG decode and the production dispatcher.
Each arm at both boundaries is compared to the full old raster (no
sampling), including hidden alpha and output geometry. A/A retains the
old filter in both arms; shared-host tail variation is not removed.
P50 is median, P95 nearest rank. Raw rows in samples.csv.

| Fixture / output | Fit P50 old→new ms | Fit P95 old→new ms | Total P50 old→new ms | Total P95 old→new ms |
|---|---:|---:|---:|---:|
| bars 300×169 | 27.557→15.071 | 35.320→19.902 | 38.795→24.281 | 46.277→29.335 |
| bars 382×215 | 31.226→19.088 | 144.403→23.194 | 42.254→29.096 | 52.716→34.690 |
| bars 478×269 | 31.807→22.556 | 37.105→27.647 | 42.598→33.054 | 52.546→154.993 |
| bars 549×309 | 36.125→36.086 | 44.791→49.528 | 45.983→47.272 | 69.427→156.360 |
| bars 776×437 | 40.912→44.131 | 46.339→68.188 | 51.098→51.855 | 61.111→173.295 |
| texture 300×169 | 29.366→16.123 | 38.018→25.282 | 49.813→35.098 | 60.403→45.688 |
| texture 382×215 | 33.232→18.387 | 44.080→38.389 | 53.771→36.887 | 60.401→61.901 |
| texture 478×269 | 37.163→22.900 | 45.060→34.727 | 53.609→46.253 | 70.553→62.954 |
| texture 549×309 | 32.750→32.539 | 44.234→42.778 | 52.468→53.365 | 66.403→65.697 |
| texture 776×437 | 41.431→41.104 | 49.185→81.792 | 61.865→60.435 | 116.519→79.742 |

400 pairs including warmups, 1600 exact full raster comparisons. 144 measured changed-path pairs; 139 faster Fit, 131 faster total. 96 measured unchanged AB controls and 80 A/A controls. The 478×269 bars total tail and 382×215 texture total tail did not improve; no claim of uniform whole-chain tail reduction.

35 locked all-feature release tests, 9 ignored benchmarks and strict all-target Clippy passed. ICC (non-identity profile), alpha preservation, both shared consumers, exact fractional edges, maximum-axis and tall-footprint cancellation counts are checked. 27 Python fixture/receipt/observer contracts passed, including new wide RGBA source 8191×1023, six alpha witnesses and exact same-output fractional >=8× geometry. A new pinned private X11 ABBA job measures real Files preview. It has not yet run; no display or physical scanout claim.

## Native fixture geometry correction

The first actual X11 run
[52243977083](https://github.com/beamiter/jwm/actions/runs/52243977083)
failed **on the baseline**, before any candidate samples. The failure
artifact 18030456040 shows the 8191×1023 PNG decoded to 768×95 and reached
after-paint (59.110 ms), but the existing 5×5 window-center color poll
timed out. There was no captured screenshot, so the exact position of that
failed window's image is not established. The product centers the picture
in the content area below two header rows, not the whole window. A model
with 80 px top chrome reproduces the center miss for the former wide
fixture and preserves its valid image-center marker. The new portrait
2047×4095 fixture (8,382,465 pixels) exercises the same >=8× fractional
horizontal reduction with more vertical room; modeled 64/80/120/144 px
chrome all pass the existing marker bars and six alpha checks. Exact
before/after source, raster and sample counts, cache receipt, timeout and
actual X11 pixel gates are unchanged. This is a fixture correction, not
a demonstrated fix of a product rendering regression. The updated
actual paired run remains required.
