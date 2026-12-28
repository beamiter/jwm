# Output layout and framebuffer envelope

JWM's Wayland DRM backend composites into one **global framebuffer** whose size
covers each KMS head's origin plus mode
(`proposed_output_framebuffer_size` / `KmsState::total_screen_size`). A
soft-disabled head keeps its space in the framebuffer until it is unplugged.

## Arrange active displays

With two or more active displays, press `Alt+Ctrl+O` (`monitor_layout`) on
X11 or Wayland DRM/KMS. Use `Tab` to select a display and `[` or `]` to
choose its reference. Arrow keys attach it to one side of the reference.
`Shift+Arrow` moves 10 pixels and `Ctrl+Arrow` moves one. Align the start,
center or end with `S`, `C` or `E`. Press `Enter` or middle-click to apply,
or press `Esc` to cancel. An error leaves the panel open.

The panel changes positions only. It preserves modes and scales and leaves
disabled heads alone. Wayland checks for a locked output, another pending
layout or a change in the active heads before applying. It uses the same
KMS validation, rollback and output notifications as wlr-output-management.
The [framebuffer opt-in](#transactional-candidate-explicit-opt-in) also
applies to changes made here.

## What still works without growing the envelope

Rearranging or disabling outputs works when the layout's bounding box
stays the same width and height. With modesets disabled, clients can echo
the current mode along with a scale or position change. Both Test and Apply
keep the existing mode, including when the requested refresh is zero or
within 200 mHz of the current refresh. A real mode change, even at the same
resolution, still needs the modeset opt-in.

JWM checks the output manager's serial at dispatch and again before applying
a queued configuration. If an earlier change has made it stale, the client
receives `cancelled` and can retry against the latest `done` serial.

## Connecting and disconnecting displays

The native session can extend one desktop across DRM cards on the same
seat. Set `JWM_DRM_DEVICE` to a device path to prefer a render GPU.
Otherwise JWM prefers the seat's primary GPU and falls back to a card with
connected displays. The render card retains familiar names such as `DP-1`.
A display attached to a second card uses a name such as `card1-DP-1`.
Use the reported name in output settings and IPC. DRM card numbers can
change across boots.

Each card has its own connectors, CRTCs, color properties and page flips.
For each secondary output, JWM tries 10-bit and then 8-bit PRIME scanout.
It tests the memory layouts shared by the renderer and the primary plane
individually, including linear buffers where available. A successful PRIME
import lets the secondary card scan out the compositor's DMA-BUF without a
CPU copy. JWM passes the render fence to KMS where possible and waits for
the renderer when no usable fence descriptor is available. If a driver
refuses a PRIME frame with a native input fence, JWM can retry that head
with a render wait before counting storage failures. A previously working
fence keeps precedence when a color or VRR change was also requested.
In the ordinary secondary repaint loop, each head can wait on its
producer without blocking input or other heads. Initialization, recovery
and the separate CPU copy path can still require blocking work.

If every PRIME configuration fails at setup, JWM tries a 10-bit and then
an 8-bit scanout-local buffer. It can use a linear GBM buffer or allocate
a dumb buffer through KMS, including on cards without a GBM driver.
It waits for rendering to finish and copies each row at its original
depth. This consumes CPU and memory bandwidth.

A mode change tests PRIME again at the new size and current color depth
before publishing the layout. If neither path works, JWM tries to restore
the previous mode. Power-on, VT resume and swapchain export failures can
also trigger a fresh probe. A failed submission delays retries on that
head, starting at 50 ms and increasing to at most 2 seconds. Two consecutive
driver refusals of ordinary PRIME commits trigger a same-depth copy test
even when the driver's initial plane test passed. A busy queue, a rendering
error or a rejected VRR or color transition interrupts this count. Other
heads keep their own scanout paths and presentation schedules.

In the Wayland status report, each `presentation_timing.outputs[]` entry
lists `render_device` and `scanout_device`. Confirmed compositor buffers
and cross-device client primaries can also report the following fields.

| Field | Meaning |
| --- | --- |
| `scanout_buffer_path` | `local` on the render card, `prime` for an imported image or `cpu_copy` for a scanout-local copy |
| `scanout_fourcc` | DRM format of the framebuffer, such as `XR24` or `XR30`, after opaque substitution |
| `scanout_modifier` | Explicit DRM layout modifier, including 0 for linear. Implicit layouts omit the field |

For a confirmed secondary framebuffer, `scanout_sync` identifies the
synchronization used by that submission.

| Value | Evidence |
| --- | --- |
| `in_fence_fd` | KMS accepted the compositor's native render fence |
| `render_complete` | Rendering finished before submission |
| `cpu_copy` | A synchronized copy finished on the receiving GPU's storage |
| `client_implicit` | Every plane of the direct client's DMA-BUF was readable |
| `client_acquire` | The explicit acquire point signaled before submission |
| `client_in_fence_fd` | KMS also accepted the sync file exported from this attachment's acquire point |

For explicit client synchronization, JWM waits asynchronously for the
acquire point before sampling an image or assigning it to a plane. If the
producer has submitted the fence, JWM can export the sync file early and
monitor it in the event loop. An eligible secondary plane then receives
that same file through `IN_FENCE_FD`. A future point uses a timeline
eventfd until it signals. The receiving card can accept native client
and renderer fences even when it cannot create syncobjs. If the driver
refuses the fence, JWM retries the same frame once with its original
synchronization. A successful retry disables client fence export on that
CRTC and leaves the compositor's render fences alone.

A `prime` row can describe the desktop or a fullscreen client. Check
`direct_scanout.kms_outputs[].active` on the same output and look for
the client synchronization value. A client buffer cannot establish the
compositor's [10-bit HDR path](hdr.md#hdr-on-a-secondary-gpu). Once HDR
is confirmed, a matching fullscreen PQ client can maintain it. The buffer
fields are absent on a local client primary and while the framebuffer is
unconfirmed, including after VT handoff or a power change. Async flips
stay restricted to the render card.

Where available, Wayland clients receive the panel's EDID manufacturer,
model and serial through output management. JWM uses the monitor name and
serial text first, then the EDID product code and nonzero numeric serial.
VRR, HDR and gamma settings stay with the identified panel and connector
when KMS is rebuilt. A matching connector name on another GPU does not
inherit those settings.

On a connector change, JWM probes each active DRM device using its own
master file descriptor. It reserves usable CRTCs for surviving displays.
For the remaining connectors JWM considers every available encoder and can
move a new assignment to a different CRTC to make room for a more
constrained connector. A compatible live panel keeps its Wayland output
object, current mode, scale, transform and color state.

During one DRM session JWM remembers the eight most recent non-overlapping
multi-display layouts. A returning set restores positions and the reconnected
display's scale and rotation when connector identities, physical dimensions
and mode sizes match and the surviving displays still fit. With
`behavior.wlr_output_mgmt_allow_modeset` enabled,
JWM tries the saved resolution and exact refresh on returning heads if the
panel still advertises them. Otherwise, or if the driver rejects the saved
mode, it uses the preferred mode. Power and color requests stay out of
this history. Newer edits to the relative positions of surviving
displays take precedence. A different
panel that reports identical identity fields and dimensions on the same port
cannot be distinguished.

For a new arrangement JWM shifts the surviving heads together to remove
unused space above and to the left. It appends new displays to the right.
If the result overlaps or exceeds the framebuffer limit, JWM packs the
displays into rows. An unchanged set keeps its custom positions.

An unplug withdraws that output and its pending capture sessions. A new
output must initialize its scanout and neutral color state before it enters
the window manager's layout. A failed secondary without usable outputs
is released and can be probed again on hotplug. The surviving outputs
remain available. The final unplug can leave the DRM
device open without any active heads.

The compositor keeps its EGL context while adding and removing scanout
cards. Replacing the render GPU requires new KMS and compositor objects. See the [virtual KMS
check](wayland/virtual-kms.md) for a reproducible connector test and the
[hardware validation guide](hardware-validation.md) for physical coverage.

## Disabling an output and moving windows

Disabling a head through wlr-output-management keeps its connector available
for re-enabling. Desktop workspaces, taskbar output membership, popup bounds
and pointer routing follow enabled heads. Clients receive `wl_surface.leave`
when the display stops participating and a new enter when their content is
shown there again. If the pointer was on a disabled or unplugged monitor,
JWM moves it to the nearest point on a remaining display, even before the
next physical input event.

A power-management request cannot turn a soft-disabled display back on.
Use output management to re-enable it. On atomic KMS JWM detaches retained
planes before waking a dark display, so the first newly committed frame can
show a lock screen even if the session locked while the display was dark.
Legacy KMS has no equivalent plane reset in this path.

Native applications using `wp_fractional_scale_v1` receive the scale of
the enabled monitor containing their window center. JWM updates the
preference on monitor moves, scale changes and hotplug. A window outside
all displays falls back to the first enabled monitor's scale.

## Fixed-rate outputs and wlr-randr

Version 4 of [wlr-output-management](https://wayland.app/protocols/wlr-output-management-unstable-v1)
includes the current adaptive-sync state in each head. JWM publishes changes
when the KMS VRR state changes. A client such as wlr-randr can echo
`disabled` as part of an unrelated layout change. Test and Apply accept
this value when the atomic connector probe explicitly reports a fixed rate
and sync is already off. No VRR override is created.

On a VRR-capable output, wlr-randr can echo either value during a layout
edit if it matches a confirmed [`set_vrr`](wayland/frame-pacing.md#per-output-vrr-control)
override. Check that `vrr.control.mode` is `on` or `off` and
`vrr.control.state` is `confirmed`. Keep that output enabled and at its
current mode and refresh rate. Apply rechecks each override before changing
the layout. A command restoring `auto` can invalidate a queued Apply even
if the published bit stays the same.

For automatic VRR, an unprobed output, a failed probe, legacy KMS or a
display requiring a modeset to change VRR, use a layout client that omits
the adaptive-sync field. Requests to change adaptive sync through this
protocol still fail before any layout mutation. Check `get_wayland_status`
for the rejection reason.

## Transactional candidate (explicit opt-in)

The default still refuses a live `wlr-output-management` Test/Apply that grows
or shrinks the framebuffer envelope. Set
`behavior.wlr_output_mgmt_allow_modeset=true` only in an independent test session
to exercise this path. The compositor uses the desktop dimensions after each
output's transform, keeping the original DRM mode for timing and scanout. For
example, a 1024×768 display rotated 90° occupies 768×1024 desktop pixels.
This requires the opt-in if it changes the overall desktop extent. Origins
must still be nonnegative. The separate output planning tool retains its own
restrictions on rotation.

Apply preflights the output extent and allocates replacement GLES targets before
changing KMS. DRM TEST_ONLY and the existing modeset transaction then run; only a
successful hardware transaction publishes the prepared compositor targets. A
failed prepare leaves the active targets intact. KMS or publication failures
retire prepared resources and use the existing reverse KMS rollback, with
rollback outcome reported explicitly. Capture/recording targets and input/window
geometry are synchronized after publication. An unfinished rollback remains a
failure, never success inferred from a resource allocation.

Offscreen GLES tests cover resource prepare/cancel/publish. The
[virtual KMS regression check](wayland/virtual-kms.md) also exercises live
wlr-randr transactions and checks both console images after each change.
These tests do not prove a
monitor stays visible during a real modeset or rollback. Mixed refresh rates,
negative origins, rotations, fractional scale, recording, lock/VT transitions,
unplug and allocation failure still need hardware evidence before enabling this
by default. The operator countdown wrapper below adds a separate confirmation/revert flow;
the low-level transaction itself does not display confirmation UI.

## Workarounds

1. Prefer layouts that keep the same bounding box.
2. For a size change, enable the transactional option in a test session
   before applying the layout with the panel or an output manager such as
   kanshi. A VT round trip normally retains the existing KMS outputs.

Tracked as gap 6 in [sota-gap-queue](sota-gap-queue.md). The staged
candidate covers resource preparation and publication; hardware stress and
failure-path acceptance remain open.

`jwm-tool health` prints compact `monitors` for output layout operators.

## Interactive display preview

With a `wlr-randr` version supporting `--json` (the wrapper follows the upstream
[v0.5.0 JSON and CLI contract](https://gitlab.freedesktop.org/emersion/wlr-randr/-/blob/v0.5.0/main.c)):

```sh
jwm-display-preview --timeout 15 -- --output DP-1 --mode 1920x1080@60Hz --pos 0,0
jwm-display-preview --snapshot   # read-only; allowed without a TTY
```

Enter confirms; Esc, timeout or interrupt restores and verifies the prior
settings. Before applying, the wrapper validates a complete snapshot and runs
`--dryrun`. It restores only named outputs, and only while the complete observed
layout, physical identity fields and mode catalogs still match the preview.
An observed concurrent change, unplug or replaced identity ends its ownership
without overwriting that change. Failure or unverified rollback is explicit.
Catchable interrupts trigger this cleanup; SIGKILL or a host failure cannot run
a client-side rollback. The compositor transaction still owns allocation/KMS
failure handling independently of this operator helper.

**Boundary:** upstream JSON omits the protocol serial and head object generation.
Therefore a short unplug/replug with identical identity between polls, or another
client applying between the final equality check and the restore command, cannot
be excluded by this CLI wrapper. It is conservative snapshot checking, not atomic
compare-and-swap or proof of a physical safe restore. A future persistent protocol
client can retain the actual serial for an atomic stale-configuration rejection.

Only explicit advertised modes, positions, scales, transforms, adaptive-sync
values and on/off flags are accepted. Supply refresh rate when a resolution has
multiple advertised rates. `--off` is the only setting allowed for its named head
in that preview. An initially-disabled head cannot be enabled here because its
prior geometry is absent from the upstream JSON and would not be restorable.
The upstream `wlr-randr --json` mode refresh is in **Hz**, even though the
underlying protocol uses mHz. The wrapper's optional diagnostic report contains
normalized `mode: [width, height, refresh_mHz]` tuples; its restore command converts
that last value back to Hz. Do not pass the normalized integer as a Hz argument.
Older distribution packages without `--json` fail before changes; install a
compatible `wlr-randr` first. This task tests the wrapper against a fake CLI and
private TTY only; it does not invoke output changes on the working desktop.
