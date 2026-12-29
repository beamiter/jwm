# Join ordinary tag spans and jump standalone tag comments

Baseline: d1debd3365bf8acde8b5c5df05082c73c386a802, portable metadata
source blob 4a639370fa46af285da4e9d402a85a520e1b8a0c. Candidate
530fd30bc4b48cf6e2a2060eec09f4e100e2d680.

Tag extraction previously materialized one range per ordinary Markdown
line even if no inline or fenced code was possible. For this private
tag-reading path only, one contiguous range is sufficient if there are no
backticks and no possible tilde fence; newline already qualifies as an
inline-tag boundary. Check a bounded 256-byte prefix to decline obvious
code/tilde notes without another full-body search. YAML-only metadata
needs no code spans. The public outside_code_spans API and all other
callers retain their original per-line boundaries.

Standalone comments are evaluated only at actual line beginnings, with
the original line ending, full-span coverage, valid-tag, Unicode folding,
and 64-tag quota checks. A prefix embedded in prose/code is not a new
match. No change to the Notes query, FTS, index, tag normalization,
metadata ordering, file identity, or editor/publication rules.

## Local Rust and actual headless indexed path

Official checksum-verified Rust 1.101.0. Standalone locked jwm_markdown
suite: 18 passed; one ignored benchmark explicitly run. Clippy strict
all-targets and rustfmt passed. New differential enumerates 23³ = 12,167
fragment concatenations plus 40 UTF-8/prefix boundary controls and
quota/long-note witnesses; existing comment, YAML, inline/fenced code,
Unicode, authored-tag and reference tests remain. All exact.

The pure parser benchmark used 24 AB and 24 AA pairs per workload,
first four warmups, three complete separate rounds (1,296 pairs total).
Final round includes bounded early code-marker guard; earlier two pilots
are retained in parser-pairs.csv. CPU 2 affinity, actual wall time,
synthetic data. P95 nearest rank; shared host noise includes long outliers.
No claim of a speedup on code/fence, short or no-tag controls.

| final parser case | old P50/P95 µs | new P50/P95 µs | faster |
|---|---:|---:|---:|
| ordinary heading, no tags | 128.88/511.13 | 101.59/194.29 | 14/20 |
| standalone comment, 4096 lines | 129.18/417.34 | 85.64/203.04 | 17/20 |
| late inline tags | 194.92/832.21 | 84.52/343.16 | 16/20 |
| YAML only | 91.09/193.54 | 14.15/14.99 | 20/20 |
| 30,000 short lines, late tag | 521.81/3430.85 | 33.49/142.72 | 20/20 |
| code, fenced / inline | 529.49/992.79 | 396.17/619.38 | 14/20 |
| tilde fence | 162.81/546.45 | 197.45/1604.75 | 7/20 |
| short control | .29/.30 | .27/.31 | 15/20 |
| no-tag control | 13.89/33.56 | 13.93/19.33 | 10/20 |

The short-line median improvement is about 15.6x in this final round,
not the Notes application's latency. AA short-line median 738.74→755.99µs,
earlier pilots also all20 faster. Tilde-fence and other control timings
are mixed; all raw evidence (including scheduling tails and unfavorable
controls) is kept.

Separate counting allocator, not enabled for timing, compiled exact old
and candidate modules together. Four paired repetitions per nine inputs
in both pilot and final (72 pairs). All tag sets equal. Requested bytes
count allocations and reallocations cumulatively, not live bytes/RSS.
30K-line case: 16→2 requests, 1,048,796→284 bytes; heading-only
262,080→0, comment 262,428→348, YAML-only 262,370→290. Code/fence requests
unchanged. No peak-memory or whole-app claim.

Actual headless production Notes search modules, exact read_limited,
note_title, types and source scope linked with real jwm_knowledge,
jwm_content_core, bundled SQLite/rusqlite. Baseline uses the identical
production search module except the tag-parser import points to original
metadata.rs. All 34 selected registry identities match production
Cargo.lock. Actual standalone module suite: 29 pass, 7 ignored (one
explicitly run). Final harness binary SHA256
8256fd144b5b8796574476db904af4959527585191c5c5754ffcc6d490be29d5.

Both rounds used the same-size freshly seeded 512 synthetic notes of
10,000 short mixed-language lines, with alternating comment/YAML/inline
tag and fenced code-only decoy; warm indexed scan reuses 512 and reads
zero source bodies per arm. Exact ordered results/file-version witnesses
and FTS flag match in each of 160 AB/AA pairs. First two of ten per arm
are warmup; final eight measured (P95 max).

| final headless query | matches | old P50/P95 ms | new P50/P95 ms | faster |
|---|---:|---:|---:|---:|
| tag:work |384|346.276/483.688|215.649/297.410|8/8|
| tag:missing |0|352.347/541.458|219.169/341.516|8/8|
| tag:work 17 |24|352.200/451.558|254.931/350.566|7/8|
| 17 (no tag, control) |31|165.083/233.143|146.088/187.054|5/8|

AA medians (old/old) in order: 370.664→328.159, 348.994→423.604,
337.353→337.797, 177.718→177.348 ms. Pilot positive-tag median
369.268→239.130, missing356.870→223.624; final actual complete indexed
scan matches the earlier direction (~1.61x median tag:work and
tag:missing). Not asserting a gain for the no-tag control, physical
desktop or cold-disk operation. These are synthetic notes, no user data.

## Native acceptance

A separate exact-baseline/candidate X11 ABBA workflow reuses the existing
tagged-broad fixture and all original receipt, 2047 exact matches,
code-only decoy, source-version/replacement, ordered visible result and
editor checks. Original prior tag-specific workflow is unchanged. The
60 existing Python fixture/receipt/probe tests passed locally; native GTK
display is not installed here. Native paired run pending.

## Reproduce

```sh
cargo test --locked --release --manifest-path crates/jwm_markdown/Cargo.toml
cargo test --locked --release --manifest-path crates/jwm_markdown/Cargo.toml \
  --lib benchmark_joined_tag_spans -- --ignored --nocapture --test-threads=1
python3 docs/benchmarks/notes-joined-tag-spans-20261229/measure-alloc.py
taskset -c 2 python3 docs/benchmarks/notes-joined-tag-spans-20261229/module.py
```

Use the exact baseline Git commit and candidate checkout, with declared
path dependencies. The temporary harness has its own lock derived from
the application lock, verifies every selected registry identity, and
does not use the user's data or desktop.
