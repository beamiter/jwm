# Native nested terminal dismissal

The `term` scratchpad keeps a drawing-only exit copy in both nested Wayland
backends. Input geometry is parked immediately. Hit-testing excludes its
surface and popups while the copy exists. A stationary pointer is retargeted
without waiting for mouse motion. Drawing promotes this copy above ordinary
applications but below system windows and the existing top/overlay/lock passes.

The `wayland-winit` and `wayland-x11` hosts share a front-to-back scene.
Both use the same layer passes, managed window order, transient popups,
IME anchors, pointer hit regions, lock shield and terminal exit visual.
The ordinary X11 window managers and DRM/KMS keep their own rendering paths.
Both nested hosts keep the position of a moving xdg toplevel locally.
During layout animation, a position-only sample no longer asks the client
for an identical buffer. Initial configures, size or state changes, owed
maximize replies and explicit policy configures still go out on the wire.
Both hosts can [defer idle maintenance](performance.md#idle-nested-wayland-hosts).
Input dispatch, exit animation frames and protocol replies keep their
normal cadence.

The Winit loop paces submissions at the nested output refresh rate.
After drawing to a new EGL surface it requests swap interval zero, as
specified by Smithay’s Winit configuration. This avoids a second wait on
hosts where EGL defaults to interval one. The driver can clamp the request.
Setting either `vblank_mode` or `__GL_SYNC_TO_VBLANK` leaves pacing to the
existing driver settings and the loop's frame budget.

Winit reuses host pixels only while the last successful EGL surface remains
current for reading and drawing. The host and output sizes must agree, and
the reported buffer age must fit the last four successful swaps. Exposure,
resize, failed submission and either lock screen break that history.
The next frame redraws in full. This leaves the DRM/KMS path unchanged.

When a Winit host grows, a fullscreen Wayland client can still have a
buffer covering only the previous output. JWM flushes its size request
and gives that client one chance to draw before presenting the larger
frame. Incoming client traffic wakes the loop early. The wait uses at most
4 ms of the remaining frame budget. The next tick draws even if the client
has stalled or the host changes size again. A lock screen, active system
panel or terminal exit visual bypasses the wait.

The previous native winit baseline is preserved in draft #114,
run 44404173276, artifact 14475330815. Its original failures are not rerun to
claim success. A follow-up corrected a diagnostic frame-count cap; no pixel
threshold was relaxed.

Acceptance uses real xdg-shell/wl_shm clients on a private Xvfb-hosted winit
compositor, with native keyboard/pointer event receipts and continuous host
output pixels. It tests floating/PiP/fullscreen overlap, cleanup, reversal and
stationary-pointer handoff during a visible ordinary-window exit. The input
probe runs alongside pixel sampling during the short PiP overlap. The fixture
disables the desktop shell and verifies its process is absent. It also
disables the independent desktop clock to keep the host output still
during the idle Present check.

For native-only tests, `JWM_NESTED_XWAYLAND=0` skips the inner XWayland
server on `wayland-winit` and `wayland-x11`. JWM still uses the outer
display for rendering and input. Its child environment removes that
`DISPLAY` before launching clients. Both backends start their own XWayland
server by default. This setting has no effect on a direct DRM/KMS session.

To exercise X11 clients inside the nested session, leave XWayland enabled
and use the `DISPLAY` that JWM passes to its children. On normal shutdown,
the nested event loop releases its XWayland display lock and socket, even
if a client was still open. The optional test
`xwayland_source_releases_the_event_loop_on_early_exit` also covers exit
before XWayland reports readiness. It requires Xwayland and a private
`XDG_RUNTIME_DIR`.

Run the same tests locally after building the release binaries and the
`native_shell_client` example in `crates/jwm_shell`. The shared X11 fixture
uses Python's `tomllib` or the `tomli` package on Python 3.10.

```sh
python3 scripts/test-terminal-exit-wayland.py --backend wayland-winit \
  --diagnose --check-cursor --evidence-dir artifacts/native-wayland-terminal
```

`--check-cursor` first maps a native client with a 24×18 magenta pointer.
The host samples the actual pixels around five pointer positions, including
a hidden cursor, a committed surface offset, a hotspot change and a return to
the initial image. It also checks the previous location for stale pixels and
requires a cursor frame callback. A second pass queues pointer motion and
host resize in both orders on one X connection. It checks the coordinates
received by the Wayland client, the visible or hidden pointer and the
entire background after the client commits the new size. This catches
unpainted strips and stale cursor copies away from the new location.
The PNGs, client events and `cursor_resize` observations accompany the
terminal test report. Each `post_commit_captures` count includes the first
matching screenshot. Its value depends on host sampling and scheduling.

## Private DRI3 host

The `wayland-x11` backend needs a DRI3 display and a DRM render node.
Xvfb lacks that combination. For a local check, select a render node with
working GBM and EGL support. The following example also needs Sway, Xwayland,
`xdpyinfo` and libXpresent in addition to the tools above.
The fixture requests a 1280×800 headless output and passes `-geometry` only
when Xwayland advertises that option. It checks both the actual dimensions
and DRI3 support with `xdpyinfo` before running any input or pixel checks.

```sh
python3 scripts/test-terminal-exit-wayland.py --backend wayland-x11 \
  --dri3-render-node /dev/dri/renderD128 --diagnose --check-cursor \
  --evidence-dir artifacts/native-wayland-x11
```

The Eva desktop IPC test can use the same private host. With the default
backend list, only `wayland-x11` uses the selected render node. The other
three backends still run under Xvfb.

```sh
python3 eva/tests/desktop-ipc.py --jwm target/debug/jwm \
  --dri3-render-node /dev/dri/renderD128 --report /tmp/jwm-eva-ipc.json
```

The fixture starts Sway with a temporary configuration, a headless output
and no physical inputs. A private rootful Xwayland supplies DRI3. Sway can
warn about other loaded graphics modules on a hybrid system. Verify the
selected device and the JWM GL renderer in `session.log`. The clients still
connect directly to JWM's Wayland socket.

The additional X Present check subscribes to the host window. Each of two
idle windows must contain zero completions. Motion between them must produce
at least one. Host presentation events do not prove physical scanout.
A first-frame submission is requested synchronously after input release.
Presentation may be asynchronous. This fixture does not test physical
DRM/KMS, touch gestures, native Above requests or credentialed lock-screen
and override-redirect pixels.


## Continuous regression coverage

`wayland-terminal-acceptance.yml` runs on relevant pull requests (including
forks and drafts), pushes to `master`, and manual `workflow_dispatch` runs.
There is no branch-name gate. Both automatic events share path coverage for
production Rust, workspace/path dependencies, lockfiles/build configuration,
the native client, the sampler it imports, dependency installation, and this
regression's workflow/documentation. Unrelated prose and frontend-only changes
outside these paths do not start this job. Manual dispatch becomes available
once the workflow exists on the default branch.

Each matching event adds one Ubuntu runner job, bounded to 40 minutes, including
native release compilation, four focused tests and the same strict native
pixel/input test. The live test is bounded to five minutes; dependencies to ten.
A PR update and its eventual master merge intentionally each incur one job so
the merged tree is tested too. Rust caches reduce repeat build cost but are not
a guarantee. Pixels and native receipts are retained as artifacts even when the
behavior test fails; there is no continue-on-error or softened threshold. This
adds CI compute/artifact cost, not a claim that repository branch protection has
been changed. Hosted Xvfb CI covers winit. The DRI3 test runs separately
on compatible hosts.
