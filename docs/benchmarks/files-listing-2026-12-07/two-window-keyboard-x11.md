# JWM Files: native Home during a provisional listing

This follow-up to the [two-window paint baseline](two-window-x11.md)
measures when a visible 100,000-entry folder becomes selectable through
one real native Home press. The existing deferred Home behavior is
unchanged. The provisional list itself has no selection and cannot open
files; Home may select the exact first row only after commit.

| Interval, milliseconds | Focused window only P50/P95 | Other window also loading P50/P95 |
| --- | ---: | ---: |
| Location request → first correct provisional paint | 86.376 / 93.669 | 124.912 / 141.282 |
| First paint → GTK receives Home | 8.481 / 9.031 | 14.005 / 14.667 |
| GTK receives Home → committed selection of the exact file | 217.927 / 227.709 | 247.807 / 264.275 |
| Location request → committed selection of the exact file | 313.810 / 323.775 | 387.695 / 405.423 |
| Location request → committed list paint | 335.589 / 345.360 | 416.759 / 432.018 |
| Committed selection → committed list paint | 21.853 / 24.696 | 26.858 / 93.243 |

In 31 of 32 paired trials, request-to-selection took longer with a
second folder loading. The median paired increase was 71.628 ms.
Home delivery-to-selection was longer in 18 of 32 pairs; the separate
eight-pair pilot on another runner did not show the same median
difference for that interval. These are useful isolation data, not
evidence that all of the added delay is in key handling. Optimize
request-to-correct-selection and identify where time is spent before
changing scheduling. Preserve the two-window makespan advantage measured
in the separate paint-only benchmark.

## Proof and limits

- [Recorded run](https://github.com/beamiter/jwm/actions/runs/47739411961):
  exact source `7020baac7c7b6fb17b596bb36381f7be929ff700`, production
  ancestry unchanged from `1c92dba171f0f1663d526d39592c218c5ea2a646`.
  Ubuntu 24.04 Xvfb, Cairo renderer, Rust 1.92 release test, four logical
  CPUs, kernel `7.0.0-1020-azure`, GNU stat's `ext2/ext3` label for the
  temporary fixture. Disposable HOME, XDG state and D-Bus; no desktop or
  file changes outside the synthetic fixture.
- 32 blocks on that runner alternate the two conditions. Two visible
  windows share one process. The left window is the focused subject
  throughout; in solo the right window remains on its one-row anchor,
  and in overlap it navigates to its own 100,000-entry folder in the same
  main-context turn. Both folders are warm. GTK receives an actual X11
  Home in a focused primary list displaying the exact 64-row prefix.
  The signal for selecting exactly the first named file in the full
  committed model records the end. The separate committed-paint event
  verifies full row count, first and last row names, and folder path.
- All 64 timed cases selected the correct first row. Four
  committed-Home controls selected it in 0.293–0.344 ms from GTK event
  receipt. Four no-input controls did not select. Four late
  supersession controls replaced the left directory **after** the first
  provisional paint and delivered Home, but before commit; no old
  model committed, no replacement row inherited Home, and the right
  directory still committed. None of the 76 cases opened another
  window or preview.
- The [raw receipts](two-window-keyboard-x11.receipts.txt) match the run
  log and GitHub Actions artifact `16025228250` (archive SHA-256
  `2618c17de8e416a7b0c79d2da8dcd0ee37fee5622a7d79f72c4bf1d2a3c1db06`).
  Reported P50 is median and P95 is nearest rank. The [pilot](https://github.com/beamiter/jwm/actions/runs/47738475906)
  is not pooled with these observations.
- First-paint-to-Home includes the input harness. Selection means an
  actual model selection, not pixels of a selection highlight or
  physical display latency. This does not measure arbitrary keys,
  clicks, native Wayland, differing storage devices, or competitors.

Rerun **Files two-window native keyboard** on GitHub Actions. It runs
on request or a same-repository pull request changing its harness, and
does not add a regular master-push benchmark.
