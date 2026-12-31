# Notes: repeated inline tags below the distinct-name limit

Baseline: `7e617de3523c616f9672103986deba90a062ef91` (Markdown blob
`a043154080eb01880fbac695e0ec05bef062a64d`). The candidate keeps the 64-distinct
inline tag cap, all comment/YAML precedence, span rules, Unicode lowercase and
exact file/search semantics. The parser's token scanner already admits only
a subset of the characters accepted by `valid_tag`; the existing letter and
64-character checks imply nonempty and valid source length. In long notes
(>= 1024 bytes), the first 64 valid inline candidates use direct insertion.
If the set still has room, repeated names are proven to exist. Subsequent
candidates already present as exact normalized names do not need another
lowercase allocation. No normalized name is removed.

## Validation

Official Rust 1.92.0 components verified against its SHA256 manifest;
`jwm_markdown` original lock SHA256
`60f45565c976dcd29eda9e620c893809353522a189672a39b12bbf6f221f2a7e`.
21 tests passed, one pre-existing benchmark ignored, strict all-target Clippy
and formatting passed. Independent deterministic baseline comparisons
(10,000 generated mixed Markdown inputs) and 1,112,064 Unicode scalar
lowercase-idempotence checks plus contextual probes passed.

Run `taskset -c CPU python parser.py` with the exact baseline in `BASE_REPO` and
Rust 1.92 in PATH. It uses the production parsing modules; comparison arms
0 (A/A), 1 (chosen candidate), 2 (remove redundant validation only).
Each row is case, trial, arm, baseline us, other us, distinct count. 16
paired trials per case/arm per CPU with alternating order; trials 0–3 discarded
before reporting. Long samples are means over 30 invocations, short over
8,000, both within each paired observation, not per-call P95. Both baseline
and candidate tag sets must match. 960 raw, 720 retained pairs across two CPU
affinities, including the alternative and A/A controls.

| Case | CPU 4 baseline → candidate P50 µs | CPU 7 baseline → candidate P50 µs |
|---|---:|---:|
| Repeated mixed-script lowercase | 2769.773 → 1019.776 | 2843.872 → 937.756 |
| Mixed case | 6279.705 → 4847.659 | 4025.210 → 3111.891 |
| Early saturation | 55.909 → 56.281 | 48.563 → 45.359 |
| Late saturation | 2338.644 → 1219.586 | 2517.131 → 1480.179 |
| Sparse long note | 206.184 → 155.098 | 133.966 → 152.783 |
| Invalid candidates | 478.278 → 521.043 | 841.719 → 914.579 |
| Code and repeated visible tags | 1800.030 → 902.977 | 2812.581 → 1442.059 |
| Comment and repeated inline tags | 1880.954 → 824.413 | 1997.189 → 856.440 |
| Short note | 0.271 → 0.238 | 0.258 → 0.230 |
| Small distinct set | 4.795 → 3.925 | 3.237 → 3.009 |

Repeated and late-saturated pairs, and code-heavy repeated pairs, all improve
(24/24 each); comment 23/24 and mixed case 20/24. Sparse, invalid and
early-saturation cases do not show a universal improvement, and invalid
microbenchmarks are somewhat slower. Earlier unconditional set-lookup and
length-only admissions were not adopted; early saturation receives no extra
lookup with the final admission. A/A controls are retained to expose jitter.
These are parser measurements, not GUI input latency.

## Headless indexed production scan

The actual Notes reconciliation/search source is compiled with the original
application lock's selected registry identities and bundled SQLite; no GTK
or fixture substitution for the search implementation. `taskset -c CPU python
module.py` replays the benchmark. It extracts the unchanged production read,
scope and title helpers and compiles the same scan with the pinned original
tag parser independently. Generated 128 notes: four classes of repeated
lowercase, mixed case, late comment and inline-code decoys. The four query
counts are 128 Rust, 64 tag, zero hidden and 32 comment. Checks require exact
ordered rows, file-version map, warm reuse of 128 with zero reads, non-FTS
paths and no index errors. The full application lock SHA256 is
`fe8d4f873453a675965028cd67599ccb5228441aebd015ec5961788a49022300`.

36 production headless Rust tests passed on each affinity; ten pre-existing
benchmarks ignored, and the selected paired test passed (34 exact registry
identities). 128 raw A/B and A/A paired observations (256 scans), trials
0–1 discarded; 96 retained, including 48 A/B. Timings are from actual
indexed scan entry to returned snapshot; not disk cold-start or GUI.

| CPU | Query | P50 ms before → after | P95 ms before → after | A/B faster |
|---|---|---:|---:|---:|
| 2 | tag:rust | 181.919 → 111.310 | 210.707 → 142.706 | 6/6 |
| 2 | tag:tag | 185.606 → 99.572 | 208.134 → 155.237 | 6/6 |
| 2 | tag:hidden | 184.436 → 130.302 | 206.588 → 198.205 | 6/6 |
| 2 | tag:comment | 218.217 → 129.992 | 288.105 → 170.550 | 6/6 |
| 6 | tag:rust | 213.780 → 165.027 | 321.606 → 332.154 | 4/6 |
| 6 | tag:tag | 195.694 → 129.412 | 231.483 → 206.547 | 4/6 |
| 6 | tag:hidden | 223.647 → 131.724 | 302.994 → 278.804 | 6/6 |
| 6 | tag:comment | 280.509 → 139.703 | 367.681 → 467.935 | 5/6 |

A/A variation and individual trials are retained. No universal tail
latency or whole-app multiplier is claimed. The existing saturated-tag
private X11 test is not this unsaturated workload; new native GUI
measurement is still needed.
