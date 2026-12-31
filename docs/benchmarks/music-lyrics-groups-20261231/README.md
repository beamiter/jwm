# Music simultaneous LRC group allocation, 2026-12-31

Base: `d84458333ad5e897c09e77e92eab553a955c2703`, exact lyrics source blob
`34ff8246ab40a9f8fea05cde06a51826af61b473`. Publication parent
`589564d302216c487666373140e189688b4a4e7e` changed only unrelated desktop
relay files; Music source, lock and native fixture baseline are unchanged.
Rust 1.92.0 official manifest/component checksums verified, release -O
extracted actual parser. The shipped Music Cargo.lock SHA256 is
`ff174397b3d4e0a7b0f09b331233bcdd1644eec968d58df056ed56ca7e7ded1e`.

The ordinary distinct-timestamp path now returns the original sorted vector.
For simultaneous nonempty lines, retain stable timestamp order and the
first Arc when possible, append into one growable string, and materialize
the final merged Arc once. Every original error limit remains: 16 nonempty
lines, 8192 merged bytes, 8192 cues, 4096 input lines, 256 KiB input, expanded
text, and UTF-8/BOM UTF-16/control filtering. No changes to file authority,
sidecar worker generation, GTK rendering or playback checkpoint logic.
The first pilot without the no-duplicate path was rejected for normal
fixture slowdown.

## Timing (microseconds per complete parse including drop)

40 pairs per fixture per CPU; discard the first 4 pairs (two AB and two AA),
18 retained AB/BA pairs and 18 AA controls per CPU and fixture. Identical
input bytes, same executable, exact entire returned document/error checked
outside timing. Each sample averages 16 complete parses. Timing binary uses
the ordinary system allocator; allocation counts below come from a separate
counting binary. P95 is nearest rank (with 18 samples this is the max),
not a stable tail estimate when AA noise is large. Only owned synthetic
lyrics, not actual listening or complete app latency.

| CPU | Fixture | AB P50 before → after µs | AB P95 before → after µs | After faster | AA P50 A → A µs |
|---|---|---:|---:|---:|---:|
| 2 | normal | 2128.439 → 2199.052 | 4149.955 → 14015.126 | 10/18 | 3028.872 → 2943.057 |
| 2 | bilingual | 1136.229 → 880.433 | 4199.676 → 1480.186 | 16/18 | 1221.472 → 1192.840 |
| 2 | dense | 2352.828 → 1066.874 | 3787.141 → 1392.270 | 18/18 | 2116.460 → 2457.338 |
| 2 | long-dense | 1471.064 → 1029.782 | 2436.197 → 1840.739 | 18/18 | 1409.858 → 1508.323 |
| 2 | unsorted | 2960.220 → 1443.612 | 6277.621 → 3750.628 | 18/18 | 2943.309 → 2867.010 |
| 2 | plain | 447.157 → 386.008 | 919.010 → 1147.511 | 10/18 | 523.210 → 504.338 |
| 2 | empty | 0.775 → 0.772 | 0.826 → 4.594 | 10/18 | 0.768 → 0.766 |
| 6 | normal | 1216.801 → 1125.031 | 1794.603 → 1520.019 | 14/18 | 1233.053 → 1211.157 |
| 6 | bilingual | 1502.418 → 1200.784 | 3429.545 → 2354.932 | 16/18 | 1378.552 → 1461.595 |
| 6 | dense | 3935.805 → 1720.177 | 6724.803 → 5324.228 | 18/18 | 3520.091 → 3745.861 |
| 6 | long-dense | 2329.671 → 1483.009 | 7721.245 → 2391.472 | 16/18 | 2658.828 → 2378.717 |
| 6 | unsorted | 2806.135 → 1472.114 | 7674.287 → 3198.436 | 17/18 | 2847.261 → 2851.418 |
| 6 | plain | 327.254 → 332.596 | 338.259 → 353.389 | 4/18 | 323.784 → 322.900 |
| 6 | empty | 0.819 → 0.817 | 2.258 → 3.311 | 10/18 | 0.798 → 0.788 |

Dense simultaneous fixture (256 × 16 lines) median 2.21× / 2.29× faster;
ordinary distinct, plain, and empty controls do not show uniform latency
improvement. Cumulative allocated/reallocated requested bytes are not peak
RSS or live memory.

| Fixture | Alloc/realloc requests before → after | Cumulative requested bytes before → after |
|---|---:|---:|
| normal | 4024 → 4013 | 829024 → 632512 |
| bilingual | 12023 → 8023 | 1224720 → 976720 |
| dense | 15892 → 5652 | 7317824 → 1849920 |
| long-dense | 2496 → 896 | 7789712 → 1681272 |
| unsorted | 15892 → 5652 | 7317824 → 1849920 |
| plain | 2513 → 2513 | 329011 → 329011 |
| empty | 11 → 11 | 562 → 562 |

The oracle checks exact Rust Debug representation of the entire timed/plain
document or original error, 20,000 deterministic mixed valid/adversarial
UTF-8 and UTF-16 documents, 126 length/count controls and three malformed
encodings. Actual original locked Music library/CLI tests: 45 + 1 passed,
18 ignored, strict all-target default-feature-disabled Clippy and fmt
passed. New Rust test checks stable translations, 16/17 nonempty lines,
8192/8193 merged bytes and empty duplicates. Existing X11 lyrics smoke now
also checks a real paused app sidecar refresh with 16 exact lines, 17th
refusal and valid recovery; this display test was not run locally.

## Reproduce

From the exact published source root, with Rust 1.92 installed:
```sh
d=docs/benchmarks/music-lyrics-groups-20261231
work=$(mktemp -d)
git show d84458333ad5e897c09e77e92eab553a955c2703:crates/jwm_music/src/lyrics.rs > "$work/base.rs"
cp crates/jwm_music/src/lyrics.rs "$work/candidate.rs"
cp "$d"/{bench,oracle}.rs "$work/"
python3 - "$work" <<'PYTHON'
from pathlib import Path
import sys
p=Path(sys.argv[1])
for name in ("base","candidate"):
    s=(p/(name+".rs")).read_text()
    (p/(name+"-parser.rs")).write_text("use std::sync::Arc;\n"+s[s.index("const MAX_BYTES:"):s.index("struct Authority")])
PYTHON
rustc --edition=2024 -O "$work/oracle.rs" -o "$work/oracle"
"$work/oracle"
rustc --edition=2024 -O "$work/bench.rs" -o "$work/bench"
taskset -c 2 "$work/bench"
taskset -c 6 "$work/bench"
rustc --edition=2024 -O --cfg count_alloc "$work/bench.rs" -o "$work/alloc"
"$work/alloc"
cargo test --locked --manifest-path crates/jwm_music/Cargo.toml --no-default-features -- --test-threads=1
```
Use available CPUs and keep both arms identically pinned. The raw CSV timing
columns are fixture, pair, AB/AA, old-us, second-us. Allocation CSV columns
are fixture, old/new request counts, old/new requested bytes. No claimed
real GTK performance gain until display-path evidence is acquired.
