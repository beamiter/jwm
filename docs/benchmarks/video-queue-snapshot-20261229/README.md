# Video queue snapshot allocations

Baseline `c0d788755c2d8e5590d82bcf85e16add584e433f`.
The 33 ms Video GTK refresh used to clone every queued path (up to 128) and
then compare that vector with the displayed queue. The new path compares in
order under the existing queue lock, cloning only a changed snapshot. The
Next checks in playback events and MPRIS need only a nonempty flag. The
pinned descriptors, stamps, transactions, stale-removal admission, queue limit
and widget updates on changed paths are unchanged. Lock poison still means
an empty snapshot. A change back to the displayed path order incurs no UI
replacement, just as before.

## Local operation evidence, not a GTK benchmark

The harness extracts the exact old and new queue snapshot method bodies and
Queue definitions from the two source files, then compiles them with a small
Engine wrapper containing the same Mutex<Queue>. Synthetic 0/1/16/128 path
lists use short names or deep Chinese paths, descriptor clones and stamps.
Measurements exclude GTK/GStreamer, real file enqueue/storage, allocation
of the initial queue, and any display work. Actual Rust 1.101.0 optimized
build, Linux x86-64 on AMD EPYC 9V74; each pair uses the same logical CPU, alternating AB/BA.
Each timing sample averages 5000 calls; the first pair (0) is warmup. All
`same`/`changed`/`late` comparisons check ordered PathBuf equality, including
empty, reversed, duplicate, same-length stale and normalized-component
controls. The poison test intentionally panics inside the mutex, catches it,
and checks the exact old empty-snapshot result; no application crash. The
benchmark compares both early and last-path mismatches, not just cache hits.

128-entry snapshot per-call wall-clock ns, P50/P95 of 21 samples (each is an
average, not individual-call tail latency):

| CPU | Case | Old | New | Faster pairs |
|---|---|---:|---:|---:|
| 3 | unchanged short | 6029/8386 | 1045/1372 | 21/21 |
| 3 | unchanged deep | 6055/7218 | 1677/2398 | 21/21 |
| 5 | unchanged short | 5699/8393 | 998/2263 | 21/21 |
| 5 | unchanged deep | 4895/10288 | 1438/2816 | 21/21 |
| 3 | early change short | 6409/7981 | 6568/8718 | 9/21 |
| 3 | early change deep | 5932/11394 | 6438/14546 | 7/21 |
| 5 | early change short | 5809/12360 | 6475/17774 | 8/21 |
| 5 | early change deep | 6705/12119 | 5906/11070 | 12/21 |
| 3 | late change short | 6631/9102 | 6888/9564 | 10/21 |
| 3 | late change deep | 8001/13321 | 7622/11861 | 9/21 |
| 5 | late change short | 7468/9727 | 6906/8863 | 12/21 |
| 5 | late change deep | 7257/13322 | 7149/13013 | 9/21 |

The unchanged path is consistently faster on two CPUs; changed paths are
mixed and some are slower. At 128 entries the boolean path also avoids all
clones. Its ~4 ns estimate is a microbenchmark only, not a user-facing speed
claim. The nine pairs per CPU of A/A comparisons show baseline variability.
Separate allocation-instrumented builds count Rust allocation requests and
requested bytes, not RSS (1000 calls per sample, 3 measured pairs). An
unchanged 128-entry snapshot used 129 allocations per call, 5376 bytes for
short or 12672 bytes for deep paths; new path used zero in all measured
pairs. Changed snapshots retained the same 129 allocations and byte counts.
The new boolean admission also used zero allocations. No GUI latency or
whole-player speedup is asserted.

Reproduce from checkout containing the candidate and baseline available:

```sh
root=$(git rev-parse --show-toplevel)
work=$(mktemp -d)
cp "$root/docs/benchmarks/video-queue-snapshot-20261229/"{build-harness.py,harness.rs} "$work/"
git show c0d788755c2d8e5590d82bcf85e16add584e433f:crates/jwm_video/src/queue.rs > "$work/queue.old.rs"
cp "$root/crates/jwm_video/src/queue.rs" "$work/queue.rs"
cd "$work"
python3 build-harness.py
rustc --edition=2024 -O harness.rs -o bench
rustc --edition=2024 -O --cfg allocations harness.rs -o alloc
taskset -c 3 ./bench > timing-final-cpu3.csv
taskset -c 3 ./bench AA > timing-aa-cpu3.csv
taskset -c 5 ./bench > timing-final-cpu5.csv
taskset -c 5 ./bench AA > timing-aa-cpu5.csv
taskset -c 3 ./alloc > allocation-final.csv
```

Measured executable SHA256 `285e5b8f9f27a0fe7e265837a8059a22f58ef9baec016bc4f5024a3117cb34e1`
(timing), `b112844876c7752f1077518413d8a4e82913b752cb59ecb39f6693374939b86c`
(allocation). Full application compilation and existing Content Suite GTK
queue, playback, MPRIS and stale-file regressions must be checked in CI;
local GTK and GStreamer development dependencies were unavailable.
