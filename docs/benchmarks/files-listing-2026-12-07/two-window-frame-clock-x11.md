# JWM Files: where the first correct frame waits under X11

In a 32-pair isolated X11 run, the paired median delay added by the second
100K-entry window was 21.697 ms **before** the next subject-frame callback
and 1.013 ms **inside** the first correct client frame. The trace did not
show an intervening subject frame with stale content. This is not an
end-to-end speedup or proof of a compositor defect.

## 32-pair frame-clock trace

[Hosted run and exact job log](https://github.com/beamiter/jwm/actions/runs/47760595957/job/146433880669)
ran experiment `9653e1f03110cb84d6acbbb8d439cbf6a43dadab`, a test-only
instrumentation commit. The real GTK client used Xvfb, X11 and Cairo on one
four-logical-CPU runner. The focused window received real Home during the
64-row provisional list; 64/64 timed requests selected the correct file.
Each solo request was paired with an overlapping second-window request.

The first interval starts at prefix ingestion and the final interval at
verified selection. Both end at the target frame's GTK `before-paint`.
The within-frame interval ends at the client receipt, not scanout. All
timestamps use the same monotonic epoch. All 128 frame-counter/time pairs
matched the recorded subject-frame series; zero intervening callbacks
occurred between either start event and its next target callback.

| Segment | Solo P50 (ms) | Overlap P50 (ms) | Paired median delta (ms) |
| --- | ---: | ---: | ---: |
| Prefix ingest to first frame | 15.170 | 36.629 | +21.697 |
| Within first correct frame | 2.775 | 3.783 | +1.013 |
| Correct selection to committed frame | 12.526 | 16.839 | +4.319 |
| Within committed frame | 3.489 | 3.787 | +0.298 |

Paired deltas are medians of the individual overlap-minus-solo values, not
differences of rounded medians. The formal final-frame result is much
smaller than the exploratory eight-pair pilot's +38.537 ms; don't use the
pilot as an estimate of final-frame delay. Its experiment recorded fewer
samples and did not export the full subject-frame series.

[64 joined rows](two-window-frame-clock-x11.csv) are sourced from artifact
`16035470035` (ZIP SHA-256
`acedf14a3dea9ab9e11602750a5d8891d33faafa7ae84abd8887760552fdf97f`);
all 877 benchmark lines independently matched the checkout-verified job log.

## Observer/control test: a single default-idle callback

[Hosted ABBA run and exact job log](https://github.com/beamiter/jwm/actions/runs/47764438661/job/146446224006)
checked out `482c616fab2d212770f58456fb85562b1b3c3f66`. Four eight-pair
blocks ran as off/on/on/off, sharing one test binary and runner, each with
a fresh GTK process and private Xvfb/display, bus and profile. The two
active blocks add exactly one default-idle source when the 64-row GTK
model becomes visible to observers. The source only records its dispatch
time; it doesn't enqueue work or change selection, rendering or focus.

| Block | Probe | Subject first receipt, overlapping P50 (ms) | Peer committed receipt P50 (ms) | Correct Home |
| --- | --- | ---: | ---: | ---: |
| 0 | off | 66.077 | 227.689 | 16/16 |
| 1 | on | 64.976 | 225.184 | 16/16 |
| 2 | on | 63.375 | 226.970 | 16/16 |
| 3 | off | 65.214 | 230.155 | 16/16 |

- Solo: the callback ran before the first frame in 8/16 probe-on
  requests. The two probe blocks' median post-to-run waits were
  4.023 ms and 9.757 ms.
- Overlap: it ran **after the first correct client receipt in 16/16**
  requests, with block medians of 26.325 ms and 26.264 ms post-to-run.
  Posting itself occurred a median 5.612 ms and 5.812 ms after GTK
  prefix ingestion. The probe is not a direct measurement from ingestion.
- The observed block medians are not a statistically validated speed
  change, and are not comparable directly with the 32-pair run above.
  Larger sampling and a trace-off timing baseline are needed for a speed claim.

[64 ABBA rows](two-window-main-context-abba-x11.csv) are sourced from
artifact `16036146177` (ZIP SHA-256
`ac0aeb13e4faea8a2d47b1ffc79cbc72b7df1c2f7e91ca9393eb33e053dfd920`).
All 952 benchmark lines in the four block logs matched the exact job log.

## Interpretation

A default-idle callback did not provide an earlier execution opportunity
than the first correct frame under overlap on this runner. That does not
prove the main context was continuously busy: source priorities, frame
scheduling and CPU scheduling all matter. Don't add an idle scheduling
change on this evidence. Runtime behavior remains unchanged.
Both experiments stop at GTK client receipts under isolated X11.
Neither measures presentation on physical hardware or on Wayland.
