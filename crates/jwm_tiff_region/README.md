# Isolated TIFF region decoder

This is a Linux-only Rust backend used by the isolated JWM Picture/Viewer
TIFF probe and navigation-region workers. It is an alternative to the libtiff bridge in
the [region design](../../docs/content-suite/viewer-tiff-jpeg-region-design.md),
using the same tiff 0.11.3 identity already in JWM's root lock. The standalone
lock's registry packages all match identities in the root lock.

Scope: classic single-IFD TIFF, top-left opaque RGB8 chunky samples, strips or
tiles with uncompressed, LZW or Deflate compression. BigTIFF, multi-page,
sub-IFD, alpha, nontrivial orientation, ICC and other formats are not enabled.
Returned pixels are exact raw RGB samples with alpha 255, not a color-managed
display promise. No full-file verification: unrequested compressed chunks
are not decoded.

The file descriptor and length are supplied by the caller; positioned reads
don't mutate the shared cursor. The initial IFD extent and count are checked
before library initialization; metadata read budget 4 MiB, total read 64 MiB,
per native block 8 MiB, at most 1,024 touched blocks and 64 MiB cumulative
native block output, maximum 1,024 × 1,024 returned samples. Unsupported and
over-budget paths must remain distinguishable. Library allocation limits and
the worker's address-space/CPU/deadline gates are independent: the
input budget cannot alone establish a complete process resource bound.

## Reproduce the isolated benchmark

From this directory (the fixture generator requires NumPy):

```sh
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
python3 examples/make_fixture.py /tmp/jwm-tiff-region-owned.tiff
cargo run --locked --release --example region_bench -- /tmp/jwm-tiff-region-owned.tiff
```

2026-12-25 Dot-owned Linux, Rust 1.101, owned 8,003 × 4,001 RGB8 deflate
TIFF (100,702,232 bytes, 256 × 256 tiles), warm filesystem, 24 paired 513 × 511
ROIs, alternating order after two discarded warmups:

| Path | P50 | P95 |
|---|---:|---:|
| Same tiff library full decode + RGBA crop | 80.358 ms | 109.726 ms |
| Bounded region decode + RGBA | 1.516 ms | 2.326 ms |

All sampled pixels matched both full decode and the independent fixture
formula. Region reads accounted for about 2.06% of the file, including
metadata, with no whole-image RGBA allocation. File open excluded from both
timings; no physical display, Viewer startup, compositing, cold disk,
libtiff comparison or process resource measurement is included. This is
approximately 53× P50 / 47× P95 on this **isolated workload**, not a whole
Picture app speedup. Earlier two local paired groups also favored the bounded
region path; use same-machine controls rather than comparing across runners.

## Integration gate

Next: route only approved profiles through an isolated Viewer worker, with
same-source version checks, existing output and byte-credit accounting,
original CPU/AS/deadline caps, source replacement/cancellation tests, and
real native 1:1/fit/pan capture. A sparse overview that exceeds the native
block budget must remain explicitly unavailable or be served by a separately
validated native thumbnail/pyramid; do not silently fall back to full decode.
Keep PPM/BMP and existing small-image behavior unchanged. Validate additional
profile/tag combinations and malformed IFDs under the worker boundary before
enabling any untrusted-source route.

The worker-facing `probe` validates the bounded directory and reports source
geometry without decoding samples. `assess_region` uses the exact same
geometry, block-work and declared compressed-byte admission as `read_region`;
it returns a conservative native-byte charge, not measured process memory
or completed pixels. Do not cache admission as proof of source identity:
all calls require the original pinned version checks in the worker.

The 8,003 × 4,001 example has 512 native tiles. Its Viewer-style fit request
(step 8, 1,001 × 501 output) would charge 96 MiB of native tile work, exceeding
the 64 MiB cap. Both assessment and decoding reject it. The test also checks
that step 512 would merely yield 16 × 8 samples (not a successful fit);
exact 1:1 odd-edge samples remain available. The benchmark includes the same
fit rejection and exact odd-edge check on the actual Deflate fixture.

## Partitioned exact overview backend

The single-region fit rejection above remains unchanged. The new
`plan_overview` splits the original fit lattice into disjoint sampled native
block ranges (maximum 16 chunks, 32 MiB and 512 blocks per chunk, 256 MiB total
native work). It refuses excess geometry rather than reducing the original
fit resolution. Each region still uses the original decoder limits, including
compressed-byte admission and the 64 MiB read cap. The worst-case sum of input
read caps is 1 GiB; no aggregate deadline or process resource promise is
implied by the plan. `assemble_overview` accepts a sequential callback, checks
dimensions, exact block count and bounded read receipt, and returns no partial
frame on error or cancellation.

The 8,003 × 4,001 Deflate tiled fixture produced four chunks, 501,501 exact
samples at the original step 8, 96 MiB total native work, and 114,361,032
source bytes read. One release backend observation was 27.26 ms (all samples
checked independently against the fixture formula). This is not an isolated
child, Viewer or display timing. A second regression uses actual Deflate
strips with odd block boundaries, verifies all pixels and confirms the
ordinary fit request remains rejected. Geometry tests cover sparse and odd
tile/strip shapes; error and cancellation do not return partial pixels.

Viewer Fit is **still unavailable** on navigation-only sources. The next
integration must keep the existing immediate 1:1 path, execute one isolated
region child at a time, retain packet and assembled-image credits, check the
pinned source and generation before and after each child, and use one absolute
overall deadline. Do not run the whole partition in a single child or treat
this backend result as native GUI acceptance.
