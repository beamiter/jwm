# JWM Files: explaining the two-window paint delay

The [paint](two-window-x11.md) and [keyboard](two-window-keyboard-x11.md)
baselines describe two separate benefits/tradeoffs: overlapping large
folder requests can finish sooner in aggregate; the focused window can
still paint or select later. These traced X11 experiments separate some
of the worker and GTK-side intervals. They make no default or runtime
change.

## What the trace isolated

32 paired blocks used two side-by-side GTK4 Files windows sharing one
process in a private Xvfb server. The focused left window loads a warm
100,000-entry directory. The right window either stays on its one-row
anchor or concurrently loads a second 100,000-entry directory. The role
and time windows prove overlap of both workers, not just overlapping
dispatch. A shared process monotonic epoch joins worker and GTK receipts
without including private paths. First paint still requires the exact
provisional first row; final paint and selection are independently
checked against the expected full model.

| Left-window interval, median ms | Solo | Overlap | Median within-pair difference |
| --- | ---: | ---: | ---: |
| Enumerate names | 21.712 | 26.405 | +4.646 |
| Sort runs | 4.776 | 4.824 | +0.033 |
| Verified prefix ready → GTK takes prefix | 0.413 | 0.371 | +0.055 |
| GTK takes prefix → first correct paint | 11.700 | 27.131 | +14.868 |
| Request → first correct paint | 46.903 | 68.573 | +21.666 |
| Tail finished → GTK takes full reply | 0.575 | 1.058 | +0.866 |
| Apply full GTK model and restore preview state | 29.864 | 27.164 | −0.599 |
| Request → exact committed selection | 182.602 | 199.774 | +20.097 |
| Exact committed selection → full list paint | 14.381 | 44.021 | +29.180 |
| Request → full list paint | 196.788 | 242.356 | +47.490 |

All 32 pairs spent longer between GTK prefix ingestion and the first
verified paint when both folders loaded. Sorting was nearly unchanged;
the measured worker-to-GTK handoff was short. This narrows the initial
search area to GTK work **after** ingestion, but does not distinguish
layout, frame-clock policy, render, or X11 scheduling. Differences between
paired intervals need not sum to the median total difference. GTK paint
signals are not scanned-out pixels or physical latency.

[Trace run](https://github.com/beamiter/jwm/actions/runs/47742985523):
exact checkout `a8bdf1d5f0b700d686a7278d0f780001a58152b4`, Ubuntu 24.04
runner kernel `7.0.0-1018-aws`, four logical CPUs, Rust 1.92 release
test, Xvfb with Cairo. [Phase receipts](two-window-phase-x11.csv) contain
the 64 left-window trial records and matching right worker start/end
when applicable. The archive `16027490955` was independently verified
(SHA-256 `af0ac43f5ea080878c0e00f0644965ca35f3727b2f4b83e02f73adfd49e68844`);
all 619 phase receipt lines match the exact checkout job log.

## A scheduling change that did not pass the first-paint screen

A test-only switch inserted a GLib default-idle turn after each handled
browser notification. It was tested against the current pump in ABBA
order on one X11 runner with fresh processes and eight solo/overlap
pairs per slot. All 64 native Home presses targeted the correct row.
Below are per-slot medians for the left window under overlap.

| Slot | Pump | Request → first paint, ms | GTK receives prefix → paint, ms | Request → correct selection, ms | Request → full list paint, ms |
| --- | --- | ---: | ---: | ---: | ---: |
| 0 | Baseline | 75.948 | 34.075 | 225.739 | 268.282 |
| 1 | Idle turn | 76.438 | 34.000 | 223.765 | 260.483 |
| 2 | Idle turn | 74.834 | 33.554 | 234.260 | 254.092 |
| 3 | Baseline | 74.582 | 32.827 | 204.921 | 260.596 |

Neither adjacent comparison improved first paint. Correct selection was
slightly earlier in one adjacent comparison and substantially later in
the other; the focused window's full paint was earlier in both. That
does not establish overall throughput: this run did not measure the
second window's full paint or test all notification categories. Keep
the default scheduling unchanged. Next prioritize the same phase measurements
under native Wayland and a more precise split of GTK layout vs paint
before selecting a narrower intervention. Do not make provisional
rows actionable.

[ABBA run](https://github.com/beamiter/jwm/actions/runs/47744153301):
exact checkout `3552945f8ee127f1240ec8881b241a3b745b9ad5`, four logical
CPUs, kernel `7.0.0-1020-azure`. [ABBA
receipts](two-window-pump-abba-x11.csv) are grouped by fresh process;
do not subtract timestamps across slots (each process has its own
epoch). Artifact `16028265412` was independently verified (SHA-256
`d18035e333a623a6da7959e5ed283396196485978eb5e2b6a8d0c69a5554c139`); all 656 phase and arm records match the job log.
This is a traced pilot; do not pool the arms with the trace
run above or with the uninstrumented baselines.
