# Files integration: Wayland Flatpak chooser acceptance

The chooser can hand documents to sandboxed apps in the tested JWM Wayland
configuration. The installed GTK provider paints the dialog; JWM's own portal
descriptor remains ScreenCast-only. This test does not change which file
manager opens folders, and does not measure chooser latency.

## Recorded run

The [passing job](https://github.com/beamiter/jwm/actions/runs/47528062994/job/145698944498)
built nested JWM `wayland-winit` and the matching JWM portal from
[`abda0b1`](https://github.com/beamiter/jwm/commit/abda0b17120229df94379e68fce2b04a92f9eddb),
based on JWM master `ccd5d72734a81054992e8d03e1ad62f69a99eaa0`.
On the disposable Ubuntu 24.04 runner it installed the matching
`jwm-portal-metadata` package (0.2.0-1) and used the packaged broker
(1.18.4-1ubuntu2.24.04.3) and GTK backend (1.15.1-1build2). The broker found the
normally installed JWM preferences without `XDG_DESKTOP_PORTAL_DIR`, exposed
FileChooser version 3 and used the native GTK provider. The outer private
Xvfb window transported keyboard input; the dialog itself connected to the
nested Wayland socket with no X11 fallback. The client was a real Flatpak
fixture (`org.jwm.FilesProbe`), not an unsandboxed caller or a browser.
It had no static home or host filesystem grant, no network sharing and no
unfiltered bus sockets.

| Operation | Verified result and scope |
| --- | --- |
| Cancel | Escape returned no file URI, added no document-store grant, and did not change the host fixture. |
| Open | Before selection the app could open neither the target nor the decoy directly. The chosen `机房 100% proof.txt` was readable through the returned document URI. The grant resolved to the exact host path, the decoy remained ungranted, and the app read SHA-256 `28a2c2aa7358619c0462bab7cb8606e254272d55a72bfd5b28137d4ba2c10995`. |
| Save As | The named `另存为 100% proof.txt` was absent before confirmation. No payload existed before the app explicitly wrote through the grant. The granted destination and the host file matched, with SHA-256 `cb1daf710e5b4168b0f5b32c1b7490d18cfa5451eadde9dc558fa0fb20d5ec66`; the decoy was unchanged and ungranted. |

The Open grant in this run included write permission; the result does not
establish a read-only chooser contract.

## Recheck and limits

The [pinned diagnostic workflow](https://github.com/beamiter/jwm/blob/abda0b17120229df94379e68fce2b04a92f9eddb/.github/workflows/files-installed-wayland-chooser.yml)
is intended for an ephemeral Linux CI runner, not a user's desktop. It uses
a dedicated test account, a private D-Bus session, stock Flatpak and a real
Documents portal mount. The job's `files-wayland-flatpak-chooser` artifact
contains the source and package records, three dialog screenshots and
`native/result.json`; the job log also prints each acceptance receipt.
The driver checks that the sandbox and broker share the normal login
runtime path convention instead of rewriting returned URIs.

This is one full passing CI run, not a claim about Chromium Flatpak, another
broker version, all Wayland compositors, or a physical login session.
The existing [X11 chooser checks](../.github/workflows/files-portal-chooser.yml)
with an unsandboxed D-Bus caller and host Chrome are separate coverage.

## Separate check: official FreeCAD AppImage

The [FreeCAD 26.3 run](https://github.com/beamiter/jwm/actions/runs/47719575198/job/146303824968)
used the official x86_64 AppImage (SHA-256
`e2028091b1e4168ce75f62f49e9a6694932f7865911a712efed1368ee96c39b2`)
and [exact JWM diagnostic source](https://github.com/beamiter/jwm/commit/01976d0434fc24d27b75338c3247c7f66bf38742).
This was a fresh, private profile on Ubuntu 24.04 with `FREECAD_QT_QPA_PLATFORM=wayland`.
The Qt platform theme and FreeCAD's file dialog preferences were left at their
defaults. The broker loaded the staged shipped JWM portal preferences.

In both trials Ctrl+O from the real FreeCAD main window opened a separate
GTK portal chooser. The broker sent each response to the requesting FreeCAD
process on its exact request handle. Escape produced response 2 and the
visible Cancel button produced response 1 on GTK portal 1.15.1-1build2.
Neither returned a file URI. The chooser closed and the same original
FreeCAD Wayland surface received keyboard focus again, without forced
refocus. Screenshots, source and binary hashes, the D-Bus wire trace and
two records are in the run's `freecad-native-dialog-route` artifact.

This covers opening and dismissing the dialog, not opening a CAD document,
Save As, geometry preservation or the FreeCAD Flatpak. The AppImage is
not a Flatpak and this run does not test document-store permissions.

## Optional FreeCAD file round trip

The [round-trip run](https://github.com/beamiter/jwm/actions/runs/47724049447/job/146318076733)
used the same official 26.3 AppImage and a fresh, private JWM Wayland session.
Unlike the dismissal check, it opened a synthetic CAD model, saved it under
a different Unicode name, closed it and reopened the new file through the
real GTK chooser. The D-Bus monitor recorded the exact directed OpenFile,
SaveFile and OpenFile responses. The new file did not exist before confirmation,
and the original and differently sized decoy were unchanged.

FreeCAD read back exactly one valid `Part::Box` measuring **17 × 23 × 31 mm**
with volume **12,121 mm³** after reopening. The saved FCStd passed ZIP integrity
checks and its SHA-256 was unchanged after reopening:
`ecf6cf779cd34672e966c957d058ef1654e1770a614899707193e76a844b842a`.
The private Wayland session restored keyboard focus to the original FreeCAD
window. The run's artifact SHA-256 is
`a9f9b0a5a5a09c60dec3cc35c2b1daa80a658c0ffcf0cdeca6f363ecac57ac91`.

[Run this test on demand](../.github/workflows/files-freecad-fcstd-roundtrip.yml). It downloads the pinned official
AppImage (about 767 MB), verifies it before execution, and keeps all files
and settings in an isolated runner. It does not run on routine master pushes.
It does not validate a physical desktop session, production CAD files,
large assemblies or FreeCAD Flatpak.
