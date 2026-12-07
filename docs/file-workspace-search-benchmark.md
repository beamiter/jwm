# Files acceptance: find and open a specific duplicate name

This is a reproducible task protocol, not a performance result. It tests name matching under a selected directory and correct file choice, not full-text search, recursive traversal throughput, or a claim about any file manager being faster overall.

The [2026-12-02 execution report](benchmarks/files-search/2026-12-02/README.md)
preserves the actual runs and their evidence from that date.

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
4. Select the target result, then press **Enter** to open it from the search surface. Count every input. Stop the end-to-end clock once the target's content is visibly open. Check the distinct payload against the manifest. A wrong duplicate, missing row, timeout, or unverified payload is not a successful trial.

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

## Private native comparison runner

`crates/jwm_files/tests/run-search-benchmark.py` orchestrates the same task for
JWM Files, Nemo and Nautilus. It reuses the generator and receipt validator
above. The runner creates a **new absolute output directory** and refuses to
overwrite an existing one. It does not launch a desktop session, change the
current desktop's associations, or modify Image Viewer, Music, Notes or Video.
Each application/corpus/surface state gets a separate HOME, XDG configuration,
cache, data, state and runtime directory. A new D-Bus session and a private
1600×1000 Xvfb display are created for that state. Inherited display, Wayland,
session-bus and credential environment variables are not forwarded.

For a full run on an otherwise idle Linux reference machine:

```sh
cargo build --locked --release --manifest-path crates/jwm_files/Cargo.toml
/usr/bin/python3 crates/jwm_files/tests/run-search-benchmark.py \
  --output /tmp/jwm-search-comparison-NEW \
  --jwm-binary "$PWD/crates/jwm_files/target/release/jwm-files" \
  --build-label release \
  --apps jwm-files nemo nautilus \
  --files 10000 100000 --surfaces fresh reused \
  --samples 30 --max-attempts 60 --timeout-ms 60000
```

Choose a short output path because D-Bus and AT-SPI use Unix socket addresses.
The runner checks each state's runtime path against the 107-byte Linux address
budget, reserving 32 bytes for service socket suffixes. An overlong path is
recorded as `not_run` with a request to choose a shorter output path; it is not
misreported as an unsupported application.
The default system Python is `/usr/bin/python3`; override it with `--python`
when the required modules are installed in another interpreter. The environment
needs GTK 3 introspection, Gdk, AT-SPI introspection, `pyatspi`, `Xvfb`,
`xvfb-run`, `dbus-run-session`, `dbus-daemon`, `xdotool`, `xclip`,
`update-desktop-database`, `gsettings`, `xprop`, and the accessibility bus service.
JWM itself needs its normal GTK 4 runtime. The preflight checks real Unix
socket creation and binding as well as installed commands and Python imports:
exposed executables do not prove that a sandbox can create a private desktop.

Use `--preflight-only` to collect capabilities and the complete planned matrix
without running graphical trials. A blocked state produces one `not_run`
environment receipt with an explicit reason, rather than fabricated per-trial
latencies. A smaller `--samples` value is useful for a pilot; it does not lower
the formal 30-observation threshold. `--max-attempts` bounds retries and failures
remain in the record. Targets alternate between beta and alpha according to the
native driver schedule; each formal cohort must contain at least 15 successful
opens for each duplicate.

### Common task and timing

The driver invokes each file manager's scoped filename search using XTEST,
enters the manifest query, and selects the requested duplicate by its visible
relative path. It opens that result with Return in each file manager's native
search surface (`native-result-open`). JWM's fresh trial counts five inputs
from invoking search through opening the file. After the open endpoint, the
driver returns to the same JWM search window and verifies its X11 window ID,
query, completed page, result order and selected row. Reused trials check the
previous query, run a distinct query that completes with no matches, and
submit the benchmark query on that same window. The default matrix plans
twelve cohorts (360 successes). Record the exact driver revision when
comparing action counts or timing across runs. Historical JWM receipts retain
the `native-reveal-then-open` flow and the outcomes reported at the time.

A dedicated text viewer is registered only in that state's
private profile; it hashes the bytes it actually opens, presents that content,
and supplies the independent open receipt. The manifest provides the expected
answer, not observed result paths or the opened payload hash. A content-only
hit, out-of-scope hit, indistinguishable duplicate, wrong open, timeout, or
unverified content cannot become a successful timing sample.

The viewer pins both Gtk and Gdk to version 3 and emits its receipt after the
native `GdkFrameClock::after-paint` signal. This avoids an optional Python Cairo
foreign-structure dependency in a `draw` callback. The receipt records file-read,
after-paint and log timestamps; the independent auditor requires that order
before the driver's actual opened-content screenshot. This toolkit frame
boundary is defined in the [GTK 3 frame-clock source](https://github.com/GNOME/gtk/blob/3.24.41/gdk/gdkframeclock.c),
and does not claim physical monitor presentation.

The clock starts at scoped-search input dispatch. AT-SPI inspection and X11
screenshots provide the observation boundary. The resulting intervals include
automation, accessibility polling and screenshot overhead. They are neither
human task completion measurements nor physical input-to-monitor presentation
measurements. Keep this timing method separate from the existing GTK
after-paint pilot and from hand/video timings. Application startup, initial
focus and corpus generation remain outside the task interval and are retained
as setup evidence. The declared timing method is
`xtest-to-atspi-visible-and-x11-capture-v3`. Input is submitted as soon as the
search field is editable; in JWM it may overlap index construction through
the application's queued-search behavior. The driver does not wait for
index readiness before typing. PNG encoding and the hashing/writing of
screenshot and accessibility-tree artifacts are deferred until the task clock
has stopped. The viewer computes the actual opened-content SHA256 within the
task interval. Pixel acquisition and AT-SPI observation stay within the interval; each snapshot's duration and node count
and the aggregate observation cost are retained, without subtracting any
overlapping work from the measured latency. A shared frame can prove both the
first and both-results boundaries at the same timestamp.

Accessible names and a `showing` flag do not establish that layout has finished.
The native driver requires allocated result-row and path-text rectangles,
path text contained in its own row, and distinct non-overlapping rows before
counting a result as visibly distinguishable. GTK's transient 4×4 row and 0×0
label rectangles do not qualify. It saves the actual selection-basis tree and
checks that the XTEST point uniquely hits the instructed result. The independent
auditor additionally reconstructs JWM's path-label/row geometry from the saved
timing frames and selection evidence; it does not trust a driver's ready flag
or a lucky correct payload. A later correct open cannot repair an unsupported
earlier first/both timestamp. Pixel review remains necessary to detect clipped
or ellipsized text even when the rectangles have been allocated.

As soon as both paths are visibly distinguishable, selection and native open
proceed. Nemo and Nautilus may continue streaming the scoped search in the
background. Their positive completion state and entire selected result set are
checked **after** the content-open timestamp, with an independent
`--post-validation-timeout-ms` budget (default 60000). The driver keeps the
actual open timestamp if that audit fails, but the trial is not a successful
sample. Extra, missing, out-of-scope or content-only hits still fail. JWM's
completed last-page ordinal is checked before the native open. Returning to
the panel and checking its retained state also uses the post-validation time
budget. The clock for visible open excludes those checks.

The earlier `v1` driver serialized JWM index readiness before input, performed
artifact writes during the task and used a copied-path JWM open helper. Its
receipts are diagnostic evidence for that workflow only and cannot be pooled
with this native-workflow comparison. The intermediate `v2` driver used native
open but waited for full search completion before selecting in Nemo/Nautilus;
that is a different task from opening as soon as both results are usable, and
its observations remain diagnostic only. A setup/reset/warmup failure before the
measured search invocation is `not_run`; a failure after invocation remains
an attempted-query error or timeout.

Only the accessibility bus and registry service files may activate on the
private session bus. Tracker/miner services are not exposed there. This allows
comparison of the scoped on-demand task without accidentally indexing the real
home directory. It does **not** make the engines identical: JWM may build its
own process-local filename index while another app walks the tree. Record
these differences. The runner uses `on-demand-no-background-index` and
`reused-search-no-background-index` as state labels; these are not cold-cache
claims. OS cache stays `unknown`, and the runner never drops system caches.

An independent index preparation cost is `null` with a reason unless a separate
readiness boundary was actually measured. The on-demand work needed to reach
two usable paths and verified open is included in the task interval. Remaining streaming search and the complete-set
audit may continue after that endpoint; their full CPU or preparation cost is
not independently measured here. Never infer zero index cost from a missing
preparation measurement, and never subtract overlapping worker microbenchmarks
from this end-to-end latency.

### Evidence, statistics and qualification

The output includes `schedule.json`, `hardware.json`, `applications.json`,
`preflight.json`, the generated corpora, a machine-readable `index.json`, and a
readable `REPORT.md`. Each state retains metadata, the worker configuration,
process logs, `trials.jsonl`, the validator summary, and referenced traces and
screenshots. The schedule rotates application order by corpus and surface.
The hardware identifier hashes CPU, RAM, kernel, architecture, filesystem and
the controlled display setup; it does not collect a hostname or personal
machine identifier. JWM metadata records the checkout commit and binary hash;
keep the build provenance separately because those two identifiers alone do
not prove how a binary was built. Distribution app versions come from package
metadata, with a binary-hash fallback; GUI executables are not started just to
probe their version outside the private display.

New rows bind to the exact corpus with `corpus_file_count` and
`manifest_sha256`, the SHA256 of the manifest's **original bytes**. This prevents
mixing 10K and 100K runs, whose two target names and payloads intentionally
match. `timing_method`, `open_flow`, `run_id` and
`post_validation_timeout_ms` also participate in cohort
grouping. The strict comparative mode requires these labels on all rows,
including unavailable and failed states; legacy receipts are not silently
relabeled as the new workflow.
`receipt` is relative to the state's output directory; `receipt_sha256` hashes
that file's original bytes. Absolute paths, parent escapes, symlink escapes,
missing files and hash mismatches are rejected when evidence checking is on.
The integrity check does not itself establish that an image or trace proves
the claimed visible state; retain and review those artifacts.

To revalidate one state:

```sh
python3 crates/jwm_files/tests/summarize-search-trials.py \
  /tmp/jwm-search-comparison-NEW/corpora/10000/manifest.json \
  /tmp/jwm-search-comparison-NEW/00-jwm-files-10000-fresh/trials.jsonl \
  --evidence-root /tmp/jwm-search-comparison-NEW/00-jwm-files-10000-fresh \
  --require-comparative
```

The original two-positional-argument validator invocation remains supported.
`--evidence-root` may be used without `--require-comparative` to check a pilot's
artifact integrity. Formal qualification requires at least 30 successful
`observed` receipts, at least 15 successes per target, corpus binding, consistent
cohort metadata, and checked receipt files. Synthetic rows never qualify.

`comparative_ready` reports that sample and evidence qualification; it is not
a claim that all attempts passed or one application is faster. A cohort with
30 successes and one timeout can qualify and must still report its 1/31 error
rate. `all_trials_passed` remains false and the CLI exits nonzero. P50/P95 and
action statistics use successful trials only; every failed attempted query,
including timeout and wrong-open cases, stays in the error-rate denominator.
`unsupported` and `not_run` require reasons, are counted separately, and are
excluded from that denominator. With zero attempted queries, error rate and
latencies are `null`/N/A, not zero. The summary includes index preparation
statistics from successful trials and, separately, from all attempts where
that interval was measured.

A driver interruption has its own `outcome: "driver_interrupted"` environment
receipt, a reason, and `query_started: "unknown"`; it carries no task timings
or action count. Complete trial records prove their own queries, but their
existence does not prove that another query began before the driver stopped.
Such an interruption therefore adds neither a confirmed attempt nor a failed
query. `attempted` and `failed_attempts` retain the confirmed recorded counts,
`driver_interruptions` counts these diagnostic records, and
`attempt_count_complete` becomes false. `total_attempted` and the overall
`error_rate` remain null/unknown. `known_attempt_error_rate` describes only the
confirmed records and is not an estimate of the missing total. Even 30 balanced
successful observations cannot grant `comparative_ready` when the attempt
count is incomplete; their raw timings and descriptive statistics remain
available. A failure to spawn the child process is positively known to precede
any query and remains `not_run`.

The orchestration exit status is 0 only when all requested states satisfy the
strict validator and all attempts pass; 1 means a report was preserved with
failures, unavailable states or insufficient formal samples; 2 means invalid
input or a setup error. If a started driver crashes or its watchdog expires,
completed trial rows are retained and a separate `driver_interrupted` receipt
records the uncertainty; no extra query is inferred from the number of saved
rows. A truncated JSONL tail
is preserved in `trials.interrupted.raw.jsonl` with its hash; complete rows are
recovered and the interruption is explicitly reported. This classification
adds no logging within the task clock and does not change v3 timing. No
previous failure is deleted to obtain 30 successes, and legacy receipts are
not rewritten.

After the native CLI returns normally and finishes cleanup, it writes
`native-completion.json` outside the task clock, binding the run, application,
surface and return code. The parent accepts exit status 0 or 1 only with this
matching marker and retained trial records. Python also uses status 1 for an
unhandled exception, so that status alone cannot establish normal completion.
A missing, malformed or mismatched marker produces `driver_interrupted` for
a process that started. This marker is required for new executions; it is not
retroactively added to historical artifacts.

Run the orchestration regressions with:

```sh
python3 crates/jwm_files/tests/test-run-search-benchmark.py -v
python3 crates/jwm_files/tests/test-search-benchmark-native.py -v
```

The dedicated `.github/workflows/file-search-benchmark.yml` workflow provides
an isolated native runner and preserves raw artifacts even when the comparison
step fails. A completed unit test, preflight, worker benchmark or artifact
upload must not be described as a completed native comparison. Only actual
state receipts establish how many valid observations were collected.

CI first opens both duplicates once in each application's 10K fresh and reused
states. Those twelve diagnostic observations live under `pilot/` and stay
outside the formal matrix. The full matrix runs only if all twelve opens pass.
When an open fails, CI saves the full matrix as `not_run` and records the
blocking adapter check in `pilot/gate.json`. CI publishes the pilot evidence
early and runs the independent index diagnostics on the same host once the
pilot passes.

`audit-search-benchmark.py` independently checks original receipts, manifest
bindings, timing arithmetic, task actions, actual opened content, and referenced
PNG/accessibility-tree hashes. Optional `--ocr` checks the saved pixels with
Tesseract English; it does not run inside the task clock. OCR ambiguities
require inspection of the original image or lossless cropped region and do
not silently change application outcomes. Zero successful observations is an
explicit non-successful audit result. A formal comparison needs both the
statistical qualification and reviewed visual evidence.

```sh
python3 crates/jwm_files/tests/audit-search-benchmark.py \
  /tmp/jwm-search-comparison-NEW \
  --output /tmp/jwm-search-audit-NEW --ocr --workers 2
```

### Repeated index preparation diagnostic

`profile-search-index.py` also wraps the existing
`index_worker::tests::search_build_breakdown` test executable. It starts a new
process for each observation, keeps the native output and its SHA256, validates
the corpus count and mode, and reports P50/P95 separately for each mode. For
example, after `cargo test --locked --release --no-run` in `crates/jwm_files`,
use the emitted release test executable path:

```sh
python3 crates/jwm_files/tests/profile-search-index.py \
  --test-binary /absolute/path/to/release/deps/jwm_files-TEST_HASH \
  --manifest /tmp/jwm-search-comparison-NEW/corpora/100000/manifest.json \
  --output /tmp/jwm-search-index-100k-NEW \
  --samples 30 --modes attach
```

Repeat for the 10K corpus, or pass `--modes walk watch build attach` to rotate
all diagnostic modes. The `attach` interval reaches the actual UI worker's
index readiness; it excludes user input, painting, selection and content open.
It therefore remains a component diagnostic, never an extra successful GUI
observation and never a substitute for Nemo/Nautilus index costs. Keep its
machine/build provenance and raw evidence with the end-to-end report, and do
not combine measurements from different hosts.

The component wrapper additionally saves each child process's `wait4` resource
receipt, including user/system CPU time and Linux peak RSS in KiB. These are
whole-process costs (startup, assertions and teardown included), not an index
allocation delta. It does not subtract cumulative `RUSAGE_CHILDREN` maxima.
Missing measurements remain null. The source uses in-memory SQLite for
build/attach, but persistent disk bytes have not been independently measured
and are not reported as a measured zero.

### Adapter source references

The adapter assumptions were checked against the upstream Nemo 6.0.2 and
Nautilus 46.2 sources. These references explain the selected controls; actual
GUI compatibility and performance still require receipts from the installed
versions recorded in `applications.json`.

| Application | Requirement | Primary source |
|---|---|---|
| Nemo | Filename and content queries are separate; the filename field is submitted with Return | [query editor](https://github.com/linuxmint/nemo/blob/6.0.2/src/nemo-query-editor.c), `nemo_query_editor_get_query`, `entry_activate_cb` |
| Nemo | The literal fixture query has no wildcard/escape characters and follows substring matching | [advanced search engine](https://github.com/linuxmint/nemo/blob/6.0.2/libnemo-private/nemo-search-engine-advanced.c), `word_strstr`, `visit_directory` |
| Nemo | Stop/Reload visibility follows the native loading state | [window](https://github.com/linuxmint/nemo/blob/6.0.2/src/nemo-window.c), `nemo_window_sync_allow_stop` |
| Nemo | The explicit no-results page follows completed loading | [window slot](https://github.com/linuxmint/nemo/blob/6.0.2/src/nemo-window-slot.c), `view_end_loading_cb` |
| Nautilus | Recursion is explicit and full-text search can be disabled | [preferences schema](https://github.com/GNOME/nautilus/blob/46.2/data/org.gnome.nautilus.gschema.xml), `recursive-search`, `fts-enabled` |
| Nautilus | Text changes search automatically; Return activates the selection | [query editor](https://github.com/GNOME/nautilus/blob/46.2/src/nautilus-query-editor.c), `entry_changed_internal`; [window slot](https://github.com/GNOME/nautilus/blob/46.2/src/nautilus-window-slot.c), `query_editor_activated_callback` |
| Nautilus | Final selection status and the empty-results page are gated by loading completion | [files view](https://github.com/GNOME/nautilus/blob/46.2/src/nautilus-files-view.c), `real_floating_bar_set_short_status`, `real_check_empty_states` |
| Nautilus 46.4 | Its query-editor container may have no AT-SPI Text interface; the native window title is generated from the current query text | [query model](https://github.com/GNOME/nautilus/blob/46.4/src/nautilus-query.c), `nautilus_query_to_readable_string`; [query editor](https://github.com/GNOME/nautilus/blob/46.4/src/nautilus-query-editor.c) |
| GTK 4.14 | Screen-coordinate extents return zero origins; window-coordinate extents include ancestor offsets | [AT-SPI component](https://github.com/GNOME/gtk/blob/4.14.5/gtk/a11y/gtkatspicomponent.c), `translate_coordinates_from_accessible` |

The GTK 4 adapter retains raw window/screen extents, the actual X11 top-level
origin and CSD frame extents when deriving screen coordinates. The selected
row and native open result must confirm that the input reached the intended
control. A visible accessible path alone is insufficient if the actual pixels
are ellipsized. The private framebuffer and the primary file-manager windows
use the same 1600×1000 size. Native dialogs, including JWM's modal search panel,
retain the application's own size; their actual X11 geometry is saved in the
trace and is not described as identical across apps. Nemo's Name/Location
divider is adjusted with real pointer input during setup so the
two directory paths can be distinguished. Renderer configuration is included
in the hardware/setup fingerprint; `GSK_RENDERER=cairo` is a requested runtime
configuration, not a claim of independently measured rendering internals.

For JWM the final page's ordinal range must also agree with the observed row
count. Merely seeing two expected rows and a last-page label would otherwise
miss an extra result outside the viewport. Receipt integrity checks do not
interpret pixels: review saved screenshots for clipped or ellipsized path
labels before treating a sample as a visual comparison.

### Folio adapter smoke, not a comparison row

[Omarchy 4.6](https://omarchy.org/news/2026/12/omarchy-4-6/) introduces
Folio as its Files app. The initial probe built upstream [Folio v0.8.4 at
`e759cc99`](https://github.com/omacom/folio/tree/e759cc99ce18edfa1c59a0c206d8f160019fb20c).
That identifies the source under test, not the package from an installed
Omarchy system.

[Run 47486729213](https://github.com/beamiter/jwm/actions/runs/47486729213)
used Arch Linux, Qt 6.12.1, a private X11 display, and the existing 10K
duplicate-name corpus. The first Down selected the alpha result; a fresh
window with two Down presses selected beta. Return handed both exact
paths to the same isolated GTK benchmark viewer. Its frame-clock records
verified the full SHA-256 and text against the fixture. The artifact
includes pre-open and painted-viewer screenshots, independent receipts,
and build and runtime provenance. The test did not use a copied or
injected expected path to open the file.

The two observations are a correctness smoke test, not a performance
sample or evidence that Folio, JWM, Nemo or Nautilus is faster. The
fixed waits, environment and app versions differ from the existing
comparison; do not combine them. Before scoring Folio, run all managers
on the same X11 host with a compatible Qt version, preserve exact
selection and painted-open verification, and interleave at least 30
observations per supported state and corpus size. Treat continuity
after returning from an opened file as a separate task: prove that the
original search surface and scope survive, then open the other result
and verify its different digest without silently rerunning the search.

### Same-query return and second-open pilots

On the 10K duplicate-name fixture, both managers opened two different
files from **one** submitted query, with no refresh or re-entry. These
are independent correctness pilots, not a same-host comparison:

| Manager and fixture | Native route and result |
| --- | --- |
| [Folio v0.8.4, run 47490300410](https://github.com/beamiter/jwm/actions/runs/47490300410), private Arch X11 with Qt 6.12.1 | Down and Return opened alpha. After closing the text viewer, the same Folio window and process opened beta with Down and Return. |
| [JWM Files, run 47491917809](https://github.com/beamiter/jwm/actions/runs/47491917809), release build from master `d09ec8a` plus diagnostic-only harness, private Ubuntu X11 | Selected beta and pressed Return. After closing the viewer, AT-SPI verified the original query, list order and selection in the same search window. Selected alpha from those results and pressed Return. |

The independent GTK text handler recorded two ordered after-paint
receipts per pilot. The exact path, full SHA-256 and decoded text matched
for each result. The JWM artifact includes `same-query-pair.json`, both
viewer captures and a native-completion status of 0. Its workflow still
returned 1 at the separate comparative validator because a single pair
does not meet the required sample counts, not because either native
open failed.

Do not use these observations for a latency or action-count ranking:
the hosts, selection routes and observation overhead differ. A formal
return-and-second-open comparison must interleave both target orders on
one compatible host, define the second-open timing boundary, and tally
failures as well as successes.

### Same-host Folio and JWM correctness preflight

[Run 47547419076](https://github.com/beamiter/jwm/actions/runs/47547419076)
built release binaries for [Folio v0.8.5 at
`155b8072`](https://github.com/omacom/folio/tree/155b807249958fdda04a0a4e924b8bc9cec195e2)
and JWM Files from the `64459b9` product tree. The diagnostic commit
`9c5d2a24` adds only benchmark fixtures on top of that tree. Each
corpus-size job ran both binaries on the same private Arch Linux X11
runner and reused the same corpus and exact manifest. The 10K and
100K jobs are separate hardware observations; do not pool them.

| Corpus | JWM fresh search | JWM reused search | Folio second open from one query |
| --- | --- | --- | --- |
| [10,000 files](https://github.com/beamiter/jwm/actions/runs/47547419076/artifacts/15944222789) | 2/2 exact opens | 2/2 exact opens | 2/2 exact opens |
| [100,000 files](https://github.com/beamiter/jwm/actions/runs/47547419076/artifacts/15943857848) | 2/2 exact opens | 2/2 exact opens | 2/2 exact opens |

Both apps opened both same-named Unicode files through the native
default action. The controlled GTK handler recorded the exact paths
and payload SHA-256 after paint. In this Folio version and private Qt
fixture, the AT-SPI app tree was present but did not identify the two
result rows or their selection. The independent Folio check instead
verified the visible full parent path and unique preview text in the
selected details pane before Return. The screenshot digest binds each
selection audit to its saved frame. A swapped-target offline check of
the preceding 10K captures rejected both incorrect selections. This
does not generalize to the accessibility of other Folio views or builds.

This is a shared-host correctness preflight, **not** a timing or
action-count comparison. The JWM reused state and the Folio one-query
pair exercise different tasks. The order was not interleaved, the Folio
pilot contains fixed waits, and the sample counts are insufficient.
A separate timed comparison should interleave matching task states on
each host, use the same clock boundary for invoking search and the GTK
handler's after-paint receipt, record observer work separately, and
retain failed as well as successful attempts. Do not put screenshot
encoding or offline OCR in a timed interval. Keep the previously
defined native result-readiness metrics separate if the two apps'
observations cannot be made equivalent.

### JWM and Folio: interleaved fresh search comparison

[Run 47551330775](https://github.com/beamiter/jwm/actions/runs/47551330775)
compared the `64459b9` JWM Files release build with Folio v0.8.5 on
warm synthetic duplicate-name corpora. The builds ran in the same
private Arch X11 session within each file-count job. This is **fresh
application process**, not a cold filesystem cache test. Neither the
hosts nor the absolute times are pooled across corpus sizes.

Each size ran 32 pairs, balanced across the alpha and beta targets
and the two app orders. All 128 attempts opened the independently
verified exact relative path and SHA-256. Timing started just before
native search invocation and ended at the controlled GTK viewer's
GDK after-paint receipt. Both adapters used in-memory visual readiness
checks, with screenshot encoding and OCR after the endpoint. Observer
time is recorded, not subtracted. An action is one bound input command;
clipboard staging and observer probes are not counted as user actions.

| Warm corpus | Manager | Valid / attempted | P50 | P95 | Actions |
| --- | --- | ---: | ---: | ---: | ---: |
| 10,000 files | JWM Files | 32 / 32 | 0.434 s | 0.460 s | 5 |
| 10,000 files | Folio | 32 / 32 | 0.546 s | 0.568 s | 4 |
| 100,000 files | JWM Files | 32 / 32 | 1.850 s | 1.901 s | 5 |
| 100,000 files | Folio | 32 / 32 | 0.706 s | 0.729 s | 4 |

P50 is the median; P95 is nearest rank. JWM was faster in all 32
10K pairs, while Folio was faster in all 32 100K pairs. At 100K the
median from query dispatch to selection was 1.465 s in JWM versus
0.381 s in Folio. This interval includes foreground lookup or index
construction, result rendering and visual observation; it is **not**
an isolated index measurement. Median visual capture work in that
cohort was 28.513 ms for JWM and 11.294 ms for Folio. This points to the
100K first-result path as the next place to instrument and optimize,
rather than attributing the entire difference to the index.

[Audit summary](benchmarks/files-search/2026-12-05/ci-47551330775/summary.json) ·
[10K audited trial rows](benchmarks/files-search/2026-12-05/ci-47551330775/fresh-10000.jsonl) ·
[100K audited trial rows](benchmarks/files-search/2026-12-05/ci-47551330775/fresh-100000.jsonl).
The original artifacts retain the screenshots, complete receipts and
fixture manifest. These timings do not establish a ranking for reused
search, cold storage, physical-display presentation, Finder or overall
file-manager experience. Do not combine them with the earlier
JWM/Nemo/Nautilus protocol.

### Orca preview speech pilot

The [December 7 caret-reset follow-up](benchmarks/files-search/2026-12-07/orca-current-line.md)
verified current-line speech in both duplicate orders and records the
bare-key and full-lifecycle controls separately.

[Run 47506432657](https://github.com/beamiter/jwm/actions/runs/47506432657)
used Orca 50.3, GTK 4.22.4 and an isolated X11/Openbox session with a
private speech sink. It tested JWM master `eb67520` plus a test-only
pause in the native Files fixture. It did not change the application.

The stock GTK read-only text control passed first. For each of two
same-name search results in JWM Files, the test opened the text preview,
focused the body with Tab, and used
[Orca Find](https://gnome.pages.gitlab.gnome.org/orca/help/howto_orca_find.html)
(desktop layout: KP Delete) with a substring of the body. After the Find
dialog closed and speech settled, KP 8 requested the current review line.
Find also announced no match in the trace; this is not proof that it
successfully positioned the review cursor. Both full body lines, not just
the typed substring or the path, nevertheless completed
on Speech Dispatcher. The recorded PCM was non-silent; this is an
utterance-lifecycle check, not audio transcription. Escape returned focus
to the original result in both cases.

The [evidence artifact](https://github.com/beamiter/jwm/actions/runs/47506432657/artifacts/15927177523)
contains the source revision, native focus receipts, Speech Dispatcher
trace, exact completed message IDs (alpha 51, beta 75) and captured WAVs.
In this single pair, the alpha body waited about 13.74 s from queueing to
speech start; beta began immediately (under 1 ms at the observed boundary).
The alpha delay is a reason to measure queueing separately, not a
representative latency estimate. This pilot does not establish automatic
body speech, bare KP 8 without Find, Wayland parity, or general
accessibility readiness.

### Staged index: eager versus staged release on the same host

The [large-root search optimization report](benchmarks/files-search/2026-12-05/ci-47567860470/README.md)
keeps 32 matched first-open and same-panel repeat pairs per size. It compares
[#531](https://github.com/beamiter/jwm/pull/531) with its eager parent, not with
Folio. Under the same-host 100K X11 fixture, first-open P50 was 1.569 → 1.421 s.
See the separate repeat tails and compact painted-open receipts in the report.
