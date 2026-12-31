# Notes: bounded reuse of accepted cased tag spellings

Baseline bbcef3f6514512b27eb24b779d15d1a62371a5f0; the Markdown
source is unchanged in the intervening Music resource report e9ab287.
This follow-up handles repeated upper/mixed-case raw tags that could not
hit the previous exact normalized-name lookup.

The hint samples at most 256 UTF-8-safe bytes and eight possible tokens.
Only a repeated cased spelling enables the new code path; a hint never
admits a tag by itself. In the actual parser, the first 64 valid source
tokens still use direct insertion. Only after that, four borrowed slices
remember the raw spellings that were actually accepted and differed from
their Unicode-normalized name. Exact reuse is safe because the set only
grows in this last metadata stage. All other candidates still undergo
the original length, character, code, comment/YAML, lowercase and
64-distinct-name quota checks. Public code spans and metadata ordering are
unchanged. No schema, identity, query ordering, cancellation or draft
changes. No persistent cache or new dependency.

## Local validation

Official Rust 1.92 components checked against SHA256 manifest.
Original Markdown lock SHA256
60f45565c976dcd29eda9e620c893809353522a189672a39b12bbf6f221f2a7e,
23 tests passed, one prior benchmark ignored; strict all-target Clippy
and rustfmt passed. Independent compare.rs checks 24,512 mixed/Unicode
documents against the exact original parser, including public spans.
The comparison was repeated on the final formatted candidate. New crate
test covers lowercase/unique admission refusal, cased/Unicode admission,
code/comment, UTF-8 prefix truncation and quota.

For parser replay put `git show bbcef3f6514512b27eb24b779d15d1a62371a5f0:crates/jwm_markdown/src/metadata.rs`
in base.rs and this commit's metadata.rs in candidate.rs beside compare.rs
and bench.rs in a private directory. Compile with `rustc --edition=2024
-O compare.rs` / `bench.rs`; run compare and use `taskset -c 4 ./bench` and
`taskset -c 5 ./bench`. Measurements below use the same final product
logic (before formatting and the additional test; Rust non-test build).
24 paired observations per case per CPU (8 AB, 8 BA, 8 AA). Each pair
contains means over 12 invocations (1,000 for short/saturated).
No trimming; no per-invocation tail claim. The raw 624 paired records
include A/A. Unconditional two/four-entry cache variants were rejected:
lowercase and saturated controls regressed. The bounded admission keeps
the ordinary path, although very short and sparse input timings remain
noisy and do not establish universal improvement.

| Case | CPU 4 P50 µs old → new | CPU 5 P50 µs old → new |
|---|---:|---:|
| Upper single | 851.11 → 416.17 | 1512.47 → 640.76 |
| Upper pair | 811.06 → 462.94 | 894.57 → 378.14 |
| Upper four | 930.44 → 450.05 | 1116.99 → 460.22 |
| Unicode pair | 2317.35 → 960.57 | 2378.24 → 912.11 |
| Unicode four | 3913.13 → 1910.76 | 3064.76 → 1256.15 |
| Code + cased visible tags | 1996.31 → 1128.37 | 1207.76 → 925.38 |
| Lower pair | 350.71 → 319.94 | 352.48 → 330.50 |
| Lower four | 500.90 → 495.17 | 520.76 → 492.30 |
| Ordinary, no tags | 10.53 → 11.07 | 10.48 → 10.14 |
| Short | 0.94 → 0.94 | 1.00 → 1.17 |
| Saturated | 188.44 → 156.76 | 114.55 → 87.58 |

These are parser microbenchmarks, not a whole-application speedup.

## Actual indexed Notes pipeline (headless)

module.py and scan.rs.in use the production Notes reconciliation,
descriptor-relative open, scope, title, index and query implementation
with bundled SQLite; only the baseline parser is imported from the
pinned Git object. It compiles an independent test harness using the
original application lock and verifies that all 34 selected registry
identities are contained in that lock (SHA256
fe8d4f873453a675965028cd67599ccb5228441aebd015ec5961788a49022300).
Run `BASE_REPO=/path/to/jwm python3 module.py` from the benchmark
directory in the checkout with Rust 1.92 and CPUs 2,6 available.
36 actual headless Rust tests passed, 10 pre-existing benchmarks
ignored; both explicitly selected paired tests passed.

128 synthetic long real notes: uppercase pair, Unicode repeated tags,
code/visible tags with comment, and lowercase control. Query result
counts: 128 Rust, 96 notes, 0 hidden, 32 comment. Every pair requires
exact ordered rows and file-version maps, no source reads, 128 reused
entries, non-FTS path, no index errors. Raw rows include 128 paired
observations (256 scans), of which trials 0–1 are warmups; 96 retained
pairs including 48 AB. 47/48 candidate pairs faster. A/A variation is
visible; the reported maxima are six-observation maxima, not universal
tail performance.

| CPU | Query | Median ms baseline → candidate | Max ms baseline → candidate |
|---|---|---:|---:|
| 2 | tag:rust | 332.0045 → 155.6787 | 522.0885 → 330.0217 |
| 2 | tag:notes | 256.4105 → 141.0122 | 285.2834 → 220.4231 |
| 2 | tag:hidden | 282.6706 → 176.8409 | 419.2893 → 278.0223 |
| 2 | tag:comment | 253.2045 → 154.6893 | 294.2794 → 202.7026 |
| 6 | tag:rust | 313.6874 → 170.7022 | 655.4512 → 268.8889 |
| 6 | tag:notes | 402.3060 → 184.6879 | 522.1147 → 320.7706 |
| 6 | tag:hidden | 232.9177 → 137.0808 | 324.1140 → 218.7716 |
| 6 | tag:comment | 218.0192 → 122.7108 | 375.9184 → 134.7705 |

summarize.py checks the raw pair coverage and counts before calculating
these figures. The index measurements end at the correct returned
snapshot, not GUI actionable input, physical display or cold start.
Native matched X11/Wayland evidence for this particular workload is a
separate next step; do not claim it from existing lowercase tag tests.
