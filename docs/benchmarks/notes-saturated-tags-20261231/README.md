# Saturated inline-tag parsing — 2026-12-31

Baseline `f30f4b92165ba4778a57630b63ba87d59e0a94d6`, metadata blob
`715135cb72b8d7f63c75e0b7dc833ec16d63444c`. An inline tag is the last
metadata source: standalone comments and YAML are already processed;
inline insertion is bounded to 64 distinct entries. The old loop kept
scanning and validating every remaining inline token after the 64th
entry, despite never adding any. Return immediately at that insertion.
The existing caller only enters below the quota. Duplicates do not fill
slots; comments still reject overflow, YAML order and code spans are
unchanged. No change to SQL, FTS admission, file identity, result order,
query cancellation, editor state or publication.

## Reproduction and correctness

Official SHA256-checked Rust 1.92.0, unmodified jwm_markdown/Cargo.lock.
20 tests pass (one existing benchmark ignored), strict all-target Clippy
and rustfmt pass. New unit tests cover cap, repeated names, later comment
precedence, comment overflow and fenced decoys. The independent baseline
module comparison in `probe.rs.in` also checks 1,560 combinations around
quota with YAML/comments, Unicode and fenced/inline code. No assertion
was relaxed.

From the repository root, with the exact baseline commit available:

```sh
base=f30f4b92165ba4778a57630b63ba87d59e0a94d6
probe=$(mktemp -d)
git show "$base:crates/jwm_markdown/src/metadata.rs" > "$probe/baseline.rs"
cp crates/jwm_markdown/src/metadata.rs "$probe/candidate.rs"
cp docs/benchmarks/notes-saturated-tags-20261231/probe.rs.in "$probe/probe.rs"
rustc --edition 2024 -O "$probe/probe.rs" -o "$probe/probe"
taskset -c 4 "$probe/probe"
taskset -c 7 "$probe/probe"
cargo test --locked --manifest-path crates/jwm_markdown/Cargo.toml
cargo clippy --locked --manifest-path crates/jwm_markdown/Cargo.toml --all-targets -- -D warnings
```

24 pairs per workload per CPU, AB/BA/AA/AA, first four pairs warmup.
288 raw pairs, 240 retained, 10 AB and 10 AA per group. Every output
matches the original tag set. Timing includes output comparison; shared
machine contention remains. Initial pilot forms of the early return
suggested a late-saturation cost; final form removes the redundant
pre-insertion limit check and only checks length on successful insertion.
All raw final measurements (including unfavorable controls) are included.

| workload | CPU4 P50 µs before→after | CPU7 P50 µs before→after |
|---|---:|---:|
| early saturation | 6843.26→317.46 | 5170.02→273.06 |
| comment precedence | 5431.83→320.11 | 5339.03→319.95 |
| code-heavy | 2129.08→1016.90 | 2110.07→1001.20 |
| unsaturated | 1855.50→1978.45 | 1582.03→1619.98 |
| late saturation | 675.51→715.58 | 706.86→730.02 |
| short | 0.48→0.46 | 0.51→0.44 |

All 60 retained AB pairs for the early-saturated/comment/code groups
faster (about 19–22x early pure parser median, 2.1x code-heavy).
Unsaturated/late-saturation controls have modest slower medians and
mixed pair outcomes, not a universal gain. Short controls are noisy.
No peak memory or entire-app claim.

## Actual indexed Notes scan, headless

`module.py` links the production notes_search/notes_scope and original
read_limited/note_title helpers with actual bundled SQLite and current
jwm_knowledge/jwm_markdown. Only the baseline's tag import points to the
old metadata module. It seeds the original app lock and verifies every
selected registry identity (34 selected exact version/source/checksum;
production lock SHA256 fe8d4f873453a675965028cd67599ccb5228441aebd015ec5961788a49022300)
before locked builds/runs. 36 tests passed, 10 ignored; paired benchmark
explicitly run. No GTK in this reduced crate. Synthetic private temporary
128 notes, each about 72 KiB; 32 have the later comment. The same warm
index is reused. Every pair compares complete ordered rows, file-version
maps, source-body reads (0), reused documents (128), FTS flag (false),
and exact counts. Eight AB and eight AA per query per CPU (16 pairs),
first two of each arm warmup; six AB and six AA retained per group.

```sh
taskset -c 2 python3 docs/benchmarks/notes-saturated-tags-20261231/module.py
taskset -c 6 python3 docs/benchmarks/notes-saturated-tags-20261231/module.py
```

| query | rows | CPU2 P50 ms before→after | CPU6 P50 ms before→after |
|---|---:|---:|---:|
| tag:t0 | 128 | 213.986→46.299 | 200.743→48.326 |
| tag:t63 | 96 | 172.994→35.753 | 216.957→43.039 |
| tag:late | 0 | 161.567→36.329 | 193.031→42.388 |
| tag:comment | 32 | 184.477→43.011 | 208.914→51.939 |

128 raw pairs (256 scans), 96 retained; all 48 retained AB pairs faster,
roughly 4.0–5.0x median on this deliberately high-density notebook.
AA medians in query order: CPU2 221.283→212.880, 171.801→179.905,
177.834→181.636, 191.227→171.793; CPU6 188.907→179.458,
199.665→252.593, 189.964→179.086, 175.661→196.859.
Small groups are not a dependable P95 estimate. This is actual complete
warm indexed scan, not a native GUI or a physical device; native
query-to-actionable-result validation for this workload is still needed.
