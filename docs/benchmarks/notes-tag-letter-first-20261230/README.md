# Notes tagged single-letter admission — 2026-12-30

Baseline `3ee82c1ad5adab43e70d7383d33ec304030d89f1`.
A valid tag query with exactly one lowercase ASCII letter and at least
1024 bytes of note text uses the existing allocation-free exact single
letter predicate before parsing Markdown tags. A literal miss cannot
match, so no tag parser is needed. Positive results must still satisfy
all the original Markdown tags. The unchanged predicate includes ASCII
upper/lowercase, Kelvin sign and dotted I. The case-free literal branch,
tag-only queries, invalid tags, untagged queries, multi-character or
non-ASCII queries and short-note semantics are unchanged. No SQL/FTS
admission, index, source version, result-order, cancellation or cache
identity change.

## Exact locked Rust and SQLite

Local Rust 1.92.0 Release used the actual notes_search, notes_scope,
jwm_knowledge and jwm_markdown sources, the original read_limited,
MAX_TEXT_BYTES and note_title helpers and 34 selected registry package
version/source/checksum identities from production Cargo.lock. Reduced
crate excludes GUI dependencies. Normal tests: 36 passed, 9 ignored.
The new predicate differential covers 3,120 metadata/length/tail/query
combinations, including case, special Unicode mappings, invalid tags,
fences, comments, tag-only and short inputs. The new real indexed
regression checks exact ordered rows and file-version map plus reused
documents and zero source-body reads. Existing gates unchanged.

    cargo test --manifest-path crates/jwm_apps/Cargo.toml --locked --release \
      --lib benchmark_tag_letter_first -- --ignored --nocapture --test-threads=1

The benchmark creates 512 owned long mixed-language Markdown notes,
each about 50 KiB, with code spans, late uppercase Z only on 16 files
and no q. The warm index and order index are shared across both
variants; every timed full indexed scan verifies exact ordered rows,
versions, 512 reused documents and zero source-body reads. The baseline
is the original tag-first path in the same binary (test-only toggle).
No FTS is used for the zero/one-character body query. Four sequential
CPU-affinity runs (two per CPU2/6), 16 pairs per query, AB/BA/AA/AA.
Discard the first four pairs of every run as warmup; six AB and six AA
retained per group. All 320 raw pairs/640 scans passed exact comparisons.
A brief independent fixture-generation step may overlap the first
CPU6 run; the second isolated repeat is also included, with all raw
samples and A/A controls. No exclusions beyond specified warmup.

Retained AB P50 milliseconds (elapsed complete indexed scan, not GUI):

| Query | Matches | CPU2 first | CPU6 first | CPU2 repeat | CPU6 repeat |
|---|---:|---:|---:|---:|---:|
| tag:work q | 0 | 83.265→28.565 | 109.609→35.747 | 126.406→42.889 | 118.705→36.103 |
| tag:work z | 16 | 89.489→30.378 | 114.598→31.828 | 102.001→33.380 | 132.979→39.746 |
| tag:work o | 512 | 88.712→91.723 | 100.261→119.963 | 121.696→96.491 | 132.329→127.797 |
| tag:missing o | 0 | 99.894→95.608 | 97.902→105.993 | 126.840→120.615 | 110.526→96.792 |
| tag:work | 512 | 110.420→116.433 | 101.594→107.783 | 115.648→106.697 | 144.637→164.526 |

All 48 retained AB sparse/miss pairs faster in both independent rounds
(roughly 2.9–3.6x group median). Broad positive, missing-tag positive
literal and tag-only groups fluctuate, including slower observations
and A/A controls; no stable gain there. Six pairs per group are not a
reliable tail-latency estimate. No native/physical UI latency claim;
the existing original native gates and separate paired display evidence
are still required.
