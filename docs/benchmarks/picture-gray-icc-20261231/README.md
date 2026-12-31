# Gray ICC decode: bounded in-place expansion (2026-12-31)

Baseline: `4f0aa955865f1c900cbb8ccf8a9cd47a9ef6460e`. Product decoder:
`crates/jwm_content_image/src/icc.rs`. Rust 1.92.0 (official component
SHA-256 verified), locked moxcms 0.8.1 and png 0.18.1. The unchanged
crate lock SHA-256 is
`dd3d2df026e6340e70f72b84d2c4c5ee5c361d2569ded08a3daafe289c76bbec`.

An embedded grayscale ICC profile requires expanding Gray to RGB or
GrayAlpha to RGBA. Previously both complete rasters were live during
conversion. The new path grows the original vector and visits rows in
reverse; nonoverlapping input/output rows go directly through the same
moxcms transform. Row zero retains scratch, and alpha is restored from
the original bytes. The allocator can relocate on growth. Initialization
polls cancellation every 256 KiB, and conversion still polls per row.
RGB/RGBA, profile admission, transform settings and malformed input
checks retain their earlier paths. No new cache or on-disk files are
introduced by the product change.

## Actual paired isolated decoder processes

Synthetic static PNGs, the same linear Gray ICC profile and varying
luminance/alpha bytes, dimensions 3840x2160, 1920x1080, 1024x8192,
127x8192. Exact production `decode_viewer_samples` in a Release test
binary, with only the baseline implementation selected by a private
test-only switch. Each process reads its original PNG, times decode
through successful return, then writes the complete result; Linux
`wait4().ru_maxrss` includes process startup, source read, decode and
writing result. Process peak RSS is not a count of live Rust allocations.
CPU affinity 2 and 6, eight alternating AB/BA pairs per combination,
128 pairs. All 128 pairs have identical geometry, layout and SHA-256
of every output byte; 128 A/A baseline process pairs also match.
The benchmark binary SHA-256 was
`2ce89845beea407ef9774f671a69ee480f0dae07e4c8e0f115604d65fbbf9174`.

Median actual process peak RSS (KiB):

| CPU | PNG | baseline | candidate |
|---|---|---:|---:|
| 2 | 3840x2160 Gray | 35534 | 27354 |
| 6 | 3840x2160 Gray | 35516 | 27320 |
| 2 | 3840x2160 GrayAlpha | 51780 | 35612 |
| 6 | 3840x2160 GrayAlpha | 51796 | 35650 |
| 2 | 1024x8192 GrayAlpha | 52290 | 35914 |
| 6 | 1024x8192 GrayAlpha | 52292 | 35906 |

All 112 pairs outside the narrow opaque 127x8192 case had lower
peak RSS; the narrow opaque case was essentially flat. The 4K
GrayAlpha medians fell by about 31%. A/A peak RSS was nearly stable;
decode times had substantial A/A host noise and mixed AB medians, so
no general latency or tail-speed improvement is claimed. Earlier
private alternatives were not published. This covers decoding, not
GTK compositing, display scanout, total Picture RSS or physical input.

## Reproduction

In a clean disposable copy containing the candidate, obtain the
baseline module from the exact baseline commit. The preparation script
adds a private test-only selection and fixture; never run it on an
ordinary checkout intended for publishing.

```sh
git show 4f0aa955865f1c900cbb8ccf8a9cd47a9ef6460e:crates/jwm_content_image/src/icc.rs > /tmp/icc-base.rs
d=docs/benchmarks/picture-gray-icc-20261231
python3 "$d/prepare.py" crates/jwm_content_image/src/icc.rs /tmp/icc-base.rs
cargo test --locked --release --no-run --manifest-path crates/jwm_content_image/Cargo.toml
# Use the exact jwm_content_image test executable printed by Cargo.
python3 "$d/measure.py" /path/to/test-executable ab.csv
python3 "$d/measure.py" /path/to/test-executable aa.csv AA
python3 "$d/summarize.py" ab.csv aa.csv
```

Use `JWM_BENCH_CPUS` for two available logical CPUs. Raw CSV contains
the individual paired decode times, peak RSS and output hash. The
ordinary production test suite (all features, 52 passed, 20 existing
ignored) and strict all-target Clippy passed without the private
benchmark switch. New regressions include 60 actual encoded PNG
geometry/profile/alpha cases against the forward out-of-place reference,
cancellation during initialization and conversion, malformed shape and
existing RGB, JPEG and other pixel gates. Native desktop/GUI acceptance
is a separate step.
