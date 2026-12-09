# JWM Files: simultaneous large-folder navigation

This X11 benchmark measures a two-window tradeoff, not a change in the
default browser. Two separate real GTK4 Files windows in one test process
switch from distinct one-file anchors to two separate warm 100,000-entry
directories. A private Xvfb display places the windows side-by-side without
overlap. The fixture uses the real location action, progressive listing,
and primary pane; toolbar labels and the sidebar cannot satisfy a result.

| Metric (milliseconds) | Serial P50 | Overlapping P50 | Serial P95 | Overlapping P95 |
| --- | ---: | ---: | ---: | ---: |
| First correct paint per window | 85.434 | 124.598 | 92.974 | 133.517 |
| Committed full list paint per window | 324.532 | 407.620 | 340.401 | 420.971 |
| Both windows completed | 650.991 | 409.559 | 675.759 | 424.786 |

## Method and evidence

- [Exact run](https://github.com/beamiter/jwm/actions/runs/47732688862)
  checked out `30b396d229aac8f69c098aff810bfdf0569e1c93`. Browser
  production code is from the parent baseline
  `76c2e1afa18a2e7c4715caa232781c62ba75c375`. Ubuntu 24.04 runner,
  four available logical CPUs, kernel `7.0.0-1020-azure`, fixture file
  system reported by GNU stat as `ext2/ext3`; this label does not
  distinguish all ext-family formats. Xvfb X11, GTK4 Cairo renderer,
  optimized Rust 1.92 build, disposable HOME, XDG and D-Bus.
- There are 32 same-runner blocks (64 valid window observations per mode).
  Order alternates between modes, and leading window rotates between
  blocks. The serial arm waits for the first committed paint before
  dispatching the second location. The overlapping arm dispatches both in
  one main-context turn; the second starts 0.955–1.657 ms after the
  first, before either first paint. This establishes overlapping
  client requests, not overlap of particular worker phases. Warmup and
  anchor resets are excluded from timing summaries. P50 is the median;
  P95 uses nearest rank. Both-complete time is the later of each
  window’s dispatch offset plus its committed-paint interval.
- A first paint requires a visible label matching the exact first row in
  the displayed model. All measured first paints showed 64 provisional
  rows. A committed paint also requires the exact directory title, the
  committed selection model, 100,000 rows, and the correct final
  row name. These are GTK client frame signals, not display-present or
  input-readiness timestamps, and do not validate all intermediate rows.
- In a separate immediate supersession check, the left window replaced
  its pending large scan with a one-row folder before GTK serviced the
  pending results. No stale model commit appeared, and the right window
  still committed its own 100,000 rows. This does not test cancellation
  after a provisional view has already painted.
- [Receipts](two-window-x11.receipts.txt) reproduce the benchmark lines
  exactly, cross-checked against the Actions job log and ZIP artifact
  `16022611693` (SHA-256:
  `851c7ecd161c104f88710df53d38da5db466fdcd121ca2f7e1c843e81ec2b9ad`).
  The whole-process high-water mark was 211,452 KiB, not a per-arm
  memory measurement. There is no per-arm CPU attribution.

## What to optimize next

Overlapping cut median two-window makespan by 37.1% and won all 32 blocks.
It also raised the median first-paint interval of each window by 45.8%;
all 64 matched windows took longer to first paint and to finish. Do not
serialize every scan just to improve the first-window number: that would
sacrifice both-window completion. Use separate traces to attribute the
first-paint delay, then re-run this protocol to check that any change
improves per-window first paint while retaining overlap, route validation,
and cancellation isolation. Do not infer Wayland performance, physical
display latency, or comparative file-manager leadership from this run.

Re-run **Files two-window listing diagnostic** on GitHub Actions. The
workflow runs on request and on same-repository PRs touching its benchmark
or workflow; it is not a routine master-push benchmark.
