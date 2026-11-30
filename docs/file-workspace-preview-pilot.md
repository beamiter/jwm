# Files acceptance: browse a run of images in Quick Preview

Measure actual rendered preview content, not title, spinner or decoded-object arrival. This protocol does not report performance results.

1. Generate the six images in a new disposable directory. Use one generated copy across the apps under test and verify the manifest SHA-256 values; different encoders may produce different bytes. Use the images directory only and sort ascending by name. Confirm each app's configured preview service, shortcuts, viewport and recording settings.
2. Report fresh open separately: start with the first file selected and no preview visible. Time from the open gesture to the first frame with the matching central color and marker bars. No warm-up may populate this measured state unless disclosed.
3. Report paced browsing: from the already-open first preview, move through the next five images, waiting for each body to match before the next gesture. Record every input-to-content interval. JWM uses Ctrl+PageDown inside the preview; use each app's native route and count extra actions.
4. Report burst browsing: from the already-open first preview, send the same requests at a fixed cadence (choose and disclose it, e.g. 80 ms). Measure final gesture to correct final body. Log skipped intermediate images separately from a wrong body under the current selected item or title. A cleared placeholder is not a wrong image. Timeouts and wrong images are failed trials.
5. Record title/selection and body in a single capture clock. Use a central sample in the image, not an app theme or border. Preflight a tolerable color range per capture, not by tuning against observed failures. Keep same-host Linux results separate from Finder on macOS; disclose app/OS versions, GPU/display backend, filesystem, viewport size, capture rate, preview service, and observable cache state. Publish count, median and nearest-rank P95 per mode plus wrong/skipped/timeout counts and input actions; label small samples as pilots.

The third JPEG is large but within JWM's explicit 8 MiB, 8,388,608-pixel and 8192-per-axis limits. Do not expect a visible skip or delay in every run. If contention appears, add a separate deterministic worker barrier experiment before attributing it to image decode. A controlled barrier is evidence for queue behavior, not real latency.

## Run the JWM Linux pilot

The opt-in runner exercises fresh preview windows and paced rightward
navigation. It uses an isolated 24-bit Xvfb server and the normal native
Files binary. The clock starts before `xdotool` sends the key and ends at
the first sampled preview-window pixels matching five points around the
center. This includes input dispatch and polling overhead. It does not
inspect the heading, measure compositor presentation or prove that no
incorrect intermediate frame appeared. A timeout fails the pilot. The optional
burst arm is described below. Cross-app measurements use the manual protocol.

From `crates/jwm_files`, build `cargo build --locked`. With Python/Pillow,
Xvfb, xauth, xdotool, libX11, and a private D-Bus session available:

```sh
fixture="$(mktemp -d)"
trap 'rm -rf -- "$fixture"' EXIT
python3 tests/make-preview-benchmark-corpus.py "$fixture/corpus"
dbus-run-session -- xvfb-run -a -s '-screen 0 1280x800x24 -nolisten tcp' bash -c '
  export JWM_FILE_PREVIEW_PRIVATE_DISPLAY="$DISPLAY"
  python3 tests/preview-x11-pixel-pilot.py "$1" "$2"
' preview-pilot "$PWD/target/debug/jwm-files" "$fixture/corpus"
```

“Fresh” means a fresh native Files process and closed preview before the
first gesture, not a cold filesystem cache: the fixture is generated
locally and its bytes are checked before the first trial. The displayed
results are for this controlled X11 profile, not Finder or a physical
display.

For a paired build-profile comparison, generate the fixture once, build
both `cargo build --locked` and `cargo build --release --locked`, then run
the same driver against `target/debug/jwm-files` and
`target/release/jwm-files` in fresh private Xvfb sessions on the same
runner. Report per-image values and sizes rather than ranking the pooled
paced median. CI runs the optimized arm on relevant pull requests and master
pushes, including changes to the decoder, preview UI, pilot or workflow.
A shallow push checkout without its previous tip also runs it. The CI order is debug then release; this is a small
comparative pilot, not a randomized or cold-cache benchmark. The
`release` executable is an optimized test build, not necessarily the
same build as a distribution package.

## Rapid navigation (optimized X11 pilot)

Use the same six-image SHA-256 manifest in a dedicated Xvfb session. Run the
pilot with `--burst` on the optimized Files binary to start with the verified red
image, then send three real Ctrl+Page Down inputs about 50 ms apart (green,
large blue JPEG, yellow). Record the actual dispatch offsets and the sampled
image transitions. Do not require the intermediate images to paint. Require
the last request to paint yellow and watch for an older image reappearing
during a 350 ms sample window. This complements rather than replaces the
paced run and does not change Files behavior.

Dispatch times are recorded just before xdotool, and frame observation times
are samples of X11 backing pixels, not compositor acknowledgments. A missed
50 ms target is visible in the receipt. The test cannot rule out a frame
between samples and does not measure a physical monitor, prove that every
trial overlaps a decode, or establish a comparison with another file manager.

## Large JPEG first open and return

Pass `--large` to the same driver to select the third listing row before the
timed Space. The process opens on blue, navigates to yellow with Ctrl+Page Down,
then returns to blue with Ctrl+Page Up. Each interval has its own pixel check
and label (`fresh-large`, `away`, `revisit-large`). CI runs this release scenario
with speculative reads disabled and enabled. Use `JWM_FILE_PREVIEW_PREFETCH=0`
to disable only speculative reads. Both arms exercise the decoded Fit cache.
After the timed center check, the driver locates the blue rectangle in the
window and verifies all three asymmetric white bars and intervening blue gaps.
Traced large-image trials require the bound revisit request to report a
decoded cache hit without a read or decode. The release `--rewrite` regression
uses its own disposable corpus copy. It writes a different valid JPEG of
identical byte length into the blue file's inode while yellow is displayed,
then checks for the new magenta pixels when navigating back.

Pass `--report NEW_DIRECTORY` to persist the manifest and append run metadata,
gesture starts, successful samples, burst observations and terminal status to
`events.jsonl`. Each event is flushed. If the process is killed, an unfinished
receipt may have a gesture without a completion or a final status. CI uploads
these directories as `quick-preview-receipts` even after a failed test.
The run record includes the tested executable SHA-256, GitHub SHA, X11 screen
geometry and configured renderer. The corpus manifest records dimensions,
compressed byte counts, image hashes and encoder versions.

With `JWM_FILE_PREVIEW_TRACE=1`, a reported run also saves the application
stderr separately for each trial. The two large-image CI arms enable traces;
the historical paced and burst arms use ordinary execution. Read internal
stage times relative to their request and compare them with the external
input-to-window-pixels interval. GTK frame callbacks and the Cairo/Xvfb
measurements do not supply physical presentation or GPU upload timings.

The release stage probe uses the same corpus and a separate private display.
It times in-memory JPEG decode, then drives GTK with already decoded Full and
Fit RGBA rasters. `stages.log` records each result. Use these controls for
attribution and the ordinary Files arm for product latency. The controlled
measurements come from independent runs and should not be added or subtracted
as if they were spans of a single frame.

For the in-memory decode measurements on a host without a display, build
the release example and run it against the generated large JPEG:

```sh
cargo build --release --locked --example preview-stages
target/release/examples/preview-stages "$fixture/corpus/images/03-large-blue.jpg" 5 --decode-only
```

The example reports the selected decoder, output dimensions and elapsed
time for each trial, alternating the order of Fit and Original.

## Stage attribution and cancellation regressions

The production trace distinguishes these intervals. All times are monotonic
wall-clock measurements, not CPU instruction counts:

| Field / interval | Meaning |
| --- | --- |
| `opened open_us` | Validate the parent/child and open a readable, pinned regular file |
| `read_end read_us` | Read the bounded compressed bytes, or verify a prefetched source |
| `prefetch_wait_us` | Time joining a matching speculative read; separate from the read itself |
| `header_us`, `alloc_us`, `decode_us` | Decoder header checks, explicit output allocation, codec execution |
| `orient_us`, `resize_us` | EXIF orientation and final area-average filtering |
| `texture_ready construct_us` | CPU-side `GdkMemoryTexture` construction only |
| `bound bind_us` | Assign the texture and image-view state on the GTK main thread |
| `bound` → `before_paint` | Wait until GTK starts a frame |
| `after_paint gtk_frame_us` | GTK frame service, including update/layout/paint; `-1` if binding occurred after that frame had started |
| External pixel sample | Input dispatch through the first observed correct X11 backing pixels |

`GdkMemoryTexture::new()` wraps CPU bytes; it does **not** prove GPU upload.
Cairo/Xvfb has no GPU-upload stage. A hardware renderer needs its own upload
and GPU-fence measurements. `after_paint` is not a physical presentation
receipt, and its frame interval includes work other than drawing this image.
Never subtract independent control-run medians to manufacture an upload time.
Only one frame observation is retained, and its handlers are disconnected on
completion, superseding requests or close, including windows that stop painting.

For a GTK-free reader/decoder profile, use the production core example:

```sh
cargo run --release --locked --manifest-path crates/jwm_file_core/Cargo.toml \
  --example preview_profile -- /absolute/path/image.jpg 20 640 480
```

It alternates Fit and Original, reopening through the same pinned-file reader
for every sample. Output includes byte counts, all decoder stages, and an RGBA
fingerprint computed **after** the timed interval. The fingerprint is a
same-toolchain diagnostic, not a cryptographic file-identity check. The corpus
manifest's SHA-256 checks remain mandatory. Add an EXIF-rotated input when
measuring orientation: the ordinary blue JPEG has orientation 1 and does not
exercise a nontrivial transform. No disk-cache eviction is attempted.

The JPEG filter uses known-opaque alpha and reuses horizontal source intervals;
PNG still averages premultiplied alpha. Rounding and pixel values are unchanged.
The extra interval table is at most 16 bytes per output column (128 KiB under
the existing 8192-axis limit). A larger accepted Fit raster retires smaller
rasters of the same file version before enforcing LRU, preserving room for
other files. The cache remains limited to 32 MiB / 64 entries. Those are cache
limits, **not** a total-process RSS limit: current textures, Original mode,
compressed input, decoder temporaries, GTK and the allocator also use memory.

### Native error, rapid reverse and close/reopen pilot

The regression runner keeps these checks separate from latency samples. From
`crates/jwm_files`, with an existing verified corpus:

```sh
python3 tests/test-preview-pixel-receipts.py
python3 tests/test-preview-regression-pilot.py
dbus-run-session -- xvfb-run -a -s '-screen 0 1280x800x24 -nolisten tcp' bash -c '
  export JWM_FILE_PREVIEW_PRIVATE_DISPLAY="$DISPLAY"
  exec python3 tests/preview-regression-pilot.py "$@"
' preview-regression "$PWD/target/release/jwm-files" "$fixture/corpus" \
  --report /new/receipt/directory --trials 2 --loops 4
```

The runner makes disposable copies for truncated JPEG/PNG cases, requires
`error` for the current request, verifies old image pixels disappear, and
then verifies a subsequent valid image. Rapid reverse navigation checks the
latest bound generation plus actual final pixels. Close/reopen cases observe
`read_end` and `decode_end` before sending Escape and retain the actual
`closed`/`worker_end`/`stale` order; a worker that finished before close is not
reported as an in-flight cancellation. Each terminal state is sampled for
at least 350 ms. Sampling cannot exclude a shorter frame between observations.
RSS/HWM are observations only; they are not asserted to return immediately
to the starting value after freeing a buffer.

Unix-domain Xvfb is the normal CI path. An executor using Xvfb's supported TCP
transport may use `127.0.0.1:N` only with matching
`JWM_FILE_PREVIEW_PRIVATE_DISPLAY`, `JWM_FILE_PREVIEW_PRIVATE_XVFB_PID` and
`JWM_FILE_PREVIEW_PRIVATE_XAUTHORITY` receipts. The harness checks the owned
live Xvfb process, exact server arguments and a single private 0600 MIT cookie;
an arbitrary DISPLAY or existing desktop is refused.

The deterministic GTK test holds a real decoded worker result behind a channel
barrier, supersedes or closes/reopens its preview, and then delivers the old
result through the production `finish()` path. It asserts that neither Fit
nor Original receives the stale texture. It also exercises current-image
success followed by an error clearing both paintables. Run it in its own test
process under the private display:

```sh
GDK_BACKEND=x11 GSK_RENDERER=cairo xvfb-run -a \
  cargo test --locked --manifest-path crates/jwm_files/Cargo.toml \
  native_preview_held_completions_cannot_paint_after_replace_or_reopen \
  -- --ignored --nocapture
```

This barrier tests delivery/generation handling rather than pretending that
every real-time key trial overlaps a codec call. The existing native JPEG
scanline-cancellation test separately proves early termination. Full PNG and
pure-Rust JPEG codec calls still have non-preemptible sections; cancellation
is checked around them, and their obsolete results are rejected.

Memory regressions use actual RGBA allocations with drop counters, not only
the cache's accounting integer. They cover 64-entry LRU, oversized single
rasters, Original bypass, cancelled cache hits, stale completion release,
shared display/cache lifetime, and increasing viewport sizes that must not
evict an unrelated image because of redundant old sizes.

### Diagnosing an intermittent X11 close/reopen failure

On master `9bcb0babad394fc22776b4bc4dc9bfb4de5fd134` two attempts of the same File Workspace run timed out at different boundaries. The first reached dispatch of Escape and timed out waiting for the request's `closed` receipt. The second timed out looking for the first preview window after the session's initial Space. The first failure's close-decode_end-2 trace shows request 3 finished and bound, then request 4 queued, closed, finished cancelled and was rejected as stale. The original check correctly kept waiting for request 3. The second failure's close-read_end-2 stderr had no preview request. A third attempt passed. A timeout identifies the last condition the pilot could verify. [Escape attempt](https://github.com/beamiter/jwm/actions/runs/46361136080/job/141656321958) · [initial Space attempt](https://github.com/beamiter/jwm/actions/runs/46361136080/job/141660027378) · [successful attempt](https://github.com/beamiter/jwm/actions/runs/46361136080/job/141706411398).

Two diagnostic branches were closed without merging. #438 ran additional synchronous xdotool focus/ownership queries around input; consecutive replies can describe different instants. In its four close cases, 3.95–4.15 ms elapsed between the original close-gesture timestamp and the added before-Escape receipt, with the Escape command still to be issued. [#438 measurement artifact](https://github.com/beamiter/jwm/actions/runs/46364484176/artifacts/15352067019). #440 checked focus just before dispatch, acknowledged the anchor selection and row after navigation, and polled GTK action and Escape receipts. GTK can handle model updates, focus changes or a worker message during those intervals. Checking focus before XTEST still leaves time for it to move. The additional logging also adds writes on the GTK thread. Neither experiment isolates a product fix. [#438](https://github.com/beamiter/jwm/pull/438) · [#440](https://github.com/beamiter/jwm/pull/440).

The #440 paired job used **one** Ubuntu 24.04 runner, one release executable, and one corpus. Six alternating pairs used a new private D-Bus session and Xvfb display per arm. Each arm invocation ran the full pilot with two trials, four reverse loops, and four close scenarios. Both scripts returned 0 on all six invocations and completed 24 close cases each. In each arm, the 12 read-end cases recorded a stale completion after close; the 12 decode-end cases recorded worker completion and binding before close. These counts describe that job and both gate orderings. [Paired job](https://github.com/beamiter/jwm/actions/runs/46374437186/job/141698536621) · [paired artifact](https://github.com/beamiter/jwm/actions/runs/46374437186/artifacts/15356551538).

#### Capture one trial

With the same release binary, corpus and private-display wrapper used above, set `JWM_PREVIEW_RACE_TRACE=1` on the regression pilot. Use the distro Python with python3-xlib, an Xvfb build with RECORD, x11-utils and x11-apps. The report directory must be new. From `crates/jwm_files`:

```sh
dbus-run-session -- xvfb-run -a -s '-screen 0 1280x800x24 -nolisten tcp' bash -c '
  export JWM_FILE_PREVIEW_PRIVATE_DISPLAY="$DISPLAY" JWM_PREVIEW_RACE_TRACE=1
  exec /usr/bin/python3 tests/preview-regression-pilot.py "$@"
' preview-race "$PWD/target/release/jwm-files" "$fixture/corpus" \
  --report "$fixture/race-run" --trials 2 --loops 4
```

The observer starts before the application. The driver retains the pilot's original XTEST commands, sleeps, focus calls, phase gates and polling deadlines. There is no focus query between click and Space or between the three Down keys. On the traced arm, the driver stamps the **existing** calls into a shared memory map before and after xdotool. GTK and the worker reserve fixed slots in a second mapping. They publish a complete record with one final sequence store. Each application process has 4,096 GTK/worker slots and 1,024 driver slots. There are no per-event file flushes or new acknowledgments on the gesture path; the observer writes from a separate process. The extra controller, callbacks, memory writes and server-side RECORD stream still consume CPU. The original arm leaves the new recorder disabled and uses the same executable and the pilot's pre-existing phase trace.

#### Reading a failure

The run receipt records the two first-row click coordinates. Earlier revisions
clicked (350, 72) twice. The current opener uses (350, 72) and the reopen uses
(390, 72) so rapid selections stay outside GTK's double-click distance on the
same row. Include both coordinates when comparing runs across revisions.

Each regression process gets up to 30 seconds to map its first owned listing
before the first gesture. An earlier process exit fails immediately. A startup
timeout reports the PID and available Linux process state. Discovery of the
preview and reopened window keeps its eight-second deadline.

Start with `outcomes.tsv` and the failing arm's `events.jsonl`, console and `<session>.stderr`. For example, `close-read_end-1` names the first trial that dispatches Escape after observing read_end. The failure hook captures focus, the X window tree and a private-display XWD image while GTK is still alive, after the failing assertion. The JSON records command errors if the app/display has disappeared. On a hard timeout, raw records can be the only available evidence. An observed assertion keeps its original exception and exit status even when collection also reports an error.

| Evidence | What to match |
| --- | --- |
| Driver and native X11 | The current session's successful getwindowpid calls identify the observed listing, old preview and reopened XIDs in order. Match click, Down, Space or Escape in the driver to server device events, core delivery records where available, FocusIn/Out and existing clients' SetInputFocus/GetInputFocus traffic. A device event has no recipient. GTK may use XI2, so a missing core delivery record alone is inconclusive. |
| GTK input and selection | Match window key events by hardware keycode, event time and modifiers. The GTK window cookie is process-local; role 1 denotes the browser, role 2 the preview. Use map/focus/destroy and XID observations to associate lifetimes. GTK focus kind is 0 none, 1 list, 2 grid, 3 editable, 4 button and 5 other. Look for primary-list or popup controller dispatch. Selection changes carry epoch, affected range, a six-row bitmask and model length. On Space, inspect the original committed-model predicate, pending scan, selected row, entry count, and the cursor's device/inode. Row 4294967295 denotes no unique selected row. |
| Window close | Follow popup Escape, the handler's dismiss decision, close request, generation reset, GTK unmap/destroy and native visibility/destruction. The old window can become invisible before the object is destroyed. A destroy event can also arrive after the pilot's failure during cleanup. |
| Decoder and pixels | Follow request_cause from previous active generation to successor: 1 open, 2 previous, 3 next, 4 viewport Fit upgrade, 5 size toggle. The historical successor's cause was unrecorded. Match request, worker start/end (0 success, 1 cancelled, 2 error), accepted/stale and image binding by generation within a single process. Read the original phase trace and five-point painted-pixel/retention assertions alongside this timeline. A worker ending after close may be safely rejected. Binding an old generation or an old sampled marker after reopening is actionable evidence. |

The merged `<session>.timeline.jsonl` uses local monotonic nanoseconds. Driver timestamps bracket a command, GLib timestamps have microsecond resolution, and X11 observer timestamps mark receipt of a batch. Use the X server's wrapping 32-bit millisecond timestamps, sequence numbers, window identity and request generations for within-stream ordering. Matching clock units cannot turn batch arrival into exact dispatch time. Read `<session>.counts.json` and the X11 completion footer before interpreting an absent event. Distinguish a recorder error, a pilot assertion, and an interrupted run in the results. Runner teardown may prevent the final upload.

Retain the original binary maps, X11 JSONL and per-session stderr even when decoding fails. After the writers stop, regenerate an available partial timeline with:

```sh
/usr/bin/python3 tests/preview_race.py "$fixture/race-run" close-read_end-1
```

A hole, overflow, incomplete X11 stream or missing GTK data is marked in the exported counts. A normal assertion failure never schedules extra synthetic input. Post-failure screenshots and focus snapshots describe the later state and should be read against the preceding timeline.

#### Cross-runner paired experiment

Dispatch **Quick Preview X11 race diagnostic** for the complete commit under study. With GitHub CLI, run from the repository root:

```sh
gh workflow run quick-preview-race.yml --ref master -f source_sha="$(git rev-parse HEAD)"
```

One job builds the locked Rust 1.92.0 release executable and creates the corpus. Three independent Ubuntu 24.04 VMs check the source, binary and corpus hashes. Each executes six original/traced pairs, alternating order between pairs and reversing the initial arm on replica 2. Each arm uses a fresh private display/session bus and runs errors, reverse and close scenarios in their existing order. A completed matrix schedules 72 close cases per arm (36 per phase per arm). Preserve the OS image version, boot identity, CPU, package versions, lockfile and binary hashes in each replica artifact; a different image, GTK version, architecture or self-hosted machine is a separate cohort.

Each runner records every arm's exit code and separately checks the expected four successful close receipts and final status. The job fails after collecting its other pairs if any arm failed or was incomplete. Count failed and incomplete *invocations* as well as completed close cases. Keep aborted subsequent scenarios out of the success denominator. Compare breakpoints and observed worker/close order by runner, gate and pair order. If only the original arm fails, retain its raw phase trace and failure snapshot and report possible observer influence. A failure confined to the traced arm needs a check for an observer error first. Zero failures across this matrix bounds the observations to these runs; the four scenarios per invocation share runner state and do not constitute independent estimates of a population failure rate.
