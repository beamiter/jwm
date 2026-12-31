# Notes: coalescing ordinary lines around sparse code

Baseline: `dac95283a69454d468cafa5fb2c3c7e2dab6c70c`. This changes only tag metadata's fallback scanner for notes at least 1 KiB long. It merges adjacent source spans only across an original newline. That boundary is already whitespace for inline tags. It cannot cross an excluded code run, and standalone comments still require their original full line. Public editor spans, short-note parsing, YAML, normalization, tag limits and search/file authority are unchanged.

Verified Rust 1.92.0 (official manifest and components' SHA-256), original Markdown lock. 22 tests passed, 1 ignored, strict all-target Clippy and formatting passed. The independent oracle compares 466,976 exact old and new tag sets and public range vectors across exhaustive delimiter/Unicode/CRLF combinations and seeded longer cases. The added long-note test checks the joined ranges split back into precisely the public ranges.

## Parser and span memory evidence

Run `python3 parser.py` from the candidate checkout, with the baseline commit available in Git. This compiles actual old and new metadata modules with `rustc --edition=2024 -O`. The recorded two CPUs each ran 40 paired rounds per six fixtures, 16 iterations per measurement, alternating AB and AA and order; discard the first four rounds. The 480 raw pairs (432 retained) are in the two final CSV files. CPU contention and AA variation mean isolated elapsed-time gains are not universal.

- Sparse code: CPU2 median 154.44 → 154.96 μs, CPU6 186.89 → 148.25 μs.
- Sparse fenced code + comment: CPU2 217.41 → 152.00 μs, CPU6 218.58 → 183.63 μs. CPU2 P95 worsens.
- 30,000 short lines around inline code: CPU2 552.51 → 525.96 μs, CPU6 651.72 → 530.08 μs.
- Code on every line: CPU2 573.79 → 559.28 μs, CPU6 556.31 → 570.67 μs; mixed tails. Ordinary no-code and short paths remain unchanged.

The actual range vectors' lengths and capacities, not RSS or whole-app memory, are recorded in span-counts.log. On this 64-bit target a range occupies 16 bytes: sparse 4,100 → 2 ranges, allocated capacity 8,192 → 4 slots (128 KiB → 64 B); 30,000 short-line case 30,002 → 1, capacity 32,768 → 4 (512 KiB → 64 B). Dense code capacity remains 8,192. This reduction applies to temporary tag-scanner storage only.

An extra per-span hash/comment filter was rejected after paired pilots showed no reliable advantage and short-path regression; it is not part of the product change. These are synthetic CPU measurements, not physical display or an application-wide speedup.

## Indexed scan

`python3 module.py` compiles the actual Notes reconciliation/search modules against the app lock in an isolated headless harness, verifying every selected registry package/version/source/checksum. It exercises 128 generated notes (ordinary text interspersed with inline/fenced code, comments, and dense control), checks exact ordered rows and versions and cache reuse for each paired scan. GTK and physical input are not exercised here.

Actual run: 34 lock-matched registry identities, 36 tests passed, 10 ignored, and both paired release tests passed. The raw scan CSVs hold 128 paired observations (256 scans), 96 retained after discarding trials 0–1 in each arm. All ordered rows, source versions, exact query counts (128/64/0/32), zero rereads, 128 reuses, and FTS-disabled path matched. 35/48 measured AB pairs faster. P50 in milliseconds, CPU2/CPU6 respectively: rust 100.74→89.29 / 91.98→92.79; tag 124.86→95.60 / 119.67→101.29; hidden 101.81→96.85 / 111.30→99.60; comment 104.90→108.99 / 90.99→77.20. Some P95s and AA comparisons are mixed; do not claim universal speedup. The change's strongest result is the temporary range-vector storage reduction above. Real GTK acceptance is pending.
