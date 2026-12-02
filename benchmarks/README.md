# Files performance baseline

`jwm-files-benchmark` runs the existing production Rust profiling examples and
optional native GTK paint benchmark. It records individual samples and derives
nearest-rank P50, P95, and P99. With five samples P95 and P99 are both the maximum.
Use at least 20 samples for exploratory comparisons and retain the raw receipts.

```sh
benchmarks/jwm-files-benchmark --samples 20 --profile release \
  --suite directory,preview --output artifacts/files-benchmark/core

benchmarks/jwm-files-benchmark --samples 20 --profile release \
  --suite ui --ui-entries 100000 --output artifacts/files-benchmark/ui

benchmarks/jwm-files-benchmark --samples 20 --profile release \
  --suite directory,ui,switches \
  --directory-entries 100,1000,10000,100000,1000000 \
  --ui-entries 100,1000,10000,100000,1000000 --scroll-frames 120 \
  --output artifacts/files-benchmark/full-local

benchmarks/jwm-files-benchmark --samples 20 --profile release \
  --suite ui,switches --ui-backend wayland --ui-entries 1000,10000,100000,1000000 \
  --scroll-frames 120 --output artifacts/files-benchmark/wayland
```

Choose the Rust toolchain with `--toolchain 1.92.0` or another installed supported
toolchain. Core profiling requires the dependencies described by
`crates/jwm_file_core/build.rs`. GTK profiling additionally needs GTK4 development
libraries, Xvfb, `xvfb-run`, and `dbus-run-session`. Each command builds with
`--locked` before collecting timings. Rust builds and filesystem fixture creation
are excluded from the reported product intervals. The whole-command durations
remain in the command receipts for troubleshooting.

Place the output directory on the storage device to measure. The runner sets
`TMPDIR` to a private fixture directory under that output directory. Core and GTK
examples create their own disposable subdirectories there. The runner requires
an empty output directory and removes its fixtures afterward. It preserves raw
stdout/stderr and the JSON report after failures. No desktop associations or
current session settings are changed.

The directory suite uses `directory_latency --staged` and preserves each eager
and staged sample at every `--directory-entries` size. By default it runs 100,
1,000, 10,000 and 100,000 entries. The example verifies that both complete
snapshots match and the provisional prefix matches the exact start of the
complete listing. These times cover local provider work. When GNU `time` is
available the command receipt also gives maximum process RSS, including fixture
creation and correctness checks. The opt-in million-entry case creates a
million native empty files and needs sufficient inodes, disk space and memory.

The preview suite uses `preview_profile` with alternating fit/original order and
a 640×480 viewport. Its default fixture is the repository's orientation JPEG.
Supply `--image /absolute/path/4k.jpg` to measure a larger PNG or JPEG. Each image
is identified by byte length and SHA-256. The reported RGBA byte count describes
the decoded image buffer. Use a process memory profiler to measure total resident
memory.

The UI suite starts an independent Xvfb and D-Bus session without service
autostart. X11 clients use Xvfb directly. `--ui-backend wayland` requires Sway
and runs GTK natively against a private Sway compositor with the Pixman renderer.
The runner gives GTK disposable XDG directories and uses
`bench_ui::fresh_window_benchmark` at each `--ui-entries` size. Raw per-child
receipts capture the first correct row paint, committed listing paint and
process peak RSS through the committed frame. The trace flag adds instrumentation
overhead. `--scroll-frames` optionally collects 60 to 400 consecutive intervals
between GTK after-paint callbacks that confirm viewport movement, using a 48 px
adjustment per tick in the first child at each size. Scroll work follows the
paint and memory measurements. Hardware presentation, display scanout, input
latency and ordinary application cold launch need separate measurements.

The `switches` suite times 1,000 confirmed directory changes in the main Files
window. Each switch checks the committed row count and native marker and waits
for that marker to paint inside the visible list. It also submits 1,000 rapid
requests in groups of ten and checks that each group commits its final request.
Model notifications check both provisional rows and committed rows for stale
results. The report preserves all sequential latencies, process peak RSS and
the exact switch and stale-event counts.

All supplied suites use warm filesystem caches. The runner never drops kernel
caches. Its metadata records CPU, total memory, kernel, filesystem and storage
inventory, GTK and Rust versions, git revision and dirty state, build profile,
fixture and renderer. An unavailable metadata probe retains its diagnostic
instead of inventing a value. When the storage source is virtual or layered,
record the host storage separately before comparing hardware.

`report.json` uses schema version 2 and contains `environment`, `configuration`,
`commands`, `measurements`, and `unmeasured`. Each measurement includes `samples`,
`sample_count`, `unit`, `percentile_method`, `p50`, `p95`, `p99`, `minimum`, `maximum`,
and scope metadata. The top-level `status` is `passed` only after every selected
suite completes, every expected raw receipt is present and the recorded sources
and checkout stay stable. Command receipts include raw output SHA-256 hashes.
Each subprocess has an adjustable `--timeout` and the runner terminates its
process group when it times out.

A successful run establishes the selected measurements. Cold-cache experiments,
transfer and search workloads, thumbnail memory, remote providers, physical
display measurements and sustained multi-task runs have separate acceptance
scopes. The JSON `unmeasured` list preserves the outstanding dimensions for the
selected run.

## Compare two staged provider builds

Build and retain the baseline and candidate `directory_latency` release binaries
using the same copy of the observer example and the same Rust toolchain. Record
the source revisions used for each build. Then run the comparison on an output
path on the device being measured.

```sh
benchmarks/jwm-files-scan-ab \
  --baseline /tmp/files-baseline/directory_latency --baseline-revision "$baseline_commit" \
  --candidate /tmp/files-candidate/directory_latency --candidate-revision "$candidate_commit" \
  --entries 100000,1000000 --samples 30 --output artifacts/files-benchmark/staged-ab
```

The observers open the same temporary directory and warm it independently.
Pairs alternate execution order, and each sample checks its complete snapshot
and any published prefix against the warmed eager reference. The driver records
both binaries' SHA-256, the common directory identity, raw samples, and paired
bootstrap intervals for the median and P95 differences. Use `--cpu` to pin both
observers to the same allowed logical CPU on a mixed-core host. Run `--trace`
separately to attribute time to enumeration, sorting, merging and metadata.

## Compare fresh GTK windows and the first grid switch

Build `jwm-files` test binaries with the same `bench_ui.rs` probe and toolchain.
Run the comparison in a private display session. For Wayland, place
`bash benchmarks/run-files-bench-wayland.sh` before the driver and select
`--backend wayland`.

```sh
dbus-run-session -- xvfb-run -a -s '-screen 0 1280x800x24 -nolisten tcp' \
  benchmarks/jwm-files-gtk-ab --backend x11 \
  --baseline /tmp/files-baseline/jwm-files-test --baseline-revision "$baseline_commit" \
  --candidate /tmp/files-candidate/jwm-files-test --candidate-revision "$candidate_commit" \
  --entries 100,1000,100000 --samples 30 --output artifacts/files-benchmark/gtk-ab
```

The driver starts each child with a disposable profile. It warms both binaries
on the same fixture and alternates their order. Each child confirms the first
correct list row, the committed list and the first painted grid after switching.
The first two timings include fresh client startup. The grid timing starts at
the view action. `--trace` adds phase logs for a separate diagnostic run.
Use `--grid-scroll-frames 120` for a separate run that collects grid client
after-paint intervals after the switch. It preserves the individual intervals
in stdout and compares one nearest-rank P95 per child across paired trials.

Replace `--entries` with `--thumbnail-images 1000,10000` to benchmark mixed
directories. Each fixture has the requested number of valid PNG and JPEG files,
the same number of ordinary text files and the first-row marker. The child
confirms visible thumbnails at both ends of the grid, then revisits the top
and verifies a cache reply. The report retains worker decode timing, cache
replies, queue and cache peaks, process RSS and the native paint receipts.
Keep the same diagnostic hooks in both builds for this comparison.

## Foreground durable copy

Build the opt-in release worker and use one binary for both arms. The
baseline calls the ordinary durable Copy service with proof off, and the
reversible arm records the same proof used by Files. Each trial receives a
fresh process, operation store, and destination in the selected filesystem.
The separate operation-store fixtures are under `/tmp` by default. Set
`--state-root` to measure with another trusted state filesystem.

```bash
cargo +1.92.0 build --manifest-path crates/jwm_file_ops/Cargo.toml --locked \
  --release --features copy-benchmark --example copy_throughput

benchmarks/jwm-files-copy-ab \
  --binary crates/jwm_file_ops/target/release/examples/copy_throughput \
  --fixture-root /path/on/test/filesystem --sizes-gb 1,10,100 --samples 20 \
  --cache-state warm --output artifacts/files-benchmark/copy-warm
```

Use `--cache-state cold` and a separate output directory for source-page
eviction via `POSIX_FADV_DONTNEED`. The driver checks sampled source pages
with `mincore` immediately before each process. Warm trials read the whole
source first. Device caches and destination page residency are uncontrolled.
The fixture is fully written and independently SHA-256 verified. The
largest requested file must fit alongside one output and a 256 MiB reserve.
`--fixture-bytes` gives a small smoke run with its own size unit.

The worker times issued-key and journal preparation, staging with
checkpoints, publication through the synced journal receipt, optional proof
capture, and closing through the terminal record. The driver checks phase
totals, independent input and output hashes, and actual allocated bytes
outside that interval. The raw process receipts also record user and
system CPU time. `report.json` preserves both arms' P50, P95, P99 and
paired differences alongside the filesystem, fixture and binary hash.

For an implementation comparison, add `--reference-binary /path/to/previous-worker`
and `--reference-revision COMMIT`. Both workers run with proof enabled. The
report retains each binary's hash and associates every raw command with the
reference or candidate measurement.
