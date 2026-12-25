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

Rearranging or disabling outputs is fine when the new layout's bounding box is
**unchanged** (same width and height). Soft-disable, DPMS, and same-size
modesets go through the normal output-management Apply path.

## Connecting and disconnecting displays

JWM drives one DRM card per native session. Set `JWM_DRM_DEVICE` to a
device path to prefer a particular card. JWM otherwise prefers the seat's
primary GPU and falls back to a card with connected displays. Only outputs
with a working scanout on the selected card enter the desktop layout.
A connector without a free CRTC or a second GPU's same-named connector
cannot claim a monitor or reserve framebuffer space.

Where available, Wayland clients receive the panel's EDID manufacturer,
model and serial through output management. JWM uses the monitor name and
serial text first, then the EDID product code and nonzero numeric serial.
VRR, HDR and gamma settings stay with the identified panel and connector
when KMS is rebuilt. A matching connector name on another GPU does not
inherit those settings.

On a connector change, JWM probes the active DRM device with its existing
master file descriptor. It reserves usable CRTCs for surviving displays.
For the remaining connectors JWM considers every available encoder and can
move a new assignment to a different CRTC to make room for a more
constrained connector. A compatible live panel keeps its Wayland output
object, current mode, scale, transform and color state.

During one DRM session JWM remembers the eight most recent non-overlapping
multi-display layouts. A returning set restores positions and the reconnected
display's scale when the connector identities, physical dimensions and mode
sizes match. The reconnected panel starts in its preferred mode. The history
never requests a modeset or restores power or color properties. An edit to
the relative positions of surviving displays takes precedence. A different
panel that reports identical identity fields and dimensions on the same port
cannot be distinguished.

For a new arrangement JWM shifts the surviving heads together to remove
unused space above and to the left. It appends new displays to the right.
If the result overlaps or exceeds the framebuffer limit, JWM packs the
displays into rows. An unchanged set keeps its custom positions.

An unplug withdraws that output and its pending capture sessions. A new
output must initialize its scanout and neutral color state before it enters
the window manager's layout. Failed additions use bounded retries. The
surviving outputs remain available. The final unplug can leave the DRM
device open without any active heads.

The compositor resizes in its existing EGL context. A different DRM device
still requires fresh KMS and compositor objects. See the [virtual KMS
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

An unprobed output, a failed probe, legacy KMS and a display that requires a
modeset to change VRR do not qualify. Explicit requests to change adaptive
sync still fail before any layout mutation. On VRR-capable displays use a
client that omits that field when changing layout. Check
`get_wayland_status` for the rejection reason and [frame pacing](wayland/frame-pacing.md)
for per-output timing.

## Transactional candidate (explicit opt-in)

The default still refuses a live `wlr-output-management` Test/Apply that grows
or shrinks the framebuffer envelope. Set
`behavior.wlr_output_mgmt_allow_modeset=true` only in an independent test session
to exercise the candidate path; the setting now also permits envelope changes
for the existing supported nonnegative, normal-transform topology. Unsupported
rotation/negative-coordinate plans remain rejected by output planning.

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
