# Notes backtick run witness (2026-12-29)

Baseline `b75417cb27aea2fab49eea1ff80e9d766670df9a` contains a
map of run lengths to vectors of every backtick run position. The forward
parser only consults the **last** position of each length, so the candidate
retains a single witness per length, with a stack table for lengths 1–7
and a map for longer runs. It preserves public byte ranges, UTF-8,
tag syntax, fence / unmatched-inline behavior and existing parser decisions;
no new normalization, filter, catalog or persistence behavior.

Official SHA256-verified Rust 1.101.0, Linux x86_64, optimized standalone
binary SHA256 eab2bc46a20c615f04423d064a71a23e8c44d7a37a34600bfdf2745552505ea5.
`compare.rs` links the exact baseline and candidate metadata source modules.
Each run checks 160,000 four-fragment combinations and eight larger
fixtures, comparing complete span vectors and tag sets before timing.
Two pinned CPUs (2 and 6), 26 alternating pairs per fixture/operation of
each A/B and A/A (discard first two trials), 4 calls per sample (1000 for
short). 1,664 pairs including warmup; CSV values are sample-mean
nanoseconds per call, with A/A labeled true. The separate alloc rows count
allocator requests and reallocations, **not** live bytes or RSS.

Selected A/B P50/P95 in milliseconds (24 retained pairs each):

| Fixture / operation | CPU | Old P50/P95 | New P50/P95 | Faster pairs |
|---|---:|---:|---:|---:|
| 8,192 inline rows / spans | 2 | 1.754 / 2.380 | 1.057 / 1.549 | 24/24 |
| 8,192 inline rows / spans | 6 | 3.293 / 4.541 | 1.839 / 2.982 | 24/24 |
| 8,192 inline rows / tags | 2 | 3.224 / 5.100 | 1.978 / 3.722 | 23/24 |
| 8,192 inline rows / tags | 6 | 4.120 / 8.816 | 2.467 / 5.038 | 21/24 |
| 32,768 inline rows / spans | 2 | 4.953 / 8.129 | 3.567 / 6.716 | 20/24 |
| 32,768 inline rows / spans | 6 | 3.997 / 7.405 | 2.857 / 5.183 | 24/24 |
| 32,768 tilde-fenced rows / spans | 2 | 5.182 / 7.548 | 2.228 / 3.749 | 24/24 |
| 32,768 tilde-fenced rows / spans | 6 | 3.027 / 5.787 | 1.314 / 3.084 | 24/24 |
| 32,768 backtick-fenced rows / tags | 2 | 4.706 / 6.859 | 2.059 / 3.673 | 24/24 |
| 32,768 backtick-fenced rows / tags | 6 | 2.702 / 5.651 | 1.319 / 2.629 | 24/24 |

The tilde-fenced span workload uses 32 allocator requests totaling
2,097,300 bytes before and 1 totaling 64 bytes after. For complete tags:
34 requests and 2,097,587 bytes → 3 and 351 bytes. Inline 32k spans:
31/3,145,780 bytes → 15/2,097,088. Common inline/fenced code improved
consistently; ordinary tag-only and unusual run-length timing is more
mixed (see raw rows and A/A). No uniform acceleration claim. Local locked
release Markdown suite: 19 passed, 1 ignored explicit benchmark;
strict all-target Clippy and formatting pass. Native GUI timing not
measured by this experiment.

## Reproduce

Copy the baseline's `crates/jwm_markdown/src/metadata.rs` as `before.rs`
and the candidate's source as `after-array.rs` alongside `compare.rs`
in a disposable directory. Run
`rustc --edition 2024 -O compare.rs -o compare`, then
`taskset -c 2 ./compare 2 >array-cpu2.csv` and
`taskset -c 6 ./compare 6 >array-cpu6.csv`. Time row fields:
kind,cpu,fixture,operation (0=spans,1=tags),trial,aa,old_ns,new_or_old_ns.
Allocator fields: kind,cpu,fixture,operation,new,requests,requested_bytes.

The dedicated native X11 workflow uses a distinct 2,048-note fixture with
1,024 repeated inline-code rows per note. It keeps the original tag
metadata spellings, code-only/prefix decoy exclusion, exact full-match
count, ordered actionable viewport, editor content and same-name
replacement gates. Four private sessions ABBA (six samples per arm).
The new fixture and receipt contracts are opt-in; ordinary benchmark
fixtures are unchanged. Native results remain pending until that exact
workflow executes.
