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
and staged sample at 100, 1,000, 10,000 and 100,000 entries. The example verifies
that both complete snapshots match and the provisional prefix matches the exact
start of the complete listing. These times cover local provider work.

The preview suite uses `preview_profile` with alternating fit/original order and
a 640×480 viewport. Its default fixture is the repository's orientation JPEG.
Supply `--image /absolute/path/4k.jpg` to measure a larger PNG or JPEG. Each image
is identified by byte length and SHA-256. The reported RGBA byte count describes
the decoded image buffer. Use a process memory profiler to measure total resident
memory.

The UI suite starts an independent Xvfb and D-Bus session without service
autostart. It gives GTK disposable XDG directories and uses the existing
`bench_ui::fresh_window_benchmark` and captures both first correct row paint and
committed listing paint from its raw per-sample receipts. The trace flag adds
instrumentation overhead. The suite measures fresh test-client startup through
GTK after-paint on a virtual display. The filesystem fixtures stay warm. Hardware
presentation, display scanout, input latency and ordinary application cold launch
need separate measurements.

All supplied suites use warm filesystem caches. The runner never drops kernel
caches. Its metadata records CPU, total memory, kernel, filesystem and storage
inventory, GTK and Rust versions, git revision and dirty state, build profile,
fixture and renderer. An unavailable metadata probe retains its diagnostic
instead of inventing a value. When the storage source is virtual or layered,
record the host storage separately before comparing hardware.

`report.json` uses schema version 1 and contains `environment`, `configuration`,
`commands`, `measurements`, and `unmeasured`. Each measurement includes `samples`,
`sample_count`, `unit`, `percentile_method`, `p50`, `p95`, `p99`, `minimum`, `maximum`,
and scope metadata. The top-level `status` is `passed` only after every selected
suite completes and every expected raw receipt is present. Exit status is 1 on
build, execution or sample-validation failure. Each subprocess has an adjustable
`--timeout` and the runner terminates its process group when it times out.

A successful run proves those measured workloads completed. Product SOTA targets
also require million-entry fixtures, cold-cache experiments, transfer and search
workloads, thumbnail/memory measurements, remote providers, physical display
measurements, and sustained multi-task runs. The JSON `unmeasured` list preserves
these outstanding dimensions alongside the recorded results.
