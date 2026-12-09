# JWM Files and Folio: first open on 100,000 warm names

This is a paired observation of the **default** JWM Files release build at
[49b34d39](https://github.com/beamiter/jwm/commit/49b34d39adefaa7c6cac174f71e00d2f4001cab0),
not the opt-in watched-name candidate, against the frozen
[Folio 0.8.5 source](https://github.com/omacom/folio/tree/155b807249958fdda04a0a4e924b8bc9cec195e2).
Both ran on one isolated Arch X11 runner, with fresh processes and one warm
100,000-file corpus. These results do not establish a ranking against newer
Folio versions, macOS Finder, or any other workloads.

| Application | Correct / attempted | P50 | P95 | Input actions |
| --- | ---: | ---: | ---: | ---: |
| JWM Files | 32 / 32 | 908.728 ms | 936.853 ms | 5 |
| Folio | 32 / 32 | 581.226 ms | 591.271 ms | 4 |

Folio was faster in 32 / 32 pairs; the median paired difference was
325.061 ms. Timing starts before the native search invocation and stops at
the shared external GTK viewer's after-paint receipt. Each open matches the
expected relative path and SHA-256 of the distinct, identically named fixture.

| Observed phase | JWM P50 | Folio P50 |
| --- | ---: | ---: |
| Start to query action (JWM Return, Folio paste) | 78.690 ms | 15.913 ms |
| Query action to selection input | 578.983 ms | 315.851 ms |
| Selection input to open input | 105.928 ms | 111.152 ms |
| Open input to viewer after-paint | 141.072 ms | 137.786 ms |

The largest difference precedes selection. The phase includes UI dispatch,
index work, result rendering and fixture observation; it does **not**
establish that scanning or indexing alone accounts for the gap. Median
observer work (reported separately, not subtracted) was 23.220 ms for JWM
and 14.719 ms for Folio. These phase medians are not additive.

## Reproduce and audit

- [Isolated run](https://github.com/beamiter/jwm/actions/runs/48245291518) and
  [raw archive](https://github.com/beamiter/jwm/actions/runs/48245291518/artifacts/16256487575)
  preserve all paired receipts and the executable/source identities. The
  archive SHA-256 and frozen adapter are recorded in [samples.json](samples.json).
- The workflow-only test commit adds no product code. Its product tree is
  the stated master revision. The normalized rows retain times relative to
  search invocation, exact target hashes, action counts and pair order.
  Run `python3 audit.py` in this directory to recompute the table.
- Do not subtract the older table from this one as a controlled old/new
  experiment. A follow-up should instrument dispatch, scan, first usable
  results and selection, then compare against the same default binary on
  the same runner before altering production search behavior.
