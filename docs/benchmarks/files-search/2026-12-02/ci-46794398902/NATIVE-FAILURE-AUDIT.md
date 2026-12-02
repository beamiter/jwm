# Native failure and repeated-surface audit

Run: 46794398902; source: `62f548afa77dd8d4500de736a4b78b128a737965`. Original evidence was read without modification.

The raw run reports 301 successful observations and 3 attempted-task failures. The new geometry check rejects 11 of the successful JWM observations as lacking fully allocated first/both tree geometry, in addition to all 3 recorded failures. These are kept as evidence and are not relabeled or pooled into the next full run.

All three retained failures clicked (18,109) using overlapping 4x4 placeholder rows and 0x0 path labels; native reveal then showed alpha while the instruction requested beta. The driver stopped before opening content. This proves an automation selection/layout race; it does not establish a native search or reveal defect.

## Recorded failures

| State | Trial | Target | Click | Revealed parent |
|---|---|---|---|---|
| 00-jwm-files-10000-fresh | jwm-files-fresh-013 | beta | [18, 109] | JWM Files · /tmp/jwm-sb-46794398902/corpora/10000/search-root/projects/alpha/records |
| 00-jwm-files-10000-fresh | jwm-files-fresh-031 | beta | [18, 109] | JWM Files · /tmp/jwm-sb-46794398902/corpora/10000/search-root/projects/alpha/records |
| 07-jwm-files-100000-fresh | jwm-files-fresh-025 | beta | [18, 109] | JWM Files · /tmp/jwm-sb-46794398902/corpora/100000/search-root/projects/alpha/records |

## Distinct observations

All 14 affected original PNG result-list crops independently contain both alpha and beta path strings in the saved pixels: 14/14 OCR confirmations. Pixel visibility does not repair the stale or ambiguous coordinates used to select a row. No failed trial opened a content viewer, so these are not verified wrong-content opens.

The 11 originally observed cases with insufficient geometry are:
- 00-jwm-files-10000-fresh/jwm-files-fresh-004; actual opened path: `projects/alpha/records/机房交接.txt`.
- 00-jwm-files-10000-fresh/jwm-files-fresh-014; actual opened path: `projects/alpha/records/机房交接.txt`.
- 00-jwm-files-10000-fresh/jwm-files-fresh-019; actual opened path: `projects/beta/records/机房交接.txt`.
- 00-jwm-files-10000-fresh/jwm-files-fresh-022; actual opened path: `projects/alpha/records/机房交接.txt`.
- 00-jwm-files-10000-fresh/jwm-files-fresh-023; actual opened path: `projects/beta/records/机房交接.txt`.
- 00-jwm-files-10000-fresh/jwm-files-fresh-024; actual opened path: `projects/alpha/records/机房交接.txt`.
- 00-jwm-files-10000-fresh/jwm-files-fresh-028; actual opened path: `projects/alpha/records/机房交接.txt`.
- 00-jwm-files-10000-fresh/jwm-files-fresh-029; actual opened path: `projects/beta/records/机房交接.txt`.
- 07-jwm-files-100000-fresh/jwm-files-fresh-005; actual opened path: `projects/beta/records/机房交接.txt`.
- 07-jwm-files-100000-fresh/jwm-files-fresh-011; actual opened path: `projects/beta/records/机房交接.txt`.
- 07-jwm-files-100000-fresh/jwm-files-fresh-024; actual opened path: `projects/alpha/records/机房交接.txt`.

## Reused search surfaces

| State | Separate warmups | Formal trials | Completed distinct reset verified before each t0 |
|---|---:|---:|---:|
| 03-nemo-10000-reused | 1 | 30 | 30 |
| 04-nautilus-10000-reused | 1 | 30 | 30 |
| 10-nemo-100000-reused | 1 | 30 | 30 |
| 11-nautilus-100000-reused | 1 | 30 | 30 |

All four reused cohorts retain one independent successful warmup, preserve the same native window, and show the explicit completed absent-query state before every formal invocation. Nautilus also changes its actual native title to the exact absent query. No formal trace contains an application restart.

The accompanying JSON records original trace/tree/PNG SHA256 values, actual click points, OCR text from each authentic crop, and every repeated-surface reset check. This is an audit of existing observations, not a new GUI benchmark.
