# Picture RGBA in-place Cairo packing (2027-01-01)

Baseline: `822c048518ed3ddaea7820d4ce6b239258557529`.
The Viewer converted every RGBA pixel to native-endian premultiplied
Cairo ARGB32 individually, with a per-pixel opaque branch. On x86-64
targets with compile-time SSE2, process complete 16-byte blocks in place.
All-opaque blocks only swap red and blue; mixed blocks widen channels,
multiply by alpha and use the exact floor division
`(x + 1 + (x >> 8)) >> 8` for products 0..65025, then preserve the
original alpha. Unaligned loads and stores only address full blocks.
Scalar tail and other architectures retain the original implementation.
No memory allocation, pixel format, color profile, source witness,
decoder/cancellation or byte budget changes. This also applies to the
already decoded RGBA region surface path; direct Gray/RGB paths unchanged.

## Local test and timing evidence

Official SHA256-verified Rust 1.101.0, exact extracted production helpers,
debug and optimized unit test passed. Exhaustive 65,536 alpha/channel
combinations (each RGB channel permuted independently across the range),
all 16 per-block opaque masks, 16 offsets × 80 lengths, guard/trailing
bytes and same allocation checked; complete comparison to original
scalar path. Non-x86-64 execution not tested locally.

Pilot compared plain branchless, packed integer and two SSE2 variants.
Scalar branchless variants regress opaque images; pure SSE2 lacks
the all-opaque short path. Pilot results are separately archived.
Final benchmark uses two CPU affinities, 1080p/4K/32MP, five alpha cases
(opaque, 1% nonopaque, alternating opaque/random alpha, random alpha,
row gradient), 8 AB/BA + 4 AA per case per CPU, total 360 pairs.
Each timed invocation cloned the same raster outside the timer then
compared every resulting byte against a separate arithmetic oracle.
No decoding, display, allocation or file I/O inside the timer.
P95 = largest of 8 values; A/A shows host variability.

| CPU | Size | Alpha | P50 old → new ms | P95 old → new ms |
| --- | --- | --- | ---: | ---: |
| 2 | 4K | opaque | 13.500 → 6.566 | 24.115 → 11.198 |
| 2 | 4K | sparse | 9.282 → 5.186 | 14.821 → 9.394 |
| 2 | 4K | mixed | 18.026 → 9.234 | 21.458 → 17.585 |
| 2 | 4K | random | 39.176 → 9.272 | 63.206 → 12.743 |
| 2 | 4K | gradient | 49.005 → 14.600 | 76.342 → 16.504 |
| 6 | 4K | opaque | 9.645 → 3.887 | 13.507 → 8.127 |
| 6 | 4K | sparse | 8.918 → 5.101 | 12.869 → 7.787 |
| 6 | 4K | mixed | 24.999 → 13.943 | 34.134 → 24.549 |
| 6 | 4K | random | 38.628 → 9.126 | 71.374 → 73.600 |
| 6 | 4K | gradient | 68.639 → 17.744 | 99.479 → 21.381 |
| 2 | 32MP | random | 158.654 → 50.487 | 206.517 → 55.009 |
| 6 | 32MP | random | 183.019 → 47.277 | 231.458 → 70.803 |

All 360 full-raster comparisons exact. Medians improved across all 30
final cells, isolated outliers remain (e.g. CPU6 4K random P95).
This is the in-place pixel packing stage, not full app, physical screen,
decoder speed, process RSS or proven whole-viewer latency.

## Native acceptance

New dedicated paired X11 workflow builds separate exact before/after
Release binaries with Rust 1.92.0. Two actual 4K RGBA PNG fixtures
(opaque and mixed alpha), complete 33 MB IMG1 packet vs independent
oracle, actual small RAW4 packet vs original fully decoded bytes,
16 ABBA window launches, 405 backing pixels per launch, exact per-arm
cross comparison, independent visible alpha/background checks, unchanged
source bytes and process ownership. Three local Python fixture/oracle
negative tests passed; **native workflow not yet run locally**, no GUI
claim until the real CI artifact and exact revisions are verified.
Existing Picture gates remain unchanged.

## Reproduce local unit and stage benchmark

From this directory:

```sh
python3 extract.py ../../../crates/jwm_apps/src/viewer.rs
rustc --edition 2024 --test candidate.rs -o /tmp/premultiply-tests
/tmp/premultiply-tests
rustc --edition 2024 -O bench.rs -o /tmp/premultiply-bench
taskset -c 2 /tmp/premultiply-bench
taskset -c 6 /tmp/premultiply-bench
```

Final CSV: width,height,alpha case,index,executed AB/BA/AA order,
first and second elapsed nanoseconds. Pilot CSV: width,height,alpha
case,variant,index,old ns,new ns (execution order alternates).
