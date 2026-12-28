# Fractional packed RGB Fit (2026-12-28)

The weighted packed RGB path previously recalculated horizontal overlap
and multiplied the vertical weight for every contributing pixel. For
horizontal reductions of at least 3:1, the new path precomputes two edge
weights, sums full-width interior RGB samples, and applies the vertical
weight once per source row. Integer distributivity preserves all sums and
the original single final round. Horizontal intermediates are bounded
by 8192 * 255; output sums use u64. The column plan remains O(output
width). No persistent cache/version change; no allocation proportional
to source pixels for the weight plan. Integer square paths, smaller
fractional reductions, alpha/gray layouts, source bounds, and cancellation
checks (including tall-footprint checks) are unchanged.

## Matched release benchmark

* Exact parent: c06829aa1084b7312ee0753761ae466619586fc6.
  Same test executable calls both the previous weighted filter and
  the product dispatch, and compares both with the old full raster.
* Rust 1.92.0, CPU 0 affinity, AMD EPYC 9V74, locked release,
  warm-file bytes, no concurrent build. Two synthetic 3840x2160 PNGs
  (bars and texture) within the existing 8 MiB source limit.
  Initial texture outside this limit was rejected and not timed.
* 3 invocations per fixture, 7 geometries, 14 AB/BA pairs each,
  first 2 pairs per geometry/invocation warm-ups, all raw samples retained.
  588 total pairs; 504 measured, of which 288 use the changed path,
  216 are unchanged-path controls. Both Fit and actual PNG decode+Fit
  arms compare every RGBA byte (2352 complete raster comparisons).
  In changed arms 282/288 Fit and 276/288 full decode+Fit pairs were
  faster. The small-reduction unchanged controls show natural noise;
  early experimentation with the new path for near-1:1 fit regressed,
  so that path is deliberately not enabled.
* The first two invocations per fixture used test-binary SHA-256
  `5213fb7fa2f6589642aefcfefc48e0d0a18ee07ac4ec97dbcc2ff2fb1353382c`.
  The final invocation used
  `431cccae21cd049d9ee94f5cb7c175866d101d515cb8bee2adbd0088729b8fbb`,
  with identical product code plus a new profile/transparency test.
  Initial bars measurement briefly overlapped offline Python fixture
  checks; repeat and confirmation ran without other test/compile jobs.
  No outlier removal.

| Fixture and output | Fit P50 old/new (ms) | Fit P95 old/new (ms) | Decode+Fit P50 old/new (ms) | Decode+Fit P95 old/new (ms) |
| --- | ---: | ---: | ---: | ---: |
| Bars 1278x719 | 44.115 / 31.969 | 70.354 / 52.203 | 49.640 / 39.083 | 87.685 / 50.323 |
| Bars 999x562 | 39.927 / 24.051 | 59.064 / 35.911 | 45.899 / 29.885 | 82.428 / 72.257 |
| Bars 776x437 | 33.901 / 18.195 | 38.190 / 27.614 | 39.799 / 24.405 | 48.680 / 28.803 |
| Bars 300x169 | 27.897 / 9.669 | 40.253 / 12.680 | 35.835 / 15.195 | 48.065 / 19.501 |
| Texture 1278x719 | 43.992 / 32.178 | 82.956 / 52.917 | 100.827 / 87.589 | 114.698 / 130.973 |
| Texture 999x562 | 37.288 / 23.277 | 42.269 / 29.748 | 90.628 / 78.505 | 128.700 / 96.881 |
| Texture 776x437 | 33.239 / 17.692 | 41.806 / 21.191 | 88.296 / 72.867 | 131.856 / 92.547 |
| Texture 300x169 | 25.735 / 9.057 | 30.808 / 12.107 | 82.814 / 64.719 | 103.703 / 86.202 |

All eight changed groups improved Fit P50/P95; texture 1278x719
decode+Fit P95 regressed, so no universal end-to-end latency claim.
These are CPU stages, not GTK drawing, first visible pixel, whole
Picture app, scanout or physical desktop results. The new dedicated
private-X11 same-run before/after workflow uses a 3839x2159 opaque
RGB fixture and rejects cached cold results, square/integer-only
output, unsupported reduction ratio, mismatched geometry, and wrong
visible markers. Its successful execution is still pending at publication.
Native timing is reported independently of the CPU benchmark.

## Reproduce

Generate the two synthetic PNGs (Pillow 13.0.0, NumPy) using
`python make-fixtures.py <new-directory>`. Input SHA-256:
bars `df1f0755e7bdfdf1792535275e96c5e957b47e0c68e3629c755a8203cbe0e74e`,
texture `40896c322aeaf82d773675db2cac4a02cc3555075d645826030b3f86ddf259e5`.
PNG compressor versions may change the compressed bytes.
Run the locked commands once per fixture (repeat three times):

```sh
cargo test --release --locked --manifest-path crates/jwm_content_image/Cargo.toml --features disk-cache
JWM_PNG_RGB_BENCH=/absolute/path/rgb-bars.png taskset -c 0 cargo test --release --locked \
  --manifest-path crates/jwm_content_image/Cargo.toml --features disk-cache \
  compare_fractional_rgb_fit_paths -- --ignored --nocapture --test-threads=1
```

34 Rust tests passed (8 ignored benchmarks); release all-target strict
Clippy and format checks passed. Actual RGB PNG preview and viewer
thumbnail compare with the original weighted filter, including
embedded sRGB profile and RGB tRNS normalization; alpha-path tests,
extreme-width and tall cancellation-count checks retained. 25 Python
fixture/receipt tests passed, including the new fractional gate.
Raw samples: [samples.csv](samples.csv).
