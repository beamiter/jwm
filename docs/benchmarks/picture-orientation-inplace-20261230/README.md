# Dimension-preserving JPEG EXIF orientation (2026-12-30)
Baseline bd3a003a8415fbc66c7943195aa550c0488b7ef4. EXIF 2, 3 and 4
(horizontal mirror, 180-degree rotation, vertical mirror) now reorder
the owned RGBA buffer. No second full image allocation. EXIF 5–8
transpose path, format admission, color management, pixel rounding,
source identity and cache recipe stay unchanged. Checks still occur
once per logical row (paired rows in orientations 3/4); partial
cancelled pixels are never returned. At 3840x2160 this removes a
33,177,600-byte (31.64 MiB) second pixel allocation, not a measured process RSS.

Actual locked jwm_content_image default-feature library on verified
Rust 1.92.0: 45 passed, 20 ignored. Original Cargo.lock SHA256
dd3d2df026e6340e70f72b84d2c4c5ee5c361d2569ded08a3daafe289c76bbec.
New tests preserve allocation pointer, complete RGBA including alpha,
odd/even/one-pixel dimensions, check every cancellation threshold;
existing real JPEG fixture with EXIF value changed to 2/3/4 decoded
through both Preview and Viewer, compared against independent mapping
of orientation 1. Local libjpeg native bridge and GTK absent.

## Matched raster stage, not full decode or GUI
Use `cargo test --release --locked --manifest-path crates/jwm_content_image/Cargo.toml --lib compare_dimension_preserving_orientation -- --ignored --nocapture`.
Pinned process separately CPU2/6; 24 pairs per orientation/size/CPU,
first four warmup per cell, ten AB and ten AA retained. Both inputs
cloned outside timing, baseline exact former loop including cancel
checks, full pixel comparisons after timing. AA old/old control;
AB old/new. All 288 raw pairs exact, 240 retained including controls.
114/120 retained AB faster. P95 is largest of 10 per cell; noisy AA
means tail values are observations not stable guarantees.

| CPU | EXIF | raster | Old P50/P95 ms | New P50/P95 ms | Faster |
|---|---|---|---:|---:|---:|
|2|2|1080p|2.372/25.171|1.171/10.867|9/10|
|2|2|4K|14.088/21.447|7.154/21.370|9/10|
|2|3|1080p|2.376/3.698|1.006/3.857|9/10|
|2|3|4K|11.332/21.812|4.964/8.882|9/10|
|2|4|1080p|4.181/6.046|0.752/2.226|10/10|
|2|4|4K|9.777/51.451|3.040/4.057|10/10|
|6|2|1080p|3.214/4.324|1.908/2.853|10/10|
|6|2|4K|12.443/32.467|7.787/13.768|10/10|
|6|3|1080p|1.752/3.103|0.839/2.016|9/10|
|6|3|4K|9.795/12.971|4.346/6.754|10/10|
|6|4|1080p|3.486/4.197|1.556/3.172|9/10|
|6|4|4K|14.491/18.348|4.198/4.783|10/10|

First variant reversed both rows then swapped for EXIF3, giving mixed
latency (see rejected logs); replaced with direct reversed pixel-pair
swaps. Raw final and rejected results preserved separately. No new
physical-screen, native libjpeg or full application speed claim.
