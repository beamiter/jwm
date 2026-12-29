# 4K PNG to 192px Picture gallery (exact 20×)

Baseline `3af2b557ea63f4f2caee93442720c5cbc1d34d01`. The original shared
image decoder admitted exact square reductions of 2–16 only, so a valid
3840×2160 static PNG reaching the real 192px gallery edge used the full-raster
fallback. This change additionally admits exactly 20 when the decoded row
band is at most 524,288 bytes (the prior worst case, 8192 × 16 × 4). For 4K
RGBA this is 307,200 bytes; sum-of-products ≤400×255×255 fits u32. Other
large factors, oversized bands, profiled/interlaced/animated inputs,
Viewer's EXIF/16-bit rules and the original pixel/input/axis limits are
unchanged. Opaque grayscale gallery retains its original fallback. All
streaming paths still finish the PNG reader, validate the trailer, and
check cancellation.

## Local production decoder tests and paired timings

Rust 1.101.0, Linux x86-64, AMD EPYC 9V74. `compare_square_twenty` uses the
actual shared crate's existing full decode + fit as the old arm, which is
the exact prior factor-20 production branch, and the actual updated public
Preview and Viewer thumbnail functions as the new arm. 3840×2160 patterned
8-bit L/LA/RGB/RGBA with varying alpha, all 82,944 output bytes per pair
compared; 192 paired observations per run including warmups and A/A, three
runs (576 total). The first run was not CPU pinned; two reruns pinned each
single process to one logical CPU. 10 measured pairs per series after first
2 warmups. A/A control compares two full-path calls; order alternates.

Gallery path selected medians (wall-clock ms, P50/P95 nearest rank across
10 measured pairs; P95 is the maximum here):

| Layout | CPU | Earlier P50/P95 | Updated P50/P95 | Faster pairs |
|---|---:|---:|---:|---:|
| LA | 2 | 19.918/31.833 | 12.535/17.030 | 10/10 |
| LA | 6 | 19.464/58.490 | 13.009/30.970 | 8/10 |
| RGB | 2 | 21.339/32.085 | 14.375/85.694 | 9/10 |
| RGB | 6 | 37.278/84.920 | 22.646/33.553 | 10/10 |
| RGBA | 2 | 38.198/61.960 | 25.368/47.090 | 9/10 |
| RGBA | 6 | 43.558/71.259 | 29.654/95.347 | 8/10 |

The Preview path also improved median times for all four layouts in both
pinned runs. Shared-host timing noise and slower P95 in some cases remain;
no claim that every tail improved. Opaque-gray gallery is a fallback
control, not a speedup. Actual application rendering, input-to-correct
visible result and cold storage are not timed here.

Separate child processes measured Linux `wait4` peak RSS, 6 alternating
pairs per layout and consumer (96 observations) with exact complete-output
hash equality. Python/Pillow/NumPy generate a separate fixed patterned PNG
fixture. The child startup floor in these runs was about 9,728 KiB; values
are total process peak, not absolute decoder allocations or GUI memory.
Gallery medians (KiB): L 10,868→10,898 (same fallback), LA 19,080→9,728,
RGB 27,158→9,728, RGBA 35,318→9,728 (~72.5% lower). Preview RGB/RGBA
showed similar reductions. All sample values, including A/A and slower
pairs, are preserved in the CSV files.

`cargo test --locked --all-features --release` passed 48 tests (19 ignored),
including exact 20x across layouts/geometry, valid and over-budget bands,
all previous source admission/cancellation/corruption controls. The new
ignored benchmark and memory probe were explicitly run. Locked all-feature
all-target Clippy with `-D warnings` and formatting passed. The local
system lacks the optional native JPEG C bridge and a display; this is not
an actual Picture application or native X11 acceptance.

## Reproduce

```sh
cd crates/jwm_content_image
cargo test --locked --all-features --release
cargo clippy --locked --all-features --all-targets -- -D warnings
cargo test --locked --all-features --release --no-run
# Use the exact executable printed by cargo (unittests src/lib.rs).
# Here BIN is its absolute path.
taskset -c 2 "$BIN" --ignored --exact streaming_png_probe::compare_square_twenty --nocapture --test-threads=1
taskset -c 6 "$BIN" --ignored --exact streaming_png_probe::compare_square_twenty --nocapture --test-threads=1
cd ../../docs/benchmarks/picture-gallery-square20-20261229
python3 make-fixtures.py
python3 rss_probe.py "$BIN" > rss-local.csv
```

Binary SHA256 `e30a80f8b2c196a4f787530d6112c458feced98459b87ea8ce9bfff4aa5626f0`.
Pillow 13.0.0 and NumPy 2.3.5 fixture SHA256:

* L `2dc20159958772eb92e2f0a13cb52627617f30c12b6f7348e172939e1ed3368a`
* LA `e3b522052ecadff282b12f53bc67497df736c45333b9bf2f6230ad09feef1da8`
* RGB `844ab50f81cfd0ebb68f68e0496e27a5e451871b8c16a175b6662ebbd4f9ccfc`
* RGBA `fb1386a1a6f7e16c9bbc4f696ac7a87305549e4108df553a22bc7a911bbaf6cc`

The independent paired native workflow runs the existing Picture gallery
journey on exact revisions, same compiler/flags, 72 RGB 4K PNGs, 24 first
page color markers, End/open/filmstrip/mirror/replacement/exact crop, three
fresh processes per session and ABBA four private X11 sessions. No native
results are claimed before the run completes.
