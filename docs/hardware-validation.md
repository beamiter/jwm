# Hardware validation gate (Phase 6)

Hosted CI cannot certify a kernel/GPU/driver combination. Before the first
published `jwm-v*` release, maintainers must run this matrix on real hardware
and keep the results with the release notes (or a private checklist if the
report includes hostnames).

**Daily-drive gate:** `jwm --backend wayland-udev --doctor` must exit 0 with no
blocking errors on every machine in the matrix. Warnings are allowed only when
explicitly accepted in the release notes.

An optional [virtual KMS check](wayland/virtual-kms.md) exercises the native
input, presentation, modesetting and capture paths on a private virtio GPU.
Keep this evidence separate from the physical machine rows below.

## Machines

Record at least **two GPU vendors**. NVIDIA is strongly preferred as a third
row when available.

| Field | Machine A | Machine B | Machine C (optional) |
| --- | --- | --- | --- |
| GPU vendor / model | | | |
| Driver / Mesa / kernel | | | |
| Distro | | | |
| Outputs (count, mixed DPI?) | | | |
| Doctor exit / notes | | | |
| `jwm-tool perf record` baseline path | | | |

Baselines go under `perf/baselines/` with a complete system label (see
[performance](performance.md)). Never compare unlabeled cross-machine results.

## Scenario checklist

Run on `wayland-udev` unless a row says otherwise. Mark Pass / Fail / Skip.

| # | Scenario | Pass? | Notes |
| --- | --- | --- | --- |
| 1 | Cold start from DM Wayland session | | |
| 2 | Doctor green before and after install | | |
| 3 | Single-monitor modeset + client map | | |
| 4 | Dual-monitor layout + hotplug add/remove | | |
| 5 | Suspend / resume restores session | | |
| 6 | VT switch away and back | | |
| 7 | Interactive screenshot + clipboard PNG paste | | |
| 8 | Screen recording start/stop | | |
| 9 | Lock / unlock | | |
| 10 | Fullscreen game / video (VRR path if panel supports) | | |
| 11 | Control center: audio output switch ≤2 actions | | |
| 12 | Continuous session ≥7 days without forced restart | | |
| 13 | `scripts/test-install-lifecycle.sh` on a clean prefix | | |
| 14 | Upgrade then rollback per [upgrade](upgrade.md) | | |
| 15 | X11 compatibility smoke (`x11rb`) optional | | |
| 16 | Touchpad two-finger scroll: vertical, horizontal, diagonal, lift and restart | | |
| 17 | Pointer stays visible on unequal-height and offset outputs; floating drops adopt the largest overlap | | |
| 18 | Held mouse button across screenshot, launcher, lock and VT changes releases cleanly | | |
| 19 | Physical three-finger tag switching, minimize, and exact-window restore preview | | |
| 20 | Mixed refresh (60 Hz and 120+ Hz), both settings, including hotplug and capture | | |
| 21 | Fullscreen async requests, sync fallback, visible cursor and popup transitions | | |
| 22 | Client pointer shape, custom surface with hotspot offset, hidden cursor, lock and WM grabs | | |
| 23 | Mixed refresh across two DRM cards, with independent output power and input | | |
| 24 | Per-output HDR and VRR, including SDR and fixed-rate neighbours | | |
| 25 | Removal and reconnection of a hot-pluggable secondary GPU while on another VT | | |

For rows 6, 10 and 20–25 use the [per-output checks](#per-output-checks)
below. Record the physical connector, DRM card, panel model and supported
modes for each head. Mark unavailable capabilities separately so an SDR
pass cannot stand in for an HDR test.

For row 6, note the original VT. Press physical Ctrl+Alt+F1 through F12
to select a different available VT, release the keys there, then return.
Repeat with a popup open, while locked, and with a held key, button or
touch contact. The switch must not deliver the function key to a client.
Verify that the lock still protects the desktop, the next key has no stale
modifiers or repeat, and a new drag or touch works on its first attempt.

While away, unplug one monitor and reconnect it to a different port if
available. Verify that layout, DPMS and VRR requests cannot change the
other VT. A gamma client can update or drop its ramp while away. Check the
latest ramp after neutral color reset on return. Confirm that every live
head presents a fresh frame and reports the current mode. For a delayed
device handoff check the logs for independent retries. The input retry
backs off from 250 ms to 8 s. Recovery of the original DRM master continues
every 15 s once its initial retry budget is exhausted.

For the output power check, turn off a secondary displaying a test pattern.
Lock the session on the primary, then wake the secondary. On atomic KMS
verify that the first visible frame shows the lock screen or shield.
Check for any flash of the old pattern. Repeat with both the built-in lock
and an external session locker. Confirm that the primary keeps presenting.

For rows 20–22 follow [frame pacing and presentation](wayland/frame-pacing.md).
Record `jwm-tool perf kms --seconds 30` for the same outputs and modes and
keep local `jwm-tool wayland-status --json` snapshots to investigate blockers.
The latter can contain window titles. Test the switches independently. Drive both heads
with animation, then leave one static. Confirm both heads make progress,
idle settles, and no delayed frame leaks from a previous lock, VT or capture.
Repeat with a fullscreen client that commits async hints and then returns to
vsync. Check actual scanout, acceptance, measured samples, rejected attempts,
timeouts and visible artifacts. Record unsupported hardware as skipped.
Use external instrumentation for claims about input-to-photon latency.

For the two-finger touchpad row, use a native Wayland client with scrollable
content in both directions. Verify that lifting the fingers ends each active scroll axis
and a new gesture works immediately; normal application kinetic scrolling may
continue after lift. If available, also check a pointing stick's continuous
scroll and a mouse wheel, including high-resolution partial wheel steps.
Nested-backend smoke checks should include a client bound to `wl_pointer`
version 4 to verify ordinary wheel scrolling without newer axis events.

For the three-finger row, use the actual touchpad and a disposable test window.
Record the effective directions and `runtime.operational` from
`jwm-tool msg get_gesture`; note any custom bindings before judging a direction.
With the default bindings and animated workspace transitions enabled (not
instant or disabled):

1. Swipe left and right. Check that the tag transition previews without
   changing the active tag until release. Try a short swipe or reverse before
   releasing and check that a canceled gesture leaves the tag unchanged.
2. Swipe up to minimize the focused test window. Swipe down to open restore
   preview. Check that the test window stays minimized when you press Escape.
   Open the preview again, confirm the same window and verify that it is
   restored and focused, rather than a different window.
3. Immediately try two-finger scroll in the client. With multiple displays,
   verify that the tag on the display not involved in the swipe is unchanged.

Keep the before/cancel/confirm window state and any preview capture with the
acceptance notes. A keyboard-driven `basic-app` pass or a synthetic X11 gesture
does not satisfy this physical row. See
[touchpad gesture validation](touchpad-gestures.md#validation) for replay
coverage and device-specific sensitivity checks.

For the multi-output pointer row, move into the gap below a shorter display
with both a mouse and an absolute device when available. Check output edges,
negative output origins, and a disabled display that overlaps an enabled one.
Drop floating windows across a boundary in both directions, including after
keyboard focus moves to a different window, and verify position and tags.

## Per-output checks

Capture a baseline and repeat after each change. Use the connector names
reported by JWM in place of the examples. A secondary GPU can expose a
name such as `card1-DP-1`. Match by name across arrays and by physical
panel across reconnects. A card number can be reused. Keep raw snapshots
private because they can contain titles and panel identifiers.

```sh
jwm-tool msg get_monitors
jwm-tool wayland-status --json | jq '.wayland_status | {
  outputs: [.outputs[] | {name, geometry, scale, refresh_mhz, refresh_rate_hz,
                          hdr_capable, vrr}],
  timing: .presentation_timing,
  delivery: .color_delivery.outputs,
  hdr_refusals: .color_management.session_policy.hdr_enable_refusals
}'
```

### Mixed refresh on two cards

1. Start with two independent outputs at different rates, such as 60 and
   144 Hz. Verify the connector-to-card mapping against
   `/sys/class/drm/card*-*/status` and the active modes against the display
   menus. Check `get_monitors` geometry and the matching `outputs[]` entries.
   The expected `refresh_rate_hz` is `refresh_mhz / 1000`. For each
   `timing.outputs[]` entry, `refresh_interval_ms` should agree with
   `1000000 / refresh_mhz` at fixed refresh. Record `render_device`,
   `scanout_device` and `scanout_buffer_path` from each timing row.
   On the second card, keep separate results for `prime` and `cpu_copy`.
   Capture `scanout_fourcc` and any explicit `scanout_modifier` per output.
   Check the active primary plane's framebuffer, imported object and DMA-BUF
   attachment in DRM debugfs if available. A successful format probe alone
   cannot establish the path used by a displayed frame.
   On a test driver that accepts the plane test but refuses actual PRIME
   commits, check that the second consecutive refusal leads to a copy on
   the affected head. Verify a later mode change can restore PRIME and
   confirm the depth and pixel pattern after each switch.
   If the user lacks direct card access, verify that the session can still
   acquire both cards through its seat and that render nodes never appear
   in the list of scanout devices.
2. Start in SDR with managed colour, VRR and async flips off. Compare
   `behavior.wayland_mixed_refresh` off and on with the same workloads.
   Show distinct moving patterns on both panels. Move a window and pointer
   across the boundary, then stop motion on one panel. Compare two samples
   within the same `session_started_ns` and `output_generation`. Each busy
   head should advance `flips.completed`. After settling, check
   `frame_pending` and `redraw_deferred` clear and inspect any new
   `queue_failures`, `cancelled`, `stale_events` or `unmeasured` under
   `flips`. Mode timings alone cannot establish smooth delivery.
   For a high-refresh panel, also try 240 Hz or higher alongside a
   fractional rate such as 59.94 Hz. Record each head's presentation
   deltas separately, including the 95th percentile and skipped periods.
   Repeat with animation that does enough work to occupy half a fast
   period. Distinguish timer wakeups from completed hardware flips.
3. Disable the secondary, move the pointer on the primary, then restore
   the secondary. Check the primary keeps presenting, the disabled head's
   counter stays still while dark and both patterns return on the correct
   panels. A head disabled through output management can leave `outputs[]`
   while remaining in `timing.outputs[]` and `delivery[]` under its
   `output_name`. Expect `participating=false` and `last_success=null`
   until it presents again. Check for probe, import or fence errors in
   the session log.
   If JWM cannot drive the second card, record the failure and whether
   the primary stayed usable. This only tests fallback on that GPU pair.

### Fullscreen DMA-BUF on the secondary GPU

With `JWM_DMABUF=1` and `JWM_DMABUF_FEEDBACK=1`, enable `direct_scanout_enabled` and
`fullscreen_unredirect`. Keep both heads in SDR without capture or
effects. Present an opaque, mode-sized, explicitly linear RGB buffer on
the secondary with the pointer on the primary.

* Match the client's DMA-BUF inode to the active primary plane's buffer
  on the receiving card. Check the same output's completed flip,
  `direct_scanout.kms_outputs[].active`, `scanout_buffer_path=prime`,
  `scanout_sync` and the client's zero-copy presentation feedback.
  Compare patterns on both heads. Repeat with a mutually supported
  non-linear modifier if available.
* Delay an implicit writer, then enable `JWM_EXPLICIT_SYNC=1` on a
  supported render card and repeat with an explicit acquire point.
  Submit alternating patterns and reuse buffers after release. Check
  that the old image stays intact before acquisition, the client cannot
  reuse a buffer still being scanned out, and the other head keeps
  presenting. Expect `client_implicit` for implicit synchronization. With
  explicit synchronization, check for `client_in_fence_fd` when the
  receiving primary plane accepts an exported acquire fence. Match each
  exported timeline point to the sync file on that plane's successful
  commit. A signaled acquire without that handoff reports `client_acquire`.
  Repeat with the same buffer attached at a new timeline point.
* Test both a future timeline point and an already submitted unsignaled
  point. Trace the timeline eventfd for the former. For the latter, match
  the early sync file export to event-loop registration and the receiving
  plane's input fence. Check that the client transaction remains blocked
  until the signal. Delay a composited PRIME frame on a receiving plane
  without native fence support. Verify the other head still repaints and
  that callbacks for the delayed head wait for the matching completion.
* Disable the seat externally with `chvt` during a long render and again
  during a deferred submission. Check the master and libseat event order.
  A pending disable should cancel the prepared frame. Record any EACCES
  without a pending disable separately. Restore the original VT and
  check that both heads present fresh buffers before reporting recovery.
* On a secondary already presenting HDR with VRR enabled, repeat the inode
  and feedback checks with the [matching PQ profile](hdr.md#fullscreen-pq-direct-scanout-on-a-secondary-gpu).
  Remove the description, then restore it. Verify the intervening frame
  uses composition and check the active metadata, VRR and pixel codes at
  each transition.
* Keep a static direct client on the secondary. Switch only that head's
  refresh rate without changing resolution. Check that the old scanout
  observation clears and the eligible client returns to direct scanout
  after a verified repaint without a fresh client commit. Watch for
  extra redraws once the desktop settles.
* Move the pointer onto the client, then back without a new client
  commit. Verify composition includes the pointer and direct scanout
  resumes with the same image. An implicit layout must stay composited.
  Repeat across a VT cycle. Verify the old framebuffer is no longer
  reported while the output is unconfirmed.

### Independent VRR and HDR

Exercise each control separately, then together on supported hardware.
Run one command at a time and repeat the snapshot after each. Save the
initial settings and restore them at the end.

```sh
jwm-tool msg set_vrr --args '{"output":"DP-1","mode":"on"}'
jwm-tool msg set_vrr --args '{"output":"DP-1","mode":"off"}'
jwm-tool msg set_vrr --args '{"output":"DP-1","mode":"auto"}'
```

* On a capable head compare `vrr.control.mode`, `vrr.control.target_enabled`
  and `vrr.current_enabled`. After a change, wait for a matching flip and
  `vrr.control.state` equal to `confirmed`. Compare with the same card and
  CRTC's `VRR_ENABLED` using a read-only DRM property query. Record
  `rejected`, `mismatch` or a persistent pending state. Confirm the
  neighbour keeps its policy. In `auto`, move a fullscreen client between
  heads with `behavior.vrr_enabled` enabled. Compare the panel's live
  refresh indicator under variable load. A property read establishes
  driver state only. `min_refresh_hz` and `max_refresh_hz` reflect JWM
  configuration. See [VRR control](wayland/frame-pacing.md#per-output-vrr-control).
* On a fixed-rate head an explicit `on` should fail and leave the policy
  unchanged. If the panel has an Adaptive Sync switch, change it, trigger
  a hotplug reprobe or VT return, and check `vrr.supported` again even
  when the mode list stays identical. A dark or suspended output must
  drop out of the active VRR indication. If the connector loses VRR
  capability while its CRTC still reports enabled, check that the stale
  bit alone does not let a 59.94 Hz head run ahead of a 60 Hz peer.
* If the driver rejects a VRR transition, keep motion on another output
  and compare its completed flips before and after the refusal. The
  rejected head must keep its last confirmed setting or report the
  failed observation. Check for a retry limited to the affected head.

For [HDR](hdr.md), start JWM with `JWM_COLOR_MANAGEMENT_ADVANCED=1`.
Enable `color_management_render_path`, `scene_linear_compositing` and
`kms_color_pipeline_offload` under `[behavior]`. Use non-overlapping
outputs at unit scale with normal transforms and non-negative origins.

```sh
jwm-tool msg get_hdr_status
jwm-tool msg set_hdr_metadata --args '{"output":"DP-1","enabled":true}'
jwm-tool msg set_hdr_metadata --args '{"output":"DP-1","enabled":false}'
```

* Enable HDR on a capable render-card connector while the other head
  stays SDR. Check the panel's signal menu and the matching
  `delivery[].last_success` after a new flip. Expect
  `hdr_metadata_active=true`, `colorspace_signal=bt2020_rgb` and
  `target_transfer_function` of `st2084_pq` or `hlg`. Verify the SDR
  neighbour and the withdrawn signal show `default_sdr`, `srgb` and
  inactive metadata.
* Repeat on a secondary output with a confirmed `prime` framebuffer in
  `XR30` or `AR30`. Check both the connector's metadata and the display's
  signal menu after a flip. Repeat across a mode change, power cycle and
  VT handoff, checking that stale framebuffer observations disappear
  before the new signal is confirmed. Repeat with a 10-bit `cpu_copy`
  framebuffer on a card that rejects PRIME import. Check a 1,024-level
  test pattern at the receiving framebuffer and record any return to
  `prime` when switching modes. An 8-bit path or an incomplete copy
  cannot establish the required 10-bit chain. Check for
  `scanout_chain_cross_device` on that output and confirm that a sibling
  output keeps its own color state.
* Toggle VRR while HDR is active and compare both observations again.
  Then leave VRR on and switch HDR off and on. After each color flip,
  compare the same CRTC's `VRR_ENABLED` to JWM and wlr-randr. If the
  driver silently clears VRR, check that JWM reports a mismatch. If the
  driver refuses a toggle, verify the HDR metadata and pixel values
  survive rollback. On a test driver that also refuses the initial
  rollback test, verify that only the affected CRTC retries. Recheck
  `VRR_ENABLED` and the 10-bit PRIME path after the next successful flip.
  Record any driver refusal or fallback. Use described PQ or HLG test
  patterns to check highlights and diffuse white. A screenshot uses the
  sRGB capture path. Quantitative luminance or colour accuracy claims
  require a calibrated meter.

### VT handoff with a removable GPU

1. Record the original VT, timing snapshot and `jwm-tool msg get_inputs`.
   Switch away as in row 6. From the same user's session, if IPC remains
   available, check `jwm-tool msg get_gesture` for
   `data.runtime.state=suspended`, `session_active=false` and
   `operational=false`. The inactive colour rows should have
   `participating=false` and `last_success=null`.
2. On a system designed for live GPU removal, safely disconnect the
   secondary eGPU using its supported procedure. Leave the render GPU
   attached. Record which DRM card disappeared. Unplugging a display
   cable alone covers connector hotplug. Skip GPU removal on fixed
   internal cards.
3. Return to the original VT. Confirm the missing head leaves the desktop,
   the remaining heads have a new `session_started_ns` and fresh
   `output_generation` values, and a new pointer motion produces a flip.
   Check `get_inputs` for `data.runtime.active=true` and compare
   `data.runtime.devices[].identifier` for devices that stayed connected.
   Test the first click and drag.
   Repeat while locked and verify that the first visible frame protects
   the desktop.
4. Reconnect the secondary GPU and confirm its current modes, placement
   and colour state after a fresh presentation. Repeat with a different
   panel on a reused connector if possible. The replacement must start
   in SDR without inheriting the previous panel's VRR override.

The [virtual KMS fixtures](wayland/virtual-kms.md) exercise timing
accounting, VT transitions, fixed-rate SDR and secondary driver unbind
and rebind. The [PRIME fixture](wayland/virtual-kms.md#cross-device-prime-scanout)
checks an active imported XR24 framebuffer. The
[three-card fixture](wayland/virtual-kms.md#three-simultaneous-scanout-paths)
checks local, copy and PRIME paths together across a mode change and
middle-card removal. Registering an XR30 framebuffer
on a virtual driver can succeed even when no primary plane accepts that
format. Physical GPU removal, 10-bit scanout, panel signalling and variable
scanout intervals need separate evidence.

## Perf contract

On each machine that will be cited in release notes:

```bash
jwm-tool perf record --out perf/baselines/<label>.json
jwm-tool perf compare perf/baselines/<label>.json <second-recording>.json
```

Skips must carry reasons. A release that cites performance claims without a
labeled baseline is incomplete.

## Release readiness sign-off

- [ ] Repository **Settings → General → Releases → Enable release immutability**
      (administrator; cannot be set by workflow).
- [ ] Hardware matrix above completed for ≥2 GPU vendors.
- [ ] Doctor gate documented in the changelog.
- [ ] Maintainer checklist in [release-process](release-process.md) finished.
- [ ] Tag `jwm-v<semver>` pushed; assets, checksums, and provenance inspected.

Until these boxes are checked, JWM remains a development build even if the
packaging automation succeeds.

## Version-bound candidate evidence

Use the actual runner log, executable and dependencies for each case. Passing
results need all three; `fail` and `skip` need an explicit reason.

```sh
python3 scripts/acceptance_evidence.py record \
  --case login-upgrade --status pass --level physical --backend x11rb \
  --binary /path/to/tested/jwm --config /path/to/test/config.toml \
  --dependency src --dependency crates/shared_structures/src \
  --evidence /path/to/isolated-login-run.json \
  --hardware /path/to/actual-hardware.json --output /path/to/candidate/login.json
python3 scripts/acceptance_evidence.py audit /path/to/candidate/*.json
python3 scripts/acceptance_evidence.py release /path/to/candidate/*.json
```

Hardware JSON records `gpu_vendor` (`intel`, `amd`, or `nvidia`), `driver`,
`outputs` with actual modes/scale/refresh/topology and `software_renderer`.
A `daily-soak` record also needs timezone-qualified `soak_started_at` and
`soak_ended_at`; a future end date or a duration below seven days fails the gate.
The release gate additionally requires current physical `login-upgrade`,
`bad-binary`, `rollback`, `crash-recovery` and `active-exit` evidence and two GPU
vendors. Isolated Xvfb/Sway/offscreen GLES passes remain useful evidence, but do
not satisfy these physical gates. Source dependency additions/deletions, changed
executable/config/log hashes or missing files invalidate a current claim while
preserving its historical status. Review the runner's scope and result as well:
a log or a user-supplied hardware description is not independent attestation.

Explicit user waivers can be recorded with
`release --waive second_gpu_vendor --waive seven_day_soak --waiver-reason '…'`.
The report then distinguishes `candidate_ready` from `hardware_certified` and
keeps all unmet gates and the authorization reason. A waiver never converts a
missing hardware result into a pass and does not waive unrelated failures.
