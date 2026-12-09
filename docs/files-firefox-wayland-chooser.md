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

## Separate SaveFile diagnostic

This is not the OpenFile CI gate above. A second isolated Firefox 161.0
test used the public SaveFile portal through the same native Wayland setup.
[Run 47790846817](https://github.com/beamiter/jwm/actions/runs/47790846817/job/146532397361)
checked out `35191d58fb11f9a1569b8083726e42329f815d37`.

- **Cancel passed.** The matching portal request returned status 1 and no
  URIs. Firefox removed its bounded pre-approval `.part` file, left no
  published target, preserved the existing sentinel and accepted a
  trusted key in the original window after the dialog closed.
- **Literal percent was not preserved end to end.** Firefox proposed
  `合同 _ 保存.txt` before opening the chooser. The test entered
  `合同 % 保存.txt` in the GTK Name field; the matching successful portal
  response encoded the literal percent once as `%25`, so the decoded
  destination was the exact selected filename. The final directory
  nevertheless contained `合同 _ 保存.txt`, not the percent variant.
  Its 42 bytes matched the fixture's full SHA-256
  `ec453d9840e2594769d3af818629865bf4cac568c28dbe4dc3eab2e53c8395d7`;
  the sentinel was unchanged and no staging file remained. This places
  the observed filename rewrite after the portal reply in this Firefox
  flow; it does not establish an upstream regression or root cause.

The [evidence ZIP](https://github.com/beamiter/jwm/actions/runs/47790846817/artifacts/16046893495)
has independently verified SHA-256
`c58d31d1a71f45abbde07d46ed82a7d40b0994d5209fb0ce0a934d942a2ca86d`.
The exact source, cancel receipt, request tokens and encoded URI match
the job log. The strict on-disk filename assertion correctly failed;
this is not a general Save As pass. The later
[ordinary Unicode control](https://github.com/beamiter/jwm/actions/runs/47792551603)
did not get to the chooser because the page-key focus precondition failed.
It provides no evidence either way about ordinary Unicode Save As.

### Follow-up: ordinary Unicode, literal percent, and cancel

[Run 47826025541](https://github.com/beamiter/jwm/actions/runs/47826025541/job/146652457558)
used isolated Firefox 161.0 at test checkout
`951c868a2170c326489781ef9143c570a7c49878`. A trusted native key had to
reach the exact fixture link before the test could activate it. It
recorded these three separate outcomes:

| Case | Public portal response | Final directory result |
| --- | --- | --- |
| Cancel | Status 1, no URI | No published file or retained staging file |
| Ordinary Unicode | Status 0, exact decoded `合同 β 保留.txt` | Same filename, 46 bytes, full content SHA-256 matched |
| Literal percent | Status 0, `%25` exactly once in the URI; exact decoded `合同 % 保存.txt` | Firefox stored `合同 _ 保存.txt`, 42 bytes, full content SHA-256 matched |

The ordinary payload SHA-256 was
`01fdb8380e07193b0ceed3d612c2db39ebb51bde29b5fd8d9c2d0a83caf5a8ff`.
The percent payload SHA-256 was
`ec453d9840e2594769d3af818629865bf4cac568c28dbe4dc3eab2e53c8395d7`.
No case changed the existing sentinel. An [earlier run](https://github.com/beamiter/jwm/actions/runs/47824608769) captured Firefox's own Downloads panel open after a successful save when the page key did not arrive. The follow-up sent one native Escape after each successful save and then verified a trusted key on the original page. Cancel accepted the page key directly, without Escape. This does not establish immediate page focus after a successful save while the browser panel remains open.

The exact Firefox 161.0 release code
[revalidates the chooser's returned leaf name](https://github.com/mozilla-firefox/firefox/blob/FIREFOX_161_0_RELEASE/toolkit/mozapps/downloads/HelperAppDlg.sys.mjs#L405-L432),
[passes it to the MIME sanitizer](https://github.com/mozilla-firefox/firefox/blob/FIREFOX_161_0_RELEASE/toolkit/components/downloads/DownloadPaths.sys.mjs#L24-L43),
and [includes percent in the characters replaced by underscore](https://github.com/mozilla-firefox/firefox/blob/FIREFOX_161_0_RELEASE/uriloader/exthandler/nsExternalHelperAppService.cpp#L3371-L3386).
That matches the observed after-portal rename; it is not a change made by
JWM and does not imply the same behavior for every Firefox save path.

The [follow-up ZIP](https://github.com/beamiter/jwm/actions/runs/47826025541/artifacts/16062229493)
has SHA-256
`3c5c4e6f72517e4d87324e4d302709cc34d441ff9253e8781a5421735967827f`.
The three receipts were checked against the job log, request tokens and
D-Bus responses, trusted page events, and exact checkout. This is a
software-rendered nested Wayland lab result, not an installed browser or
physical desktop result.
