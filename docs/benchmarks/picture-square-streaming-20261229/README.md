# Bounded square PNG Fit and Picture gallery thumbnails

Baseline 0935d000ddca1e3b05084c50b037be3dc4632cdc, shared image library blob
5d60cafbc6bc3223e6590e6ecc6abc9d0d9bb128. Candidate library blob
941e1004f75c4332619a8f64933c8ce2357908af.

* Quick Preview now streams exact square reductions for every factor 2–16
  (new: 7, 9, 10, 11, 13, 14, 15). The eight existing const specializations
  remain; new factors share one dynamic specialization per packed layout.
  The same integer premultiplied sums and rounding produce byte-identical
  output, with at most 16 source rows resident. No new size limits,
  transformation, CRC, trailer or ICC exceptions.
* Picture's real gallery worker uses `decode_viewer_thumbnail` at edge 192.
  Now it shares the exact-square path only for eligible PNGs with at least
  2,000,000 source pixels and non-opaque-gray packed output. The original
  Viewer admission remains: 16-bit and EXIF inputs rejected by that
  consumer still fall back, profile/animation/unsupported inputs retain
  old handling, and late EXIF returns to the old reader. Fractional,
  small, opaque-gray, factors over 16, original-pixel display and JPEG are
  unchanged. Original error precedence is retained for zero edge.
* New-factor arithmetic uses at most 16² * 255² per channel (< 2²⁴),
  with bounded source width (8192), band <= 524,288 bytes, and final
  non-interlaced PNG completion/CRC before success.
* There is no change to physical image coordinates, file identity,
  cache recipe, source version, path validation, or application rendering
  policy.

## Paired actual Rust decoding, not GUI time

Dot Linux, official checksum-verified Rust 1.101.0, locked crate
dependencies, pure-Rust PNG reader. Actual candidate and exact former full
sample path in the same release test process; full pixels, dimensions and
alpha compared in every arm. Final binary SHA256:
`412c2a8bc6751b416732761520c3914fea369a13e79fad465d90e341bd6319c8`.
Times are shared-host elapsed milliseconds, not physical input-to-display.
Final rounds pinned CPU 2. P95 is nearest rank (the largest of 8 or 10).
AA means two exact baseline invocations, interleaved with AB, and the
first two trials of each arm are warmups.

All 5,056 pairs are retained, including the earlier exploratory runs;
preview 3,136, viewer 4K 960, viewer edge192 960. Preview pilot1 used 8
AB/AA per group; later preview rounds 12. Gallery uses 10 AB/AA per group.
Pilot viewer first admitted all exact factors, then excluded small
rasters, then excluded opaque gray; those rejected small/gray timings are
kept in the CSV. Final candidate limits the new gallery path by the data,
not by relaxing correctness. For preview, all new factors avoid a full
source raster; timing tails can be noisy and some are worse, e.g. final
RGB10 and RGBA10 P95. Do not claim universal latency improvement.

| Final actual 192px gallery entry point | P50/P95 ms old → new | faster pairs |
|---|---:|---:|
| RGB 1920×1080, 10× | 5.665/7.355 → 3.083/5.227 | 8/8 |
| RGBA 1920×1080, 10× | 8.593/26.756 → 5.267/6.455 | 8/8 |
| LA 2880×1620, 15× | 10.415/13.862 → 6.068/8.298 | 8/8 |
| RGBA 2880×1620, 15× | 17.268/26.568 → 12.857/15.137 | 8/8 |

Final 4K Quick Preview RGBA 10× P50 27.150→20.601 ms, P95
40.312→61.315 (mixed tail); 15× P50/P95 52.255/83.086→35.229/61.133 ms.
The 4K viewer API comparison uses other edges; real gallery 192px
4K factor 20 remains on the existing fallback, not this optimization.

## Isolated process peak RSS

Each arm launches a separate exact Rust test, uses wait4(2) RSS in KiB
and compares output digest; three paired observations per layout/factor.
The launch/test runtime contributes a roughly 11,008 KiB floor, not a
measurement of allocations or full-app RSS. All 480 process observations,
including earlier pilots, are in memory.csv.

| final measured fixture | full median KiB | streaming median KiB |
|---|---:|---:|
| 4K RGBA Quick Preview, 10× | 37112 | 11008 |
| 4K RGBA Quick Preview, 15× | 37064 | 11008 |
| 2880×1620 RGB gallery edge192, 15× | 17112 | 11008 |
| 2880×1620 RGBA gallery edge192, 15× | 22104 | 11008 |

Actual 1920×1080 RGBA gallery RSS 11264→11008 is near the test-process
floor. No peak-memory claim for opaque grayscale gallery, which retains
the original path.

## Verification and native follow-up

47 locked all-feature Rust tests passed (18 ignored in normal execution,
three paired suites explicitly exercised); strict all-target Clippy and
rustfmt succeeded. The installed machine has no libjpeg development
package, so native JPEG bridge was not exercised; this change is PNG only.
A pre-existing Rust1.101 test-only chunks_exact lint in fit.rs is fixed by
equivalent as_chunks iteration (no assertion changes). Added exact all
layouts/factors, midstream cancellation, CRC/truncation, factor17 fallback,
Viewer rejection and profile, zero-edge errors and actual gallery API
pixel comparisons. 38 Python fixture/receipt/pixel-contract tests passed.

Separate Files 10× ABBA X11 workflow pins the baseline above and tests
1800×4480 → 180×448, under the unchanged 8,388,608 pixel cap. The
existing native-app CI also now exercises actual Picture 1920×1080
gallery at edge192 (24 correct thumbnails, end/open, strip selection,
replacement, crop/mirror); retains original fixture and all original
gates. Local GTK/Xvfb unavailable: no native display acceptance claimed
until those remote jobs really execute. The gallery receipt names expected
raster geometry, not a direct trace proving the stream branch.

## Reproduction

```sh
cargo test --locked --release --manifest-path crates/jwm_content_image/Cargo.toml --all-features
# Run each ignored test with --ignored --nocapture --test-threads=1;
# pin the resulting release test binary to CPU 2 where available.
# preview: streaming_png_probe::compare_additional_square_streaming
# viewer 4K: streaming_png_probe::compare_viewer_square_thumbnail
# real gallery edge: set JWM_GALLERY_EDGE_192=1 for the viewer test
python3 summarize.py preview-final preview.log preview-final.csv
python3 make-fixtures.py /tmp/png-4k-owned 3840 2160
python3 memory.py /tmp/png-4k-owned /path/to/release-test-binary preview-rss.csv
python3 make-fixtures.py /tmp/gallery-owned10 1920 1080
python3 make-fixtures.py /tmp/gallery-owned15 2880 1620
PNG_CONSUMER=viewer PNG_VIEWER_EDGE_192=1 python3 memory.py /tmp/gallery-owned /path/to/release-test-binary gallery-rss.csv
```

The generator requires new owned directories. For the 4K viewer RSS
comparison set PNG_CONSUMER=viewer without PNG_VIEWER_EDGE_192.
