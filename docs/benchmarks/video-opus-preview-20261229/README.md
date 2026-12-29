# Video-only Opus thumbnail worker admission, 2026-12-29

**Scope:** the existing isolated thumbnail worker only. The baseline is
c7f6f29cb7b6a7397987cf77a83cb9fbac81f200. Both release workers were
built with locked dependencies, Rust 1.92, GTK 4.18.6 and GStreamer 1.26.2,
on the same x86-64 Linux sandbox. FFmpeg 7.1.6 generated synthetic four-second
640×360, 30-fps H.264/VP9 media with no audio, Opus or Vorbis. The packet
format, pixels, exact presentation time, deadline and source guard are unchanged.

The candidate stops autoplugging only for a fixed, single mapping-family-zero
Opus caps structure with one stream, one/two channels, 48 kHz, matching coupled
count, matching version-1 OpusHead and bounded, length-checked OpusTags.
Other mappings, malformed or ambiguous headers, other codecs and normal
playback retain their existing paths. The strict rule is intended to avoid
allocating and running an unnecessary audio decoder, not to broaden accepted
sources.

## Local production-worker measurements

Each fixture has 12 paired observations, alternating order and visit times
0, 0.75, 1.5, 2.5 seconds. First two per fixture are warm-up, retained in JSONL;
remaining 10 are measured. All 84 A/B pairs returned byte-identical full
57,624-byte packets and PTS. Per-process peak RSS from wait4, KiB:
| Fixture | Baseline P50 / P95 RSS | Candidate P50 / P95 RSS | Lower RSS pairs | Wall P50 baseline → candidate (ms) |
|---|---:|---:|---:|---:|
| h264-libopus.mkv | 49014 / 50020 | 45786 / 46620 | 10/10 | 361.83 → 400.24 |
| h264-libvorbis.mkv | 48944 / 49480 | 48746 / 49024 | 6/10 | 438.48 → 466.63 |
| h264-two-opus.mkv | 49280 / 50192 | 45980 / 46544 | 10/10 | 393.24 → 421.38 |
| video.mkv | 45852 / 46480 | 45770 / 46316 | 6/10 | 324.29 → 273.26 |
| video.webm | 22164 / 22476 | 22094 / 22300 | 5/10 | 208.86 → 185.75 |
| vp9-libopus.webm | 25534 / 25724 | 22224 / 22336 | 10/10 | 250.09 → 191.44 |
| vp9-libvorbis.webm | 25396 / 25724 | 25430 / 25588 | 5/10 | 213.70 → 232.90 |

With ten observations the nearest-rank P95 is the maximum. All 30 measured
Opus A/B pairs reduced peak RSS; this is a worker-memory result, not system
memory, whole-app performance, or a stable latency improvement. Wall/CPU
measurements varied considerably across unaffected media too. The later
A/A trace ran concurrently with local dependency compilation and had one
unchanged-baseline deadline timeout (83/84 exact, no gate changed).
It is retained, not silently filtered; one internal sandbox home prefix in
the diagnostic text is redacted. Do not infer a speedup from these timings.

## Decode and negative controls

The factory-log witness ran both variants both with and without tracing at
four positions per fixture: 28/28 groups, each of four packets, exact.
Opus decoder creation was observed in the baseline and absent in the candidate
for all 12 positive Opus fixture/position groups. Vorbis remained on its
decoder path for eight groups. No-audio groups remained no-audio.

Both binaries refused the six negative worker cases: audio-only Opus,
audio-only Vorbis, corrupt MKV, indirect playlist, wrong source stamp and
wrong path. Wrong stamp/path return JWMVFAIL, not a successful tile. A
separate synthetic QuickTime reference to a distinct file was refused by
both binaries. The actual inotify open watcher had a positive control
before each trial and neither binary opened the target in the negative trial.
This does not replace the full existing source-policy acceptance suite.

## Reproduction

Use a new private directory; record the exact source SHA and versions.
Build the baseline and candidate from their respective locked sources, copy
their release binaries as `$VP/baseline-worker` and `$VP/opus-worker`. The
fixture script produces equivalent synthetic fixture shapes; the original
measured file and binary SHA-256 hashes are recorded in `sha256.txt` rather
than promising identical encoder outputs with different FFmpeg builds.

With identical runtime/plugin settings and CPU affinity, no competing builds:

```sh
export VP=/path/to/private/fresh-directory
bash fixtures.sh
# Place baseline-worker and opus-worker in VP as above.
taskset -c 2,3 python3 pair.py ab > "$VP/ab.jsonl"
taskset -c 2,3 python3 pair.py aa > "$VP/aa.jsonl"
taskset -c 2,3 python3 witness.py > "$VP/witness.jsonl"
taskset -c 2 python3 source-guard.py > "$VP/source-guard.jsonl"
```

Run witness before source-guard, which creates two further control files.
Use an available equivalent affinity mask if CPUs 2 and 3 are unavailable.
The CI content-suite GTK job runs the ignored thumbnail integrations,
including the new two-Opus-track exact-packet test. Local measurements are
real headless decoder processes, not physical pointer/GTK display acceptance.

Local verification of this exact implementation: all 17 release library
tests passed, including strict Opus and AAC caps guards. Both real
two-audio-track integration tests passed (AAC and Opus, four exact packet
comparisons each). The existing cache/source validation integration passed
14/14 exact-pixel revisits with 14 validation hits. The display-dependent
pinned-worker integration is not claimed locally; native CI remains required.
