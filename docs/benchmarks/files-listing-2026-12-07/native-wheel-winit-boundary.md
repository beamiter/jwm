# Native nested Wayland wheel delivery at the Winit boundary

This follow-up splits the part of the [cadence measurement](native-wheel-cadence-jwm-wayland.md)
before GTK receives the wheel event. It makes no scheduler, scroll, or runtime change.

## Method

The isolated test uses the normal injection cadence (no added hold). It drives an
XTEST wheel detent through a private Xvfb host and JWM Winit, then into a native GTK
Wayland Files client. The vendored Smithay Winit callback stamps its axis event
using the monotonic clock. JWM preserves that stamp through the Wayland axis
frame, and [GTK 4.14.5's Wayland seat](https://github.com/GNOME/gtk/blob/4.14.5/gdk/wayland/gdkseat-wayland.c)
retains the wire time. The GTK capture and helper dispatch samples use the same
Linux monotonic clock. Independently unwrapping the 32-bit millisecond stamp
against GTK capture retained all 768 events. The first segment can have up to
0.999 ms of downward quantization, with the complementary error in the next
segment. The sum agreed with the separately measured dispatch→GTK elapsed time
within 0.018 ms across this run.

The first boundary is **the Winit callback stamp**, not physical input or a kernel
event. The first segment includes helper launch, X11 transport and nested event
scheduling; the next includes JWM routing/flush, transport, and GTK dispatch.
GTK capture→after-paint ends at the client frame clock, not compositor output,
display scanout, or visual latency.

## Observed result

Each size has 32 fresh-process blocks of 12 detents, with alternating size order.
Numbers are P50 / nearest-rank P95 of the 32 process-block medians, in milliseconds.
Every expected scroll delivered exactly once and displaced the list by 93 logical
pixels; all controls passed.

| Entries | Dispatch → Winit stamp | Winit stamp → GTK capture | GTK capture → paint | Dispatch → paint |
| ---: | ---: | ---: | ---: | ---: |
| 100K | 11.414 / 12.833 | 1.155 / 1.421 | 15.836 / 18.313 | 28.819 / 29.361 |
| 1M | 11.614 / 13.551 | 1.185 / 1.416 | 15.461 / 18.209 | 29.007 / 29.383 |

The dispatch→Winit part was longer than Winit→GTK on all 768 detents, while
GTK capture→paint was the largest median interval overall in this run. Removing
each process's first detent did not change that ordering. Quantiles are computed
separately and should not be added; the [block medians](winit-hop-block-medians.csv)
retain both the all-detent and explicit sensitivity results.

Do not optimize routing/flush alone based on this evidence, or equate the
11–14 ms first segment entirely with compositor sleep. First attribute helper/X11
versus Winit scheduling with an independent, same-host control. If a scheduling
candidate is evaluated, preserve bounded idle behavior and normal rendering,
verify wheel/keyboard correctness and full dispatch→paint against an unchanged
control, and measure both idle and active CPU. This run is not proof of a
performance gain or of behavior on a native DRM touchpad.

## Evidence

- [Isolated hosted run](https://github.com/beamiter/jwm/actions/runs/47855312229).
  Checkout `864a853c7dc8e2269f08a98d2f5075b2e9083f12`, tree
  `43db17416e1204d1618757f24279bc1fc9e52f30`.
- [Raw archive](https://github.com/beamiter/jwm/actions/runs/47855312229/artifacts/16074774825)
  SHA-256 `c1f91b221b61f7738c76f697d120cb3163f61febffedc53064edb9e55850058b`.
  Independently matched 1,986 ordered lines with the hosted job and 1,920 raw
  process lines with the retained GTK log. GTK 4.14.5, four reported logical CPUs,
  software rendering, Linux 7.0.0-1020-azure.
- [Diagnostic #574](https://github.com/beamiter/jwm/pull/574) is measurement-only
  and must not be merged as a product change.
