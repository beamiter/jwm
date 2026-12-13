# Native Files wheel: paired control for GTK phase observation

This experiment asks whether enabling the diagnostic's phase hooks noticeably changes the scroll timings being recorded. It is not a scroll optimization or a physical-display measurement. Both modes used the same installed test executable, nested JWM compositor, software renderer, input command and warmed fixture. Each mode started a fresh Files window. Two fixture sizes (100K and 1M entries) each had 32 pairs of 12 wheel steps per mode, balanced by order. The hooks recorded vertical adjustment, before-paint and paint stages in the enabled mode. Both modes used the same unchanged definitions of the request, GTK input and after-paint endpoints.

The [passing diagnostic run](https://github.com/beamiter/jwm/actions/runs/47925924497) used checkout `63e00086027d8293aec0c219ca178c24b43e5ead`, tree `0e775162ec64e30737a1a262d8a6e73c55b1b6c0`, GTK 4.14.5 and a four-CPU runner. All 1,536 inputs moved the correct list by 93 px. There were 768 GTK stage receipts in enabled blocks and none in disabled blocks; 3,072 relevant raw lines matched the normalized output byte for byte.

## Results

The table uses differences between paired block medians (enabled minus disabled), not differences between aggregated percentiles. Units are milliseconds. The [paired data](gtk-hook-paired-block-medians.csv) contain every block median.

| Interval | 100K paired P50 / P95 | 1M paired P50 / P95 |
| --- | ---: | ---: |
| Test request to GTK event | −0.015 / +1.052 | −0.016 / +1.058 |
| GTK event to after-paint | +0.312 / +1.780 | +0.263 / +1.981 |
| Test request to after-paint | +0.007 / +0.591 | −0.037 / +0.671 |

The runner conditions did not show a material shift in median end-to-end time from enabling the hooks. Some paired GTK-stage times did move, so the stage result is descriptive, not a guarantee of zero overhead or statistical equivalence. Paired medians of separate intervals are not additive. The test did not measure CPU overhead in isolation or panel response. A separate comparison of earlier runs at about 14 and 29 ms is still not a controlled measure of a speedup.

## Evidence

[Artifact and verifier receipts](https://github.com/beamiter/jwm/actions/runs/47925924497/artifacts/16108348566), SHA-256 `dc2fbb29d872a4e70e94a0fbdb07550ed1673abbba76ace536ae9d76a91af816`. A separate replay of the exact archived verifier reproduced its output byte for byte. An initial run observed a 27 µs disagreement when each receipt sampled one endpoint separately. The final diagnostic uses the same captured monotonic instants for both receipts and leaves the 3 µs consistency guard unchanged. Its maximum discrepancy due to representation was 1 µs. All optional presentation fields were unavailable; no predictions or headless frame callbacks were interpreted as physical presentation. The diagnostic draft was closed without merging.
