# First-search stage diagnostic: 100,000 files

[CI run 48252643589](https://github.com/beamiter/jwm/actions/runs/48252643589) ran a logging-only JWM build at `45258d34a8ad7b7e58b196cc897136d55314d1de` atop `19cc6b5450298bd4c59a772473f495568e973c8b`. The Arch X11 workflow used a warmed synthetic corpus, fresh app processes, four interleaved pairs, two distinct same-name targets and a shared GDK after-paint endpoint. All eight opens had the expected relative path and content digest. These four diagnostic pairs are **not** eligible for ranking or P95; see the sibling 32-pair baseline for that pinned comparison.

| JWM stage (ms) | Pair 1 | Pair 2 | Pair 3 | Pair 4 | Median |
| --- | ---: | ---: | ---: | ---: | ---: |
| Worker prepare start → reply | 592.727 | 595.258 | 594.369 | 594.474 | 594.422 |
| External Return dispatch → worker prepare reply | 511.978 | 531.118 | 532.459 | 532.799 | 531.788 |
| External Return dispatch → selection input | 575.396 | 576.610 | 572.993 | 579.054 | 576.003 |
| Worker query start → reply | 21.348 | 21.536 | 21.154 | 21.488 | 21.418 |
| UI page start → rows ready (not paint) | 0.162 | 0.178 | 0.152 | 0.175 | 0.168 |

The search was queued behind prepare in all four cases. Prepare accounts for about 92% of the measured post-Return wait before selection; SQL query time and GTK row construction are not the main bottleneck in this fixture. Prepare includes root/mount validation, watched walking and index insertion, and reconciliation; this run does not apportion cost within it. Target the watched prepare path before tuning query debounce or selection. Any candidate must preserve complete ordering, same-name identity, cancellation, and mount-reconciliation behavior, and be A/B tested against the exact default, including cold/unchanged/mutating directory cases.

To replay the arithmetic, match the four JWM `application-ready.log` names in `common-clock-pilot/paired-trials.jsonl` (the `log` field of the `application-ready` event) to their adjacent application logs. Subtract `prepare-start` from `prepare-reply`, `query-start` from `query-reply`, and `ui-page-start` from `ui-page-rows-ready`; the result is in microseconds. Convert harness XTest timestamps from nanoseconds into the same monotonic microsecond clock before subtracting. Verify exact opened paths and content digests for both apps. Artifact 16261825675 ZIP SHA-256: `79d2f67aea964b9c17df8ea4650f63ff4f1739e694a82bc57383716c7b49ad0c`. Timing includes instrumentation and observer overhead, not physical display latency.
