# JWM Files: native wheel input in warmed 100K and 1M directories

[Run 47799242145](https://github.com/beamiter/jwm/actions/runs/47799242145/job/146560734194)
used the exact experimental commit `2c53ce67b7bb8e5b0a0a4dc1bee6518f568e096c`,
one release test binary and Ubuntu Xvfb/X11 on a four-logical-CPU runner.
GTK 4.14.5 used Cairo. `stat -f` reported `ext2/ext3`; this does not
identify physical storage. The directory fixtures were reused in 32
same-runner pairs, with a fresh GTK process per size and alternating order.

A native XTEST wheel event went into the exact PID/title-verified active
window with the pointer positioned in the file list. The fixture did not
set the scroll adjustment. It captured arrival in GTK and recorded the
first subsequent GTK `after-paint` callback with an increased list
adjustment. Both first-correct-row and fully-committed paint receipts
preceded input. All 768 wheel actions (12 per process) reached this
boundary and moved the list by 65 logical pixels each.

## Measured timings

P95 is nearest rank. The primary unit is the process median of 12
actions; the four summary columns are over 32 processes per size.

| Directory rows | Request → paint P50 | P95 | GTK event → paint P50 | P95 |
| --- | ---: | ---: | ---: | ---: |
| 100,000 | 13.052 ms | 13.505 ms | 9.530 ms | 9.994 ms |
| 1,000,000 | 13.192 ms | 13.602 ms | 9.626 ms | 10.012 ms |

The median paired difference (1M minus 100K) was +0.104 ms from
injector request and +0.021 ms from the captured GTK event. This
run did not show a substantial difference for one wheel tick after
the list was ready. That is not a claim of performance equivalence.

Individual actions within a process are not independent. Their
descriptive event-to-paint tails were 18.841 ms P95 at 100K and 18.221 ms
P95 at 1M. Report these separately; the process median summaries do not
make every wheel action a sub-16.7 ms frame.

The injector is asynchronous. Request-to-event still includes helper
and UI receipt time. A prior synchronous experiment blocked GTK while
the helper ran, so its roughly 107 ms request timings were excluded
from the comparison. This is discrete input and GTK client paint,
not continuous scroll cadence, compositor presentation, GPU timing
or a physical screen result. Runtime behavior did not change.

[Raw CSV](native-wheel-x11.csv) preserves all 768 action observations.
The uploaded [evidence ZIP](https://github.com/beamiter/jwm/actions/runs/47799242145/artifacts/16050529454)
was checked against SHA-256
`748df1d3a51a8a5b248f489986c5508863d0f21df661c5a1f32b6e0e51319eb9`;
all 1,091 relevant log lines matched the exact job.

Run the **Files native wheel warmed directory comparison** workflow on
GitHub Actions, or follow its isolated setup in
[`files-native-wheel.yml`](../../../.github/workflows/files-native-wheel.yml).
Its assertions guard receipt identity and movement, not absolute
performance thresholds on a shared runner.
