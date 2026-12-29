# Picture search: borrowed filename projection (2026-12-29)

Baseline: `0b3742902d240b4bea552d4c32ed8d93df8f7d57`. Candidate:
the commit carrying this directory. Both use the same case-folding and control
replacement policy. No descriptor/source verification, cancellation, query
semantics, maximum rows or metadata cache behavior is changed.

## Isolated CPU experiment

Production `ui_name` and `folded_name` were extracted, compiled with official
Rust 1.101.0 x86_64 Linux using `rustc -O --edition=2024`. In both runs
all 65,536 two-byte filename inputs and every Unicode scalar in a surrounding
Greek/Turkish/Kelvin-sign context produce the same title and folded string.
Search over 100,000 synthetic PathBufs compares full ordered first-512 results
and total count; this does **not** open files or decode metadata or render a
window. 26 alternating AB and AA pairs per group (first two discarded);
CPU 2 and CPU 6 of the same Dot VM. Timings were taken without the counting
allocator; allocation-count runs are separate and their timings are not used.
Some independent CPU activity occurred during the run; AA and tails are noisy.
P95 is nearest rank of 24 retained observations.

| Names / query | CPU 2 P50 before → after (ms) | CPU 2 P95 | CPU 6 P50 | CPU 6 P95 |
|---|---:|---:|---:|---:|
| lowercase / missing | 33.021 → 21.417 | 54.868 → 30.700 | 40.071 → 24.402 | 85.129 → 36.112 |
| lowercase / 000 | 31.155 → 17.909 | 53.400 → 34.559 | 34.283 → 23.332 | 48.134 → 35.470 |
| uppercase / missing | 34.768 → 23.006 | 43.838 → 34.076 | 34.278 → 23.123 | 43.842 → 53.165 |
| mixed / missing | 26.374 → 15.789 | 48.900 → 39.797 | 33.225 → 24.950 | 55.491 → 41.126 |
| Unicode / missing | 49.963 → 38.094 | 101.952 → 55.582 | 85.550 → 70.732 | 159.075 → 126.840 |

All 16 group medians improved; individual tails are mixed. Separate deterministic
allocation counts per 100,000 rejected lowercase names: 300,000 calls / 4,000,000
requested bytes → 0 / 0. Uppercase 300,000 → 100,000, mixed 300,000 → 25,000,
Unicode 400,000 → 100,000. Requested bytes include reallocations, not live RSS.
Measurement executables SHA256: standard allocator `2740830cc61fba6737ebe8935f6e80a42a6af56b4b4a0d45e90a7c934a632726`, counting allocator `911c80c096b28106791e21062c79a38a9b1ba22a188e1d82aea8c0d3624a852d`. The reproducer combines these two equivalent compile configurations.
CSV files contain the original uninstrumented pair timings (including warmup)
and the identical measured allocation counts across 26 observations per CPU.

Reproduce from a repository checkout, copying compare.rs and extract.py to an
independent temporary directory:
```sh
# Run extraction from repo root (writes functions.rs in current directory).
python3 /tmp/bench/extract.py 0b3742902d240b4bea552d4c32ed8d93df8f7d57 <candidate-sha>
mv functions.rs /tmp/bench/
cd /tmp/bench
rustc -O --edition=2024 compare.rs -o compare-time
taskset -c 2 ./compare-time > time-cpu2.csv
taskset -c 6 ./compare-time > time-cpu6.csv
rustc -O --edition=2024 --cfg count_alloc compare.rs -o compare-count
taskset -c 2 ./compare-count > count-cpu2.csv
taskset -c 6 ./compare-count > count-cpu6.csv
```

The local extracted production scan also compiled and passed a controlled
702-path fixture with a synthetic examine boundary (no disk/decode claim):
name rejection, contextual Unicode folding, exact ordered cap, mixed metadata
query, unavailable status and cancellation. Local Cairo/Pango are unavailable;
the exact full application compilation, production regressions and actual
private X11 search/selection/replacement are delegated to ordinary CI and the
new push-triggered Picture search workflow. No native latency claim.
