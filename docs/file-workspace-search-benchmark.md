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
`update-desktop-database`, `gsettings`, and the accessibility bus service.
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
enters the manifest query, obtains the actual result-set paths through the
file manager's own selection/copy flow, and chooses the requested duplicate
using the visible relative path. Extra copy, reveal, selection, and open
actions are counted. A dedicated text viewer is registered only in that state's
private profile; it hashes the bytes it actually opens, presents that content,
and supplies the independent open receipt. The manifest provides the expected
answer, not observed result paths or the opened payload hash. A content-only
hit, out-of-scope hit, indistinguishable duplicate, wrong open, timeout, or
unverified content cannot become a successful timing sample.

The clock starts at scoped-search input dispatch. AT-SPI inspection and X11
screenshots provide the observation boundary. The resulting intervals include
automation, accessibility polling and screenshot overhead. They are neither
human task completion measurements nor physical input-to-monitor presentation
measurements. Keep this timing method separate from the existing GTK
after-paint pilot and from hand/video timings. Application startup, initial
focus and corpus generation remain outside the task interval and are retained
as setup evidence. The declared timing method is
`xtest-to-atspi-visible-and-x11-capture-v1`.

Only the accessibility bus and registry service files may activate on the
private session bus. Tracker/miner services are not exposed there. This allows
comparison of the scoped on-demand task without accidentally indexing the real
home directory. It does **not** make the engines identical: JWM may build its
own process-local filename index while another app walks the tree. Record
these differences. The runner uses `on-demand-no-background-index` and
`reused-search-no-background-index` as state labels; these are not cold-cache
claims. OS cache stays `unknown`, and the runner never drops system caches.

An independent index preparation cost is `null` with a reason unless a separate
readiness boundary was actually measured. On-demand work remains included in
the query interval. Never infer zero index cost from a missing preparation
measurement, and never subtract overlapping worker microbenchmarks from this
end-to-end latency.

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
match. `timing_method` and `run_id` also participate in cohort grouping.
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

The orchestration exit status is 0 only when all requested states satisfy the
strict validator and all attempts pass; 1 means a report was preserved with
failures, unavailable states or insufficient formal samples; 2 means invalid
input or a setup error. If a driver crashes or its watchdog expires, completed
trial rows are retained and a failure receipt is added. A truncated JSONL tail
is preserved in `trials.interrupted.raw.jsonl` with its hash; complete rows are
recovered and the interruption is explicitly counted. No previous failure is
deleted to obtain 30 successes.

Run the orchestration regressions with:

```sh
python3 crates/jwm_files/tests/test-run-search-benchmark.py -v
```

The dedicated `.github/workflows/file-search-benchmark.yml` workflow provides
an isolated native runner and preserves raw artifacts even when the comparison
step fails. A completed unit test, preflight, worker benchmark or artifact
upload must not be described as a completed native comparison. Only actual
state receipts establish how many valid observations were collected.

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
