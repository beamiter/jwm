# Native flow audit: run 46799208311

## Result

The 300 formal observations in all 10 supported states pass this read-only native-flow audit. Every supported state contains exactly 30 observed attempts, alternating beta/alpha with 15 correct opens of each target. The original receipts contain no formal failed or timeout query attempts. Two JWM reused states are explicitly unsupported by a saved source contract; they are not query attempts. Six pilot observations and four reuse warmups are excluded from the formal sample count.

The audited source commit is `cb251428cd2c97a6883687f5845ec524307cc91c`, with timing method `xtest-to-atspi-visible-and-x11-capture-v3`. The original evidence remains unchanged. This audit checks recorded UI geometry, actual XTEST coordinates, opening/content evidence, timing arithmetic, process reuse, and normal completion. Pixel/OCR review is a separate independent audit.

## Supported state counts

| State | Observed | Alpha | Beta | Query failures/timeouts | Task actions |
|---|---:|---:|---:|---:|---:|
| 00-jwm-files-10000-fresh | 30 | 15 | 15 | 0 | 7 |
| 01-nemo-10000-fresh | 30 | 15 | 15 | 0 | 5 |
| 02-nautilus-10000-fresh | 30 | 15 | 15 | 0 | 4 |
| 03-nemo-10000-reused | 30 | 15 | 15 | 0 | 5 |
| 04-nautilus-10000-reused | 30 | 15 | 15 | 0 | 4 |
| 06-nautilus-100000-fresh | 30 | 15 | 15 | 0 | 4 |
| 07-jwm-files-100000-fresh | 30 | 15 | 15 | 0 | 7 |
| 08-nemo-100000-fresh | 30 | 15 | 15 | 0 | 5 |
| 10-nemo-100000-reused | 30 | 15 | 15 | 0 | 5 |
| 11-nautilus-100000-reused | 30 | 15 | 15 | 0 | 4 |

The query error rate in these observed supported states is 0/300; this is a sample result, not a claim that future errors are impossible. All 12 completion markers bind the correct run, application, surface, and exit status: ten normal supported-state returns of 0 and two normal unsupported-state returns of 1. No abnormal driver termination is hidden as a normal nonzero return.

## Geometry gate exercised in the real run

Seven JWM attempts encountered accessible names before their rows were fully allocated. The saved native traces record the rejected geometry, subsequent allocated rows, evidence captures, and actual clicks. All seven eventually opened the instructed target. No placeholder row supplied a click point.

| Corpus/state | Trial | Allocated rows in the rejected observation | Rejected observation to both capture (ms) | Actual final click |
|---|---|---:|---:|---|
| 00-jwm-files-10000-fresh | jwm-files-fresh-005 | 1/2 | 104.091 | [138, 157] |
| 00-jwm-files-10000-fresh | jwm-files-fresh-019 | 1/2 | 98.415 | [138, 157] |
| 07-jwm-files-100000-fresh | jwm-files-fresh-001 | 0/2 | 95.806 | [138, 157] |
| 07-jwm-files-100000-fresh | jwm-files-fresh-002 | 0/2 | 95.612 | [138, 125] |
| 07-jwm-files-100000-fresh | jwm-files-fresh-011 | 1/2 | 94.468 | [138, 157] |
| 07-jwm-files-100000-fresh | jwm-files-fresh-016 | 0/2 | 100.076 | [138, 125] |
| 07-jwm-files-100000-fresh | jwm-files-fresh-017 | 0/2 | 91.085 | [138, 157] |

Four observations initially had both rows at 4×4 pixels and path labels at 0×0 pixels. Their first/both evidence capture waited approximately 91–100 ms for allocated rows. Three observations already had a valid beta row while alpha remained unallocated. Their first-result capture correctly used the valid beta row; the both-results capture waited approximately 94–104 ms. These intervals describe the observer’s actual recorded wait, and are not estimates of toolkit layout time.

In all 300 observations, the saved `result-selection-basis.observed_tree` equals the tree saved with that observation’s both-results capture. The XTEST selection point reconstructed from the actual `mousemove … click 1` command uniquely hits the instructed row in that tree. Path-label bounds are allocated and contained in their corresponding row region and the actual framebuffer. JWM final rows are 658×32 with 654×20 path labels, replacing the 4×4/0×0 transient state.

## Native open and timing evidence

Each formal trace has a real viewer record in the original `viewer-events.jsonl`. Recomputed SHA-256 of its actual opened bytes agrees with the raw viewer hash and receipt hash; its actual path agrees with the instructed target. All 300 satisfy `read_started_ns <= after_paint_monotonic_ns <= viewer_log_ns <= opened_capture_ns`. The first, both, and verified-open elapsed times reproduce exactly from their captured monotonic timestamps and the task start.

All PNG and tree hashes in these traces match the original files, and every deferred artifact write starts after the verified-open capture. The audited task action counts are 7 for all 60 JWM observations, 5 for all 120 Nemo observations, and 4 for all 120 Nautilus observations. Nemo and Nautilus each perform exactly 3 additional full-result-validation actions after the verified-open stop boundary; those actions are outside task action counts and timing.

For JWM, native reveal is confirmed to close the modal and navigate/select the actual observed target in its parent folder before Return opens the shared text handler. Its positive complete-page status shows first=1 and last=2. For Nemo and Nautilus, the positive native search-completion and complete-set validation happen after verified open; they do not delay selection/open once both valid rows are available.

## Fresh and reused state evidence

Each of the six supported fresh cohorts has 30 distinct application launch PIDs. Each of the four supported reused cohorts has one separate successful warmup, then 30 formal observations in the same native window, without an `application-ready` restart inside any formal trace. All 120 formal reused observations contain the actual distinct miss query readback, an explicit native empty-results state, then task start and the new query readback in that order. Nautilus exact native titles change from `Search for “jwm-benchmark-absent-reset”` to `Search for “机房交接”`. No previous result set can satisfy this reset check.

## Actual geometry and setup actions

All 300 native observations record a 1600×1000 Xvfb framebuffer. Nemo and Nautilus search/main windows are 1600×1000. All 60 JWM main windows are 1600×1000, while all 60 JWM native search modals retain their 690×390 size. The protocol therefore standardizes the framebuffer and main window, not every native modal surface.

Nemo’s actual Name-column drags occur before task start: 60 in its fresh observations and one in each of its two excluded reuse warmups. No formal observation contains a timed Name-column resize. The widened Location column is retained throughout the reused formal observations.

## Reproduction and files

Run `python3 audit-native-flow.py /absolute/path/to/evidence` against the original complete evidence directory. The script writes `native-full-flow-audit.json` beside that directory and does not modify it. The JSON contains all 300 per-observation checks, all 120 reset timings, the seven original rejected-layout events and accepted selection geometry, state counts, marker hashes, and unsupported source contracts.

This report does not pool earlier diagnostic runs or relabel their records. The earlier run with 11 insufficient geometry records remains a separate historical batch. It is not included in these 300 formal observations.
