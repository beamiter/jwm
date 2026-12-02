# JWM Files / Nemo / Nautilus search benchmark

These results describe the saved environment and task only. No SOTA or physical monitor presentation claim is made.

Run: `search-20261202T022355Z-e3023b8c`. Planned successful observations per state: **2**.

Unfinished scheduled states (no completed state report yet): none.

| App | Files | Surface / open flow | Recorded / attempted / passed | Error rate | First P50 / P95 (ms) | Both P50 / P95 (ms) | Open P50 / P95 (ms) | Actions P50 / P95 | Index prep P50 / P95 (ms) | Formal sample | Status |
|---|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|---|---|
| JWM Files | 10000 | fresh / native-reveal-then-open | 2 / 2 / 2 | 0.00% | 400.067 / 482.223 | 400.067 / 482.223 | 1152.141 / 1321.718 | 7.000 / 7.000 | N/A | no | passed |
| Nemo | 10000 | fresh / native-result-open | 2 / 2 / 2 | 0.00% | 1011.277 / 1022.175 | 1011.277 / 1022.175 | 1260.119 / 1272.697 | 5.000 / 5.000 | N/A | no | passed |
| Nautilus | 10000 | fresh / native-result-open | 2 / 2 / 2 | 0.00% | 1370.106 / 1371.993 | 1370.106 / 1371.993 | 1617.577 / 1620.622 | 4.000 / 4.000 | N/A | no | passed |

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
