# Staged filename index: exact X11 first-open and same-panel repeat

This run compares the algorithm in [#531](https://github.com/beamiter/jwm/pull/531) with the eager index in its parent. It does **not** compare JWM Files with Folio or Finder.

| Corpus | Phase | Eager P50 / P95 | Staged P50 / P95 | Paired median saved |
|---|---|---:|---:|---:|
| 10,000 files | First open | 528.8 / 555.5 ms | 526.0 / 537.2 ms | 7.0 ms |
| 10,000 files | Same-panel repeat | 424.8 / 431.2 ms | 426.7 / 447.7 ms | −2.6 ms |
| 100,000 files | First open | 1,569.2 / 1,594.0 ms | 1,421.4 / 1,449.4 ms | 144.8 ms |
| 100,000 files | Same-panel repeat | 349.3 / 384.9 ms | 350.9 / 400.9 ms | −1.0 ms |

The staged implementation won all 32 matched 100k first-open pairs. All 256 painted opens across the two corpora passed the exact path and content checks. The repeated-open tails were about 16 ms higher in the staged arm on both corpora. However, the repeat query-submit-to-selection P95 was 54.50 → 54.29 ms at 10k and 48.52 → 48.66 ms at 100k. The observations do not establish repeat tail equivalence or attribute the remaining paint difference.

## Protocol and evidence

- 32 balanced AB/BA pairs per corpus, using two independent release builds on the same Arch Linux X11 runner within a cohort. The 10k and 100k jobs use different hosts and should not be pooled.
- The eager build is exact master `da083fd376189b2fbcb580d6bb07aeeadee8e1c8`. The staged validation build is `dccaeae7119ce8a60e91b39c6bac66254437ee6f`; all six implementation and test source files match the merged [#531 tree](https://github.com/beamiter/jwm/commit/bdc4498014e0cb51abc0c2b7b0889a729efd66a4).
- The warm-corpus first clock starts before opening the filename-search panel and ends at the GTK viewer’s after-paint receipt. For repeat, close the viewer, wait the same 800 ms outside the clock, replace the Unicode query in the same X11 panel, explicitly submit, and open the other same-name file. Neither arm is charged for app launch or the timed-outside pause. The two phases must open different identity-verified files.
- The observer records actions and image readiness; its cost is not subtracted. The compact JSONL records the underlying timings, target paths, full content and frame digests. The job artifacts have the complete traces and frames for as long as GitHub retains them.
- [Exact workflow run](https://github.com/beamiter/jwm/actions/runs/47567860470) · [10k job](https://github.com/beamiter/jwm/actions/runs/47567860470/job/145823625838) · [100k job](https://github.com/beamiter/jwm/actions/runs/47567860470/job/145823625543). [Integrated watched fixture](https://github.com/beamiter/jwm/actions/runs/47564911696) separately checks foreground preemption, a cursor reused across quiet expansion, and a watched rename.

These are warm X11 timing results for the pinned fixture, not cold-cache, hardware, Wayland timing, or overall file-manager rankings. Wayland correctness was checked in the PR, separately from this timing run.
