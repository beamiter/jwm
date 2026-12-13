# Files native wheel latency inside GTK

This diagnostic observed an isolated Xvfb → nested JWM/Winit → native GTK Wayland session, using the default polling and frame cadence. It did not change product behavior or test a physical touchpad or monitor. The [diagnostic run](https://github.com/beamiter/jwm/actions/runs/47902773087) used checkout `86ab6fb15310c1f2b2caa84e024b6f56b828527d` (tree `7777e9aab69abbfa6cbcabf321cb053433ea924c`), GTK 4.14.5, a four-CPU runner and software rendering.

## Results

Two warmed directory sizes, 32 paired blocks per size in alternating AB/BA order, and 12 wheel inputs per block yielded 768 valid inputs. All moved the selected list by 93 px, all produced an adjustment notification, and all matched before-paint, paint and after-paint on the next GTK frame. Each cell below is P50 / P95 in ms across the 32 block medians, not across individual inputs.

| Elapsed interval | 100K entries | 1M entries |
| --- | ---: | ---: |
| GTK input to vertical adjustment | 0.058 / 0.080 | 0.058 / 0.071 |
| GTK input to before-paint | 7.805 / 8.380 | 7.840 / 8.849 |
| Before-paint to paint hooks | 3.018 / 3.434 | 3.082 / 3.416 |
| GTK input to after-paint | 10.794 / 11.588 | 10.951 / 11.841 |
| Test request to after-paint | 14.287 / 17.620 | 14.539 / 20.738 |

Removing the first input in each block leaves GTK input-to-after-paint P50 of 10.826 ms and 11.072 ms. The largest observed part after GTK receives a wheel event was the wait for before-paint. The adjustment itself was immediate at this measurement scale. The paint hooks are frame-clock signals, not a pixel presentation timestamp or direct CPU-cost measurement. Presentation timing was unavailable for all 768 inputs. The different total from earlier captures does **not** establish a speedup: the request-to-GTK interval also changed between runs, and hook overhead and phase scheduling were not isolated in this experiment.

## Evidence and next decision

[Raw CI artifact](https://github.com/beamiter/jwm/actions/runs/47902773087/artifacts/16098546411), SHA-256 `138128396b7d2898d8a2e5bb227058c95ad5d4f1f5a58f8557b1f5bb80ac93a5`. The 1,920 relevant raw host-log records matched the projection of the 1,986-line receipt exactly. Recomputing with the verifier reproduced the hosted JSON byte for byte; its per-event after-paint measurement agreed with the original within 0.002 ms. The [64 block medians](gtk-frame-phase-block-medians.csv) remain readable independently of artifact expiration.

This supports studying the phase at which input arrives relative to the next frame, rather than optimizing the list adjustment or forcing an extra draw. To test causality and hook overhead, compare instrumentation on and off with the same executable, same runner, paired ordering and unchanged input cadence before proposing a runtime patch. Keep exact displacement, idle CPU and frame-submission checks, and use separate hardware evidence for any claim about physical scroll responsiveness.
