# Native-endian grayscale Cairo pixel preparation

Baseline b26140a701a6a734d73668e2076cdd99854cf6fd. The Viewer previously
converted an owned Luma8/LumaA8 DynamicImage to RGBA8 through image's
color-space cast and then traversed it to premultiply for Cairo. The guarded
new path emits native-endian premultiplied ARGB32 directly for canonical
8-bit sRGB gray buffers. All other color spaces, noncanonical backing arrays,
RGB and RGBA retain their existing paths. Pixel/working-set admission is
unchanged; no new cancellation or memory-budget relaxation.

The exact before/after prepare_image functions, decoded_rgba, and
prepare_surface_pixels were extracted into probe.rs. The minimal
PreparedImage/DecodedImage storage wrapper retains dimensions and Vec bytes;
no GTK or Cairo surface is constructed. Rust 1.101.0, image 0.25.10 and
all 7 dependency registry checksums match the production app lock. The
probe lock is intentionally separate and does not change the product lock.
Exhaustive 65,536 luminance/alpha combinations, non-sRGB and overallocated
backing fallback and default sRGB admission passed; the extracted regression
and strict all-target Clippy passed. Local full GUI build unavailable.

To reproduce: create a scratch package, copy probe-Cargo.toml and
probe-Cargo.lock as Cargo.toml and Cargo.lock, and probe.rs to src/main.rs.
Build cargo test --locked --release and cargo build --locked --release,
using CARGO_TARGET_DIR=/tmp/jwm-gray-final2-target. Run measure.py on
a quiet Linux host with at least two permitted CPUs. It writes
final-pairs.csv (rename to pairs.csv for summarize.py). Each process
creates its source before timing, then times only the old/new Cairo pixel
preparation and writes the result for exact SHA256 comparison. wait4 RSS
covers the whole isolated process, not just conversion. AB/BA order and
same-reference AA control are retained. The exploratory direct capacity
version was not adopted; the final comparison runs the actual exact
guarded code and separate AA controls.

96 AB/BA and 96 AA pairs, 384 process observations across logical CPUs 1
and 5; 4K, 1024x8192, 1080p, smooth and textured Gray and GrayAlpha.
All 96 candidate timings were faster; all 192 pairs match complete
native-endian pixel bytes and dimensions. Raw CSV SHA256
221291a8406d0a29012b311690bbf2ca759d4d9b452653ff9282e2a10ea92f49.
Binary SHA256
38614bcdc8080cb09af0bae94104de71aed4c3c4c64a562ea309c36527440a0b.

## 4K preparation P50 (ms, four pairs per case)

| CPU | Layout | Texture | Reference | Direct |
|---|---|---|---:|---:|
|1|Gray|smooth|141.669|26.891|
|1|Gray|textured|145.159|23.288|
|1|GrayAlpha|smooth|150.578|24.690|
|1|GrayAlpha|textured|160.438|27.179|
|5|Gray|smooth|128.754|16.044|
|5|Gray|textured|135.323|28.793|
|5|GrayAlpha|smooth|196.448|43.258|
|5|GrayAlpha|textured|232.134|26.471|

All four-sample group nearest-rank P95s also improve; these small samples
should not be treated as a stable production tail distribution. AA timings
vary, but the direct path beats the reference in all final AB pairs.
Large process RSS is essentially flat (4K Gray ~40.5 MiB, GrayAlpha ~48.4
MiB). This is CPU pixel preparation only, not compressed-file decode,
Viewer first visible frame, full app speed, GPU or physical display.
No claim of whole-app SOTA.
