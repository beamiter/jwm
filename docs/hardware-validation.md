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

For row 10, move a fullscreen client between outputs. Compare each head's
`outputs[].vrr.current_enabled` in `jwm-tool wayland-status --json` with
the CRTC's `VRR_ENABLED` after a matching flip. Check that a powered-off
head and a suspended VT cannot keep VRR active in the HUD. On a suitable
[HDR display](hdr.md), request HDR on one output and keep another in SDR.
Compare `color_delivery.outputs[].last_success` with the display signal
before and after switching VT. Check that a replacement panel starts in SDR.
Record a missing VRR or HDR capability as skipped for that part of the test.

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
