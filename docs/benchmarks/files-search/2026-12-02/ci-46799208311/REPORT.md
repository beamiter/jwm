# JWM Files / Nemo / Nautilus search benchmark

These results describe the saved environment and task only. No SOTA or physical monitor presentation claim is made.

Run: `search-20261202T031221Z-55e6e975`. Planned successful observations per state: **30**.

Unfinished scheduled states (no completed state report yet): none.

| App | Files | Surface / open flow | Recorded / attempted / passed | Error rate | First P50 / P95 (ms) | Both P50 / P95 (ms) | Open P50 / P95 (ms) | Actions P50 / P95 | Index prep P50 / P95 (ms) | Formal sample | Status |
|---|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|---|---|
| JWM Files | 10000 | fresh / native-reveal-then-open | 30 / 30 / 30 | 0.00% | 273.779 / 288.049 | 276.430 / 369.667 | 937.492 / 1051.104 | 7.000 / 7.000 | N/A | yes | passed |
| Nemo | 10000 | fresh / native-result-open | 30 / 30 / 30 | 0.00% | 839.048 / 928.266 | 839.048 / 928.266 | 1070.994 / 1170.322 | 5.000 / 5.000 | N/A | yes | passed |
| Nautilus | 10000 | fresh / native-result-open | 30 / 30 / 30 | 0.00% | 1234.572 / 1383.548 | 1234.572 / 1383.548 | 1476.167 / 1620.627 | 4.000 / 4.000 | N/A | yes | passed |
| Nemo | 10000 | reused / native-result-open | 30 / 30 / 30 | 0.00% | 822.233 / 904.351 | 822.233 / 904.351 | 1062.475 / 1138.033 | 5.000 / 5.000 | N/A | yes | passed |
| Nautilus | 10000 | reused / native-result-open | 30 / 30 / 30 | 0.00% | 1139.602 / 1332.435 | 1139.602 / 1332.435 | 1383.230 / 1571.348 | 4.000 / 4.000 | N/A | yes | passed |
| JWM Files | 10000 | reused / native-reveal-then-open | 1 / 0 / 0 | N/A | N/A | N/A | N/A | N/A | N/A | no | unsupported=1 |
| Nautilus | 100000 | fresh / native-result-open | 30 / 30 / 30 | 0.00% | 1819.974 / 1879.228 | 1819.974 / 1879.228 | 2058.843 / 2118.191 | 4.000 / 4.000 | N/A | yes | passed |
| JWM Files | 100000 | fresh / native-reveal-then-open | 30 / 30 / 30 | 0.00% | 2367.154 / 2413.438 | 2370.549 / 2413.438 | 3035.014 / 3077.514 | 7.000 / 7.000 | N/A | yes | passed |
| Nemo | 100000 | fresh / native-result-open | 30 / 30 / 30 | 0.00% | 1590.747 / 1700.078 | 1590.747 / 1700.078 | 1821.731 / 1942.402 | 5.000 / 5.000 | N/A | yes | passed |
| JWM Files | 100000 | reused / native-reveal-then-open | 1 / 0 / 0 | N/A | N/A | N/A | N/A | N/A | N/A | no | unsupported=1 |
| Nemo | 100000 | reused / native-result-open | 30 / 30 / 30 | 0.00% | 1573.852 / 1663.717 | 1573.852 / 1663.717 | 1814.125 / 1907.965 | 5.000 / 5.000 | N/A | yes | passed |
| Nautilus | 100000 | reused / native-result-open | 30 / 30 / 30 | 0.00% | 1702.023 / 1765.054 | 1702.023 / 1765.054 | 1941.233 / 2003.644 | 4.000 / 4.000 | N/A | yes | passed |

## Interpretation

- P50 is the median; P95 uses nearest rank. Latencies and action counts include successful trials only. All failures remain in JSONL and the attempted-query error-rate denominator.
- Unsupported and not-run states are excluded from the error-rate denominator. No attempted query means N/A, never 0%.
- Driver interruptions retain all confirmed queries but do not invent another attempt. When another query's start cannot be established, total attempts and the overall error rate are unknown, and the cohort cannot qualify. JSON retains the error rate among confirmed recorded attempts separately.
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
