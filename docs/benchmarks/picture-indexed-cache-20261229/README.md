# Picture version-keyed metadata cache

Baseline: 6e10da5bbe743c58490ebad19fe756e9ffe4bee4 (search source unchanged
from c82b18c). Search's 4096-entry cache currently scans a VecDeque of complete
FileVersion keys to look up even a miss. A previous subset/name query can
move entries out of scan order. Use a hash-indexed slot LRU local to Picture,
with a direct oldest-entry check for sequential scans. Duplicate keys retain
oldest-matching-entry semantics, including concurrent puts. Neither file
identity, descriptor revalidation, cancellation, byte/entry limit, order,
query semantics, nor result cap changes. There is additional bounded index
and link storage, not a claim of reduced peak RSS.

## Evidence
Official Rust 1.92.0 rustc, std, rustfmt and Clippy archives verified against
a SHA256-verified manifest. The actual new cache module compiled against the
original ByteCache source: two tests passed, including 250,000 mixed
operations and duplicate-key order, fixed byte/entry/slot bounds, and
zero/oversized values; strict Clippy and formatting passed for the module.
The integrated Picture crate and new 128-photo source/replacement regression
are pending native workflow; GTK/Pango dev dependencies absent locally.

The isolated benchmark uses 4224 ordinary distinct 1x1 PNG files and actual
FileVersion metadata. It compares the original ByteCache to the candidate
slot implementation (same cache logic, prototype spelling/visibility) using
synthetic cached field values, with exact values and hit/miss counts asserted
every iteration. The file modes open actual descriptors and perform the
same metadata/version checks before/after hits; they do not decode images
or render UI. Subset-history moves entries with three preceding stride
queries then scans in original path order. Cache-only modes have 32768
lookups and file modes 4096 per arm. CPU2/6, 20 AB/BA pairs and separate AA
per mode per CPU; first four warmup pairs excluded, all valid. 640 pairs,
512 retained, plus 200,000 mixed operations per run. P50/P95 nearest rank
milliseconds per batch, not end-user latency.

|Mode|CPU2 P50 A→B|CPU2 P95 A→B|CPU6 P50 A→B|CPU6 P95 A→B|
|---|---:|---:|---:|---:|
|key forward|0.974→0.505|2.640→2.325|0.951→0.517|1.770→0.976|
|key reverse|13.885→1.017|16.691→6.692|12.933→0.889|25.482→1.384|
|key random|117.944→6.072|215.147→21.694|123.410→6.668|170.963→15.637|
|key miss|146.049→1.712|237.574→3.305|168.025→1.623|270.518→3.516|
|file forward|14.040→14.936|17.973→25.055|17.490→15.453|43.282→21.713|
|file reverse|29.999→14.707|57.898→20.349|33.381→17.024|47.100→82.488|
|file random|35.652→18.434|64.346→24.577|35.721→21.321|96.620→26.883|
|file subset history|22.103→15.427|111.090→32.210|21.408→15.800|33.197→40.015|

All 32 random-file pairs faster, all 32 cache-random and miss pairs faster.
Normal forward file results and some tails mixed; AA timing varies.
No overall Picture first-screen speed, native latency or RSS claim.
The first BTreeMap/index candidate was rejected: forward file medians
26.426→30.558 and 14.047→18.101ms, key-forward ~8–11x slower; raw initial
AB/AA retained for comparison. The stable-slot candidate avoids that lookup
cost and preserves duplicate order and bounded free slots.

Reproduce on Linux (the standalone harness uses Linux O_NONBLOCK 0x800):
```sh
python3 fixture.py
rustc --edition 2024 -O slots-bench.rs -o slots-bench
for cpu in 2 6; do for mode in ab aa; do
 taskset -c "$cpu" ./slots-bench "$PWD/files" "$mode" > "slots-$mode-$cpu.csv"
done; done
```
The earlier candidate is `indexed.rs` + `benchmark.rs`; run similarly
with the output names `ab-2.csv` etc. The existing private X11 workflow
now includes both cache-module tests and the actual search, metadata,
cancel, pixel, replacement and original source preservation gates.
