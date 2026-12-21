# Remote interaction measurements

The baseline (A) is `09464551853fe3c9de17f0118dd865a63a6bbb37`. The candidate
(B) is `d481ed8f189a1de8231d42f9dbd667f0257ce2fd`. Both builds
used `remote-direct`, Rust 1.100.1 and locked dependencies on a
shared Debian 13 x86-64 runner with a four-CPU quota.

## Phone video and input

The first block ran A1, B1, B2, A2 with no delay and then with delayed
receipts. Because the delayed runs varied considerably, a second block
reversed both orders. It ran B3, A3, A4, B4 with delayed receipts and
then without. The second block also logged the active FPS targets at
receipt times. Blank target columns in the first block mean unobserved.

Each run used a new private 1920×1080 Xvfb server, JWM Remote host
and HTTPS relay on loopback.
Chromium 156 used a 390×820 touch viewport. Both builds used the same
revised tap probe. A moving stripe and text exercise real capture and H.264
encoding. The test waits for the 60 FPS target, measures a 4.5 second
window, then issues 25 alternating taps. Each tap starts after the
preceding input has been acknowledged and its effect seen in the canvas.

The delayed condition adds 150 ms before each video receipt is sent.
This isolates a slow feedback path while leaving video and input on the
same loopback link. It starts after promotion, with 1.2 seconds to settle.
The delay ends after the last measured tap. A separate recovery check
then delays feedback by 480 ms on both builds.

[Run summaries](relay-runs.csv) include each window's median interval
between receipt sends and the rate of animation callbacks with a new draw.
[Tap offsets](relay-taps.csv) are measured from browser pointer-down in
milliseconds, rounded to 0.1 ms. The marker comes from the X server's
pointer position. Only a new canvas draw with the opposite marker color
can end a measurement. Reply time is recorded independently. The input
reply can reach the browser before the next visible draw or after it.

Each row pools 100 taps from four runs. The median averages the middle
two timings. The p95 uses nearest rank. Frame rates and receipt intervals
are arithmetic means of the four run summaries. Paint counts animation
callbacks with at least one new video draw per second.

| Added delay | Build | Receipt interval ms | Decoded FPS | Paint Hz | Visible median ms | p95 ms | Max ms |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 0 ms | A | 101.70 | 53.25 | 49.68 | 48.95 | 81.5 | 180.1 |
| 0 ms | B | 101.52 | 56.75 | 53.95 | 48.30 | 67.0 | 230.1 |
| 150 ms | A | 241.25 | 44.48 | 41.82 | 48.65 | 114.9 | 219.4 |
| 150 ms | B | 156.42 | 45.48 | 43.85 | 49.35 | 69.7 | 126.3 |

Delayed feedback exposed a consistent change in the receipt interval.
With one request in flight, the candidate starts batching the next
receipt while awaiting the previous response. The mean interval fell by
about 85 ms. A shorter interval can release video credit earlier. The
delayed candidate still had one 23.7 FPS window, included in the mean.

Median tap times stayed near 49 ms. In the delayed condition, p95 fell
from 114.9 to 69.7 ms. Without added delay the pooled p95 also fell,
but the first block alone went from 57.3 to 64.6 ms. The slowest undelayed
tap took 230.1 ms on B3 despite an input reply after 18.6 ms. The probe
cannot attribute that gap to a particular stage of the video path.

[Three startup attempts](relay-startup-timeouts.csv) missed the 15 second
deadline to reach the 60 FPS target, one on A and two on B. Each was retried
in its original slot before any extra delay or taps. The initial A timeout
preceded the addition of playback diagnostics, so its counters are unknown.
B was still connected at 12 and 30 FPS targets respectively. The summaries
above describe streams that reached the target and exclude startup time.

These runs measure a local relay and software decoding. The sample size
and host scheduling limit conclusions about tail latency. Display scanout,
physical touch hardware, WebRTC, packet loss and WAN throughput are
outside this experiment. This tap workload exercises isolated clicks.
The separate browser tests hold input requests open to check queueing
during trackpad motion and drag release.

To repeat, build each revision in its own directory. Use the newer test
script for both binaries. Use `CHROMIUM_PATH` to select a local Chromium
when needed.

```sh
cargo build --locked --release --no-default-features --features remote-direct --bin jwm-remote
```

```sh
measure_block() {
  for bin in "$2" "$3" "$3" "$2"; do
    python3 -B scripts/test-remote-phone-stream.py "$bin" --latency-samples 25 \
      --feedback-delay-ms "$1"
  done
}
measure_block 0   "$baseline"  "$candidate"
measure_block 150 "$baseline"  "$candidate"
measure_block 150 "$candidate" "$baseline"
measure_block 0   "$candidate" "$baseline"
```

## Single-axis CPU scaling

The H.264 encoder may need to make just one odd dimension even. Skipping
the unchanged axis avoids writing and rereading a full RGB intermediate
image. For 1280×535 → 1280×534 that image would occupy 2,054,400 bytes.
A scaler that has already processed a two-axis reduction may retain that
buffer for reuse.

[Raw timing pairs](cpu-single-axis-pairs.csv) compare the generic two-pass
filter with the single-axis path on identical generated pixels. The release
harness used `src/remote/downscale.rs` as a library with image 0.25.10
(codecs disabled) and rayon 1.12.0. Each side reused its own output buffer
and pool. Four warm-ups preceded 32 pairs per geometry with alternating
execution order. All 96 measured pairs produced identical bytes.

| Source → target | Two passes median / p95 ms | Single axis median / p95 ms | Ratio of medians |
| --- | ---: | ---: | ---: |
| 1280×535 → 1280×534 | 1.573 / 1.798 | 0.697 / 0.868 | 2.26× |
| 599×960 → 598×960 | 1.433 / 2.180 | 1.053 / 1.187 | 1.36× |
| 1280×959 → 1280×958 | 2.718 / 2.990 | 1.202 / 1.650 | 2.26× |

This measures CPU scaling only. The 16:9 stream above scales both axes
and uses a different path. To run this benchmark in the project build,
use the following command.

```sh
scripts/test.sh --release --no-default-features --features remote-x11 \
  --lib remote::downscale::tests::benchmark_single_axis_scaler_same_input_pairs \
  -- --ignored --nocapture
```
