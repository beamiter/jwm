# Seamless viewer input (explicit opt-in)

## X11 and native Wayland desktop viewers

```
jwm-remote connect HOST --grab-input --seamless-input
jwm-remote ssh USER@HOST --grab-input --seamless-input
jwm-remote ssh USER@HOST --grab-input --seamless-input=click
```

The host must authorize pointer control. Hover mode also requires compatible
keyboard control. This option grants no new remote permission and is never
saved in a connection profile.

Move into the displayed remote image to acquire input without a click. Move out
of that image, including into letterboxing, to release the local grab and all
forwarded remote keys/buttons. The pointer is never confined. The pre-existing
local focus is not rewritten. The title indicates the current input mode.

Use `--seamless-input=click` with `ssh` or `connect` to acquire input with a
click. The local pointer stays visible as you position it before clicking and
comes back as soon as control is released. A shallow exit releases the grab
after 500 ms outside the image.
Returning inside during that time keeps control. Moving 24 pixels past an
edge releases immediately, and resuming control takes another click.
During a forwarded drag, the viewer keeps control until it sends the last
button-up, then applies the edge rule. Ctrl+Super+F12 releases immediately.

### Native Wayland desktop

On JWM Wayland, use `--viewer-backend wayland-desktop` to select the native
desktop window explicitly. The viewer uses the last presented image at the
current output scale. Distances are in logical pixels. Black bars count as
outside the image and never generate clicks or scrolls on the remote desktop.
The 500 ms grace applies inside the window while it retains pointer focus.
Losing pointer or keyboard focus releases the grab immediately.
In click mode, dragging from the image into a black bar moves the remote
pointer to the image edge before the button is released. Starting a drag
on the bar does not send a remote press.

Hover acquisition requires keyboard focus and a clean local keyboard and
button state. The local compositor controls focus and decides when shortcut
inhibition becomes active. If you stop just inside the image, the remote
pointer catches up when input becomes active. After Ctrl+Super+F12, a resize,
a focus change or dismissing the Displays menu, move out of the image and
back in. Crossing a black bar counts.
For single-window grants, see the separate scoped Wayland mode below.

### X11 focus and grab handling

In hover mode, the viewer checks the X server's hit path before acquisition
and again while input is synchronously grabbed. This rejects queued entry events when another local
window already covers the viewer, while allowing WM frames and viewer child
windows. These separate queries are not an atomic server transaction; the
post-grab checks observe frozen logical input state, not a continuously sampled
physical state. They do not eliminate every race with later window or pointer
changes.

Hover entry waits until physical keys and core mouse buttons are released, so a
local chord or drag is not transferred halfway through. Ctrl+Super+F12 (or the
configured escape key) releases input. In hover mode, leave and re-enter the
image to resume after manual release, focus loss, unmapping or resizing. In
click mode, click inside the image to resume. Closing or losing the connection
releases all forwarded input.

On X11, session cleanup now returns any local keyboard/pointer grab before
waiting for network and clipboard workers. The ending viewer cannot grab again;
it only checks already delivered close, escape and clipboard-restriction intent.
If it still held a grab when cleanup began, an unexpected disconnect requires
an explicit reconnect, even with retry options: after local input is returned,
Escape typed in the original local application no longer reaches the viewer.
Sessions without an active grab retain the existing retry checks. A local
release failure prevents automatic retry but does not skip other cleanup.
Native Wayland seamless sessions likewise terminate local handoff before
waiting for workers. The destroy request has a bounded 50 ms flush; failure
closes only this viewer's private connection and remains a reported cleanup
error. Compositor-side restoration is asynchronous: it restores the previous
eligible focus, or quarantines physically held keys until their real release.
No synthetic key release is sent to the previous local application. Native
authorization still ends permanently, with no automatic reconnect.

Native Wayland's
scoped, one-shot authorizations still revoke on surface leave and are never
silently renewed. Desktop/compositor-reserved shortcuts are not guaranteed to be
forwarded. Mouse-follow input is an explicit per-session choice: hovering the
remote image can capture typing even when another local window had focus.

With [file dragging](remote-control.md#drag-files-between-desktops) enabled
from host to viewer, the viewer holds a primary drag across the edge until
button-up. Releasing outside the viewer over a local folder requests a file
copy. Other gestures end remotely. Extra mouse buttons beyond the core X11 button state and
multi-seat interaction are not part of this mode's tested contract.

## Regression

The `Remote window safety` workflow runs the owned-Xvfb crossing regression. To
run it on a dedicated test server (never a user's live display):

```
xvfb-run -a -s '-screen 0 800x600x24 -nolisten tcp' sh -ec '
  export JWM_TEST_X11_DISPLAY="$DISPLAY" JWM_REMOTE_TEST_VIEWER_OWNED=1
  cargo test --locked --no-default-features --features remote-x11 --lib \
    seamless_input_crossing_releases_and_escape_requires_exit_on_x11 \
    -- --ignored --test-threads=1 --nocapture
'
```

## Experimental native Wayland (JWM udev)

This is a separate opt-in from desktop `--seamless-input`. Both machines must run
compatible JWM native protocols, and the viewer must run under **JWM's udev
backend**. It does not enable focus-following on arbitrary Wayland compositors
or nested JWM, and it never falls back to X11. Missing permissions or protocol
support cause an error rather than silently selecting another input mode.
Update **and restart the local JWM compositor**, not only `jwm-remote`. The
default 30-second mode requires source control protocol v4 and local handoff
protocol v2, which guarantees scene hit-testing and position-aware geometry
guards. Longer explicitly requested budgets require source control v5 and local
handoff v3. Both `jwm-remote` helpers must use application protocol v35, including
for the default duration; old network peers are rejected. Updating the binaries
does not upgrade an already-running compositor. Unsupported versions are
refused, never silently shortened or downgraded.

**Entering the displayed remote image can redirect your typing and ordinary
keyboard shortcuts away from the previous local window.** Both peers must
explicitly authorize this behavior for this one session. Defaults remain off.

Example using an existing, securely provisioned shared key file and a manual
SSH tunnel. Run the host in the source machine's JWM session, select the intended
window when prompted, and keep that source window focused. Do not put key
contents in command arguments or logs. Paths below are placeholders for each
machine's private copy of the same key.

```sh
# Source machine: trusted local selection, loopback listener, one connection.
jwm-remote host --wayland-select --once \
  --allow-wayland-control --allow-resumable-control \
  --listen 127.0.0.1:48221 --key-file /private/session.key

# Viewer machine, separate terminal: keep this SSH port forward running.
ssh -N -L 48221:127.0.0.1:48221 user@SOURCE_HOST

# Viewer machine, under JWM udev:
jwm-remote connect 127.0.0.1:48221 \
  --viewer-backend wayland --wayland-control --wayland-seamless-input \
  --key-file /private/session.key
```

The dedicated client flag requests resumable combined control. There is no
separate client resumable flag to add. The host's `--allow-resumable-control`
is required in addition to ordinary `--allow-wayland-control`; neither side's
permission alone is sufficient. The desktop viewer options `--grab-input` and
`--seamless-input` cannot be combined with this mode. The `jwm-remote ssh`
subcommand and saved profiles do **not** support the scoped
`--wayland-seamless-input` option. The manual `ssh -N -L` command above
only supplies a tunnel; it does not launch or authorize the remote host.

### Explicit duration, without renewal

The commands above keep the **30-second default**. For a longer session, add
`--max-wayland-control-duration SECONDS` on the host and
`--wayland-control-duration SECONDS` on the viewer. Each accepts an integer
from **30 through 300**. The host flag requires `--allow-resumable-control`;
the client flag requires `--wayland-seamless-input`. For example, using the
same key and tunnel setup:

```sh
# Source: explicitly approve a ceiling of 300 seconds for this connection.
jwm-remote host --wayland-select --once \
  --allow-wayland-control --allow-resumable-control \
  --max-wayland-control-duration 300 \
  --listen 127.0.0.1:48221 --key-file /private/session.key

# Viewer: request exactly 120 seconds, not the host's larger ceiling.
jwm-remote connect 127.0.0.1:48221 \
  --viewer-backend wayland --wayland-control --wayland-seamless-input \
  --wayland-control-duration 120 --key-file /private/session.key
```

A request above the host's independently approved ceiling is **rejected**, not
silently reduced to the minimum. A host ceiling of 300 with no client duration
flag still requests only 30 seconds. Omitting the host duration flag leaves its
ceiling at 30, so it cannot approve a client's 120-second request. Neither flag
is saved in profiles or supported by the `ssh` subcommand.

This is an initial **absolute budget**, not a promise of that much active typing
time. Authentication/setup from the initial negotiation, admission and all
pauses consume it; grant or resume ACKs do not restart it. Local/native deadlines may shorten the budget. Existing
sequence/rate limits, source or focus changes, failed checks and other terminal
conditions can end the session earlier. Reaching the limit requires a new
explicitly authorized session, not automatic reconnection or renewal. The
longer duration grants no additional input types, shortcuts or quotas.

### What entry and exit mean

- Entry waits for clean physical input, actual local compositor focus and a
  presented remote frame. It does not immediately authorize input from an
  unacknowledged transition.
- Leaving the image immediately stops forwarding and releases local shortcut
  inhibition. A native release acknowledgement must confirm remote held-key
  cleanup before any resume. Keys still physically held are quarantined until
  release, not replayed into the previous local application. The pointer is
  never confined.
- Re-entry resumes only the same original authorization, with fresh checks and
  presentation proof. **The absolute budget defaults to 30 seconds (up to 300
  only with both explicit duration approvals) and never renews on pause, hover
  or resume.** Expiry is terminal; there is no automatic
  reconnect or new lease. Start a new explicitly authorized session if needed.
- Crossing into black bars releases control, but v1 uses a surface-entry token:
  you must leave the entire viewer surface and enter it again before resuming.
  Moving from a black bar straight back into the image is insufficient.
- **Ctrl+Super+F12 permanently releases this session.** It is not X11's temporary
  escape latch; leaving and re-entering cannot restore it. Configured JWM
  lock-screen and lock-monitor shortcuts remain local while control is active.
  The native keyboard allowlist does **not** permit Super: pressing Super ends
  remote control instead of forwarding it. The emergency chord remains local,
  but the session may already have ended at its Super press. Do not expect all
  desktop/system shortcuts to pass through.
- Unrelated focus loss, lock, source/viewer geometry changes (including window
  position), keymap/seat changes,
  malformed transitions, failed checks and disconnection are terminal. Normal
  hover exit is accepted only as an ordered compositor transaction, not as a
  reason to treat arbitrary focus loss as resumable. Window movement or
  occlusion can change the pointer's actual recipient even while the physical
  mouse is stationary; this must not retain control of the old recipient.
- Crossing monitors can trigger a non-transactional WM focus change and end
  the session. Resumable cross-monitor handoff is not guaranteed. Startup with
  the cursor already inside uses Smithay's normal enter delivery, but that
  startup ordering has not had dedicated acceptance testing.

No drag or modifier-click is supported. Keyboard and pointer actions remain
sequential, not overlapping gestures. Compositor modifier+mouse bindings are
not suppressed and can terminate control through a focus or geometry change.
Clipboard, static-lossless repair, resize/follow-size, stored permissions and
multi-seat operation are not part of this native seamless mode. Without the
native flag, existing one-shot Wayland control still revokes on surface leave.

### Validation boundary

Owned headless JWM compositor tests exercise real native viewer presentation,
authenticated TCP, native pause/release ACKs, held-key cleanup, fast re-entry and
terminal focus loss. They also check that the same lease and deadline survive
pause/resume. These tests do **not** establish physical mouse/keyboard, live
desktop, DRM/GPU or two-machine acceptance. Parser-to-options tests and actual
production-viewer TCP tests provide **separate layers of evidence**. The latter
construct options in the fixture; they do not launch the CLI as an independent
process.

The separate `scripts/test-remote-wayland-cli.sh` CI gate builds and launches
actual `jwm-remote host` and `connect` processes against two owned compositors.
It requires all three cases to execute with strict GL and no skipped tests:
real input/pause/resume under the same lease followed by successful process
cleanup, missing host permission rejection, and old local protocol rejection.
Readiness is observed only after the real ACK, local fence and fresh proof;
recipient events and lease identity are checked separately. Unix socket or GL
unavailability fails this gate rather than turning it into a passing skip.
Passing this owned-software process gate is still not physical desktop acceptance.

See the [native integration contract](remote-wayland-seamless-design.md) for
protocol and state-machine details. This remains experimental, not a generic
Wayland remote-desktop guarantee.
