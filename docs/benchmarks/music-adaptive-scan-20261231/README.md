# Music adaptive metadata probing and publication

The starting point is [a3896860](https://github.com/beamiter/jwm/commit/a3896860fe8098ff3ce16cec42a07525d19c1d3f).
The [initial paired data](../music-parallel-probe-20261231/scan-raw.csv) give
3.785129 and 2.407895 seconds for a fresh catalog of 24 warm synthetic sources,
four runs per arm. That 36.39% change belongs to the original two-child patch.
The four-way pilot timed subprocesses alone.

The [follow-up resource data](../music-probe-resource-20261231/) already
present on master matter for admission. For the four-CPU first scan, the
median sampled peak sum of RSS rose from 37,370 to 69,082 KiB (four runs per
arm). Independent PSS medians rose from 35,569 to 49,372 KiB (two per arm).
This motivates keeping a default ceiling of two and using conservative
headroom checks. None of those observations describe GTK latency.

## Policy and invariants

* Each scan owns a lazy pool of long-lived coordination threads. Every new
  or changed file still goes through a separately restricted ffprobe process.
  A vacant slot can take another job before an older slow job finishes.
  Only the traversal thread touches SQLite. Sequence numbers and a deque
  hold at most twice the admitted width outstanding (eight maximum), plus
  one candidate being inspected by the walker. Shrinking the budget blocks
  new admissions until active work and the backlog drain below the new limits.
  Reordering space and pinned input count are independent of catalog size.
* `JWM_MUSIC_MAX_PROBES` accepts 1 through 4, default 2. Invalid values
  revert to 2. At most once per 500 ms during changed-file dispatch, compute
  the minimum of the ceiling, half of Rust's available CPU count, and the
  number of 512 MiB slots after reserving 256 MiB from the smaller of Linux
  MemAvailable and visible cgroup v2 memory.max minus memory.current across
  ancestors. Floor at one. CPU, I/O or memory PSI some avg10 at 80%, 20%
  or 2% respectively reduces the budget to one. Missing PSI prevents more
  than two. Missing usable host memory data forces one. A host without
  a visible cgroup memory limit relies on host data. These are initial
  heuristics, with no hard aggregate RSS or per-machine cross-process cap.
* Start with one or two. Four consecutive healthy observations add one
  slot. A gap over five seconds resets promotion and caps restart at two.
  GTK sends current playback intent at Scan and on its existing 50 ms tick,
  including preroll and pending transport. The worker checks the atomic
  flag before dispatch and after waits. Playing forces one without killing
  children already running. Separate CLI processes do not share this signal.
  Paused sessions retain their exact queue identity and ordinary admission.
* `JWM_MUSIC_SCAN_ENTRIES` explicitly raises or lowers the 100,000-entry
  default, from 1 to 1,250,000. The limit includes directories, sidecars
  and skipped entries. Invalid values or overrun abort the scan. For a
  million-track tree use `JWM_MUSIC_SCAN_ENTRIES=1250000 jwm-music`.
  The depth, root, same-device, path, format and no-follow checks remain.
  The limited worker backlog does not bound SQLite TEMP, FTS or WAL size.
  Provision disk space for these separately.
* The existing 512 MiB address-space, two CPU seconds, three wall seconds,
  64 KiB output and pinned file-only limits remain per metadata child.
  The version check has a separate 35 s ceiling and is cancellable. Spawn,
  pipe and wait I/O errors, timeout, signal termination, worker panic or
  changed source abort publication. Ordinary invalid media still follows
  existing rejection semantics. ffprobe can report different underlying
  errors through the same ordinary failure exit code.
* On cancellation the scanner stops admitting, polls running children,
  kills and reaps them, and joins workers before leaving TEMP staging.
  GTK keeps the SQLite progress hook and bounded writer retries. A successful
  commit is the publication boundary. A late cancellation cannot undo it.
  Existing no-op validation, sparse and broad removals, FTS triggers, queue
  identities and session epochs remain in effect. Changed sources get a
  streaming path/identity check after staging, before the main writer.
  Explicit rowid order preserves visit order even with out-of-order results.
  This is an observation of a live filesystem. Playback must still verify
  identity on open. The main writer rechecks the root and catalog, then
  publishes the entire delta atomically. A very large first import can
  still occupy the writer for a long time and a cancelled import has no
  resumable checkpoint. Never publish partial deletions to shorten that lock.

## Local measurements

Baseline A was `06d7ef3072c790024a2ae0f4600f38110dcda16e`, the existing
fixed two-slot implementation. Candidate B was
[`a3bb4e96`](https://github.com/beamiter/jwm/commit/a3bb4e96d9feebbe0f374085d5cfbf2fcb419ba7).
The next commit adds the test module and GTK driver. Rust 1.92.0, locked
release CLI, ffmpeg/ffprobe 7.1.6-0+deb13u1. SHA-256 of the measured CLIs:

```text
ef56bc0c7ef196f4939b2f1005a7808cc96d3fd43c376943745b2014c93b3d1e  A
000374bb4421965710b5ce756ed56fbfd30849a52b679e9a9740c49798a2884f  B
```

[Paired raw times](probe-pair.csv) come from the existing
[scan_pair.py](../music-parallel-probe-20261231/scan_pair.py) with the
two binaries above. ABBAABBA, four samples per version, CPUs 2,3,6,7.
The first attempt overlapped heavy build and fixture work. On trial 3 the
baseline timed out on two files and the original 24-row assertion stopped
the run. The complete rerun used fresh fixtures after that load subsided.

| 24 files, median seconds | Fixed pair | Adaptive |
| --- | ---: | ---: |
| Fresh catalog | 2.025436 | 1.975236 |
| All unchanged | 0.134052 | 0.111853 |
| Two changed | 0.277697 | 0.286519 |

The two-change median moved slightly upward. These few noisy trials do
not establish a consistent speedup or a tail latency improvement.

### Admission controls

[admission.csv](admission.csv) uses the unmodified
[resource_pair.py](../music-probe-resource-20261231/resource_pair.py)
with the **same** B executable on both arms. In this file alone A is B
launched through an exec wrapper setting `JWM_MUSIC_MAX_PROBES=1`. B uses
defaults. For 24 new files on CPUs 2,3,6,7 the sampled maximum child
counts were 1 and 2 respectively in every trial, with median summed RSS
peaks of 37,520 and 68,908 KiB. On CPUs 2,3 both used a single child on
every trial, with respective medians 37,454 and 37,428 KiB. Each cell has
four observations. These instrumented trials include sampling overhead.

[affinity.py](affinity.py) also changed CPU affinity of one owned live
scan of 224 WAV files from four CPUs to two and back to four. The
[observed metadata concurrency](affinity.csv) peaked at 2, 1 and 2
during the three evaluation intervals. The two-CPU phase last sampled
two active children 198.380 ms after the reduction. After restoration
the first two-child sample was at 2,205.837 ms. These observations
include the polling interval, scheduling and probe durations. The check
requires at least three observed PIDs per interval and verifies all final
paths in traversal order, source identities, metadata and FTS integrity.

### Large mixed-change acceptance

[scale.py](scale.py) uses 1,000 paths per directory. Unchanged fillers use
hard links within each group and the 32 replacement sources have distinct
inodes. It seeds real SQLite rows and FTS triggers after final link creation,
then replaces exactly 32 files. Each row below is one release CLI invocation
including startup, directory walk, real probes, validation and commit.
Preparation and subsequent exhaustive verification are outside the timer.

| Track paths | Visited | Probed / unchanged | Elapsed | Sampled sum RSS peak | Samples | Max gap |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| [100,000](scale-100000.json) | 100,100 | 32 / 99,968 | 10.706614494 s | 71,568 KiB | [419](scale-100000.csv) | 133.183 ms |
| [1,000,000](scale-1000000.json) | 1,001,000 | 32 / 999,968 | 37.144137383 s | 70,920 KiB | [1,599](scale-1000000.csv) | 225.275 ms |

Both scans observed 32 distinct metadata PIDs and at most two simultaneous
children, zero rejections and zero removals. The check compares every row,
source identity and ID, exact FTS matches, FTS5 external-content integrity,
foreign keys, both original queue entries (including one stale source),
cursor, epoch and paused position. The 100K run overlapped preparation
of the million-row fixture. An earlier sampler reading VmRSS encountered
an exiting process and aborted before publication. The retained sampler
reads state, group and RSS from one stat record per process, checking the
owned process group about every 20 ms plus overhead. Shared pages count
once per process and brief peaks can be missed. The host exposed nine CPUs
and lacked PSI files, so promotion above two was exercised by deterministic
tests only. Do not infer full-import throughput, cold-disk behavior, GUI
latency or scaling ratios from these two observations.

## Reproduction

Run from the repository root, with isolated writable scratch space. Use
separate checkouts for A and B and preserve both release binaries.

```sh
manifest=crates/jwm_music/Cargo.toml
bench=docs/benchmarks/music-adaptive-scan-20261231
cargo build --locked --manifest-path "$manifest" --release --no-default-features --bin jwm-music-library
binary="$PWD/crates/jwm_music/target/release/jwm-music-library"
TMPDIR="$PWD" python3 "$bench/scale.py" --binary "$binary" --out /tmp/music-scale-results
python3 "$bench/probe_faults.py" --binary "$binary"
python3 "$bench/affinity.py" --binary "$binary" --out /tmp/music-affinity.csv
# The resource script needs CPUs 2,3,6,7,8 and an unused output path.
serial=$(mktemp)
printf '%s\n' '#!/bin/sh' 'export JWM_MUSIC_MAX_PROBES=1' 'exec "$MUSIC_BINARY" "$@"' >"$serial"
chmod 700 "$serial"
MUSIC_BINARY="$binary" python3 docs/benchmarks/music-probe-resource-20261231/resource_pair.py \
  --base "$serial" --candidate "$binary" --output /tmp/music-admission.csv
rm "$serial"
python3 crates/jwm_music/tests/parallel_probe_cancel.py
cargo test --locked --manifest-path "$manifest" --lib -- --test-threads=1
cargo clippy --locked --manifest-path "$manifest" --all-targets --features gtk-app -- -D warnings
# scan_pair.py writes scan-raw.csv in its working directory.
runner="$PWD/docs/benchmarks/music-parallel-probe-20261231/scan_pair.py"
(cd "$(mktemp -d)" && taskset -c 2,3,6,7 python3 "$runner" --base "$BASE" --candidate "$binary")
```

### Correctness and local limits

The no-default library suite passed 54 tests with 19 ignored, including
refill before the first slow job finishes, ordered IDs with
reverse_unordered_selects, four-to-one admission, I/O failure and a late
in-place edit. The separate finite two-child gate also passed. The real
CLI [fault test](probe_faults.py) forced SIGTERM and timeout of a pinned
child, verified reaping and exact rollback, then checked traversal overflow
and a fresh retry. The three Python receipt tests passed after the sampler update. Formatting, strict
all-target Clippy with and without gtk-app, and a single-job GTK build
passed locally. This sandbox denied Unix socket creation for D-Bus and
Weston, so native display results require another host.

The local gtk-app library run had 71 passed, three failures and 19 ignored.
The existing 25 ms sink buffer lateness assertion failed for rate changes,
stereo and three-source playback at 45.692, 34.387 and 37.149 ms.
In an immediate isolated comparison of the original five gapless tests,
[baseline](base-gapless.txt) and [candidate](candidate-gapless.txt) each
passed four and exceeded the same threshold on stereo (38.025 and
31.971 ms). These tests finish scanning before playback. They show a
timing failure on both builds and cannot establish playback behavior
under concurrent scanning. No timing assertion was changed.

### Native X11 and Wayland

The [driver](../../../crates/jwm_music/tests/adaptive_gtk.py) opens the
production GTK binary with isolated state and a private bus. The wrapper
uses Xvfb or Weston headless with kiosk-shell, a single allowed GDK backend
and Cairo. The action sequence is an AT-SPI queue add, real scan, observed
pinned ffprobe, Play queue, alternating search edits, then pause, durable
checkpoint and quit. The monitor requires both the GTK Pause label and
MPRIS Playing on the exact URI. After observing more distinct active inputs
than the ceiling, the candidate must have just one active probe at a time.
The gate requires search and advancing playback observations bracketed by
real probe work. It verifies the final catalog and FTS results independently.

```sh
cargo build --locked --manifest-path crates/jwm_music/Cargo.toml --release --features gtk-app
for backend in x11 wayland; do
  bash crates/jwm_music/tests/adaptive_display.sh "$backend" \
    --bin-dir crates/jwm_music/target/release --tracks 100000 --changed 64 \
    --assert-serial-playback --output "/tmp/music-$backend"
done
```

Use a new output directory for each trial. Repeat with `--tracks 1000000`
and a larger timeout. Replace `--changed 64` with `--cold --timeout 240000`
for an empty scanned root. The two playback/search controls remain in a
different root. For the idle control use `--idle` without the playback
assertion. For paired trials run the same driver on both binaries in ABBA
blocks, omit the candidate-only assertion for A, and preserve every failure.
A cannot scan a million entries, so use a 100K common workload or a serial
candidate control (`--max-probes 1`) at the larger size.

The files `config.json`, `music.log`, `tree.csv.gz`, `gui.csv` and on success
`summary.json` record binary identity, monotonic sampling times, aggregate
process-tree RSS, pinned inputs, AT-SPI search edit to selected actionable
row, and MPRIS position. The scan endpoint includes status polling delay.
The driver samples real GTK and GStreamer under isolated displays. It cannot
establish physical input-to-photon latency, an audible glitch rate, or
zero dropped audio frames. For rollout, compare repeated trials on each
storage class with the same files, playback state, resource limits and
renderer. Keep three and four slots opt-in until native latency, write
contention, audio sink continuity and memory under pressure are measured.

### Native evidence and sampling failure

In [the first run](https://github.com/beamiter/jwm/actions/runs/52955342251/job/163954829324)
at `79ef39ff`, X11 stopped when the observer received EACCES reading
`/proc/9199/fd/0`. The preceding sample had seen that same PID with the
expected fixture input. The log alone cannot establish why access failed.
There is no usable X11 summary from that trial. The Wayland step passed
(17 edits, 14.782/16.592 ms P50/P95) and the GTK-enabled Rust library
passed 74 tests with 19 ignored. The original native two-child cancellation
test reaped both children in 172.5 ms under its controlled gate. This
cancellation timing includes XTEST input and uses parked fixture workers.

The [observer correction](https://github.com/beamiter/jwm/commit/53cac686b936a8b2fbca51ba77887d836ba12078)
requires a vanished PID or pidfd exit event before dropping an access-denied
child from active counts. Access denial on a live child or on the app still
fails. The final active set rechecks stdin identity. Tests hold a real
ffprobe process and inject each race outcome. No production code changed.

### Verified two-backend run

[Native GTK content applications, run 52956456813, job 163958557538](https://github.com/beamiter/jwm/actions/runs/52956456813/job/163958557538)
passed at `53cac686b936a8b2fbca51ba77887d836ba12078`.
[Artifact 18326731731](https://github.com/beamiter/jwm/actions/runs/52956456813/artifacts/18326731731)
had SHA-256 `f8976b49003e5e17a39f4f22683c51d7a89589a62fc6f2c9933df2bedfdabf20`.
The [X11](native/x11/) and [Wayland](native/wayland/) directories retain
the configuration, GUI and tree samples and summaries, with CSV line
endings normalized and tree samples decompressed. Each run used the same
debug Music binary, four CPUs, 100,000 scanned paths, 64 real changed WAV
inputs, a separately queued playback control and ffprobe 6.1.1. The job
also passed the GTK-enabled library suite (74 passed, 19 ignored) and
the separate XTEST two-child cancellation gate (174.2 ms).

| Observed quantity | Xvfb X11 | Weston Wayland |
| --- | ---: | ---: |
| Scan action to observed completion status | 3,677.789 ms | 3,201.634 ms |
| Search edits | 24 | 21 |
| Edit to actionable row P50 / P95 | 15.373 / 19.943 ms | 15.017 / 16.632 ms |
| Play action to observed position over 50 ms | 402.019 ms | 335.206 ms |
| MPRIS position advance across edits | 2.715824 s | 2.333115 s |
| Process-tree RSS sampled maximum | 181.15 MiB | 111.56 MiB |
| Tree samples / largest interval | 175 / 25.291 ms | 154 / 23.059 ms |
| Maximum active probes overall / after playback drain | 1 / 1 | 2 / 1 |

Recomputing nearest-rank edit percentiles, tree and probe RSS maxima,
position advancement, and post-drain occupancy from the CSVs agreed with
the summaries. In the playing phase the samples covered 54 distinct
sources on X11 and 51 on Wayland. Only Wayland witnessed the change
from two slots to one in this run. One trial per backend cannot rank the
display systems or establish a regression. These results concern the
100K mixed-change workload. Million-path evidence here is CLI-only.
