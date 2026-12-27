# Timeline result notification (2026-12-27)

Baseline: `bf7c4485c12942995306a864d34f5e76ad6927c1`. The thumbnail
worker already coalesces requests and bounds decoding, but the GUI
previously consumed its mailbox only on a 40 ms periodic source.
The candidate sends a nonblocking hint over a private Unix datagram pair
after publishing into an empty mailbox. A GIO socket source consumes
hints at default main-context priority; the original 40 ms source,
120 ms debounce, 300 ms validation, source/epoch/version/target checks,
paint-before-caption publication, and single-child limit remain.
A lost, full or closed notification channel cannot replace the mailbox.
Socket setup failure falls back to periodic polling. The source is
destroyed on shutdown and drop; no global socket or file is created.

## Measured result delivery only

Actual production `watch_result` on the GLib main context with a
controlled worker thread publishing an instant to a one-slot mailbox.
The old arm consumes only on a 40 ms GLib timer; the new arm also
uses the same nonblocking datagram and GIO source as the GUI. Both
arms send the same private hint; no decoding or widget paint is timed.
Six phases (1, 8, 16, 24, 32, 39 ms after timer setup), twelve matched
repetitions per run with alternating order, two independent runs;
four A/A timer-only repetitions per phase per run. All callbacks assert
one observed publication. CPU 0, AMD EPYC 9V74, Rust 1.92.0,
unoptimized test build, GLib 2.84.4, GTK 4.18.6, GStreamer 1.26.2.
Wall-clock shared-host scheduling produces some noisy tails, retained.
Raw millisecond readings are in [samples.csv](samples.csv).
P50 median, P95 nearest rank; not physical input/scanout.

| Run | P50 old/new ms | P95 old/new ms | Faster pairs |
| --- | ---: | ---: | ---: |
| 1 | 23.934 / 0.148 | 39.018 / 1.657 | 72/72 |
| 2 | 19.165 / 0.157 | 39.043 / 2.852 | 70/72 |
| Pooled | 23.586 / 0.151 | 39.021 / 1.698 | 142/144 |

Pooled A/A (48 pairs): P50 23.943/23.884 ms; P95
39.011/38.957 ms. The approximately 23x pooled P95 improvement
is **mailbox delivery only**, not overall thumbnail decode, first
visible pixel, or whole Video application.

## Validation

* Real locked Rust 1.92 app build; 14 library and 10 executable tests
  passed (3 pre-existing/diagnostic/display tests ignored in the ordinary
  run), including notification coalescing, stale epoch rejection,
  closed reader fallback and source removal. Both explicit timing runs
  passed. Strict all-target Clippy and formatting passed.
* Real ffmpeg/GStreamer `pinned_worker_real_tiles_latest_request_and_source_guard`
  passed, including post-publication wake, red/blue requested and actual
  timestamps 1/3 seconds, latest-request/cancel/source and replacement
  guards, child timeout 2006 ms and nonblocking shutdown. Private
  verified Debian GStreamer X/Pango plugin was needed for the existing
  subtitle fixture; the initial environment lacked textoverlay.
* Native GTK X11 paired workflow uses identical baseline/candidate
  fixture, strict calibrated continuous-motion and pixel gates in
  both arms, plus stationary pointer-to-caption/pixel observation
  timings, original playback state and replacement/cleanup assertions.
  Local native display was not available. No end-to-end improvement
  is asserted before the actual paired run.
