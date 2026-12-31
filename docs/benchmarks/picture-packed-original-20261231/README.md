# Packed-original RGBA expansion: peak process memory

Baseline: 6022cd781b6e6d11c9fadaa7459cd67466a4fa30. The new path
only admits checked, canonical packed Gray, GrayAlpha or RGB rasters
of at least 2,000,000 pixels. It grows the existing allocation, initializes
the added tail in cancellable 256 KiB pieces, and expands backward by row.
The first overlapping rows use one row scratch. The allocator may relocate
the buffer. Size admission, straight alpha and hidden color, small and
already-RGBA paths, and per-row cancellation remain intact. Large conversions
add cancellation checks; no partially converted raster is returned.

## Reproduce

On Linux, copy probe.rs into crates/jwm_content_image/examples/packed_original.rs
in two separate source snapshots (baseline and candidate). Build both with
the locked Cargo graph, Rust 1.101.0, separate CARGO_TARGET_DIRs:
`cargo build --locked --release --example packed_original --features disk-cache`.
Copy the executables to /tmp/jwm-packed-old and /tmp/jwm-packed-new.
Run make-fixtures.py then measure-original.py (uses private /tmp files; run
only one measurement process at a time). The latter writes original-pairs.csv;
rename to pairs.csv to run summarize.py. The fixtures are generated from a
deterministic row/column/channel formula, with alpha and hidden colors.
Each decoded Original RGBA frame is checked independently against that
formula, including exact geometry and SHA256 of all pixels.

Two pinned CPU IDs (1, 5), same machine, warm tmpfs, four alternating AB or
BA pairs per fixture and CPU, and four baseline-only AA pairs. Separate
processes with wait4 peak RSS; duration is inside the real production
decode_preview_image Original PNG entry point, excluding input file read and
output write. RSS includes process startup, read, decode and output write.
512 process observations, 128 AB/BA pairs and 128 AA pairs, all exact.
Raw SHA256 c5f772bf9e6b17f7b949e1f50b2ed40589b7518fac7020accf89da244e4257c4.
Baseline binary SHA256 95c6d9d7b3fa7ad2499d15b1032beb14eefb87667181efcfcc205420b7f6eca6;
candidate 031819b04b613ec9fed0ab7ace2f7a5b9b742b5d28c55fb237a31a6b96319ee7.

## Median peak RSS (MiB)

| Fixture | CPU 1 baseline → candidate | CPU 5 baseline → candidate |
|---|---:|---:|
| 3840×2160 Gray | 41.09 → 33.19 | 41.09 → 33.14 |
| 3840×2160 GrayAlpha | 49.19 → 33.39 | 49.18 → 33.33 |
| 3840×2160 RGB | 56.97 → 33.30 | 57.04 → 33.29 |
| 1024×8192 Gray | 41.55 → 33.63 | 41.60 → 33.64 |
| 1024×8192 GrayAlpha | 49.67 → 33.64 | 49.63 → 33.65 |
| 1024×8192 RGB | 57.96 → 34.04 | 58.04 → 34.04 |

All 48 large packed AB/BA pairs have lower RSS, around 19% Gray,
32% GrayAlpha and 41% RGB at 4K. Already-RGBA controls are essentially
flat. Some smaller fixtures encounter a ~14 MiB measurement floor;
do not infer an exact allocation saving from those RSS observations.
Decode times are mixed and AA timing varies substantially; no stable
wall-time improvement is claimed (e.g. 4K GrayAlpha CPU 1 26.73→30.84 ms,
CPU 5 37.17→27.78 ms). This is a shared decoder process improvement,
not Viewer window memory, GPU memory, physical display or GUI latency.

Local locked disk-cache library test run: baseline 52 passed/20 existing
ignored; candidate 53 passed/20 existing ignored, including the existing
small exact cancellation-count checks and new large forward-reference
pixel/early, growth, first and last row cancellation checks. After an
equivalent test assertion spelling adjustment for Rust 1.101 Clippy, the
new test and strict all-target disk-cache Clippy passed. Rustfmt passed.
Local libjpeg development and full native display were unavailable;
these are not native-JPEG or X11/Wayland GUI acceptance.
