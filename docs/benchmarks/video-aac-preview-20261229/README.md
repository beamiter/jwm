# Video thumbnails: omit unused MPEG-4 AAC decoding

Tested base `fa12f28464db6d85634c26198ca16cc1084e1394`. The existing
thumbnail worker disables audio, text and visualization output but the
playbin autoplug trace still creates AAC parsers and decoders for
video+AAC files. Expose only fixed MPEG-4 AAC caps to the video-only
thumbnail playbin rather than decoding these unused tracks. The existing
source-authorization hook is installed first and stays unchanged. Do
not admit other audio formats or mixed, unknown or adaptive caps. Normal
playback, local source/stamp checks, exact seek, RGBA format, frame cache,
one-child rule and deadlines/resource limits are unchanged.

## Reproduction and evidence

Same host, verified Rust 1.92.0 locked **release** build, GTK 4.18.6,
GStreamer 1.26.2, FFmpeg 7.1.6. Private software decoder registry warmed
before tests. Official signed Debian trixie dependencies extracted to a
private directory. Private runtime only supplies missing installed
libraries/plugins. No GPU, GUI, physical input or real display measured.
Host is shared; scheduling noise is visible. The old debug study
[video-preroll-20261228](../video-preroll-20261228/README.md) is not a
matched release baseline. These are synthetic local test patterns and
audio test tones, not user media.

Run in a disposable checkout with a private `VP` directory. Copy
this benchmark and its prior `instrument.py` into the private location
first. Supply the normal system runtime and plugin configuration.
Use matching Rust compiler, dependencies and release flags for both
revisions, copying the binaries before changing source:

```sh
export VP=/absolute/path/to/private/benchmark
export GST_DEBUG=0 GST_REGISTRY_FORK=no GST_REGISTRY="$VP/registry.bin"
export OPENBLAS_NUM_THREADS=1 OMP_NUM_THREADS=1 MKL_NUM_THREADS=1
sh "$VP/scripts/fixtures.sh"
python3 -c 'import ctypes; g=ctypes.CDLL("libgstreamer-1.0.so.0"); g.gst_init(None,None)'
# On pinned base, then current source, respectively (same flags):
CARGO_INCREMENTAL=0 cargo build --locked --release --manifest-path crates/jwm_video/Cargo.toml --bin jwm-video
# Copy base binary to "$VP/baseline-worker", candidate to "$VP/narrow-worker".
# For each revision, run the existing instrument.py against disposable source,
# build identically and copy diagnostic binaries to diagnostic-worker /
# narrow-diagnostic-worker. Restore exact uninstrumented source afterward.
taskset -c 2 python "$VP/scripts/release-profile.py"
taskset -c 2,3 python "$VP/scripts/narrow-pair.py" ab
taskset -c 2,3 python "$VP/scripts/narrow-pair.py" aa
taskset -c 2,3 python "$VP/scripts/witness.py"
taskset -c 2 python "$VP/scripts/source-guard.py"
```

The paired observers retain exact whole 57,624-byte packet SHA256 and
PTS. Eight inputs × 12 alternating AB/AA pairs (first two warmups
excluded), 96 AB and 96 AA exact pairs, each 80 measured. Individual
child CPU and peak RSS from wait4, unchanged two-second parent limit.
Separate release stage profiling: 84/84 exact matched pairs, 7 fixtures,
12 each. Different GOPs/containers are different inputs, not a same-work
before/after comparison. Each comparison uses the same input and time
on both arms. Fixture hashes recorded; muxer-generated identifiers may
vary when regenerating WebM/MKV. See raw JSONL and strict `summarize.py`.

| Fixture | Wall P50/P95 ms before → after | Peak RSS median KiB before → after | Faster measured |
|---|---:|---:|---:|
| H264 + one AAC |213.619/412.009 → 177.140/676.814|54950→49364|8/10|
| H264 + two AAC |225.722/290.679 → 199.179/255.358|55864→49472|8/10|
| MKV H264 + AAC |217.599/357.991 → 188.213/314.319|54818→49162|8/10|
| H264 no audio, same video |208.853/310.537 → 204.100/272.125|49098→49140|6/10|
| Long GOP 4K no audio |712.462/1303.277 → 772.155/1501.657|111756→111686|4/10|
| Short GOP 4K no audio |260.889/439.417 → 258.506/420.375|110580→110804|4/10|

All 30 measured AAC RSS pairs are lower; the CPU median for two AAC
falls 225.174→198.420 ms, MKV 213.275→188.541 ms and one AAC
210.927→179.789 ms. The one-AAC wall tail regressed, 4K no-audio has
no proven benefit, and noise is large (4K no-audio AA median
1015.623→780.197 ms; one AAC AA P95 479.039→584.230 ms).
Do not claim general preview speedup. Other controls in raw receipts.

Prior broader audio-category experiment was restricted to MPEG-4 AAC
because independent Opus/Vorbis acceptance is absent. Diagnostic
factory witnesses: all 12 actual AAC time/fixture combinations created
AAC parsers and decoders on the baseline, neither on the narrow
candidate. Across all 32 fixture/time cases, both real binaries and
both instrumented binaries delivered identical full packets and PTS.
All five negative cases (audio-only, corrupt, indirect playlist, wrong
stamp, wrong path) refused; wrong stamp/path retained JWMVFAIL.
The local QuickTime reference process check observed a direct positive
open with inotify before each control; neither baseline nor candidate
opened the distinct target, and both returned an uridecodebin error
without a packet. Existing Debug output only exposes the GError
pointer; an initial string-content assertion was not supported even by
the unchanged baseline. This test asserts the observed open refusal,
not an unobservable error message or complete network security proof.

4K long-GOP release accurate-seek stage medians at 0.75/1.5/2.5 s:
263.12/497.89/884.25 ms, against short-GOP 160.96/40.03/48.01 ms on
a separately encoded clip. This identifies seek/GOP cost as the
remaining long-video bottleneck; it is not an optimization across
different inputs. Retain exact seek and software decoder policy.

## Tests

16 locked release library tests (including 15 cap-admission examples)
passed. New real direct two-AAC remux test compared the exact video
packet at four times, passed. Existing re-visit cache test passed
14/14 exact pixels/validation hits. Existing full playback state test
fails locally at the same line and general GStreamer core-library error
on both the unchanged baseline and candidate, prior to a demonstrated
thumbnail regression; underlying cause has not been established.
The native GTK/Wayland/X11 acceptance must still run in CI. No relaxed
assertions or altered source policy.

Observed binary hashes (original worker, diagnostic, candidate,
candidate diagnostic):
```
d9965332de6a9f97d16fb352ab88bec472efd8f628a4ab5d9f791375d6509082
4d2b90394eb91428130748224837e2e2ab22ab99940daa56a4db983b8ce35e63
ce3c5d05213e75f02df0cdfe1152dc0e4b72ccc6b6da0f25921a13d9327a7ad4
b02a25b3be4c6085f29b0548bf637f48869b7c254c6de1f0fec786eaffe27360
```
