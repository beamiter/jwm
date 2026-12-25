# Frame-associated output color transitions

JWM maintains a narrow Smithay extension for native DRM color transitions:

* `FrameProperty` permits only the owning CRTC's DEGAMMA_LUT, CTM and GAMMA_LUT, and the owning connectors' Colorspace and HDR_OUTPUT_METADATA. Plane framebuffer/routing and modeset properties remain Smithay-owned.
* `DrmOutput::prepare_color_transition` forces a full repaint before rendering pixels in a new output domain. `queue_frame_with_properties` rejects nonempty properties on partial or empty frames.
* The property vector belongs to the specific queued framebuffer. Smithay builds one complete atomic request containing both FB_ID and these color properties, tests a clone, then submits the original. Test or real submission failure never publishes the new state or transfers old mode-blob ownership. Later frames cannot inherit the failed vector.
* JWM stages the target handles, generation and effective HDR profile. The queued framebuffer carries its own copy of the profile, including PQ/HLG, peak and minimum luminance and MaxFALL. A reprobe cannot change the profile of a pending frame. JWM compares the 32-byte CTA payload to avoid allocating a new blob for an unchanged signal.
* The flip must match the submission ID, output generation and queue time boundary. A confirmed frame publishes its profile even if a newer generation is pending. A later frame can change mastering metadata alone and still notify colour management clients. A stale event, cancelled submission or uncertain completion cannot publish a new profile.
* Replaced blob IDs stay owned until the newest desired generation presents. An accepted older framebuffer updates observed state but leaves the newer target retry/full repaint armed and retains all replaced IDs. JWM allows only one pending framebuffer per output, so that receipt also retires older frame references. Cancellation, missing timestamp and queue failure retain the IDs. The total current plus retired plus newly allocated IDs is capped at 64 per output; reaching the budget rejects new allocations while an allocation-free neutral clear remains possible. Teardown releases retained IDs after resetting hardware state.
* Stable output generations submit an empty property vector and retain Smithay's ordinary page-flip path. Color transitions may require a blocking modeset. The [optional async path](frame-pacing.md) requires a stable, immediate primary replacement and never carries frame properties.
* Gamma-control takeover waits for the frame-associated CTM/LUT teardown to present before writing its client ramp. Subsequent frames leave that client-owned gamma stage alone.

Annotations and the screenshot toolbar draw into the common-linear scene before final delivery and canonical sRGB capture. Recording region, REC/MIC and capture-status cues draw after capture into FP16 scratch storage, followed by local output delivery. The persistent linear scene is restored so a later partial capture cannot inherit a previous local-only cue. Lock/editor visibility rules are retained.

## Software validation

`cargo test --manifest-path vendor/smithay/Cargo.toml --lib --no-default-features --features backend_drm frame_color_request_tests` uses the production atomic request executor with a recorder and injected test/real failures.

JWM's `frame_color_transaction_tests` cover profile replacement, fallback peak luminance, publication ordering, stalled-presentation resource bounds and staging/queue contracts. The colour management tests also check per-output isolation and client feedback when only mastering metadata changes. `wayland_hdr_editor_chrome_and_local_cues_preserve_capture_pixels` renders actual GLES pixels for software output-region conversion and hardware-OETF preparation; it checks annotation shapes/strokes/text, toolbar, canonical capture exclusion, and clean persistent FP16 storage. These checks do not certify physical HDR displays or kernel driver acceptance.
