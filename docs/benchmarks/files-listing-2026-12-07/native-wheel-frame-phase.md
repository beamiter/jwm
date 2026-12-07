# Nested JWM wheel: observed frame phase

This is a diagnostic result, not a runtime change or proof of physical touchpad latency. It extends [the Winit boundary measurement](native-wheel-winit-boundary.md) with a direct CLOCK_MONOTONIC stamp at the Winit axis callback and receipts for the surrounding compositor dispatch and sleep boundaries.

## Fixture and evidence

- [Native workflow](https://github.com/beamiter/jwm/actions/runs/47875584427/attempts/2), [job log](https://github.com/beamiter/jwm/actions/runs/47875584427/job/146841096469), artifact ID 16089298990; archive SHA-256 a9b4ae5236282dc07f930c7252eedd4745638ae0f833bfc7ae8eb45571ba7638.
- Diagnostic [PR #577](https://github.com/beamiter/jwm/pull/577), closed unmerged. Exact synthetic checkout 1b97661b3cd5f7738bb4d1b0b6016a6a5f559165, tree 1761b98c4498b4400e0ebd033e7ac86f92e55815. Private Xvfb, nested JWM, GTK 4.14.5, 4 CPUs, Linux 7.0.0-1020-azure. Polling, policy, render and sleep order were unchanged.
- 32 ABBA size pairs, 64 fresh GTK client blocks, 12 detents per block, and 6 detents for each of the same one-shot XTest command and warmed persistent XTest helper. The warmed helper captures the return from XSync on its own X11 connection.
- 768 exact wheel movements (+93 px each) and matched wrapped millisecond stamps, direct callback clocks, GTK timings and paint observations. All 64 exact focus, quiet-no-input and first/full-paint controls passed. The 3,522 archived receipts match the hosted job text; its 3,456-line test/compositor projection matches the raw session log byte-for-byte. The separate analyzer reproduced the archived JSON exactly.

## Results

Times below are P50/P95 of **32 within-block medians** per size and arm, in milliseconds. Each block has six detents per arm.

| Entries | Arm | Request → direct callback | Dispatch entry → callback | Callback → GTK | Request → paint |
|---|---|---:|---:|---:|---:|
| 100K | One-shot | 14.230 / 14.986 | 0.052 / 0.071 | 0.548 / 0.859 | 29.216 / 29.829 |
| 100K | Warmed | 14.275 / 14.989 | 0.056 / 0.072 | 0.817 / 1.042 | 29.433 / 29.990 |
| 1M | One-shot | 14.219 / 15.006 | 0.053 / 0.079 | 0.576 / 1.016 | 29.110 / 29.894 |
| 1M | Warmed | 13.946 / 14.975 | 0.053 / 0.075 | 0.663 / 0.950 | 29.233 / 29.894 |

In the warmed arm, XSync returned during the previous compositor sleep in **187/192** detents at each size (374/384 total). Excluding the first detent of each block gives **175/176** at 100K and **176/176** at 1M. Warmed median XSync-return → callback was 14.086 ms at 100K and 13.764 ms at 1M. Median paired end-to-end difference (warmed minus one-shot) was only +0.283 ms / +0.035 ms. The [block medians](winit-frame-phase-block-medians.csv) retain both complete and first-detent-excluded rows.

## Interpretation and next test

The helper completed XSync while the nested compositor was sleeping for almost all warmed observations, and direct callback time was close to the next observed dispatch entry. Waiting for nested input service is a plausible target in this fixture. XSync is a server acknowledgement on a separate connection and is not proof of when a particular Winit event became readable; observation alone cannot attribute the entire interval to sleep or predict a product gain. This also does not remove the remaining GTK-to-paint time.

Use the same fixture to compare unchanged cadence against a bounded, opt-in earlier input-service opportunity with the same render deadline and at most one extra nonblocking dispatch per frame. Require a lower paired end-to-end P95 (not only an earlier callback), exact wheel/keyboard/focus/terminal behavior, no extra renders, and measured idle and sustained active CPU costs. Keep the diagnostic out of the default path until those checks pass; physical-device and DRM results remain separate.
