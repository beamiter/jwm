# Frame pacing and presentation on Wayland

The native `wayland-udev` backend has two independent experimental options.
Both default to **false** and are omitted from generated defaults. Test one
change at a time in the existing `[behavior]` table. To return to the default
path, set that key to false and reload the configuration.

```toml
[behavior]
wayland_mixed_refresh = true
wayland_allow_async_flip = false
```

For a separate tearing test, set `wayland_mixed_refresh = false` and
`wayland_allow_async_flip = true`. Leave `wayland_enable_tearing_control`,
`direct_scanout_enabled` and `fullscreen_unredirect` enabled. An application
that requests tearing can display a visible tear. These options have no
effect on X11 or nested Wayland sessions.

The native backend also needs `JWM_DMABUF=1` in the compositor process
environment at session startup for clients to supply DMA-BUFs. Set
`JWM_DMABUF_FEEDBACK=1` there as well to advertise feedback when supported.
Check `capture.dmabuf_advertised` and `capture.dmabuf_format_count` in
`jwm-tool wayland-status --json`. A shared-memory client still needs
composition. Reloading the configuration cannot change these globals.

## Different monitor rates

The `outputs` array in `get_wayland_status` reports fractional
`refresh_rate_hz` and integer `refresh_mhz`. A 59.94 Hz mode reports 59.94
and 59940 respectively. Older versions sent millihertz under the Hz key.
The native mode scan and output-management updates preserve the exact
millihertz used by the KMS scheduler. Only compositor policy rounds to Hz.

JWM renders a shared desktop. With the default barrier it waits for every
pending page flip. A secondary waiting on its producer has yet to submit
a flip and can wait independently. On a stable SDR desktop with mixed
refresh enabled, available fast heads may advance while a slower head has
a pending flip. Each fixed or unverified head with a pending flip must
have a period more than 5% longer than the
fastest ready head. This keeps 59.94 and 60 Hz fixed modes together. A busy
adaptive head can run independently of its nominal rate when the connector
probe supports VRR and a matching flip and CRTC read confirm it is enabled.
If the panel withdraws VRR support, a stale enabled bit alone cannot split
the fixed-rate group. For example, a nominal
240 Hz panel waiting for a delayed flip can coexist with a 120 Hz desktop
on the other panel. The loop waits whenever all heads are busy.

Each busy output remembers one dirty bit and consumes the latest scene
when free. A skipped update adds no buffer or presentation callback to
an outstanding flip or prepared PRIME frame. Replaying a deferred frame
leaves the other heads alone. New scene damage takes precedence.

On a synchronous flip with a known fixed rate, the `wp_presentation`
feedback carries the submitting output's period in nanoseconds. A 74.993 Hz
output reports 13,334,577 ns and a 59.870 Hz output reports 16,702,856 ns.
An asynchronous flip, a pending VRR readback or a mode change during the
flip leaves the period unknown. The scheduler's retry interval never
substitutes for missing mode information. Ordinary and resize-related
`wl_surface.frame` callbacks use the same monotonic millisecond clock,
including when outputs finish in a different order from submission.
Each submitted output remembers the last pending frame callback for each
surface. A late flip can complete only requests through that callback.
Once another head has completed it, the old flip leaves newer requests
alone, even if the client has reused the callback's protocol ID.

On an otherwise idle desktop, a mapped surface can commit a frame request
without attaching a buffer or reporting damage. The first such request
starts a timer for that surface. Later requests on the same surface share
its deadline. JWM uses one period of the fastest ready output showing
the surface. A window confined to a 60 Hz monitor therefore waits about
16.67 ms even when another monitor runs at 240 Hz. A window spanning both
can use the 240 Hz output after about 4.17 ms. A late wakeup selects one
output and skips missed periods.

JWM checks output membership and the current mode again before assembly.
Busy outputs wait for their flip, producer fence or retry. If the session
is suspended or no active output shows the surface, the timer stays parked.
The built-in session lock and a full monitor shade also park idle timers
for covered clients. During an external session lock, only that output's
lock surface and its subsurfaces can wake it for an idle callback.
A real submission can collect requests earlier. An empty frame checks
each surface's deadline separately. An idle callback alone leaves unrelated
heads untouched and can reuse the desktop texture on the selected head.
That head may still need a flip to repaint old damage due to buffer age.

To test this, put a static client on the slower monitor. After the first
presentation, request `wl_surface.frame` and commit again from each
`done` handler without attaching buffers or adding damage. Enable
`RUST_LOG=info,jwm::kms::presentation=trace` at startup and check
`output` and `idle_callback_period_ns` in the log. Compare the two
outputs' queued and completed flip counts before and after the sequence
with `jwm-tool wayland-status --json`. The faster monitor should stay
idle. Dispatch and client scheduling can increase the observed interval.
The `kms_pacing` and `frame_callback_cutoff_tests` unit tests also cover
late wakeups, overlapping heads, independent clients and recycled IDs.

A fullscreen client can bypass the desktop on its first frame. If the
compositor already holds the client's feedback but has no record of
sampling the surface, a direct primary assignment can claim it for the
same commit and output. The two-second retry window starts after the
first pass across the outputs. Idle and blocked time count in full. For a
redraw on a known output, up to 32 ms of rendering counts against that
budget. A pass admitted before expiry may finish if the surface, commit and output
remain valid. Only a matching page flip delivers the feedback.

Session lock, recording, capture readback, the managed color path, HDR,
pending color or VRR transitions, uncertain state and recovery restore the
shared barrier. Page-flip events wake the loop, with a watchdog for missing
events. When animation work remains and an output is ready, the fallback
timer uses the fastest ready output's period. At 240 Hz, an update taking
2 ms leaves about 2.17 ms until the next tick. Late timer dispatches keep
the original cadence and skip missed ticks. Input and flips can wake the
loop earlier. The timer disarms when idle or blocked on a shared barrier.

An output waiting to retry a local buffer or submission failure has its
own deadline, even when multiple connectors share the primary GPU. For
example, while a 240 Hz output waits for a new buffer, a healthy 144 Hz
and 60 Hz pair can keep using mixed refresh.

A confirmed DPMS power change keeps the layout and updates the compositor
clock. With 240 Hz and 60 Hz panels, powering off the 240 Hz panel drops
the HUD target and default blur budget to 60 Hz. Waking it restores 240 Hz.
A head disabled through wlr-output-management must first be enabled through
that protocol. A power-on request alone cannot rejoin it to the desktop.

Check `redraw_deferred`, `coalesced_redraws` and `resumed_redraws` under each
presentation timing output. The first is a pending flag. The other two count
updates merged into an already deferred draw and draws resumed after a wait.
They do not count monitor refreshes. Per-output timing remains necessary to
judge smoothness and to detect starvation of the slower output.

## Per-output VRR control

In a Wayland DRM/KMS session, find the connector name and check
`vrr.supported` first. Each command affects one output. Choose `on` to
request VRR even on the desktop, `off` to keep a game at fixed refresh,
or `auto` to release the override and follow `behavior.vrr_enabled` and
fullscreen coverage again. The override is local to the running session.

```sh
jwm-tool wayland-status --json | jq '.wayland_status.outputs[] | {name, vrr}'
jwm-tool msg set_vrr --args '{"output":"DP-1","mode":"on"}'
jwm-tool msg set_vrr --args '{"output":"DP-1","mode":"off"}'
jwm-tool msg set_vrr --args '{"output":"DP-1","mode":"auto"}'
```

The reply acknowledges the selected policy. Read `wayland-status --json`
after a command to compare `vrr.current_enabled` with `vrr.control.mode`.
The frame loop sets `control.target_enabled` when it evaluates that policy.
The following values of `control.state` describe progress.

| State | Meaning |
| --- | --- |
| `awaiting_frame` | The next frame will evaluate the policy. The target is still null. |
| `awaiting_flip` | A change needs a matching page flip on this output. |
| `awaiting_readback` | JWM still needs a reliable CRTC property read. A missed read after a toggle schedules one extra synchronous frame. |
| `confirmed` | The last observed value agrees with the evaluated target. |
| `rejected`, `mismatch` | The driver refused a request or readback disagreed with the target. Reissuing the command permits one new attempt. |
| `inactive`, `unsupported` | The output is inactive or uncertain, or it lacks usable VRR control. |

An inactive VT, an unknown connector and a fixed-rate panel reject explicit
toggles. If a driver withdraws control after a modeset-only test, `auto`
can still clear an existing override. A command that arrives during an
older flip preserves that flip's observation until the new policy takes
effect. If the extra read also fails, JWM waits for a natural flip or an
explicit command. Reissuing the same command can trigger a new read on a
static desktop. Reversing an unverified toggle still requires a synchronous
flip even if the new target matches the last observed value.

An accepted HDR or CRTC color update invalidates the previous VRR
confirmation. At its matching flip JWM reads `VRR_ENABLED` again. A driver
can change that bit even when the requested policy stays the same. A
failed read preserves the previous observation and schedules at most one
extra synchronous frame. A conflicting read is exposed as a mismatch.

An ordinary atomic page flip also writes the cached VRR setting. For
example, a driver may clear VRR when HDR starts, then enable it again on
the next desktop update. While the cached and observed values differ,
JWM rechecks each accepted flip on that output. The mismatch alone never
requests a repaint. Once the two values agree, ordinary flips skip the
property read.

While the cached bit differs, JWM uses synchronous flips. If the driver
refuses a flip that would reassert the requested bit, JWM tries the last
verified CRTC value. If even the rollback test fails, JWM retries that
test once per output retry deadline and still attempts the scene. The
driver may accept the original setting on a later submission. JWM checks
the value on the matching flip. A pending rollback cannot invalidate a
working PRIME import, producer fence or HDR setup. A busy CRTC retains
the request. After a rollback, reissue the VRR command to try again.

After a lost flip, the recovery frame has no presentation event. On a
CRTC with `VRR_ENABLED`, JWM waits for the replacement scene's matching
flip to verify VRR. Until then, the output cannot use adaptive pacing or
report a fixed period through `wp_presentation`.

During [layout edits](../output-layout.md#fixed-rate-outputs-and-wlr-randr),
wlr-randr can echo a confirmed explicit override if the head remains in
the same mode. Apply rechecks both these echoes and fixed-rate disabled
echoes. A change in connector capability can invalidate an earlier Test
even when the advertised bit stays the same. A layout edit cannot set or
clear the override.

## Fullscreen and asynchronous flips

These are separate observations.

1. A fullscreen window covers a particular output. This can request VRR
   independently of the cursor and independently of tearing. A VRR change
   takes one full synchronous submission, which can still use a direct
   primary. A matching page flip triggers readback of `VRR_ENABLED`. Check
   the per-head `outputs[].vrr.current_enabled` field when moving a game
   between a fixed-rate panel and a VRR panel. The HUD shows whether any
   active head has VRR enabled. A missing property read preserves the
   previous observation until another verified flip. A VRR change and an
   [HDR transition](../hdr.md) can share one submission. On a PRIME head
   with an unverified native render fence, JWM can retry after rendering
   completes to isolate a fence refusal. If the driver rejects the property
   change, JWM attempts to restore the prior VRR setting before retrying
   the colour change. A known hardware reading takes precedence over a
   conflicting cached value.
2. Direct scanout needs the committed opaque surface to match the output,
   including its origin, size and transform. An unresolved resize, an
   overlapping foreground window, effects, chrome, a visible pointer or
   capture can force composition. A window on a disjoint monitor alone does
   not disqualify it. Fully covered lower windows are allowed only when both
   the policy stack and the composited draw order establish occlusion.
   The renderer must import a [DMA-BUF](https://wayland.app/protocols/linux-dmabuf-v1)
   for that root. A conflicting device hint or mismatched RGB precision keeps
   the desktop compositor active. Equivalent opaque RGB formats can use
   different alpha layouts or modifiers if GBM and the kernel accept them.
3. The [tearing control hint](https://wayland.app/protocols/tearing-control-v1)
   takes effect at surface commit. Only the matching client surface assigned
   to the primary plane can use it. The atomic driver must advertise support.
   The [maintained Smithay extension](../../vendor/smithay/JWM_BACKPORT.md)
   only requests async for an immediate primary framebuffer replacement with
   compatible plane state. Full commits, pending modesets, color changes,
   deferred submissions and other plane changes stay synchronous.
4. An accepted async ioctl sets `render_decisions.tearing.active` for that
   submission. The [kernel UAPI](https://docs.kernel.org/gpu/drm-uapi.html#c.DRM_MODE_PAGE_FLIP_ASYNC)
   allows a synchronous transition and a driver may refuse a request. The
   ioctl alone cannot establish a visible tear or a latency improvement.
5. A matching DRM event confirms the buffer. `direct_scanout.kms_outputs[]`
   reports the latest eligibility verdict separately from `active`, which
   is null before a reliable observation or after invalidation. The last
   completed frame may differ from the latest submitted frame. A session
   starts when a direct client takes over or the client changes. Bypass time
   accrues between confirmed events, excluding open and uncertain intervals.
   Totals sum output time and can exceed wall time. Multiple different direct
   clients have no single aggregate window id.

A secondary GPU can scan out the same opaque fullscreen DMA-BUF when
the buffer has an explicit layout, matches the mode size and passes
both receiving GBM and KMS plane checks. This works in stable SDR or
for an [exact XR30 PQ match](../hdr.md#fullscreen-pq-direct-scanout-on-a-secondary-gpu)
on a head already presenting HDR. VRR can remain enabled once its state
is confirmed. For PQ scanout, a pending colour or VRR transition requires
composition.
With `JWM_DMABUF=1`, the renderer can verify an unreported linear RGB
layout using an actual EGL image and complete 2D framebuffer. An explicit
external-only restriction still wins. An implicit layout prevents
cross-device scanout. With implicit synchronization, all planes must be
free of pending writes. With explicit synchronization, the attachment's
acquire point must have signaled.
The synchronization check applies to each attachment, including a reused
buffer. Set `JWM_EXPLICIT_SYNC=1` to enable the explicit synchronization
protocol on a supported render device. Each explicit attachment keeps its
own release point until its last reader retires. If event registration
fails, JWM keeps the transaction blocked and polls the acquire point with
backoff. A lost flip keeps both buffers pinned until replacement or reset.
See [output diagnostics](../output-layout.md) for the synchronization values.

For composited PRIME frames, an ordinary nonblocking atomic flip can
carry an unfinished native render fence. If the receiving plane lacks
that capability, rejected it earlier, or needs a blocking commit, JWM
retains one prepared frame on that output. It checks readiness without
blocking the event loop, starting after 250 µs and backing off to 2 ms.
While waiting, timing diagnostics report `redraw_deferred`. The 10-second
producer limit is separate from the page-flip watchdog, which starts only
on submission. Changes to the seat, lock, output or colour state can
cancel the prepared frame. A CPU copy still requires a completed source.

A refresh-only switch on an idle secondary clears the old direct scanout
observation. If a confirmed fullscreen client was scanning out before
the switch, the first verified composited repaint can trigger one fresh
eligibility check. A static client need not submit another buffer for this
check. A resolution change or another unverified replacement cancels it.

On first map, the compositor may have reserved presentation feedback
before a fullscreen client takes over the primary plane. The direct flip
can take that feedback only for the same live surface, commit, full output
rectangle and output generation. The matching DRM completion still
determines whether the client receives a presentation timestamp.

An eligible head takes precedence over the compositor's whole-desktop size
heuristic. For an eligible client that completed through composition,
`kms_outputs[].fallback_reason` reports a known format mismatch
(`primary_format_unsupported`), a failed plane attempt
(`primary_scanout_failed`) or a less specific renderer outcome such as
`primary_composited`. The field is absent for ordinary desktop frames,
confirmed client scanout and invalidated observations.

The client receives the [presentation feedback](https://wayland.app/protocols/presentation-time)
`zero_copy` flag only after the matching completion of a sole visible root
on the primary plane. If Smithay composites that same imported root after a
failed plane assignment, its callbacks still follow the displayed buffer,
without the flag. A replaced commit, uncertain output or stale event cannot
certify presentation. JWM makes no hardware-clock claim from a monotonic
timestamp alone.

On a confirmed fullscreen primary, a new buffer from the same native root
can update that output without redrawing the desktop or submitting other
heads. This requires stable SDR outputs, a free target and no capture,
recording, deferred redraw, additional damage or conflicting policy. With
mixed refresh enabled, a pending flip on a slower output outside the
fullscreen window can continue independently. The backend checks the live
buffer and output again before queueing. It invalidates the retained desktop
so the next capture or composited frame first repairs the image.

### Reading the evidence

```sh
jwm-tool wayland-status
jwm-tool wayland-status --json > wayland-status.json
jwm-tool msg get_tearing_hints
jwm-tool msg get_metrics
jwm-tool perf kms --seconds 10 > kms-window.json
jwm-tool perf kms --seconds 10 --output DP-1 --require-direct > kms-direct.json
jwm-tool perf kms --seconds 10 --require-async > kms-async.json
```

The `perf kms` commands are read-only. Substitute the actual name for
`DP-1` to restrict the report and its checks to one output. Run a workload on the outputs
under test throughout the sample. JWM subtracts two sets of cumulative
counters using the compositor's monotonic clock. A changed KMS session,
output generation, refresh rate, experiment setting or counter reset
invalidates the comparison. Each head's `flips.modesets` counter also
detects a mode change followed by a return to the original mode between
samples. The report contains no window titles.
`completed_per_second` measures matched events in the window. An idle head
may have none. `direct_completed` counts those carrying an identified direct
client primary. `direct_repaints` counts direct submissions that skipped a
desktop redraw. The first direct flip usually needs a desktop draw and the
two counters can span different frames at the sample boundaries.
`--require-direct` needs at least one new, confirmed direct frame on a
reported output. `direct_queued_and_completed_min` excludes one potentially
older completion if a frame was pending at the start. Any confirmed new
async flip also counts as direct. Changes to the session or output set
still invalidate a filtered sample.
`async_completed` counts matched async requests. The stricter
`async_queued_and_completed_min` excludes one potentially older completion if
an async flip was already pending at the start. `--require-async` prints the
report and returns nonzero unless that lower bound is positive on at least
one output. A refusal followed by a normal flip never satisfies that check.

| Observation | Interpretation |
| --- | --- |
| `async_flip_disabled` | User opt-in is off. |
| `submission_cannot_request_async_flip` | Legacy KMS or any cross-device output, including direct client scanout. |
| `driver_cannot_flip_async` | The local atomic driver lacks async flip support. |
| `no_client_asked_to_tear` or `no_matching_primary` | No committed hint on the covering client, or no matching primary after plane assignment. |
| `composited_frame_required`, `color_delivery_retry_pending`, `vrr_change_pending`, `modeset_commit_pending`, `plane_state_changed` | This frame needs a normal submission. |
| `frame_not_submitted` or `submission_deferred` | No accepted immediate async request for this frame. |
| `async_flip_rejected` | Check `async_fallbacks` and `last_async_errno`. A successful normal retry counts as synchronous. |
| `async_completion_timeout` | The watchdog recovered a missing or ambiguous completion. Stay synchronous until mode change or reinitialization. |

For an async-specific rejection (`EINVAL`, `EOPNOTSUPP`, `ERANGE`, `EBUSY`)
JWM tries the same request once without the async flag. A refusal is remembered
for this surface until the hint, client or mode changes. Busy refusals expire
after 250 ms. Other errors and failed retries follow normal recovery.

An exhausted swapchain or a local buffer allocation or export failure
delays only the affected output. The same applies if the normal queue is
busy, interrupted, or refuses the plane or property combination. The first
retry is due after 50 ms. Repeated failures double the delay up to 2 seconds.
The CRTC must accept a submission to end the retry. A new lock-screen epoch
interrupts the wait and resets the delay. An empty redraw cannot acknowledge
that first locked frame.

A busy queue keeps a staged VRR change pending. A definitive refusal can
trigger one rollback. Both outcomes require a matching flip and property
read before JWM confirms the new hardware state. A lost seat or device still
uses session-wide recovery.

`flips` counters accumulate for the lifetime of the KMS output within a
session. Power changes advance the output generation and invalidate a
comparison while preserving those totals. Unplugging a monitor retires
its counters. On a VT switch the compositor keeps the seat's device
handle, invalidates presentation evidence and suspends submissions. When
the session returns it reinitializes DRM state, resets inherited color
properties and starts a new timing session for every head. A sample spanning
the switch fails. If a submission loses access just before the pause event,
recovery waits 250 ms and a session pause cancels that retry.

`completed` counts matched, timed DRM events. A client closing on one head
can invalidate a pending scene on another head. A verified flip on that head
still counts, but the old scene receives no presentation feedback and cannot
restore an active scanout client. An uncertain output, mismatched queue
identity or missing timestamp cannot produce a measurement.
Track `queued`, `cancelled`, `unmeasured`, `stale_events`,
`queue_failures`, `async_accepted`, `async_fallbacks` and `async_timeouts`
alongside the two timing distributions. Only the latest 240 measured events
across both modes are retained. The nearest-rank p50, p95, p99 and max are
microseconds from entering the submission path to the kernel event timestamp.
Empty distributions are null. A mode change or cancellation clears the sample
window. These times omit input processing, client rendering and panel response.

Some drivers timestamp a flip using an earlier vblank. An event older than
the queue boundary cannot safely identify this submission. JWM counts it in
`stale_events`. When a blocking atomic commit has already returned successfully
and still owns the same output, frame and lock epoch, JWM can discard that
frame's feedback and repaint the current scene without inserting a black
recovery frame. The same fallback is available for a missing event at the
watchdog deadline. Each such repaint increments `blocking_repaints`, a subset
of `unmeasured`. The replacement needs its own matching event to confirm
scanout, HDR, VRR or lock-screen delivery. The shortcut is limited to one
attempt until a measured flip or reset. Linux 4.15 and newer always report
monotonic DRM timestamps. On older drivers a realtime timestamp can still
confirm hardware state, but it cannot supply a latency sample or rearm this
shortcut. Ordinary nonblocking flips, including vsynced ones, and legacy
KMS keep the usual recovery barrier.

If an established secondary direct scanout times out while replacing
the same client's buffer, JWM rechecks eligibility once after a verified
composited recovery flip. This lets a static fullscreen client return to
direct scanout without submitting another buffer. The canceled frame's
feedback stays discarded. A timeout on the recheck cannot trigger another
recheck until a direct flip succeeds.

If the output's DRM descriptor already has readable events at the deadline,
the watchdog allows one more event-loop dispatch and increments
`watchdog_repolls`. The original deadline still applies, even if another
CRTC on that card supplied the event. This counter does not establish that
a frame completed. Check for timeouts or stale events before interpreting
latency. See the [hardware checklist](../hardware-validation.md) for the
separate physical validation.

## Pointer images

On a stable SDR desktop the compositor can reuse its last desktop image
while moving an external cursor. Smithay tracks the cursor's old and new
positions separately. Each output remembers its own image identity, so a
stationary display without a cursor can skip assembly. A new desktop draw
invalidates every head's identity before any busy head is skipped, including
when the GL texture name is unchanged. A deferred head must draw the new
content when it resumes.

All heads must be active and have the same texture allocation and generation
as their last composited image. Lock, WM cursor override, drag, capture,
recording, managed color and uncertain output state disable reuse. Hover and
pointer-driven effects retain their own damage. The
`cursor_reuses` count in `wayland-status` and `perf kms` measures
reuse during assembly. A hardware cursor update can leave the primary plane
untouched, so this counter is independent of page-flip completions.
The [virtual KMS check](virtual-kms.md) exercises the real input path and
checks the untouched display's counters and pixels independently.

Native and nested Wayland honor the focused client's hidden, named and
surface cursor requests. The [Wayland pointer protocol](https://wayland.freedesktop.org/docs/html/apa.html#protocol-spec-wl_pointer)
defines hotspot changes on surface commit. [Named cursor requests](https://wayland.app/protocols/cursor-shape-v1)
use the configured Xcursor theme and the closest supported shape. A WM
operation or lock owns its pointer image while active. Exercise both a hidden
game cursor and a client-drawn cursor when checking transitions to composition.
