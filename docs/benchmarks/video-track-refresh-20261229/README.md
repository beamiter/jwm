# Video track label refresh: isolated live GStreamer tag queries

Baseline: c82b18c7a1f2f547c12ce5440f1a5777dffdae99.
The GTK timer reads audio and subtitle tags every 33 ms, reallocating the
same label vectors even if it does not replace the dropdown rows. The change
reuses two vectors per track kind, but still queries playbin for every refresh,
uses the same title/language string formatting, and only swaps the visible
snapshot on a changed vector. No tag caching, delayed polling, stream identity,
track-selection, seek, pause, or subtitle rendering change.

## Local evidence (not production GTK)

* Official x86_64 Rust 1.101.0 rustc, std, rustfmt archives were checked against
  the SHA256-verified release manifest. One extracted production helper test
  passed (384 title/language/index combinations including empty strings and
  non-ASCII; allocation identity on repeated string). All three changed Rust
  files passed rustfmt. Full crate compile/Clippy and GTK are pending CI:
  this machine does not have the GTK4/GStreamer development pkg-config files.
* The standalone Rust FFI harness uses a real installed GStreamer playbin
  in PAUSED state, fakesinks and a four-audio/four-subtitle generated MKV.
  Each iteration queries the real properties and tag lists; baseline
  reconstructs the original formatting and dynamic names, candidate uses
  the extracted production helper and static names. This is not the
  gstreamer-rs/GTK callback itself: name conversion and ownership overhead
  can differ in the Rust bindings. All output labels are asserted against
  the initial live pipeline labels on every iteration; each run includes
  title and language variations and unknown/default titles. Pipeline values:
  audio [中文音轨 · zh, English commentary · en, Track 3 · fr, Track 4 · und];
  subtitles [日本語 · ja, English · en, Track 3 · und, Track 4 · und].
* CPU2 and CPU6, same machine; 28 alternating AB/BA pairs each including
  first four warmup pairs, 5000 full two-vector refreshes/arm. Independent
  A/A controls, same procedure. Median and nearest-rank P95 are batch ms,
  not single-frame or display latency.

|CPU|AB P50 A→B (ms)|AB P95 A→B (ms)|B faster|AA P50 A→A (ms)|AA P95 A→A (ms)|
|---|---:|---:|---:|---:|---:|
|2|36.839→23.855|64.081→40.270|24/24|38.969→37.458|63.174→54.719|
|6|39.791→23.871|56.829→34.918|24/24|42.910→46.609|73.876→73.069|

224 paired-arm observations across AB/AA, of which 192 retained; all exact.
Separate instrumented 4 pairs, 1000 refreshes/arm: Rust alloc/realloc
55000→0, requested 833000→0 bytes per warmed batch. This does not count
GStreamer/GLib C allocations, retained scratch capacity, RSS, or GPU.
Absolute savings are microseconds per refresh; no whole-player speed claim.

Reproduce inside this directory with system GStreamer runtime and official
Rust compiler (the two links use the distro shared-library paths; change
only if the runtime libraries are installed elsewhere):

```sh
bash fixture.sh
rustc --edition 2024 -O bench.rs -C link-arg=/lib/x86_64-linux-gnu/libgstreamer-1.0.so.0 -C link-arg=/lib/x86_64-linux-gnu/libgobject-2.0.so.0 -o bench
rustc --edition 2024 -O --cfg counting bench.rs -C link-arg=/lib/x86_64-linux-gnu/libgstreamer-1.0.so.0 -C link-arg=/lib/x86_64-linux-gnu/libgobject-2.0.so.0 -o count
for cpu in 2 6; do for mode in ab aa; do taskset -c "$cpu" ./bench "$PWD/tracks.mkv" "$mode" > "$mode-$cpu.csv"; done; done
taskset -c 2 ./count "$PWD/tracks.mkv" > count.csv
rustc --edition 2024 --test test-label.rs -o test-label && ./test-label
```

The existing Native GTK content applications workflow builds the exact
revision, runs Video library tests and native_playback. New native assertions
check 32 actual live repeated tagged snapshots, old rows removed, allocation
reuse, external subtitle refresh, and changing to a one-track/no-caption
source. Existing audio selection, subtitle pixel, playing/reloading,
resume, and other native checks remain in force. No native result yet.
