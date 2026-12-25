# HDR and colour delivery

JWM's Wayland/KMS backend composites in a normalized linear-sRGB working
space and converts to each output's own profile at the end of the frame. HDR
signalling — telling a display, through the kernel's `Colorspace` and
`HDR_OUTPUT_METADATA` connector properties, that it is receiving PQ or HLG in BT.2020 —
is the last step of that pipeline and the one with the sharpest failure mode:
signalling HDR over a frame the compositor encoded as sRGB is a whole-screen
colorimetric error, not a subtle one.

So it is off unless asked for, refused when it cannot be honoured, and
withdrawn the instant the frame stops qualifying.

## Asking for it

```sh
jwm-tool msg set_hdr_metadata --args '{"output": "HDMI-A-1", "enabled": true}'
jwm-tool msg set_hdr_metadata --args '{"output": "HDMI-A-1", "enabled": false}'
```

`enabled: true` latches *intent* on that output. It does not commit anything
by itself: the actual `Colorspace` + `HDR_OUTPUT_METADATA` request is made,
and unmade, by the per-frame reconciliation, because every precondition below
can change without a modeset.

The command fails immediately only when the refusal is one that waiting
cannot fix — an SDR panel, an incomplete scanout chain, a switch that is off.
A refusal that is merely momentary (a toast on screen right now) does not
fail the request; the latch is exactly what carries it across.

Start the compositor with `JWM_COLOR_MANAGEMENT_ADVANCED=1`. Enable
`kms_color_pipeline_offload` and the scene-linear render path in the
configuration. These settings allow JWM to honour an explicit request.
An EDID probe alone never enables HDR. The separate `hdr_enabled` setting
controls post-processing.

## Why it might not be on

Each output reports the first reason it has, in a fixed order — hardware,
then configuration, then participation, then this frame's content. Everything
above `output_not_participating` fails the enable command and normally
clears any previous request. The exception is a 10-bit secondary output
waiting for its first frame after a reset, as described below. Everything from
`output_not_participating` down is momentary, and the latch carries the
request across it. Participation sits on the boundary deliberately: testing it
first (as it was before) let a soft-disabled SDR panel latch a request nothing
could ever honour, answer `Ok` to `set_hdr_metadata`, and count towards
`hdr_signalling_enable_available`.

| Reason | Meaning |
| --- | --- |
| `scanout_chain_*` | A secondary output needs a verified 10-bit PRIME import or a completed copy preserving all 10 bits per colour channel. Without that evidence it reports `scanout_chain_cross_device`. On both cards JWM then checks framebuffer depth, primary plane format, CRTC colour stages, BT.2020 connector colour space and HDR metadata support in that order. The first missing link determines the reason. |
| `edid_lacks_hdr_profile` | The panel's EDID advertises neither PQ nor HLG, so there is no CTA-861.3 blob that would describe it. |
| `connector_commit_rejected` | The driver rejected the HDR assertion. JWM drops the request and needs a fresh enable to retry. A temporary loss of DRM master or a busy CRTC leaves the request pending. If a combined VRR and colour change fails, JWM first tries to restore the previous VRR setting and retry the colour change. |
| `advanced_color_management_disabled` | Clients are being told this output is exact sRGB. |
| `color_pipeline_offload_disabled` | `kms_color_pipeline_offload` or the scene-linear render path is off. |
| `software_region_topology_unsupported` | Some participating output is scaled, rotated, or placed at a negative origin. The single global framebuffer has no per-output scale or transform stage, so the region planner rejects the *whole* layout — and with it the software route HDR needs. Set **every participating output**, including SDR neighbors, to scale `1.0`, normal transform and non-negative layout coordinates. Equal fractional scales are not enough. Then request HDR again: fixing the layout does not re-arm an intent dropped by the permanent refusal. |
| `output_not_participating` | DPMS off, or soft-disabled through wlr-output-management. |
| `scene_linear_target_inactive` | No FP16 common-linear target; the frame is composed in encoded sRGB. |
| `linear_tail_unsafe` | Something in the frame tail — a toast, a session lock, an unimportable cursor tree — is assembled outside the common-linear pass, so the frame falls back to exact sRGB. |
| `legacy_gamma_override_active` | A `zwlr-gamma-control` client owns this CRTC's ramp. |
| `color_delivery_blocked` | KMS colour state is unresolved and presentation is being held. |
| `overlapping_output_profile_conflict` | This output is mirrored onto another. Giving one of two cloned outputs a different transfer function makes the region plan fail, which would withdraw the signal the next frame and re-assert it the frame after — forever. |
| `hardware_lut_route_clips_hdr_headroom` | See below. |
| `no_software_delivery_region` | No software delivery region covers this output this frame, so nothing applies its transfer function. A layout the planner can *never* cover reports `software_region_topology_unsupported` above instead. |

```sh
jwm-tool wayland-status --json | jq '.wayland_status.color_management.session_policy.hdr_enable_refusals'
```

### HDR on a secondary GPU

Use the exact output name from `jwm-tool wayland-status --json`, including
the card prefix. Check the output's `scanout_buffer_path` under
`wayland_status.presentation_timing.outputs`. Both `prime` and `cpu_copy`
can carry 8-bit SDR. JWM requires evidence for the 10-bit framebuffer on that
specific CRTC, even if a different output on the card already uses HDR.
The first proof comes from the compositor swapchain. An SDR client on a
secondary GPU must return to composition to establish 10-bit storage.
After an HDR property change, check the new VRR readback on that same
CRTC as well.
When the primary plane takes an opaque XRGB view of an ARGB allocation,
JWM checks the framebuffer format that the plane actually receives.

On the `cpu_copy` path the receiving framebuffer must have a linear or
implicit modifier. The copy must finish with all packed pixel words intact
and the channel order preserved. An allocated buffer alone proves nothing.
JWM checks storage and signalling again before staging HDR metadata.
Use `scanout_fourcc` to distinguish XR30 or AR30 from XR24 or AR24, then
confirm HDR in the output's latest colour delivery after a new frame presents.

Waking a display, switching VTs or changing mode can invalidate the current
framebuffer. An existing HDR request on a 10-bit secondary output survives
that gap. The first new frame uses SDR. Once that frame presents, JWM
rechecks the transfer path and the rest of the chain. A fresh enable
command during the gap still receives `scanout_chain_cross_device`.
An 8-bit fallback or incompatible framebuffer clears the request.

### Fullscreen PQ direct scanout on a secondary GPU

Start the compositor with `JWM_DMABUF=1` and enable the colour management
protocol with `JWM_ENABLE_COLOR_MANAGEMENT=1` or
`behavior.wayland_enable_color_management`. Once HDR is presenting,
a native Wayland client can attach the output's
current image description to its surface with perceptual intent. Commit
the description together with an opaque, unscaled, uncropped XR30
DMA-BUF covering that output. An AR30 client must declare the entire
surface opaque and the receiving GPU must register an XR30 framebuffer.
Enable both `fullscreen_unredirect` and `direct_scanout_enabled`.
The submitted profile must match
PQ, BT.2020, reference white, luminance range, mastering display and
content limits. An XR30 pixel format alone cannot establish any of these.

JWM limits this path to a single visible fullscreen root on one head.
Only that head can use the matched profile's declared peak for the
software delivery plan. A cursor crossing the head, a privacy indicator,
dimming, capture, unresolved VRR changes or a required colour conversion
keeps the output on the compositor path. A refused primary plane also
requires a composited frame before another attempt.

Check `wayland_status.color_delivery.outputs[].last_success` on the
secondary output. A presented client frame reports `direct_scanout`,
`client_buffer`, `st2084_pq`, `bt2020` and active HDR metadata.
The corresponding timing entry should show `prime` and `XR30`.
Removing the image description returns the surface to composition.
Check `outputs[].vrr` for confirmed Adaptive Sync on the same output.

### An HDR request steers the delivery route

When every participating CRTC owns the gamut matrix and OETF (the
`kms_ctm_gamma_lut` route), the compositor writes working-linear values into
an RGB10_A2 or RGBA8 output framebuffer. Those are unorm formats, so
everything above reference white is clipped *before* the CRTC's GAMMA_LUT
sees it — and content above reference white is precisely what HDR exists for.
The LUT is also keyed by transfer function alone, so no peak-dependent
tone-map can be baked into it.

The software route applies the OETF in the encode shader *before* that write,
so PQ-encoded values land inside [0,1] with their headroom intact. HDR
therefore requires a valid `software_per_output_regions` plan, even when
a matching PQ client can supply the encoded pixels directly. While any
participating output has an HDR request, the CRTC pair is suppressed for
the whole delivery group (the pair is all-or-nothing). That is the visible
cost of enabling HDR — and it is not optional, because the hardware pair is
preferred wherever the CRTC has the stages, so without the steering an enable
would be refused forever on exactly the hardware capable of HDR.

On an idle desktop the first SDR flip on the software route schedules one
new composition to check the request. No pointer motion or new client frame
is needed. If overlapping SDR outputs acquire conflicting tone maps, the
shared software plan can fail even for a separate HDR display. JWM holds
the previous frame until it can withdraw the HDR signal with the SDR
replacement. The request survives and can resume once the regions agree.

`hardware_lut_route_clips_hdr_headroom` therefore stays as a backstop rather
than the normal answer. Removing the trade-off entirely needs an FP16 scanout
framebuffer and a wider LUT key.

## Per-output luminance

The software encoder takes each panel's peak from the HDR profile staged
for that frame. Two displays showing the same scene can have different
highlight curves. A change to the peak alone invalidates the old region
plan, even when the transfer function and gamut matrix stay the same.

The compositor uses 203 cd/m² as diffuse white. If the source range
exceeds the panel's range, a smooth shoulder compresses highlights above
white. It maps the source peak to the panel peak and scales all three
linear RGB channels together to preserve in-gamut colour ratios. A panel
below 203 cd/m² clips at its own peak and advertises that lower reference
white. The SDR fallback and canonical sRGB capture keep their existing
conversion.

* **PQ** uses an absolute scale. A 600 cd/m² panel receives 600 cd/m² at
  its peak, about 0.696 of the ST 2084 signal range. Reference white
  remains about 0.581. The effective PQ profile is bounded at 10,000 cd/m².
* **HLG** is display-relative. JWM converts described input to display
  light using the nominal BT.2100 system gamma of 1.2 at 1,000 cd/m².
  A neutral signal of 0.75 corresponds to about 203 cd/m². At delivery,
  the encoder applies the inverse display transform using BT.2020
  luminance and the destination peak. The system gamma calculation
  uses the 400–2,000 cd/m² interval and holds the nearest endpoint
  outside that range.

If neither the EDID nor the configured fallback specifies a positive peak,
the connector retains its unknown luminance. The software encoder uses
the nominal scale for that transfer, 10,000 cd/m² for PQ or 1,000 cd/m²
for HLG.

## Withdrawal is automatic

Every frame reconciles the latched request against that frame's evidence.
Migrated JWM chrome, including annotations, the screenshot toolbar and
recording cues, no longer forces an encoded fallback. A remaining unsupported
scene or external element can still require withdrawal. The request is intent;
`hdr_metadata_active` is a confirmed presentation fact.

An assert or withdrawal stages the complete target color chain without
changing current scanout. Smithay associates it with the matching newly
rendered framebuffer: FB_ID, CRTC stages, Colorspace and HDR_OUTPUT_METADATA
share one TEST_ONLY request and the identical real atomic request. A failed
probe or real submission retains the previous framebuffer/color pairing.

Each output keeps the effective HDR profile with its framebuffer. When only
the EDID's HDR capabilities change, JWM keeps the existing output, its pending
frame and the user's request. A change to PQ/HLG, mastering luminance or
MaxFALL stages fresh connector metadata even while HDR stays enabled.
If the EDID omits peak luminance, the connector and client description share
the configured `hdr_peak_nits` rounded to whole nits. An unspecified MaxFALL
remains unknown. If staging a replacement fails, JWM stages an SDR withdrawal
and holds presentation if it cannot safely withdraw the old signal.

The flip must match the output generation and queued submission, with a
timestamp at or after queueing. Its framebuffer determines which profile
clients see, even if a newer target is pending. Surfaces on that output
receive `wp_color_management_surface_feedback_v1.preferred_changed` when their
preference changes. Bound output objects receive `image_description_changed`.
A later target stays pending until its own flip. Replaced blob IDs remain
owned until that latest generation presents, with a budget of 64 IDs per
output across current, retired and newly allocated blobs.

A permanent refusal drops the request instead of paying for an HDR software
route that cannot be delivered. Transient DRM ownership/resource errors retain
the request for retry. Dark outputs may drop their public active claim while
retaining connector state; the next participating framebuffer carries the
complete desired state, so no differently encoded framebuffer is presented
under inherited HDR properties. DPMS writes remain ordered before dark-output
teardown; a failed blank never strips the visible framebuffer's color chain.

On a VT switch JWM suspends submissions and clears its active HDR claim.
When the session returns, it resets inherited colour properties and checks
the saved request against the current panel and frame. Surviving heads
retain their requests during connector hotplug. A full KMS rebuild can
restore HDR and VRR requests only for outputs with the same identifier and
panel identity. A different monitor on a reused connector starts in SDR.

## What the reports mean

```sh
jwm-tool msg get_hdr_status
jwm-tool wayland-status --json | jq '.wayland_status | .color_delivery, .render_decisions.hdr'
```

Use `color_delivery.outputs[].last_success` to verify presentation. The
latest EDID describes capabilities and can change before the next frame.
A failed commit preserves the previous success on a live head. During a VT
pause, DPMS off or soft disable, `participating` is false and `last_success`
is null. A reactivated output needs a fresh confirmed frame.

- `color_management.session_policy.hdr_active` — whether any output presented
  with HDR metadata.
- `…delivery_capabilities.hdr_signalling_enable_available` — whether the
  enable *command* would be accepted on at least one output. Not "nothing is
  refusing right now": a refusal the request latch carries across (a toast, a
  route change) does not fail the command, and reading one as unavailable
  would hide the feature on the hardware that supports it. An empty
  `hdr_enable_refusals` array means the backend has no gate of its own (X11,
  headless), which is **not** an availability claim.
- Per-output `color_policy.selected_transfer_function` and
  `selected_primaries` use the confirmed HDR frame on an active output,
  with sRGB as the safe default. The `capability_*` fields reflect the
  latest probe when advanced colour management is enabled. For example,
  a PQ frame can still be visible while the next target is HLG.
- `colorspace_signal` — `bt2020_rgb` while signalling, `default_sdr`
  otherwise. Both properties move in one request, so these cannot disagree.

## Limitations

- **Entering or leaving HDR may be a blocking modeset.** The frame-associated
  transition is tested and submitted with ALLOW_MODESET because some drivers
  require it for connector signaling. Stable color generations use an empty
  property vector and keep Smithay's ordinary page-flip path. A permanent
  combined-request rejection falls back to software/SDR policy; transient
  device errors remain retryable.
- **Not verified against a real HDR display.** Recorder fault tests establish
  request association and failure boundaries; surfaceless GLES pixel tests
  establish the software color/capture behavior. They do not certify a panel's
  interpretation of CTA-861.3 metadata or driver support for a physical chain.
- The GLES test `hdr_desktop_slice_preserves_all_1024_codes_on_the_second_head`
  checks the final draw from a 10-bit desktop texture into a 10-bit target at
  a nonzero layout origin. It exercises all 1024 codes per RGB channel.
  It does not exercise kernel PRIME import or connector signalling.
- The [optional asynchronous flip path](wayland/frame-pacing.md) requires
  a stable direct primary. Secondary HDR uses synchronized flips, including
  direct client frames.
- The source peak is estimated from the transfer functions of visible
  windows on each output. For a single matching fullscreen PQ source,
  JWM can use the profile's declared MaxCLL. JWM does not measure
  individual pixel peaks, ambient light or the display's own dynamic tone mapping. These curves
  cannot replace calibration of a physical display.
- The local-only capture cues use an FP16 scratch copy and a second output
  delivery after capture. This preserves capture exclusion and keeps the
  persistent linear scene clean, at the cost of one extra copy/conversion on
  frames showing those cues.
- Non-D65 white points are Bradford-adapted, but there is no full chromatic
  adaptation transform selection.
- The scene-linear path requires composition except for the
  [matching fullscreen PQ case](#fullscreen-pq-direct-scanout-on-a-secondary-gpu)
  on a secondary GPU.
- The frame-tail verdict is frame-global: a cursor that fails to import on
  one output demotes the frame, and therefore every output's HDR signal.

## Where it lives

- `src/backend/udev_kms.rs` — `hdr_enable_refusal` (the policy),
  `hdr_profile_action` and `hdr_withdrawal_reaches_connector` (the control
  loop), `hdr_scanout_chain_gap` (the 10-bit chain),
  `set_hdr_metadata_for_output` (staging), `frame_color_properties` (frame snapshot),
  `on_vblank` (confirmed publication),
  `carry_latched_intents` (surviving a rebuild).
- `src/backend/wayland_udev/color_management.rs` —
  `publish_output_hdr_profile` and
  `ColorManagerState::on_output_description_changed` publish the confirmed
  profile to clients.
- `src/backend/hdr_metadata.rs` — the CTA-861.3 static metadata blob.
- `src/backend/edid.rs`, `src/backend/color_policy.rs` — EDID HDR capabilities
  and the image description they imply.
- `src/backend/wayland_udev/color_pipeline.rs` — transfer functions, gamut
  matrices, tone-map policy, the delivery LUT.
- `src/jwm/ipc_handler.rs` — `get_hdr_status`, the colour session policy, and
  the render decisions.

## Related surfaces

- [compatibility.md](compatibility.md) — VRR, tearing, and the per-output
  presentation policy.
- [performance.md](performance.md) — direct scanout and the frame loop.

`jwm-tool health` prints compact `hdr` for hdr operators.

See [the maintained Smithay frame transaction extension](wayland/HDR_FRAME_TRANSACTIONS.md)
for API ownership, generation, resource bounds and software validation details.
