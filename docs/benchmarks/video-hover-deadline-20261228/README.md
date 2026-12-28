# Video hover deadline — stage benchmark (2026-12-28)

Baseline: edacc7a74d4a0dc5e65ba786fd8195fc84ef7bbe. The old admission path checks the 120 ms debounce on each 40 ms periodic tick. The candidate keeps precisely the same eligibility check and schedules one cancellable GLib deadline per changed quantized target. Periodic source/range checks, transient retries, validation, request epoch and worker protocol remain in place. Clearing, replacement, leaving, shutdown and drop cancel pending admission. Same-bucket motion does not rearm.

This benchmark exercises the production deadline helper and actual GLib timeouts with a stage-only admission predicate. No GTK window is created; no media pixels or input-to-display latency are measured by the benchmark. Actual worker regressions are separate below.

Rust 1.92.0, locked debug test binary SHA256 `cecfcd5ba6d9da8fb6da41235304c1741be4890605f50163019a18019dd511ec`, AMD EPYC 9V74 CPU 0, private Debian trixie GTK4 4.18.6 / GLib 2.84.4 / GStreamer 1.26.2 development dependencies. Two runs: first overlapped Clippy compilation; second after compilation (initial seconds may overlap completion of worker regression). Each run includes 14 alternating AB/BA pairs per phase (3/12/21/30/37 ms), plus 6 AA control pairs per phase. First two repetitions in each experiment excluded from summaries; all 200 raw pairs retained. P95 nearest rank, P50 median; every measured arm admits no earlier than 120 ms. No clock or benchmark-only mode is added to production.

| Run | Arm | Input phase (ms) | n | Baseline/A P50 / P95 ms | Candidate/B P50 / P95 ms | Second faster |
|---|---|---:|---:|---:|---:|---:|
| build-overlap | AB | all | 60 | 139.412 / 158.099 | 120.167 / 122.081 | 60 |
| build-overlap | AB | 3 | 12 | 157.547 / 162.660 | 120.157 / 122.967 | 12 |
| build-overlap | AB | 12 | 12 | 148.587 / 153.898 | 120.169 / 137.370 | 12 |
| build-overlap | AB | 21 | 12 | 139.507 / 151.412 | 120.155 / 122.081 | 12 |
| build-overlap | AB | 30 | 12 | 130.704 / 181.326 | 120.314 / 123.574 | 12 |
| build-overlap | AB | 37 | 12 | 123.537 / 126.279 | 120.164 / 120.551 | 12 |
| build-overlap | AA | all | 20 | 139.747 / 159.004 | 138.675 / 157.660 | 10 |
| build-overlap | AA | 3 | 4 | 158.207 / 159.025 | 157.596 / 160.101 | 1 |
| build-overlap | AA | 12 | 4 | 148.410 / 149.161 | 148.965 / 152.685 | 0 |
| build-overlap | AA | 21 | 4 | 139.747 / 140.731 | 138.675 / 149.520 | 3 |
| build-overlap | AA | 30 | 4 | 130.773 / 135.329 | 130.718 / 131.221 | 2 |
| build-overlap | AA | 37 | 4 | 126.166 / 129.966 | 123.428 / 123.633 | 4 |
| after-build | AB | all | 60 | 140.165 / 159.142 | 120.177 / 122.470 | 60 |
| after-build | AB | 3 | 12 | 157.545 / 160.173 | 120.157 / 122.500 | 12 |
| after-build | AB | 12 | 12 | 148.965 / 162.083 | 120.168 / 120.719 | 12 |
| after-build | AB | 21 | 12 | 139.986 / 152.694 | 120.174 / 134.149 | 12 |
| after-build | AB | 30 | 12 | 130.677 / 159.142 | 120.667 / 124.604 | 12 |
| after-build | AB | 37 | 12 | 123.728 / 127.613 | 120.237 / 121.660 | 12 |
| after-build | AA | all | 20 | 139.647 / 157.821 | 139.536 / 157.578 | 8 |
| after-build | AA | 3 | 4 | 157.679 / 160.899 | 157.568 / 157.599 | 2 |
| after-build | AA | 12 | 4 | 149.116 / 153.287 | 149.056 / 152.011 | 2 |
| after-build | AA | 21 | 4 | 139.647 / 140.440 | 140.317 / 141.319 | 1 |
| after-build | AA | 30 | 4 | 130.507 / 132.085 | 130.685 / 131.654 | 1 |
| after-build | AA | 37 | 4 | 123.776 / 125.657 | 123.675 / 124.546 | 2 |

## Validation

* Actual Rust 1.92 locked library 15/15, binary 11/11 (four ignored display/benchmark tests), explicit stage benchmark twice. The new main-loop test proves replacement, rearm after expiry, explicit cancellation and drop; the same default-context test mutex prevents cross-test acquisition races with seek dispatch.
* Existing real GStreamer/FFmpeg thumbnail worker regressions 2/2: 14/14 exact cached/fresh pixel buffers and explicit validation hits; correct red/blue frames, source replacement, latest request, pinned executable and retirement checks. These are worker-level, not GTK UI latency.
* Strict all-target Clippy and rustfmt passed. YAML and embedded Bash/Python syntax checked.
* Native paired workflow compares the pinned baseline with the candidate using the existing strict X11 driver, continuous motion, stationary and revisit, exact pixels, playback/rate/metadata, source/executable replacement, one-child and clean Quit gates. It reports observed timings including observer cost. Native results pending at publication; no physical-device claim.
