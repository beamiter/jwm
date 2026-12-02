# JWM Files / Nemo / Nautilus search benchmark

These results describe the saved environment and task only. No SOTA or physical monitor presentation claim is made.

Run: `search-20261202T022423Z-3cb46cd3`. Planned successful observations per state: **30**.

Unfinished scheduled states (no completed state report yet): none.

| App | Files | Surface / open flow | Recorded / attempted / passed | Error rate | First P50 / P95 (ms) | Both P50 / P95 (ms) | Open P50 / P95 (ms) | Actions P50 / P95 | Index prep P50 / P95 (ms) | Formal sample | Status |
|---|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|---|---|
| JWM Files | 10000 | fresh / native-reveal-then-open | 33 / 33 / 31 | 6.06% | 322.599 / 344.207 | 322.599 / 344.207 | 994.019 / 1070.075 | 7.000 / 7.000 | N/A | yes | failed=2 |
| Nemo | 10000 | fresh / native-result-open | 30 / 30 / 30 | 0.00% | 984.320 / 1015.519 | 984.320 / 1015.519 | 1230.833 / 1263.752 | 5.000 / 5.000 | N/A | yes | passed |
| Nautilus | 10000 | fresh / native-result-open | 30 / 30 / 30 | 0.00% | 1326.465 / 1361.111 | 1326.465 / 1361.111 | 1573.462 / 1606.688 | 4.000 / 4.000 | N/A | yes | passed |
| Nemo | 10000 | reused / native-result-open | 30 / 30 / 30 | 0.00% | 955.009 / 998.363 | 955.009 / 998.363 | 1202.342 / 1247.594 | 5.000 / 5.000 | N/A | yes | passed |
| Nautilus | 10000 | reused / native-result-open | 30 / 30 / 30 | 0.00% | 1216.918 / 1235.624 | 1216.918 / 1235.624 | 1461.529 / 1481.893 | 4.000 / 4.000 | N/A | yes | passed |
| JWM Files | 10000 | reused / native-reveal-then-open | 1 / 0 / 0 | N/A | N/A | N/A | N/A | N/A | N/A | no | unsupported=1 |
| Nautilus | 100000 | fresh / native-result-open | 30 / 30 / 30 | 0.00% | 2028.630 / 2068.367 | 2028.630 / 2068.367 | 2273.369 / 2315.146 | 4.000 / 4.000 | N/A | yes | passed |
| JWM Files | 100000 | fresh / native-reveal-then-open | 31 / 31 / 30 | 3.23% | 2871.546 / 2975.163 | 2871.546 / 2975.163 | 3536.696 / 3639.568 | 7.000 / 7.000 | N/A | yes | failed=1 |
| Nemo | 100000 | fresh / native-result-open | 30 / 30 / 30 | 0.00% | 2747.556 / 2860.798 | 2747.556 / 2860.798 | 2995.091 / 3109.446 | 5.000 / 5.000 | N/A | yes | passed |
| JWM Files | 100000 | reused / native-reveal-then-open | 1 / 0 / 0 | N/A | N/A | N/A | N/A | N/A | N/A | no | unsupported=1 |
| Nemo | 100000 | reused / native-result-open | 30 / 30 / 30 | 0.00% | 2601.384 / 2818.107 | 2601.384 / 2818.107 | 2848.357 / 3065.566 | 5.000 / 5.000 | N/A | yes | passed |
| Nautilus | 100000 | reused / native-result-open | 30 / 30 / 30 | 0.00% | 1905.915 / 1960.215 | 1905.915 / 1960.215 | 2150.808 / 2207.169 | 4.000 / 4.000 | N/A | yes | passed |

## Interpretation

- P50 is the median; P95 uses nearest rank. Latencies and action counts include successful trials only. All failures remain in JSONL and the attempted-query error-rate denominator.
- Unsupported and not-run states are excluded from the error-rate denominator. No attempted query means N/A, never 0%.
- A formal sample requires 30 successful observed trials and at least 15 successes for each duplicate. This sample qualification does not erase failures; the complete-run exit status still reports them.
- Timing starts at scoped-search input dispatch and includes automation, AT-SPI polling and X11 capture overhead. It does not measure physical monitor presentation or human deliberation.
- Native selection/open proceeds as soon as both paths are distinguishable. Complete-result-set verification for streaming searches happens after the content-open endpoint under the separately recorded validation timeout; a failed audit invalidates the sample.
- Fresh/reused describe the search surface, not OS cache. OS cache is unknown; no global cache dropping is performed.
- The primary workflow uses each application's native reveal/open controls. JWM's reveal closes its search panel, so reusing that same panel after a verified native open is unsupported; reopening a panel is a different state.
- Screenshot encoding, evidence hashing and JSON writes are deferred until after the task clock stops. Pixel acquisition and accessibility observation remain inside the clock and their overhead is reported, not subtracted.
- The private session bus exposes only accessibility activation services. External Tracker/miner services are excluded. Apps may still build their own in-process filename index; implementations are not assumed equivalent.
- Index preparation is null unless independently measured. On-demand work remains in query latency; an unobservable component is not reported as zero.
- Corpus generation, application startup/focus, and initial surface preparation are outside the search interval and retained as setup evidence.

## Evidence

See `index.json`, `schedule.json`, `hardware.json`, `preflight.json`, `applications.json`, each state's metadata/trials/summary, and each referenced trace and screenshot. Receipt hash checking establishes file integrity, not visual interpretation.
