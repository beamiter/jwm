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
