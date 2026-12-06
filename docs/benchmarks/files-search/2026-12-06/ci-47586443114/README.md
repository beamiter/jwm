# Watched filename search: staged versus catalogue, through document paint

The experimental catalogue shortened the observed **first** 100,000-file
search-to-open task from **917.450 ms to 437.068 ms P95**. It won all 32 matched
pairs. The same-panel follow-up was essentially unchanged (P50 320.985 ms versus
320.674 ms). This is evidence for a narrow workflow, not a change to shipping
defaults or an overall comparison against other file managers.

## Results

Times are milliseconds. Each size has 32 matched pairs and a fresh plus repeat
task per tested process. P95 is the nearest-rank observation. Positive paired
saving means the experimental route was faster. A smaller tail alone does not
mean the typical user will notice a change.

| Corpus | Task | Staged P50 / P95 | Watched P50 / P95 | Paired median saving | Watched wins |
| --- | --- | ---: | ---: | ---: | ---: |
| 10,000 | First search/open | 441.865 / 456.284 | 436.753 / 447.939 | 6.046 | 27/32 |
| 10,000 | Same-panel second search/open | 403.061 / 421.298 | 403.852 / 408.104 | 0.277 | 18/32 |
| 100,000 | First search/open | 896.241 / 917.450 | 428.894 / 437.068 | 467.506 | 32/32 |
| 100,000 | Same-panel second search/open | 320.985 / 326.842 | 320.674 / 329.510 | 0.942 | 21/32 |

For the first 100k task, the submit-to-selection interval fell from
568.960 / 593.614 ms to 104.217 / 106.356 ms (P50 / P95). Selection to verified
document paint was nearly identical: 245.729 / 248.049 ms versus
244.344 / 247.867 ms. This locates the improvement before selection, not in
the document handler. The observer's screen sampling is measured and reported
separately; the totals above are observed wall-clock times, with no subtraction.

## Protocol and provenance

- [Native X11 benchmark run 47586443114](https://github.com/beamiter/jwm/actions/runs/47586443114)
  checked out the [exact validation source](https://github.com/beamiter/jwm/commit/8ba572a0806e44c6acb4b040e2711e21c7edb9f4)
  (tree `a1462b2ccc12c7f966fc7822fe98a221e9eeafd1`). The matched arms used
  one release executable, SHA-256
  `8d3c777b67208864b99a7eeac209f4e3413f9a860607ac5d0c8a4cb690b29c91`.
  Staged and watched modes were explicitly selected and confirmed on both
  displayed pages. The instrumented staged route is not a pristine master build.
- Within each host and corpus, AB/BA order was balanced for two exact Unicode
  paths with the same basename. Both arms got the same five actions and the
  same warm filesystem corpus. The first clock starts with search invocation,
  not process startup; both arms launch a fresh Files process. The repeat
  uses the original panel and excludes the identical 800 ms think delay.
- All 256 document openings were independently audited. For each, both parent
  rows were visible, the exact selected native path and UTF-8 document body
  matched the corpus SHA-256, and the viewer acknowledged the GDK frame clock's
  after-paint boundary. The ZIPs include before-open/selected screenshots,
  application backend logs, source receipts and monotonic event records.
- The 10k runner was Intel Xeon Platinum 8573C (job 145882463180); the 100k
  runner was Intel Xeon 6975P-C (job 145882462978). Only same-size,
  same-host arm differences are valid. These figures do not compare the
  different hosts, physical hardware, Finder, Folio, or Wayland speed.
- [Separate native correctness run 47585652454](https://github.com/beamiter/jwm/actions/runs/47585652454)
  passed on isolated X11 and Wayland, including exact selection, stale cursor
  rejection, and safe fallback after a watched rename. The speed benchmark
  above is X11 only. There is no rollout, production mount/churn acceptance
  or Orca claim in this report.

## Recheck the receipts

Download the two artifacts from the exact benchmark run and extract into
`10000/` and `100000/` next to [audit.py](audit.py). The artifact UI keeps the
legacy `files-index-staged-native-` prefix; use these exact IDs and digests.

| Size | Artifact | ZIP SHA-256 |
| --- | ---: | --- |
| 10k | 15960858165 | `0fe5fdebec8350957e593bef99202458b09366724a22751f0513a25bb29abe0f` |
| 100k | 15960833625 | `769edfbefa6bb26282ef61f4bd8813ee1a6b9bece34c0c49188f1266412bcee9` |

Run `python3 audit.py 10000 100000`. It verifies source and binary identity,
corpus, per-pair routing, timing, screen receipts, visible-parent OCR, and opened
path/body integrity before calculating [summary.json](summary.json).
