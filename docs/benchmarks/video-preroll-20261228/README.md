# Video thumbnail worker: preroll versus accurate seek, 2026-12-28

This is a diagnostic benchmark, not a production speedup. It varies the
local video codec, GOP, and dimensions while preserving the existing
descriptor selection, source-stamp verification, local-source policy,
software decoder, exact seek, 160 × 90 RGBA packet, 2 s child gate, and
resource limits. No product code or policy is changed by this directory.

## Reproduce

Use a **disposable checkout** of
`bef074f59c5adedabf5019bc88419f0e3009d417`, Rust 1.92.0,
GTK 4.18.6, GStreamer 1.26.2 with software H.264 and VP9 decoders, and
FFmpeg 7.1.6. This was the normal locked **debug** build, no incremental
compilation, on AMD EPYC 9V74. The host and runner were shared; scheduling
noise was visible. Use your own writable private directory for VP and
GST_REGISTRY. The registry was created before timing (1.419 s in this
run); cold registry setup is not included.

```sh
export VP=/absolute/path/to/private/benchmark
mkdir -p "$VP"
# Run from the disposable checkout of the pinned source. Copy this
# benchmark directory into a separate location first, e.g. "$VP/scripts".
export GST_DEBUG=0 GST_REGISTRY_FORK=no
export OPENBLAS_NUM_THREADS=1 OMP_NUM_THREADS=1 MKL_NUM_THREADS=1
export GST_REGISTRY="$VP/registry.bin"
sh "$VP/scripts/fixtures.sh"
# Initialize GStreamer in the parent to populate the private registry.
# Use the normal installed library and plugin search configuration.
python3 -c 'import ctypes; g=ctypes.CDLL("libgstreamer-1.0.so.0"); g.gst_init(None,None)'
CARGO_INCREMENTAL=0 cargo build --locked --manifest-path crates/jwm_video/Cargo.toml --bin jwm-video
cp crates/jwm_video/target/debug/jwm-video "$VP/baseline-worker"
python3 "$VP/scripts/instrument.py"
CARGO_INCREMENTAL=0 cargo build --locked --manifest-path crates/jwm_video/Cargo.toml --bin jwm-video
cp crates/jwm_video/target/debug/jwm-video "$VP/diagnostic-worker"
git restore crates/jwm_video/src/thumbnail.rs
# Candidate: exactly one local change, only for the experiment.
python3 - <<'PY'
from pathlib import Path
p = Path("crates/jwm_video/src/thumbnail.rs")
s = p.read_text()
a = 'element.set_property("max-threads", 1i32);'
assert s.count(a) == 1
p.write_text(s.replace(a, 'element.set_property("max-threads", 2i32);'))
PY
CARGO_INCREMENTAL=0 cargo build --locked --manifest-path crates/jwm_video/Cargo.toml --bin jwm-video
cp crates/jwm_video/target/debug/jwm-video "$VP/thread2-worker"
git restore crates/jwm_video/src/thumbnail.rs
taskset -c 2 python3 "$VP/scripts/profile.py" > "$VP/profile.jsonl"
taskset -c 2,3 python3 "$VP/scripts/thread-pair.py" ab > "$VP/thread-ab.jsonl"
taskset -c 2,3 python3 "$VP/scripts/thread-pair.py" aa > "$VP/thread-aa.jsonl"
```

The scripts run only generated local media. The direct subprocess observer
uses a 2 s parent deadline (thread-pair uses wait4 and bounded 1 ms polling,
with per-child CPU and individual peak RSS), not the native GTK thumbnail
mailbox or pointer-to-visible path. No actual device/display results.
The diagnostic emits no media content, paths, or environment, only nine
stage timings and at most 64 factory-added events. The actual production
worker still performs pre/post decode identity checks. The diagnostic
changes timing; do not treat its totals as a performance improvement.

## Exact witnesses and results

Fixtures SHA256:

- h264-short.mp4: d3663a697cd47ad530f7ff11c0fcf0430a50cf707cb8706a3980ea6cea351074
- h264-long-av.mp4: bc48576fbb00d603609a45e020c9c4ab762643c0256dec476adeb8268dff9d84
- h264-4k.mp4: fd6cf5c60ac7605cf5bc2a385db6939162fe8bbbd137508125bff5fcd64acbd0
- vp9.webm: 6e52e1d87f8533b834fd95b56e3437fdc0d06520a2f5c95452f3f936f948da6f

Observed binaries SHA256:
baseline a54b350b21e52bad8146aa8ea5a440ad9d9d673fa2723bc8187e0cdd083eaae7;
diagnostic 92cfd42867ef8a019a6dd1db8c040d2475b81230d2f8e4b35560019b904f3e8c;
thread2 002ccb5b92668460a65cb97e7f695d74ee114c9d208403aef16b7d0a30512739.

Every actual packet (header, timestamp, and all RGBA bytes) matched its
paired witness by SHA256 and exact PTS: 80/80 profile, 88/88 AB, 88/88 AA.
Two first pairs per fixture are retained but excluded from timing stats,
giving 18 profile and 20 thread pairs per fixture. AB/BA alternation,
nearest-rank P95. No failure or timeout was excluded. Recompute the tables
and validate the receipts with `python3 summarize.py` from this directory.
The profile and thread experiments used one and two allowed logical CPUs
respectively, so do not compare totals across experiments.

| Fixture | Baseline total P50/P95 ms | First preroll P50/P95 ms | Accurate seek P50/P95 ms |
|---|---:|---:|---:|
| H264 short GOP |165.267 / 203.713|128.586 / 316.723|1.795 / 3.961|
| H264 long GOP + AAC |243.133 / 395.825|158.520 / 226.437|36.666 / 70.239|
| H264 4K long GOP |766.908 / 1413.271|184.806 / 603.719|557.971 / 1456.342|
| VP9 |125.761 / 608.053|49.951 / 80.666|42.201 / 136.825|

Baseline and stage timings are from different arms. Do not add P95 or
subtract them as if synchronized. H264's interval between the prior
factory-added event and the first avdec decoder-added event had median
84.217, 108.758, 93.899 ms (short, long+AAC, 4K); VP9 was 1.469 ms
using vp9dec. This is **not** a direct measurement of dynamic loader time:
it includes autoplug, event dispatch, and scheduling. AAC decoder creation
was observed despite disabled audio output in that fixture. The 4K
accurate-seek stage, not merely initialization, is the largest observed
4K cost. Keep long-GOP input and timestamps separate from small-video
benchmarks.

## Rejected: raise max-threads from one to two

| Fixture | AB wall P50/P95 ms, before → after | AA P50/P95 ms | AB faster |
|---|---:|---:|---:|
| H264 short |166.235 / 308.130 → 169.423 / 241.746|161.820 / 213.093 → 167.226 / 337.948|10/20|
| H264 long+AAC |234.327 / 331.155 → 241.864 / 479.753|227.235 / 398.363 → 226.511 / 404.084|6/20|
| H264 4K |671.773 / 1430.280 → 612.407 / 1009.730|718.876 / 1399.734 → 744.662 / 1204.014|13/20|
| VP9 |118.637 / 253.808 → 122.643 / 175.229|113.230 / 157.858 → 117.539 / 212.269|9/20|

4K showed lower wall time, but median CPU went from 674.082 to 810.819 ms
and individual peak RSS from 114130 to 143228 KiB; every 4K RSS observation
increased. The long-GOP-with-audio tail worsened and AA variation is large.
VP9 never selected the avdec decoder. Do not adopt an unconditional
thread-count increase. Retain the original single-thread decoder policy.

Future work needs release-build and actual GUI timing, a fixed GOP and
resolution matrix, and matched resource budgets. Do not infer that changing
playbin is safe: the local-source policy explicitly monitors uridecodebin.
Any alternative pipeline must preserve the pre-source local-only refusal,
same descriptor/stamp checks, accurate timestamps, exact payload,
cancellation, resource bounds, and existing one-child semantics.
