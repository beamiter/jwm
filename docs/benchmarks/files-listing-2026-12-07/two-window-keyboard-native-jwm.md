# Files deferred Home inside JWM's nested Wayland compositor

This follows the [X11](two-window-keyboard-x11.md) and
[Sway/Wayland](two-window-keyboard-wayland.md) controls with the same
GTK test inside JWM's own `wayland-winit` compositor. This is a
private nested display, not a physical desktop or DRM-seat measurement.
No runtime behavior is changed.

| Subject-window interval (ms) | Solo P50 / P95 | Peer loading P50 / P95 |
| --- | ---: | ---: |
| Request → first correct 64-row provisional paint | 83.832 / 89.387 | 110.099 / 122.771 |
| First paint → GTK receives Home | 28.761 / 31.858 | 33.534 / 48.411 |
| GTK receives Home → exact committed selection | 171.070 / 180.943 | 170.319 / 190.889 |
| Request → exact committed selection | 283.265 / 295.705 | 307.445 / 335.012 |
| Request → full list paint | 305.540 / 322.082 | 354.239 / 382.326 |
| Exact selection → full list paint | 22.088 / 26.480 | 46.018 / 52.524 |

Request-to-selection was slower with a second large folder loading in
31 of 32 blocks (median paired difference +20.653 ms). Home receipt
to selection alone was slower in just 16 of those blocks. The committed
list's first paint was later even after selection in 31 of 32 blocks
(median paired interval increase +23.805 ms). The latter is an interval
to a verified GTK client paint, not proof of selection-highlight pixels
or display presentation, and does not identify the responsible render
stage. The send harness is included between the provisional paint and
GTK receipt.

## Native path

[Exact release test run](https://github.com/beamiter/jwm/actions/runs/47755552310)
checked out `473b3bfa614b1e7286626cf5e3fbed8e09b50863`
with tree `02e5e81e2f0308adf30dfbf552089c3271de1433`. The
[earlier eight-pair pilot](https://github.com/beamiter/jwm/actions/runs/47752079078)
built byte-identical JWM, jwm-tool, and Files test executables. Both use
a fresh private bus, stage, and synthetic directory. The GTK client has
`GdkWaylandDisplay` and no DISPLAY. The harness checks window ID,
PID, title, and visibility using JWM's own IPC, then sends the test
key to the focused X11 *parent of the nested compositor*, never to the
GTK client or a live desktop. Inner window IDs 1 and 2 had disjoint rects
`[1057,33,852,956]` and `[5,33,1041,956]`. The accepted key
receipt verifies the exact focused inner window and the 64-row phase.

The 32 warm paired trials (64 inputs) all selected the expected
first file in the committed 100,000-row list. Four Home controls
after the full paint took 0.438–0.510 ms from GTK event to selection.
Four no-key controls remained unselected. Four late-supersession
controls after the provisional Home did not carry selection into
the replacement or commit old rows; the peer still committed. No
case opened a file or another window.

[Raw receipts](two-window-keyboard-native-jwm.receipts.txt) match the
run log and ZIP artifact `16032044777` (SHA-256
`9c4ded384badd5f0a613a986d66d6a846a4ff426bc1be91d996024d9a54f58d6`).
P50 is median; P95 is nearest rank. The pilot is not pooled. Do
not rank this runner directly against X11 or Sway machines or infer
file-manager leadership.

Run **Files two-window native JWM keyboard** on demand. The workflow
also runs on same-repository PRs changing its test harness, not every
master push.
