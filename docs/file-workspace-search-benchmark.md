# Files acceptance: find and open a specific duplicate name

This is a reproducible task protocol, not a performance result. It tests name matching under a selected directory and correct file choice, not full-text search, recursive traversal throughput, or a claim about any file manager being faster overall.

## Fixture

In a disposable workspace run:

```sh
python3 crates/jwm_files/tests/make-search-benchmark-corpus.py /absolute/path/to/new-corpus
```

The output directory must not already exist. Open its `search-root` as the search scope. The fixture contains 10,000 files, including two identically named `机房交接.txt` files under different relative paths and a content-only decoy. A third identical name is outside the search root. The sibling `manifest.json` records the exact relative paths and payloads.

## Trial

1. Start at the root with the file manager focused. The trial target is the file under `projects/beta/records`; use `projects/alpha/records` on alternating trials.
2. Start the clock when invoking the file manager's scoped search. Search for the exact query from the manifest as a **filename substring**, limited to the selected directory and descendants. In JWM Files use **Ctrl+Shift+F** or **操作 → 查找子目录文件名**. Do not start from a terminal, a known full path, or a preselected result.
3. Record when both intended rows are first visible and distinguishable by path. Also record any in-scope content-only or out-of-scope results; those are incorrect for this mode. If filename filtering or scoped search cannot be configured, report the limitation rather than substituting a different task silently.
4. Use the app's own reveal/open flow. If none exists, copy the selected result path (or URI) and open it with the file manager or a text viewer; in JWM Files the copy action is **复制完整路径**; include every extra user action. Stop the end-to-end clock once the target's content is visibly open. Check the distinct payload against the manifest. A wrong duplicate, missing row, timeout, or unverified payload is not a successful trial.

For repeated trials, record results separately for a fresh search surface and for a subsequent query on a reused surface, where supported. Record OS and app versions, hardware, filesystem, display backend, locale, indexing state and whether it is known, search mode, recording method, and whether any setup time was excluded. Do not call a freshly opened window or panel a cold filesystem cache. Do not drop system caches. If background indexing is a prerequisite, record that separately and keep its state consistent inside each trial set. For Linux comparisons use the same machine and filesystem for JWM Files, Nemo and Nautilus; report Finder in a separate macOS cohort and do not attribute hardware differences to the apps.

Report planned and completed sample counts, median and P95 latency to distinguishable rows and to verified open (successful trials only, nearest-rank P95), user actions, failures, and the timeout used. Use at least 30 trials per supported state for a comparative result, or label smaller samples a pilot. Preserve failures alongside timings; do not average them away. Automated probes and human/video timings should be labeled separately.

## 100,000-file worker and UI pilot

From the repository root, build a separate disposable corpus. The generator
requires a new destination. Directory creation and fixture validation are
outside the measured intervals.

```sh
python3 crates/jwm_files/tests/make-search-benchmark-corpus.py /tmp/jwm-search-100k --files 100000
export JWM_FILE_SEARCH_PILOT_ROOT=/tmp/jwm-search-100k/search-root
cd crates/jwm_files
cargo test --locked --release bench_ui::search_worker_100k -- --exact --ignored --nocapture
GDK_BACKEND=x11 GSK_RENDERER=cairo GTK_A11Y=none \
  dbus-run-session -- xvfb-run -a -s '-screen 0 1280x800x24 -nolisten tcp' \
  bash -eu -c 'export JWM_FILE_SEARCH_PRIVATE_DISPLAY="$DISPLAY"
    exec cargo test --locked --release \
      bench_ui::scoped_duplicate_search_pilot -- --exact --ignored --nocapture'
```

The tree has 100,000 regular files and 6,007 directories including the root.
The worker pilot times attachment through completed indexing, checks the
scope survives a close/reopen, verifies every raw key of 99,997 common
matches across 2,000 pages against the generator's expected names, and
collects 100 timings each for a selective name, a long miss, an absent Unicode
scalar and a missing pair of individually present scalars. It also reports
process peak RSS growth when procfs provides it. Time per request includes dispatch and reconciliation.
The worker pilot runs without displaying a GTK window.

The private X11 pilot needs `xdotool`. Its first search in a fresh process
uses XTEST for Ctrl+Shift+F, paste of the exact Unicode query, and Return.
It reports dispatch of Ctrl+Shift+F to client after-paint of both distinct
paths, plus the narrower interval from dispatch of Return. The first includes
the panel opening and scripted clipboard paste but excludes initial X11
focus setup. The index starts when the panel opens, before Return. Later
samples use GTK signals and can reuse the recent index for the same root.
Keep these measurements separate; the controlled viewer is not an OS
handler, and GTK client paint does not measure presentation to a monitor.
Debug CI verifies correctness. Measure comparative performance on a fixed
release reference machine using the task protocol above.

## Optional cold index attribution

Use a newly generated corpus as above. Each sample starts a separate process
with no reusable index, but OS file caches are untouched. Run on a fixed
release machine; rotate the mode order and report each trial and filesystem.

```sh
# From crates/jwm_files after generating the corpus:
export JWM_FILE_SEARCH_PILOT_ROOT=/tmp/jwm-search-100k/search-root
export JWM_FILE_SEARCH_PROFILE_FILES=100000
cargo test --locked --release --no-run
for modes in 'walk watch build attach' 'watch build attach walk' \
             'build attach walk watch' 'attach walk watch build'; do
  for mode in $modes; do
    JWM_FILE_SEARCH_PROFILE_MODE="$mode" cargo test --locked --release \
      index_worker::tests::search_build_breakdown -- --exact --ignored --nocapture || exit
  done
done
```

`walk` measures descriptor-relative enumeration only. `watch` adds directory
watch setup. `build` also creates a fresh process-local SQLite database and
commits the complete watched index. `attach` measures the actual UI worker
from attachment through readiness, including mount checks and publication.
All modes check identical corpus counts. The index modes also verify the two
exact duplicate filenames after the timer stops. These timings overlap; the
differences are diagnostic, not measured component durations. Do not compare
them to input-to-paint or to a different file manager's search time.

## Summarize comparable trial receipts

Keep one UTF-8 JSON object per attempted trial, including failures and
unsupported modes. Keep the original recording or trace behind each receipt.
From the repository root:

```sh
python3 crates/jwm_files/tests/summarize-search-trials.py \
  /tmp/jwm-search-100k/manifest.json trials.jsonl > search-summary.json
```

Each row needs a unique `trial` ID and these cohort fields: `app`,
`app_version`, `os` (with version), `machine` (stable hardware/setup ID),
`filesystem`, `display`, `locale`, `build`, `recording`, `surface`,
`index_state`, `os_cache`, and `timeout_ms`. Use `unknown` for cache
state when not verified; a fresh window is a surface condition, not
evidence of a cold OS cache. An actual observation needs
`evidence: "observed"` and a `receipt` reference to its recording or trace.
Use `evidence: "synthetic"` for simulated inputs; these remain separate.

Set `outcome` to `timeout` or `unsupported` when applicable. Otherwise use
`observed` and record:

- `scope` and `query` from the manifest, and
  `mode: "recursive-filename-substring"`. Record the entire result set as
  `result_paths`, using corpus-root-relative paths for in-scope rows and a
  distinct reported path for an out-of-scope row. Record
  `paths_distinguishable: true` only when the user could distinguish the two
  paths in the tested interface.
- `expected_target` from the trial instruction, `opened_path` actually
  selected, and `opened_sha256` computed from the opened file's bytes
  after viewing it. Do not infer the opened content from the search result
  or reuse the expected hash as observation.
- `first_correct_ms`, `both_correct_ms`, and `verified_open_ms` elapsed from
  invoking search to the first correct visible row, both correct visible
  and distinguishable rows, and the target's content visibly open,
  respectively. Keep the Return-to-client-paint metric from the X11 pilot
  separate; it is not this clock. Record `actions` and, if measured, a
  separate `index_prep_ms` interval.

Keep the scheduled sample counts and raw receipts with the report. The
summary counts recorded trials, lists failures, and calculates median and
nearest-rank P95 from successful trials only. Exit status 0 means all
recorded trial rows passed, 1 means a report was emitted with trial failures
or unsupported cases, and 2 means input was invalid. The 30-observation
flag is only a sample-count check. It does not validate the referenced
recordings or establish a comparative result. Compare only matched
reference hardware, release builds, search modes, timing methods, index
state, and any known OS cache state. Keep the Finder cohort separate.

Run the receipt CLI regression tests with:

```sh
python3 crates/jwm_files/tests/test-summarize-search-trials.py -v
```
