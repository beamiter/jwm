# Inside Files first-search index preparation

[CI 48259980778](https://github.com/beamiter/jwm/actions/runs/48259980778) built diagnostic commit `df9745749ddec45d7e0558bba4b8dec0206d0f32` from master `b2e525b3f4ca7a31294adfade39d32765037e5e2`, under the same frozen X11 harness. Four interleaved JWM/Folio pairs all opened the exact expected synthetic path and verified its content SHA-256. This is a diagnostic (not a P95 or ranked comparison). Artifact 16262599017 ZIP SHA-256: `17d03e2a606f6a2060a25f183a6bfb3ac903e65d2beabf7a83ed9194482f9cd6`.

| Pair | Watched traversal with insertion (ms) | Sum of timed insert calls (ms) | Residual (ms) | Complete rebuild call (ms) |
| --- | ---: | ---: | ---: | ---: |
| 1 | 1332.897 | 403.418 | 929.479 | 1333.955 |
| 2 | 1316.196 | 391.463 | 924.733 | 1317.170 |
| 3 | 1321.811 | 391.925 | 929.886 | 1322.883 |
| 4 | 1361.445 | 412.402 | 949.043 | 1362.478 |
| Median | 1327.354 | 397.672 | 929.683 | 1328.419 |

Each timed JWM build indexed 106,006 entries and deferred trigrams. The median per-trial insert share was 30.0%; the rest covers traversal, metadata retrieval, watch work, path construction and instrumentation overhead. The residual is not exclusive syscall time. Each insert used two timer reads; observations differed from the prior job's absolute latency and must not be compared across runs as a regression or timer-overhead estimate.

The hot walk opens each entry beneath its already opened parent with kernel `NO_XDEV` semantics (including same-device bind mounts), and obtains its exact identity before insertion. Do not lose these guarantees merely to avoid a syscall. The existing unmerged optional watched catalogue is a candidate for a paired measurement against current default: observe exact identity for the offered page, fill the normal index asynchronously, and prove unchanged fallback on mount boundaries, uncertain watch state and changed paths. Include common and rare matches, no matches, deep matches, hidden/non-UTF-8 names, 10k/100k, cold/warm data, real native GUI open/presentation receipts, failure and memory/CPU data. Do not enable it by default on the strength of this diagnostic or old results.

Replay: use `common-clock-pilot/paired-trials.jsonl` to identify the JWM app log for each pair by its application-ready `log` field. Extract `jwm-index-deep-phase` lines from those logs. Convert microseconds to milliseconds; calculate residual per pair as visit minus insertion, then take the median. The catalogue candidate and the diagnostic instrumentation are not production changes.
