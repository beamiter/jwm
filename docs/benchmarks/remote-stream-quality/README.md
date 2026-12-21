# Remote streaming measurements

Base revision `1d6561f17bf5b65b77edf1d837c7db337c621992`. These checks
exercise CPU scaling, local adaptation decisions and diagnosis of a known
viewer pause. A comparison with other remote desktop products would require
the same hardware, workloads, network conditions and image quality.

## CPU area filter

[Raw timing pairs](cpu-downscale-pairs.csv) come from a shared Debian 13
x86-64 runner on an AMD EPYC 9V74 with a four-CPU quota, Rust 1.100.1,
release mode. The harness used `src/remote/downscale.rs` as its library
with image 0.25.10 (codecs disabled) and rayon 1.12.0. Other builds ran
concurrently. These timings cover only the call to the CPU area filter.

Each pair used the same generated RGB input and separate reusable buffers
and worker pools. The baseline used the generic two-pass scaler. The
candidate used the exact-ratio block path. Order alternated, four warm-up
pairs were discarded, and all 96 measured pairs matched byte for byte.

| Source → target | Pairs | Baseline median / p95 ms | Block median / p95 ms | Ratio of medians |
| --- | ---: | ---: | ---: | ---: |
| 1920×1080 → 1280×720 | 32 | 6.205 / 12.411 | 1.826 / 4.607 | 3.40× |
| 2560×1440 → 1920×1080 | 32 | 6.807 / 16.799 | 3.511 / 6.916 | 1.94× |
| 3840×2160 → 2880×1620 | 32 | 15.180 / 24.900 | 5.969 / 11.624 | 2.54× |

The median averages the middle pair of sorted samples. The p95 uses nearest
rank. The block path avoids writing and rereading an intermediate image of
`source_height × target_width × 3` bytes. For the largest case this is
18,662,400 bytes per image. A previously used generic scaler may keep its
scratch capacity for later reuse.

Run the same paired test in the project build from the repository root.

```sh
scripts/test.sh --release --no-default-features --features remote-x11 \
  --lib remote::downscale::tests::benchmark_fractional_scaler_same_input_pairs \
  -- --ignored --nocapture
```

## Adaptive resolution

The offline replay used the archived
[Blender trials](../remote-upgrade-2026-11-20/x11-blender-nvenc-adaptive-abba-raw.zip)
and [overload and recovery run](../remote-upgrade-2026-11-20/x11-nvenc-adaptive-resolution-raw.zip).
For each host log, feed the capture, send and skip counts, mean capture,
pack-and-codec, write and credit wait times and associated viewer feedback
into a new motion governor at 30 FPS. Window numbers start at one.

- In trials 02, 03, 06 and 07, both policies reduced FPS to 24 at window 38.
  At window 42 the previous policy requested 75% of each axis. The revised
  policy retained 960×640. Replay stops there because later observations
  came from the previous policy's smaller image.
- In the 36-window 1280×800 overload run both policies took the same actions
  at windows 4, 8, 12, 18, 24, 30 and 36. They selected 24 FPS, reduced
  size to 75% then 50%, restored 75% then full size and raised FPS to 28
  then 30.

These 204 windows test decisions on recorded inputs. Live NVENC quality,
throughput and latency remain unmeasured for this change.

## Paused viewer

A local debug JPEG session used two isolated 960×600 Xvfb screens,
loopback TCP, a 20 FPS limit and a 15 FPS terminal workload. The test
suspended only the viewer process for 1.35 seconds, crossing a host
reporting boundary. The first host window sampled both credits occupied
with sequence 46 pending for 301.6 ms. Its subsequent ACK took 1369.5 ms
from reservation. The viewer recorded 1442.0 ms between completions of
sequences 45 and 46. All three records matched source epoch 1 and geometry
epoch 2. This exercise checks attribution to the correct frame. A completion
gap alone cannot distinguish an idle source from a paused viewer.

See the [workload protocol](../../remote-workload-benchmark.md) to collect
and interpret paired windows.
