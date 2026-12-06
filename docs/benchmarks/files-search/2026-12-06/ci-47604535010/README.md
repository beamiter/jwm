# Experimental watched-name search vs. Folio 0.8.5

This is a **single, isolated X11 benchmark of an unreleased JWM Files candidate**. It does not measure current `master`, either app's launch time, app-wide performance, macOS Finder, or Wayland performance. The candidate needs both the non-default `watched-name-search` build feature and `JWM_FILES_WATCHED_SEARCH=1`; every measured JWM result used the watched-name path. Publishing this report does not enable that path or change any runtime code.

## Results

| App (release builds) | Valid / attempted | P50 | P95 | Input actions |
| --- | ---: | ---: | ---: | ---: |
| JWM Files, paced experimental path | 32 / 32 | 599.84 ms | 638.30 ms | 5 |
| Folio 0.8.5, pinned source | 32 / 32 | 668.38 ms | 676.67 ms | 4 |

JWM was faster in all 32 matched pairs; median paired advantage was 68.80 ms (range 26.86–82.49 ms). P95 was 5.7% lower by nearest-rank estimation, with no invalid observations in either arm. **Folio still used one fewer automated input action.** These figures do not replace, or directly subtract from, another runner's historical results.

## Protocol and limits

- Fresh process, already-open search scope, warm local corpus of 100,000 synthetic files. Both apps searched for the same Unicode basename; duplicate paths under `alpha` and `beta` had different content. Targets alternated (16 of each per app) and the app order alternated in a balanced ABBA schedule.
- Same private Arch Linux X11 display, host and clock. The timed interval started at search invocation and stopped at the shared external GTK handler's GDK frame-clock after-paint event. Screenshot/OCR and file hash validation were not used as the stop clock. This is not a cold-disk or process-startup benchmark.
- An observation required the matching running executable path, visible selected target, exact opened path and SHA-256, and paint receipt. For JWM the raw app log independently confirmed the watched-name route; Folio's selected-row screenshot independently confirmed the target parent and content marker. Untimed same-window reopen correctness is separate from this fresh-process sample.
- Neither comparative Wayland latency, cold corpus behavior, resource use under real workloads, accessibility parity, nor day-to-day workflow quality is established here. Default staged search did not participate in these timed pairs.

## Evidence and replay

- [GitHub Actions run 47604535010](https://github.com/beamiter/jwm/actions/runs/47604535010), artifact `files-paced-pinned-folio-100000`, archive SHA-256 `43ee02e8d6be7a4ed2a0fbae24a271789a2ce18d3bb6808a47fe388751521147`.
- Exact [JWM checkout and validation fixture](https://github.com/beamiter/jwm/commit/5fd8211e4ff114aeab20cb3b22456571a82a28ef), tree `2f7a632a12ffdd19e19a9f9377e33dfd1b4edc6d`; Folio v0.8.5 pinned checkout `155b807249958fdda04a0a4e924b8bc9cec195e2`. Both release binary digest receipts are in the archive.
- After verifying the ZIP digest and extracting, run `python3 audit.py /path/to/extracted/archive > replay.json` then `cmp summary.json replay.json`. The auditor recomputes the distribution from all 64 observations and cross-checks the archive's manifest, actions, timings, app log and visual receipts. [summary.json](summary.json) preserves per-observation times, hashes and pairing after artifact expiry; replay of screenshot proofs requires the original ZIP.
