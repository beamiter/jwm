# Exploratory Files baseline on 2026-12-01

The `core/` and `ui/` directories preserve successful five-sample runs of
`benchmarks/jwm-files-benchmark` against revision
`1b3907f23603714289df6b2164b20871f97243ab`, using the available stable Rust
1.97.1 toolchain and release builds. The benchmark runner was an untracked
working-tree addition when these receipts were collected. Each JSON report
retains the revision and dirty status observed at runtime.

The core run covers warm local-provider listing at 100–100,000 entries and
the small checked-in orientation JPEG. The UI run covers a warm
10,000-entry fixture using fresh test clients in a private Xvfb display,
GTK 4.6.9 and the Cairo renderer. The raw files retain build logs,
per-sample timings and GTK diagnostic output. Checkout, hostname and
keyring paths have been normalized in the retained receipts. The absolute `/tmp/` paths
identify the original collection locations. Their disposable fixture
directories were removed after collection.

Warm staged-provider completion at 100,000 entries was P50 113.213 ms and
P95/P99 125.262 ms. The 10,000-entry committed GTK client paint interval
was P50 203.112 ms and P95/P99 352.694 ms. The first correct row paint
interval was P50 202.476 ms and P95/P99 348.753 ms. With five samples,
P95 and P99 equal the maximum observation. These are exploratory host
observations with warm filesystem caches and concurrent development
activity, and establish no release or hardware display gate.

The command receipts and environment inventory support rerunning the
same measurement scope. Subsequent comparisons should increase the
sample count and control background load, image corpus, storage,
toolchain and display backend.

The `ui-isolated/` receipt validates the runner after adding disposable XDG
directories and disabling D-Bus activation. It used Rust 1.92.0, with
concurrent development work still running. Its five 10,000-entry samples
gave P50 260.005 ms and P95/P99 728.014 ms for committed client paint.
The toolchain and test environment changed between the two runs.
