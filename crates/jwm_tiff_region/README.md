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

Viewer now offers explicit Fit on admitted navigation-only sources using the
same partition plan and isolated region workers, without delaying the initial
1:1 navigation. See the Viewer region rendering documentation for its
absolute deadline, source checks and shared credit. The backend benchmark
remains distinct from actual GUI acceptance.

## Reused chunk buffer and packed-row projection (2026-12-27)

The worker retains only one admitted RGB8 chunk buffer per region, validates
the decoder's sample type, stride, plane count and extent before reuse, and
uses the same complete chunk expansion as `read_chunk`. It converts the
selected RGB samples to RGBA by bounded row slices. Cancellation checks remain
at every block and output row. Directory validation, compressed-byte and
native-byte admission, decoder limits, receipt counts, original lattice,
isolated worker credit and source-version checks are unchanged.

On Dot-owned Linux with Rust 1.92, exact source baseline
`3753ba09b42c5627d5a3ff8e662264f085049649` and this implementation were compiled
in the same release executable against the same locked tiff 0.11.3. An exploratory three-arm group and two groups with the final implementation,
each with 24 measured regions per combination (two warmups each,
permuted or alternating order; final two groups pinned to CPU 4), compared 8,003 × 4,001
opaque RGB8 Deflate and uncompressed tiles, and LZW strips. All 1,080
measured before/after pairs across the two candidate iterations (720 with
the final allocation-growth guard) matched dimensions, every RGBA byte, source
bytes read and decoded block counts. Representative final-group times
(warm filesystem, File open excluded, not a Viewer frame measurement):

| Native decode + projection | P50 before → after | P95 before → after |
|---|---:|---:|
| Deflate tiles, 1,024 × 1,024 | 3.00 → 2.35 ms | 3.71 → 2.83 ms |
| Uncompressed tiles, 1,024 × 1,024 | 2.39 → 1.67 ms | 4.17 → 2.72 ms |
| Uncompressed tiles, 3,072 × 3,072 at step 4 | 3.71 → 3.14 ms | 3.98 → 3.55 ms |

Small-region tails varied; LZW is predominantly decompression-bound, with no
stable latency gain. A separate instrumented allocator run for uncompressed
tiles (x=127, y=91, 4,000 × 3,000 at step 32, 192 chunks) recorded 621→430
allocation/reallocation calls and 37,887,558→335,430 **cumulative requested
bytes** (about 113× less). This is not peak RSS, filesystem bytes, or a
113× latency improvement. The equivalent sample pixels and read receipts
were identical. An independent local differential also covered 4,680
single-byte IFD/header/data mutations and three bounded requests, including
2,343 successful decodes; all accepted pixels/read receipts or rejected
error categories matched.

To repeat the final pair and allocator measurements in a disposable checkout,
copy the templates to separate example directories and supply the exact
historical source (do not replace a working checkout's product files):

```sh
git fetch origin 3753ba09b42c5627d5a3ff8e662264f085049649
cd crates/jwm_tiff_region
mkdir -p examples/paired_local examples/alloc_local
cp examples/region_reuse_pair.rs.in examples/paired_local/main.rs
cp examples/region_reuse_alloc.rs.in examples/alloc_local/main.rs
git show 3753ba09b42c5627d5a3ff8e662264f085049649:crates/jwm_tiff_region/src/lib.rs > examples/paired_local/before.rs
cp examples/paired_local/before.rs examples/alloc_local/before.rs
python3 examples/make_fixture.py /tmp/jwm-tiff-deflate-owned.tiff
sed 's/tiles.append(zlib.compress(rgb.tobytes(), 1))/tiles.append(rgb.tobytes())/;s/(259, 3, 1, 8)/(259, 3, 1, 1)/' examples/make_fixture.py > /tmp/jwm-tiff-raw-fixture.py
python3 /tmp/jwm-tiff-raw-fixture.py /tmp/jwm-tiff-raw-owned.tiff
cargo build --locked --release --example paired_local
taskset -c 4 target/release/examples/paired_local /tmp/jwm-tiff-deflate-owned.tiff /tmp/jwm-tiff-raw-owned.tiff
cargo run --locked --release --example alloc_local -- /tmp/jwm-tiff-raw-owned.tiff
```

The templates also accept an independently generated 8,003 × 4,001 RGB8 LZW
strip TIFF. Each workload refuses over-budget regions rather than changing
the sample lattice. The allocator template deliberately measures requested
bytes separately from latency.
