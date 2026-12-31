# Native Notes history acceptance

The descriptor-metadata change was previously verified by exact
backend enumeration and an application CI test. This separate
private-X11 workflow builds two complete real Notes releases
from the pre-optimization commit and current source in separate
target directories, with recorded source and binary hashes. It
runs only against generated notebooks on an owned, no-TCP Xvfb
display and a disposable D-Bus session. No user files are used.

* 2048 real valid snapshot entries in 128 private groups, including
  127 pending entries outside the selected document; 16 entries
  for the selected document, with distinct stored bytes and
  checked digest names.
* ABBA process order, four openings per process, each using the
  actual Ctrl+Shift+H XTEST shortcut to the focused PID-owned
  window. Timing ends at the first observed matching row-color
  frame, including XTEST and XGetImage/poll overhead. This is
  not a physical scanout measurement. Rows and nonempty preview
  are subsequently verified in the captured modal, with exact
  interior RGB equality across all baseline and candidate opens.
* Actual Down changes the selected row and preview pixels.
  Escape dismisses; all 2048 snapshot hashes and note bytes
  remain unchanged.
* Separate 16-snapshot notebooks for actual Enter restore of the
  second version: exact BOM/CRLF and content, all old snapshots
  preserved, exactly one predecessor backup with original bytes.
  A same-name source replacement after opening the modal must
  be refused, with the replacement bytes and all snapshot
  hashes intact.
* Actual display acceptance is pending CI; the local fixture and
  visual-gate controls are not native input or rendering tests.
  Timings are recorded without asserting a speedup. Analyze each
  arm, order and first vs repeated opening separately; do not
  infer whole-app latency or Wayland/physical-display acceptance.
