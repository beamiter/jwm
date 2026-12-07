# Firefox file selection on JWM Wayland

The isolated acceptance starts a real Firefox window on a private nested
JWM Wayland compositor. Use of the public file picker is verified by a
PID-matched D-Bus `org.freedesktop.portal.FileChooser.OpenFile` request
with `multiple=true`, with the shipped JWM portal configuration staged
and the GTK backend as the chooser. The test profile forces portal file
selection so this checks that integration, not Firefox defaults on every
distribution.

1. Native Space opens a focused HTML file input. A second native Wayland
   window belongs to the GTK picker, not the browser.
2. Choose two distinguishable fixture rows with a similar decoy between
   them. The local page checks both names, byte counts and complete
   SHA-256 values from Firefox's trusted FileList event.
3. Repeat and cancel. The second input must contain zero files.
4. After each dialog closes, a separate trusted key must reach the exact
   same Firefox window without a click. No automation protocol inserts
   file paths into the page.

[Baseline run](https://github.com/beamiter/jwm/actions/runs/47781239093/job/146500448463)
used Firefox 161.0 and source `b80aed8a3fe60d83a7855343916ecc5ed8aca294`.
Both Open and Cancel passed. The
[evidence ZIP](https://github.com/beamiter/jwm/actions/runs/47781239093/artifacts/16042737106)
was verified with SHA-256
`9bdece1c0fc6ce53fecdd0486ce6a709c1308464ee0e49035504875cf5d48c52`;
it contains the exact checkout, browser version, broker and D-Bus traces,
selected-row screenshots and browser receipts.

The fixture never uploads file contents to a service; it only sends
receipt metadata to its own loopback server. The browser runs with a
separate temporary profile; the harness does not disable its sandbox. The probe is an isolated
X11-hosted, native inner Wayland test, not a claim about Firefox packaged
as Snap or Flatpak, Save As, an installed physical desktop or general
Firefox portal compatibility. Compare the setup and scope with the
[Flatpak chooser evidence](files-wayland-flatpak-chooser.md).
