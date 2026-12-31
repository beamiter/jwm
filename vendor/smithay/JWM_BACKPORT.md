# Smithay pinned snapshot with JWM backports

Base: https://github.com/Smithay/smithay/tree/d33a9c98fbd4d0ddd85315f93d436747bf3393a6

License: MIT, preserved in LICENSE.txt. Package version is unchanged. This tree contains the exact tracked upstream snapshot, a set of unmodified upstream bug-fix commits cherry-picked from later upstream history, and documented local changes with regression evidence. It is not an upstream release or a claimed upstream fix.

`JWM_BACKPORT.patch` is the complete difference from the base revision (`git diff d33a9c98..` of the vendored tree, excluding these two notes). Applying it to a pristine checkout of the base reproduces this directory.

## Applying sub-surface geometry with the parent

The local compositor changes keep pending positions and stacking order on
the parent. A parent commit captures the requested layout. The transaction
applies it before post-commit hooks and hit testing, including when the
child commits buffers independently. Repeated requests for the same layout
leave the scene idle. A queued layout holds weak references to both the
surface and its role so a destroyed role cannot move its replacement.

`SurfaceData::subsurface_layout_changed` lets JWM request a frame when the
parent applied a layout change without new buffers or damage. Releasing the
role or destroying its surface detaches the child immediately. The default
`CompositorHandler::subsurface_removed` hook lets a compositor repaint that
removal without waiting for another commit.

`under_from_surface_tree` stops at the first input hit, including when the
parent sits above some children. A lower child remains eligible through a
hole in the parent's input region.

See JWM's `src/backend/wayland_udev/subsurface_tests.rs` for protocol tests
of input routing, repaint timing, blocked commits and role reuse.

## Synchronizing imported primary planes

The renderer exposes a Wayland buffer's acquire point so JWM can check
each attachment before cross-device scanout. Consecutive attachments of
the same object share the final Wayland buffer release. Each has its own
acquire and release points, including when an earlier attachment remains
on a plane. Switching to implicit synchronization clears the new
attachment's points without signaling an in-use predecessor.

Where the acquire point already has a submitted fence,
`generate_acquire_blocker` can monitor an exported sync file directly.
For a future point or unavailable export it uses the timeline eventfd.
After acquisition, `prepare_client_fence` reuses that file or exports
the point on demand for the receiving primary's `IN_FENCE_FD`. Neither
a native render fence nor a client sync file requires syncobj creation
on the receiver. Only the optional synthetic fence needs it. The primary
swapchain export decision made in `render_frame` is final for that frame.
When export fails, the compositor can wait for completion without a later
`build_planes` call silently attaching another fence.
The client export travels with one prepared frame
and takes precedence over any synthetic fence only on its primary.
A definitive refusal permits one retry with the original plane state
and properties. Only a successful retry disables further client exports
on that compositor. `current_client_fence` distinguishes an accepted
export from a retry or synthetic fence after the flip.

The DRM compositor exposes the current client framebuffer separately
from swapchain storage.
`cancel_for_reset` retains both sides of an unresolved flip to prevent
early buffer release. A subsequent blocking replacement, confirmed
post-reset flip or clear retires the extra reference. After a rejected
native input fence, `require_render_wait` makes future swapchain frames
on that compositor request renderer synchronization from the caller.
For initialization and blocking reset commits, a rejected lone swapchain
primary can retry once without the input fence after a successful render
wait. Only a successful retry switches that CRTC to renderer waits.

The EGL modifier query initializes both output arrays and ignores missing
or invalid entries. On some software drivers a successful query leaves
the external-only array untouched. The GLES renderer can opt into an
explicit linear layout using a private GBM sample if no texture capability
was reported for it. The sample must import as a 2D texture and produce a
complete framebuffer before the format joins the client advertisement.
This preserves known external-only restrictions and keeps the KMS
swapchain format selection independent of the client probe.

## Preserving the EGL surface during screenshot readback

JWM's winit backend can read back a frame between drawing it and
submitting it. Calling `EGLContext::make_current` in that interval
unbinds both EGL surfaces, so the subsequent window buffer swap can
fail even when the screenshot pixels are correct.

The local `GlesRenderer::map_texture` change keeps the draw and read
surfaces bound when the renderer's context is already current on the
calling thread. Otherwise it still makes that context current before
mapping the pixel buffer. To check for regressions, capture successive
frames under `wayland-winit` and verify that each capture succeeds and
the window continues to present the updated content.

## Frame callbacks on independently paced heads

`send_frames_surface_tree_with_limit` lets JWM select a prefix of the
current callbacks while keeping the existing visibility, throttling
and unmapped-surface checks. `send_frames_surface_tree` continues to
send all eligible callbacks. See JWM's `frame_callback_cutoff_tests`
for late flips, protocol ID reuse, retries and surface destruction.

## Retiring a blocking atomic commit without timing feedback

`DrmCompositor` records the ioctl path alongside each successful pending
frame. A synchronous tearing policy can still use a nonblocking page flip.
Only a blocking atomic commit can be retired with `retire_blocking_frame`,
and only on the same active surface with matching userdata, no outstanding
state change and no successor frame. The buffer stays current. JWM discards
the returned feedback and requests a fresh submission. This handles drivers
that report a pre-enable vblank on modesets without acknowledging an older
timestamp or displaying a black recovery frame. See JWM's
`src/backend/kms_flip.rs` for the retry and measurement tests.

## Per-output scanout, synchronization and color precision (2026-12-25)

The compositor tests exporter-provided modifier sets and retries once
with an optional fallback exporter after exhausting the preferred color
formats. Each output keeps its selected exporter. The default still sends
all common modifiers to the allocator. The implicit/linear compatibility
case uses the primary plane's modifier, including opaque equivalents.
`DrmOutput::retest_swapchain` repeats the allocation, export and plane
test at the pending mode size without changing color depth. Each output
retains the original preferred exporter so a temporary fallback can
recover PRIME on a later probe. A successful test replaces both the
exporter and its swapchain together. Failure leaves the previous pair
in place. Mode errors outside the bandwidth retry path propagate to
the caller. `try_fallback_swapchain` tests the active exporter's fallback
directly when the driver accepted a plane test but refused real commits.
If creating another CRTC fails, the manager can try bandwidth recovery
only when the caller supplied render elements for every existing head.
This avoids submitting black replacement frames over active outputs
during a failed hotplug.

`current_swapchain_framebuffer` exposes only the compositor's current
primary swapchain framebuffer. JWM additionally tracks successful commits,
matched events and cancellations. The compositor now retains the actual
primary fence descriptor before reporting that KMS can synchronize a
frame. An interrupted wait aborts a blocking setup commit.

Atomic mode and VRR tests use a depth-30 dumb buffer when the primary
plane advertises XR30 without XR24. This lets the driver test the mode
before JWM probes the actual exporter at the same size.
Atomic state discovery reads ACTIVE and VRR_ENABLED independently in
either order. The implicit GLES texture shader samples 10-bit desktop
images at high precision. Regression checks cover reversed CRTC property
order, a 1,024-level GLES ramp, and [virtual PRIME scanout](../../docs/wayland/virtual-kms.md#cross-device-prime-scanout)
with kernel framebuffer inspection across mode changes, VT handoff,
power cycling and device reattachment.

## Local cross-device framebuffer completion hook (2026-12-25)

`ExportFramebuffer::finish_frame` runs after rendering a damaged primary
swapchain image and before submitting its associated DRM framebuffer. It
receives that slot's buffer, the exact exported framebuffer and the render
fence. The returned sync point belongs to the storage that KMS will use.
The default forwards the render fence unchanged. The shared exporter
wrappers forward the hook to their underlying exporter. An export
failure resets the swapchain buffers and aborts the frame.

JWM uses this hook when a secondary GPU cannot import a render GPU's
linear DMA-BUF through PRIME. Its exporter waits for the producer fence
before copying the rendered rows into that framebuffer's local scanout
storage. The synchronous copy returns a signaled point. This keeps the
producer's fence off the destination plane so it cannot override the
destination buffer's implicit synchronization. Directly imported storage
keeps the render fence. The
[two-GPU virtual KMS test](../../docs/wayland/virtual-kms.md#two-virtual-gpus)
checks the two devices' pixels, mode changes, VT recovery and independent
page-flip counters.

## Local libinput readiness fix (2026-12-24)

The calloop source checks for queued libinput events before sleeping.
Seat assignment and VT resume can queue device additions without a new
kernel input event. The ordinary dispatcher now applies device settings
and updates the device list before the first key, motion or gesture.

## Local XWM support for shared window policy (2026-12-24)

JWM uses a Wayland surface as its seat target. The X11 parts of keyboard
enter and leave are factored out so XWayland clients still receive ICCCM
focus delivery and the focused state. Smithay’s X11 keyboard target uses
the same helpers.

Optional XWM hooks hand the original state pair, action and source to the
compositor before the legacy handler collapses them. Additional hooks
handle taskbar close and root desktop activation requests. The compositor
advertises the extra atoms it implements and publishes desktop properties,
viewports and work areas after the XWM handshake. Surface helpers preserve
independent maximize axes, skip flags, the other WM hints when changing
urgency, and the distinction between absent and zero toolkit frame extents.
Removing Motif hints restores the default decorations. The XWM exposes
the root and expected compositor selection owner so the frame feedback
worker can verify its independent connection before advertising support.
The opt-in client close helper checks the current WM_PROTOCOLS property
before choosing WM_DELETE_WINDOW or the native X11 disconnect fallback.
The original window-only close API retains its previous behavior.

`X11Wm::external_clipboard_owner` exposes the XFixes owner only while an
external client owns CLIPBOARD. JWM checks this ID and the compositor
selection on its private history connection. The XWM flushes selection
ownership changes immediately, including changes made from a native
Wayland callback or the history picker outside X11 event dispatch.
The isolated X server regression is
`xwm_history_reads_external_copies_without_taking_the_selection` in
`src/backend/wayland_udev/lifecycle_tests.rs` in the root repository.

During an incremental X11-to-Wayland selection transfer, reading a data
chunk leaves the property in place. The writable source deletes it once
the receiving pipe has consumed the chunk, then flushes that acknowledgment
without waiting for an unrelated X event. The initial INCR marker and
the empty terminator are acknowledged on receipt. A disabled source
holds no strong loop handle. When retiring an idle INCR source, restore
its poll registration immediately before removal because calloop 0.14
always unregisters on removal. JWM calls `X11Wm::cancel_selection_transfers`
on disconnect, replacement and shutdown so an interrupted transfer cannot
keep the display lock and socket alive. Transfer diagnostics report the
buffered byte count without printing clipboard contents.

XWayland display allocation lets bind reject occupied filesystem sockets.
X servers using `-displayfd` can be live without a traditional lockfile.
Cleanup checks the bound socket's device and inode. The XWM lifecycle tests
run such a server alongside the compositor's XWayland client and check that
its socket survives startup.

X11 windows can opt into bounding and input shape changes. The XWM reads
the server rectangles in window-local logical coordinates and reports real
SHAPE notifications. A helper mirrors the effective input region to the
reparenting frame so an X11 parent cannot swallow clicks through a hole.
JWM owns clipping, hit testing and repaint policy.

After a CPU snapshot is pinned, the compositor may hide a managed client's
reparenting frame. This preserves the child's Iconic state and both client
lists. Restoring checks that the child is viewable. A destroyed backing
Wayland surface can be detached without withdrawing its X11 client.

The wire tests in `src/backend/wayland_udev/lifecycle_tests.rs` in JWM
exercise delayed surface association, keyboard focus, properties, stacking,
pager requests, taskbar close and disconnection against an isolated X server.
Run `scripts/test.sh --lib -- xwm_ delayed_xwayland_association` from JWM
with Xvfb and Xwayland installed.

## Local session handoff and mode blob ownership (2026-12-12)

The libseat notifier drains seat events from a dispatch before returning
to the compositor. The separate channel still handles events queued outside
that dispatch. `poll_pause_pending` can dispatch with zero timeout before
a KMS submission. A pending disable remains visible until its notification
is consumed, including when an enable follows in the same batch.
`discard_prepared_frame` drops an unsubmitted frame without disturbing
an outstanding page flip. For [seatd-managed files](https://raw.githubusercontent.com/kennylevinsen/seatd/master/seatd/seat.c),
`DrmDevice::pause_after_master_revocation` marks the device inactive after
the seat controller has revoked master. A second drop on that file can
return [EINVAL](https://raw.githubusercontent.com/torvalds/linux/master/drivers/gpu/drm/drm_auth.c).
The original `pause` still releases a self-managed master.

Pending and committed atomic modes share ownership of the DRM property blob
until the last reference is gone. Reading existing state allocates no blob.
This keeps the old mode alive through failed commits and retires abandoned
test candidates, including on early errors and surface removal. A recorder
test checks the release order. The [virtual KMS check](../../docs/wayland/virtual-kms.md)
exercises connector replacement and real guest VT handoff.

## Local optional async primary flip (2026-12-12)

`FrameSubmission` and `queue_frame_prefer_async` are maintained JWM APIs.
The existing queue methods keep their signatures and synchronous behavior.
An immediate partial frame can request `PAGE_FLIP_ASYNC` when the only change
is a compatible replacement of the same Wayland primary element. The final
atomic submission checks the plane and event again. A deferred frame drops
the preference. Color properties, full state changes and modesets use the
ordinary path.

The outcome distinguishes an ordinary queue, deferred work, async acceptance
and a normal retry after an async-specific refusal. The retry uses the same
atomic request without the async flag. Device loss and failed retries
propagate as errors. Three recorder tests cover flag selection, the one-retry
limit, matching payloads and failure propagation. See [the presentation
contract](../../docs/wayland/frame-pacing.md) for the application policy,
completion evidence and remaining hardware validation.

The complete patch has also been refreshed to include changes that were
already present in this tree but missing from the previous patch, including
input, text input, popup and presentation handling. Reapplying it to the
pinned tree reproduced all 343 tracked upstream files byte for byte.

## Local framebuffer/color transaction extension (2026-11-03)

`FrameProperty`, `queue_frame_with_properties` and `prepare_color_transition`
are maintained JWM APIs, not upstream Smithay APIs. The property payload belongs
to one queued framebuffer; only CRTC/connector color properties are accepted.
Transitions require a full repaint, and TEST_ONLY and real commits carry the
same framebuffer/property assignments. Failed probes do not submit, failed
commits retain the old mode-blob owner, and properties never spill into the next
frame. Public output descriptions are promoted by JWM after the matching vblank.

See [the transaction contract](../../docs/wayland/HDR_FRAME_TRANSACTIONS.md).
Four vendor recorder/transition regressions passed. The regenerated complete
patch was applied to a reconstructed pristine snapshot and reproduced all 343
tracked upstream files byte for byte; evidence is in
`artifacts/gap-completion-20261103/hdr/vendor-patch-roundtrip.log` in the root
workspace. This extension does not enable PAGE_FLIP_ASYNC or certify physical
HDR output.

## Upstream backports

Each commit below is taken verbatim (`git cherry-pick -x`, no conflicts) from upstream history between the base and `24647fc8d00131eb7f388efed26e35ea316b0018` (2026-10-20), in upstream order:

| Upstream commit | Change |
| --- | --- |
| `79bbed5e` | GLES cache cleanup/invalidation only makes the EGL context current when resources are queued, so idle GPUs are not woken. |
| `0decc2ba` | xdg-decoration posts `invalid_mode` for an unknown `set_mode` value. |
| `30eb0c86` | `DrmDeviceFd::new` no longer tries to become DRM master on a render node. |
| `bc21b828` | `xdg_toplevel.set_min_size`/`set_max_size` with a negative dimension posts `invalid_size`. Previously the value reached `Size::new`, whose negative-size assertion aborts debug builds. |
| `5a7e248c` | `wl_keyboard.modifiers` is sent after the `key` event that changed them, matching GNOME (Smithay issue #2184). |
| `5ed59867` | `ext_image_copy_capture_session_v1.create_frame` with an active frame posts `duplicate_frame`. |
| `118e34ff` | `DrmSurface::use_vrr(false)` succeeds as a no-op on legacy DRM. |
| `496c98b1` | Negative `wl_region.add`/`subtract` sizes are ignored. Previously any client could abort debug builds through the negative-size assertion, and release builds stored inverted rectangles. |
| `506fda05` | Narrow `#[allow(deprecated)]` for `AtomicU8::fetch_update` (MSRV 1.87). Replaces the earlier JWM-local attribute. |
| `f94618d9` | XWM: remove a dead FocusOut handler. |
| `a6a3fa41` | XWM: clear `_NET_ACTIVE_WINDOW` the way the X server does. |
| `1fcc4850` | XWM: ignore `FocusIn(NotifyPointer)` when tracking `_NET_ACTIVE_WINDOW`. |
| `deede709` | XWM: ignore grab/ungrab-mode `FocusIn` when tracking `_NET_ACTIVE_WINDOW`. |
| `904d3bda` | input-method-v2: a second input method on the same seat is told `unavailable`; the existing instance keeps working. |
| `9428a670` | Tablet tools report pressure 0.0 on proximity out. |
| `ef8cb061` | `wl_keyboard.repeat_info` is sent for inert keyboard objects. |
| `ee1a3346` | XWM holds a weak event-loop handle so `LoopInner` is not leaked (requires calloop 0.14.5). |
| `8a270232` | Keymap updates reach active keyboard grabs (input-method keyboard grabs). |
| `023b78b1` | `ForeignToplevelListState::remove_toplevel` removes the requested handle, not a live neighbour after a lazily dropped one. |

## Virtual-keyboard compatibility migration (2026-10-26)

The `src/` changes from `7454d68aba1efc14735911f8a0bd86200b11e510`,
`553eaf9d4228e0b3a9bccdc26a9d46a156f7fa06`, and
`9786228efad25d65af0bb516642c1e8b0c359f37` are applied together. Upstream Anvil
examples and release notes are not imported. The event callback, per-device
source, destroy/disconnect key releases, raw modifier-mask API and IME grab
client/bypass APIs are included.

JWM adds `KeyboardHandle::forward_virtual_keyboard`, a **local compatibility
bridge**, not an upstream API. It reuses the previous keymap/target delivery
semantics without replacing the physical XKB state. Authorization, focus/lock
epochs, accepted-key pairing and device lifetime are now compositor-owned in
`src/backend/wayland_udev/virtual_keyboard.rs` (root repository).
Virtual input intentionally remains pass-through and bypasses grabs/WM
shortcuts. A generic virtual-to-physical shortcut-policy change is not part of
this migration. See root `docs/virtual-keyboard.md` for the real-fcitx5 gate.

Permanent socket-level tests live in root
`src/backend/wayland_udev/virtual_keyboard_tests.rs`, included by the existing
headless state tests. They are not real desktop or fcitx5 validation.

Deliberately not backported:

- `input_intercept` source/early-return (`254f8873`, `61eb2e00`), text-input activation hooks (`19c16d3e`), `PointerRc`/`TouchRc` and weak seat references (`39044641`, `d2079108`, `5c2ba413`, `0fb2a21d`): API changes with no JWM-visible fix.
- `wl_seat` `missing_capability` errors (`6bc53e3c`): spec-correct, but it disconnects clients that request a never-advertised device (for example touch on a laptop without a touchscreen). Revisit with the full upstream update.
- New protocols and backends not used by JWM (`2bf8be86` virtual pointer, `928d4a9b` winit gestures, `138ddbb6` ppc atomics).

## Local virtual-keyboard keymap read (2026-10-26)

`src/wayland/virtual_keyboard/mod.rs`, `compile_keymap`. The client's keymap is read with a bounded `pread` (at most 4 MiB, trailing NULs stripped, UTF-8 required) and compiled with `xkb::Keymap::new_from_string`, instead of `xkb::Keymap::new_from_fd`. The latter maps exactly the `size` the client announces: a one-page memfd announced as a megabyte, or a file truncated after the request, made libxkbcommon read past the end of the file, and the resulting SIGBUS killed the compositor (Smithay's SIGBUS handler covers only shm pools). Upstream (as of `24647fc8`) still maps the fd.

Regression: root `src/backend/wayland_udev/virtual_keyboard_tests.rs`, `virtual_keyboard_keymap_larger_than_its_file_is_rejected_not_mapped`; with the previous code the test process dies with SIGBUS.

## Local touch change

`src/input/touch/mod.rs`, `TouchInternal::cancel`. Cancellation creates a frame marker even after a previously framed batch, retires every active slot and deferred up-frame target, emits cancellation once per involved client target using the existing marker mechanism, and removes the marker. Previously a framed sequence had no pending marker, so cancellation returned without revoking it; unchanged slots and up-pending targets were also retained. Upstream (as of `24647fc8`) still has the original behavior.

This correction supports JWM's modal input isolation. It does not bypass authentication or change host input/security settings. The source-extracted old/new sequence tests are evidence about this state transition, not physical touchscreen or native compositor validation. JWM's permanent touch protocol regressions and full CI are required as integration gates.

Only this fixed base revision is patched via the root Cargo.toml Git-source patch. Do not change the version to suppress an advisory or replace it with an unrelated update. Review any future upstream update before removing or rebasing these changes: drop each backport that the new base already contains, and keep the local touch change until upstream fixes cancellation.

Permanent public-API regression suite: root `tests/smithay_touch_cancel.rs`, run by the ordinary `cargo test --locked --lib --bins --tests` gate when `wayland-backends` is enabled. It uses actual `TouchHandle`/`SeatState` with recording targets; no display socket, fake physical input, or native session is needed. Private marker/slot assertions are represented by no subsequent frame/motion/up delivery and a successful new sequence.

## Documented DnD trait signatures (Rust 1.101)

Rust 1.101 reports a missing-docs error for the documented `DndFocus::enter`
declaration when its cfg-gated display-handle parameter is enabled.
The `xwayland` Cargo feature already implies `wayland_frontend`, so its
declaration uses the unconditional parameter. In the other trait variant,
mutually exclusive cfg-gated method declarations retain both original
signatures and documentation. This does not suppress any lint or change
the input or transfer implementation.
