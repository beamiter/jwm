# Performance contract (Phase 5)

This document is the contract behind `jwm-tool perf`: which scenarios are
measured, which regression budgets apply, and the labeling rules that make two
results comparable at all. The machine-readable side lives in
`tools/perf_contract.rs` (schema, budgets, comparison) and is what CI or a
reviewer actually runs; this page explains it.

Two principles carry the whole contract:

1. **Every result is labeled.** A baseline permanently records the CPU, GPU,
   driver, kernel, backend, renderer API, resolution, and a fingerprint of the
   effective configuration file. `jwm-tool perf compare` refuses — it does not
   merely warn — when either side is missing label fields or when the labels
   identify different systems or configurations. Unlabeled results from
   different machines are different benchmarks, never comparable points on one
   curve.
2. **Skips are recorded, not silent.** A scenario the running session cannot
   measure (no compositor, counter not compiled in, no input timestamps) is
   written into the baseline as `skipped` with its reason. When the baseline
   has no measurement either, comparison reports the pair as *not
   comparable* instead of quietly passing it. A skip only in the candidate —
   the baseline measured the scenario — is a regression, not a
   not-comparable pair, with two exceptions whose presence depends on how
   the session was recorded: `input_latency` (the compositor sampled input
   during measured frames) and `allocation_steady` (a jwm built with
   `alloc-counter`). A candidate that lacks only those is reported as not
   comparable.

Recorded scenarios include `measurement_kind`, `source`, `clock_domain` and
`workload` under `measurement`. X11 samples use a monotonic CPU clock from
the latest observed pointer event to the return of a successful swap.
Wayland DRM/KMS uses the same clock through the end of a compositor render pass.
Benchmark frame timings describe CPU render-pass durations, including CPU
waits. GPU duration and input-to-photon latency require separate measurements.
`ambient` and `waterlily_paced` workloads differ.
Comparison refuses changed semantics, including an older unlabelled sample
against a newly labelled one: re-record the baseline under matching conditions.

## Recording

```
jwm-tool perf record                # writes perf/baselines/<label>.json
jwm-tool perf record --out my.json --frames 300 --warmup 60 --idle-seconds 10
jwm-tool perf compare baseline.json candidate.json   # exit 1 on regression
jwm-tool perf budgets                                # print the budget table
jwm-tool perf kms --seconds 10                       # native per-output event deltas
jwm-tool perf kms --output DP-1 --require-direct    # require a fresh client primary flip
```

Default baseline names include bounded readable backend/API/GPU prefixes and a
versioned stable fingerprint of all eight exact label fields. Different CPU,
driver, kernel, resolution or configuration labels therefore no longer share a
name merely because their backend and GPU prefix match. The fingerprint is not
a security identifier or a guarantee against collisions. Explicit `--out`
paths and comparisons using existing JSON paths are unchanged; old files are
not automatically renamed.

Configuration labels and baseline files accept regular files up to 4 MiB,
including symlinks to regular files. FIFOs, oversized files and invalid baseline
JSON are rejected. An unreadable configuration produces an `unknown` fingerprint,
so comparisons are refused; a missing configuration keeps the built-in-default
fingerprint.

IPC connection establishment has its own 10-second deadline, including when
the compositor's accept queue is full. Once connected, request writes and
response reads share a separate 10-second deadline; a slowly arriving response
does not restart the budget.
Responses must have a newline, a boolean `success`, and fit within 4 MiB
including the newline.
Idle process samples are limited to 64 KiB per `/proc` input.
Each sample reads through the same process-directory handle and records the
process start time. A process restart or reused PID invalidates the sampling
window instead of mixing counters from different processes.

Host-label inputs are limited to 1 MiB; unavailable or blank labels remain
unknown. Monitor-based resolution fallbacks use the min/max bounding box, so
negative or translated coordinates do not change the label's size. Idle CPU
or context-switch counters moving backwards make that sampling window fail
instead of reporting zero usage.

Recording talks to the live session over the IPC socket and samples
`/proc/<pid>` for the idle scenario. Record on a quiet desktop: close video
players and animations, and do not interact with the session during the
sampling window. The `steady_frame` scenario measures the compositor under
*ambient* damage by default, which makes its absolute numbers workload
dependent — compare like against like (see the workload note below).

A session without an active compositor, or one that refuses to start the
benchmark (another benchmark already running, for example), does not abort
the recording: the compositor scenarios are written as `skipped` with that
reason and the baseline, idle measurement included, is still saved.
When X11 reports an inactive compositor, `renderer_api` reads `inactive`
even if the configuration requested EGL or GLX. The GPU and driver fields
then describe installed hardware and software only. When a session omits
the API, a benchmark report's GL version string can still identify the
API family. Without either source, both nested Wayland backends use the
versionless label `egl/gles` for their host window. The direct Wayland
backend leaves the API unknown. Only X11 reads `behavior.compositor_api`
as a fallback.

A benchmark that overruns its 300-second deadline is stopped rather than left
running. Its partial frame numbers are discarded (`steady_frame` is written as
`skipped`: the benchmark did not complete), but the report `benchmark stop`
returns still supplies the label's GPU, driver and resolution. An overdue
candidate therefore keeps the label of a completed baseline from the same
system, and `compare` prints its lost frame times as `[FAIL]`.

If the benchmark cannot start, `perf record` uses the compositor's
`get_metrics.system` snapshot. X11 and Wayland DRM report the same
`GL_RENDERER`, `GL_VERSION` and resolution that a benchmark would capture.
This keeps an integrated GPU or software renderer identifiable on a computer
with several GPUs. A missing member of the renderer/driver pair stays unknown.
The resolution falls back to the extent of the `get_monitors` entries.

Sessions with no GL strings, including older sessions without a report,
use the host inventory as a last resort. This can name an installed GPU
that did not render the session. The NVIDIA kernel module supplies a model
and driver version when available. Otherwise the fallback driver is the
DRM driver bound to `card0`. Comparisons require matching, complete labels.

On a composited session, `--waterlily-workload` first asks
`get_waterlily_status`. When WaterLily is unavailable, no WaterLily
worker is connected, or `toggle_waterlily` does not take
effect, the compositor scenarios are written as `skipped` with
`waterlily workload unavailable: <reason>` instead of measuring ambient
damage for a paced-workload baseline. An animation that is already running is
used as is and left running; WaterLily is switched back off only when the
recording switched it on, whether or not the benchmark then started.

## Scenarios

| scenario | roadmap bullet | metrics | source |
| --- | --- | --- | --- |
| `idle` | idle CPU and wakeups | `cpu_percent_avg`, `wakeups_per_s`, `rss_mb` | `/proc/<pid>/stat` + `status` deltas over the idle window |
| `steady_frame` | CPU render-pass median/p95/p99 | `frame_time_{avg,p50,p95,p99,stddev}_ms`, `fps_avg`, `frame_samples` | compositor benchmark harness (`benchmark` IPC command) |
| `frame_cadence` | Observed swap returns or render starts | `cadence_hz`, `interval_{avg,p50,p95,p99}_ms`, `interval_samples` | Adjacent measured frames |
| `swap_duration` | Time inside X11 swap calls | `swap_{avg,p50,p95,p99}_ms`, `swap_samples` | Successful swaps within measured frames |
| `damage_redraw` | damage-area and redraw ratios | `dirty_fraction_avg_percent`, `dirty_regions_avg`, `dirty_region_merges_avg` | `get_metrics` sampled once per second across the benchmark window |
| `input_latency` | Pointer dispatch to X11 swap return or Wayland render end | `input_latency_{p50,p95,p99}_ms`, `input_latency_samples` | fresh benchmark samples only |
| `allocation_steady` | allocation counts in steady-state frame production | `allocs_per_frame`, `frames_observed` | `allocations` counter deltas (requires a jwm built with `--features alloc-counter`) |
| `multi_monitor` | multi-monitor refresh-rate and mixed-scale behavior | `monitor_count`, `refresh_hz` | `get_monitors` + `get_metrics` |
| `direct_scanout` | direct-scanout entry/exit stability | `scanout_toggles_per_minute`, `scanout_active_end` | `direct_scanout_count` deltas across the window |

The legacy benchmark `fps_avg` is `1000 / average CPU render-pass duration`.
It is an inverse CPU-cost indicator, not measured presentation FPS. The live
`get_metrics.fps` counter and elapsed wall-clock frame-count deltas are separate
observations. A high inverse CPU throughput cannot establish smooth output,
missed presentation deadlines, or physical latency.

### Cadence and render work

`jwm-tool msg benchmark_report` exposes separate clocks. A run with N
measured frames has at most N−1 intervals, excluding the gap from warmup.

| Raw field | Boundary | Meaning |
| --- | --- | --- |
| `frame_time.fps_avg` | CPU render pass | Inverse mean CPU duration, retained for existing budgets |
| `cadence` | `x11_swap_return` or `wayland_render_start` | Time between consecutive successful X11 swaps or Wayland render starts |
| `swap_duration` | `x11_swap_call` | Time inside the X11 platform swap call, including any wait |

Version 1 baselines without the new fields give `n/a` for cadence. When a
baseline supplies cadence, the candidate must keep at least 90% of its rate,
with p95 and p99 intervals growing by at most 15% and 25% respectively.
The swap-duration series is diagnostic only. Vsync may deliberately wait
longer when rendering finishes earlier.

For live scheduling, the fastest valid active mode sets the target period.
Whole-Hz rates outside 24–1000 are ignored, with 60 Hz as a fallback.
`gpu_load_percent` is a compatibility name for a render-work estimate as
a fraction of that period. It excludes idle gaps and the X11 swap call.
This estimate guides adaptive blur and cannot measure GPU utilization.
The native backend also publishes [per-output KMS completion timings](wayland/frame-pacing.md).

### Idle nested Wayland hosts

Both `wayland-winit` and `wayland-x11` keep dispatching the host and
Wayland clients on their normal frame schedule. Each dispatch still
handles input, answers outstanding xdg state requests, tracks toplevel
outputs and flushes client replies. When the desktop is quiet, JWM can
skip the window manager's maintenance pass. It checks the shared readiness
descriptor without blocking, so IPC and completed clipboard transfers
can trigger maintenance on the next dispatch.

The earlier of the handler's next deadline and 100 ms limits this
deferral. Active animations, input, damage, session locks and visible
overlays can require earlier updates. A missing descriptor or notifier,
unhealthy worker signalling or a poll error keeps per-dispatch updates.

To compare the two paths, keep the nested output size, refresh rate,
renderer and client set fixed. Sample the main thread's CPU time and
voluntary context switches during a quiet interval, then send the same
sequence of pointer motions. Check the host's repaint count in both
intervals. For clipboard latency, subscribe to `clipboard/changed`
before copying from a real client and wait for the notification without
sending queries. Repeated IPC requests themselves wake maintenance.

### Idle search fields

The caret changes phase every 530 ms. Once the opening animation settles,
the next change should wake the compositor once. Typing or moving the caret
shows it immediately and starts a fresh interval. Selecting text, leaving
the field or closing the panel cancels that timer.

On an isolated display, use a static wallpaper and two stationary windows.
Open `Alt+R`, type `windows: title:alpha` and leave the pointer still.
Wait two seconds, sample `frame_count` with `jwm-tool msg get_metrics`,
then sample again 5.3 seconds later. Repeat after `Ctrl+A` and after
`Esc`, allowing each transition to settle. With no other damage, expect
about ten frames during blinking and no recurring frames for the selection
or the closed panel. A clock, animated client or active capture can add
unrelated frames. This check measures redraws only.

The deterministic timer test and a fractional-scale Wayland render check
can also run without an interactive desktop on a Mesa software renderer.

```bash
LIBGL_ALWAYS_SOFTWARE=1 JWM_REQUIRE_HEADLESS_GL=1 \
  scripts/test.sh --lib -- idle_caret_ wayland_query_caret
```

### Input-latency limits

Both X11 transports label fresh samples `x11_pointer_to_swap_return`. A
successful swap consumes the latest pointer or button event once. Rapid
events can coalesce. An event with no immediate repaint can wait for an
unrelated frame. Keyboard events, client-side input handling and physical
scanout are outside the measurement. No estimated vblank delay is added.

On Wayland DRM/KMS, `wayland_pointer_to_render_end` starts when JWM dispatches
local pointer motion, buttons or scrolling. The next completed compositor
pass consumes the latest event. The interval ends when the CPU finishes
issuing draw commands, before KMS submission. Hardware cursor updates and
direct scanout can bypass the compositor, so an event can wait for a later
pass. Starting a benchmark, locking the session or pausing the seat clears
the pending timestamp. The benchmark excludes warm-up samples.

`get_metrics` keeps a separate rolling history of at most 300 samples.
Read `input_latency_measurement` and `input_latency_samples` before using its
percentiles. An empty history means unavailable. `perf record` skips the
scenario when the benchmark saw no fresh input, or when the timing boundary
is absent or unknown. Older estimates labelled `cpu_heuristic` need a new
baseline. Record the same input workload, mode and transport on both sides.

### Zone timing

The raw benchmark report's `zones` use fresh CPU timing totals from measured
frames, excluding warmup and previous runs. Repeated visits to the same zone
within a frame are summed. A frame that does not execute that zone supplies
no sample; zone statistics therefore describe frames where the stage ran,
not a zero-filled average over every frame. The HUD keeps its separate
rolling history. Older reports sampled those rolling averages and could
include warmup or repeat a stage that did not run in the measured frame.

Each zone reports its sample count, mean, minimum, maximum, p50, p95 and
p99 in milliseconds. These CPU intervals can include driver waits. They do
not measure GPU execution or physical presentation.

Both X11 transports time nine consecutive stages. `prepare` covers scene
planning, `textures` covers pixmap refresh and import, and `background`
includes scissoring and wallpaper. `shadows` includes glow, `windows` includes
per-window blur, and `effects` covers the remaining client effects and
post-processing. `overlays` includes the HUD, transitions and recording.
`snapshot` measures the persistent workspace image copy and preparation up
to swap entry. The copy may wait for earlier drawing commands. The workspace
texture uses RGBA8 when all three drawable color channels report 8 bits and
retains RGB10_A2 otherwise. The scene and blur targets keep their original
precision. `swap` uses the same successful return boundary as
`swap_duration`. CPU bookkeeping after the swap is outside these stages.
Wayland has its own stage boundaries. Compare stages within the same backend.

### Repainting behind stationary windows

The window manager reuses the storage for a frame, including animation
overrides and the lists used to position bars and closing scratchpads.
Each draw rebuilds visibility and stacking from live clients. An empty
desktop still submits a frame. Tab delivery compares IDs, titles, focus
and geometry on each pass and forces a replay when a compositor starts.
Both renderers borrow the ordered rectangles until a spring needs an
intermediate rectangle. An animated wallpaper can therefore repaint a
settled scene without copying the entire window list for interpolation.

When checking steady allocations, hold the window count and wallpaper
constant. Test a relayout, a tab title change, a scratchpad dismissal and
the last window closing separately. These exercise different paths from
a stationary desktop.

### Reducing fragment work

The X11 and Wayland renderers share the client outline geometry in
[`client_edges.vert`](../src/backend/compositor_common/client_edges.vert).
Borders and edge glow draw a closed strip around the perimeter, retaining
the original texture coordinates, rounded corners and antialiasing margin.
Small windows can collapse the opening to zero. A shadow skips interior
fragments only when the opaque client will cover them and the blur,
animation, transformation, radius and offset checks allow it. Other shadows
keep the full quad. The headless tests compare rendered RGBA channels with
the full-quad reference on desktop GL and GLES and check the omitted area.

To evaluate this change, compare `workload_process.cpu_ms_per_counted_frame`
under the same software renderer, thread count, viewport and workload. Also
check interval tails and the `shadows` and `windows` stages. A reduction in
CPU work on a software renderer cannot predict a hardware GPU speedup.

### Workload sensitivity

The raw compositor benchmark report's `config.window_count` is the tracked
window inventory at the end of the first measured frame, after warmup. X11 and
`wayland-udev` capture it at that boundary so clients imported after benchmark
startup are included. If a run is stopped with `frame_time.count == 0`, the
field retains the inventory snapshot from benchmark start. It is neither the
number of visible or drawn windows nor an average over the run; hidden,
auxiliary or retained closing-window entries may be tracked too. Later window
changes do not update it, so keep the workload stable when comparing runs.
Older reports captured the inventory only at benchmark start and can therefore
under-count startup clients. Correcting this metadata is not a performance
improvement.

`steady_frame`, `damage_redraw`, and `allocation_steady` measure whatever
damage the desktop produced during the window. Two recordings taken minutes
apart can differ wildly (an idle desktop renders frames in bursts; a 60 Hz
animation paces them at the refresh rate) while both being *correct*. The
label cannot capture this, so the recording protocol must: record baselines
and candidates under the same conditions, and compare actual frame-count/elapsed-time observations separately from the
legacy inverse-CPU-cost `fps_avg`; the latter cannot validate refresh pacing. For a deterministic
paced workload, `--waterlily-workload` enables the built-in continuous
animation for the duration of the benchmark window, or uses the one already
running (visible on screen either way; see Recording for when it is
unavailable).

## Layout and damage microbenchmarks

Run the CPU benchmarks on the same host and toolchain for both revisions.

```sh
cargo bench --locked --bench wm_benchmark -- 'Layout geometry'
cargo bench --locked --bench wm_benchmark -- 'Scrolling State Steady Sync'
cargo bench --locked --bench wm_benchmark -- 'Session restore'
cargo bench --locked --bench wm_benchmark -- 'X11 sparse damage'
```

The layout cases place 8, 32 or 128 weighted clients on an output left of the
origin. They measure grid, centered master, three columns and scrolling with
the last column focused. Each iteration includes allocating the layout result.
The input columns and client lists are prepared before timing.

To count allocations in the window manager's layout pass, run this test
alone. The counter covers the entire process.

```sh
scripts/test.sh --no-default-features --features backend-x11rb,backend-xcb,alloc-counter \
  --lib -- layout_reflow_allocation_profile --ignored --nocapture --test-threads=1
```

The fixture uses a simulated 1920×1080 output with 8, 32 or 128 weighted
windows. It warms each layout four times and counts 32 calls to
`arrangemon`. It includes collecting visible windows, applying borders,
computing geometry and handing results to a test backend. Scrolling runs
with both one and four windows per column. The counts measure heap
allocations only. They do not measure frame time or display latency.

To exercise the resize planner when a neighbour reaches its minimum
width, use the allocation counter in a separate process.

```sh
scripts/test.sh --release --no-default-features --features backend-x11rb,backend-xcb,alloc-counter \
  --lib -- minimum_width_bisection_allocation_profile --ignored --nocapture --test-threads=1
```

The fixture checks 2, 8 and 32 windows with both uniform and mixed borders.
Each run compares the output to fresh plans and verifies that all 32
bisection steps were needed before measuring 128 requests. The planner
retains the last valid result while probing the next size in a second
buffer. The measurement excludes fetching size hints and drawing windows.

The scrolling state cases use 16 or 256 one-window columns. `sync_visible`
reconciles the same visible clients on every iteration, as happens during
a focus change. `overview_strip` builds the normalized rectangles that
the workspace overview uses. `retain_no_empty` measures column compaction
on its own. These timings exclude window configuration, drawing and display
latency.

To check the separate path for restoring minimized or fullscreen tiles, run
`scripts/test.sh --lib -- scrolling_slots::tests`. These tests compare batch
restoration with individual insertions, including a strip that shrinks while
tiles are hidden. They also check widths and focus after whole and partial
columns return. The steady sync benchmark above keeps every tile visible.

The session cases match 8, 32, 128, 512 or 2,048 windows of one class
in reverse order. `unique` uses a distinct instance per window.
`ambiguous` clears every saved instance and checks that no window gets
another window's placement. `order` measures the separate ordering pass.
Snapshot parsing and window creation take place outside the timed loop.
Use the same benchmark source for both builds and alternate run order
when comparing changes.

With X11 enabled, the damage cases submit 1, 8, 16, 17 or 32 disjoint 10×10
rectangles to a 1920×1080 tracker. They measure tracking, the repair bounding
box and summing the submitted rectangle areas. The tracker keeps up to 16
rectangles. Beyond that limit it chooses the rectangle that adds the least
area when extended to cover the change. This trades CPU work for a smaller
swap region. The driver may handle these regions differently. Use a live
`damage_redraw` recording to assess the effect on the desktop.

## Celestial wallpaper preparation

Measure the Solar System controller's CPU work separately from drawing. Run
the test alone because the optional allocator counts the entire process.

```sh
cargo test --locked --release --lib --features alloc-counter \
  solar_preparation_allocation_profile -- --ignored --nocapture --test-threads=1
```

Each case warms up for 100 iterations and times 20,000 calls with two
1920×1080 outputs. One output is fully covered and the other has a narrow
gap between opaque windows. The cases cover Earth alone, standalone Solar
System, independent Earth and Solar System outputs, and mirrored Solar
System. The first case measures the work of ruling out a solar view.

The test reports time and heap allocations per preparation. With steady
topology and selection, the controller should reuse the resolved canvas plan
and visibility mask without heap allocations. Output changes and the first
frame of a new scene may allocate. Texture workers and GPU rendering are
outside the measurement.

## Wallpaper selection microbenchmark

The wallpaper picker retains at most 400 candidates while selecting the first
200 names from the entire listing. Its candidate storage therefore stays
bounded as a directory grows, while case-insensitive ordering and path tie
breaks stay deterministic.

```sh
cargo bench --locked --bench wm_benchmark -- 'Wallpaper Selection'
```

This benchmark generates regular-file candidates in reverse order at 200,
40,000, and 400,000 entries. It includes path and sort-key construction;
it excludes filesystem reads, image decoding, and compositor rendering.
Compare runs on the same host and toolchain. It does not measure frame time
or replace the compositor budgets below.

## Launcher parsing and ranking

Run the two groups together or filter by their full names.

```bash
cargo bench --locked --bench wm_benchmark -- 'Launcher (parsing|ranking)'
```

**Launcher parsing** times `parse_query` for English and Chinese application
names, ASCII and full-width arithmetic, a speed conversion, a mixed
length, nested functions and aggregates, a Chinese conversion with a square
root and a scheduled world clock query. Data cases cover bit and byte
rates, transfer time at an average speed and a full-width Chinese query
for the amount transferred. Date cases cover an ISO week date, an
ordinal date, a full-width ordinal range across New Year, two
consecutive shifts, a month boundary and a Chinese range with a weekday
adjustment. Another case counts weekdays between month boundaries.
Monthly queries find the last Friday and the third workday of a given
month, plus the end of the next month from January 31. Two cases specify
February 2024 directly, asking for the last Friday in English and the last
workday with full-width Chinese input. Integer conversions
cover a 64-bit hexadecimal value and a full-width Chinese decimal query.
Two unit arithmetic cases add a mixed duration and subtract a distance
using full-width Chinese input. Percentage cases cover a discount on a
sum, a full-width adjustment followed by unit conversion and the percentage
change between two values.
Travel cases cover time for a mixed distance, distance over a mixed
duration and average speed from a full-width Chinese query.
Contrast cases measure both a ratio and a search for a text
color that meets the requested WCAG target.
**Launcher ranking** parses the query
before timing and measures matching and ordering in a catalog of 4,096
applications. Both groups exclude drawing and icon loading.

Window queries with only strict conditions keep the existing focus order.
Once 128 matches are available, later windows cannot change the result.
A query with ranked words still considers every candidate, since an exact
match can outrank earlier partial matches. Already lowercase ASCII fields
can be scored directly without building a second copy.

## Clipboard filtering

`cargo bench --locked --bench wm_benchmark -- 'Clipboard filtering'`
measures typing and removing a character with the picker open. The JSON
case loads 50 arrays with a 64 KiB string in each. It applies `is:array`
before timing so subsequent edits reuse each entry's cached classification.
The cached word-count case applies `words:1` to long links before timing.
History creation, initial word counting and the first syntax check are
outside the timed loop.

## Picker filtering microbenchmark

Run the filter against a fixed catalog of 2,000 music files.

```bash
cargo bench --locked --bench wm_benchmark -- 'Picker filtering'
```

Each iteration types one complete query into a fresh picker. The four cases
cover a term shared by every path, a mixed Unicode and numeric query, a
miss, and a three-word filter. Catalog creation, scanning, drawing and player
startup are outside the timed section. The music, video and wallpaper
pickers share this filter. Only extensions of the normalized query reuse
the visible rows. Backspace, clearing the query and adopting a new scan
search the full catalog again.

## Budgets (v1)

`jwm-tool perf budgets` prints the authoritative table; in summary:

- **Ratios** bound drift against the baseline: frame-time averages and medians
  may grow at most 10%, p95 15%, p99 25%; input latency the same; the frame
  rate must keep at least 90% of the baseline; idle CPU and wakeups may grow
  at most 50%; RSS 30%; damage fraction 25%; allocations per frame 15%.
- **Absolute rails** apply to the candidate regardless of the baseline: idle
  CPU ≤ 10%, wakeups ≤ 600/s, RSS ≤ 2 GiB, damage fraction ≤ 100%, and
  direct-scanout flapping ≤ 120 toggles/minute. A zero baseline (for example
  direct-scanout on an X11 session that never toggles) is bounded only by its
  rail.
- **Exact** facts must not change between runs: monitor count and refresh
  rate. If they changed, the display topology changed and the run belongs to
  a different label anyway.

Violating any budget makes `perf compare` exit non-zero, so it can gate a CI
job or a release checklist. Recorded metric values must be finite and
nonnegative; invalid measurements on either side cause comparison to be refused
before budgets run. Zero remains valid and is evaluated under the usual rules.
If every budget is `n/a`, no budget was evaluated: `perf compare` refuses
the comparison and exits non-zero rather than reporting "within budgets".
With `--json`, it returns `"comparable": false` and a refusal reason.
Partial results still pass when at least one budget is evaluated and none
is violated.

Effective budgets are validated before comparison: lower-is-better ratios must
be finite and at least 1; higher-is-better ratios must be finite in `[0, 1]`;
absolute bounds must be finite and nonnegative. Exact comparisons ignore ratio
and absolute bounds as before.

A candidate that lost a measurement the baseline
recorded — the scenario skipped or absent, or the metric missing — is a
violation too: it is printed as `[FAIL]` with the candidate's skip reason and
fails the gate, because a regression that stops the benchmark from running
must not read as green. The exceptions are `input_latency`, which exists only
when the measured frames saw input, and `allocation_steady`, which exists only in a
jwm built with `alloc-counter`: a candidate that lacks only those is printed
as `n/a`, and a stalled benchmark still fails the gate through
`steady_frame`. Every other scenario fails closed. Otherwise `NotComparable`
(printed as `n/a`, never failing) is reserved for pairs where the baseline
itself has no measurement, for example `allocation_steady` skipped on both
sides, or a scenario the candidate gained.

## Baselines

Committed baselines live in `perf/baselines/`, one file per system label.
New recordings use a synced temporary file followed by atomic replacement;
a write failure keeps the previous complete baseline. Valid destination
symlinks keep their link and update the target atomically; directories and
special files are rejected.
They are reference points for *that machine*: refresh them deliberately (a
new driver, kernel, or config is a new fingerprint and a new file), and never
edit the JSON by hand. The `allocation_steady` scenario stays skipped unless
the session runs a jwm built with `--features alloc-counter`; that build is
compile-checked in CI but intentionally excluded from default builds, since
counting costs one atomic increment per heap allocation.

The commented-out `[profile.release]` tuning block in `Cargo.toml` remains
disabled; per the roadmap it may only be enabled together with benchmark
evidence recorded through this contract.

`jwm-tool health` prints compact `bench` for performance operators.

## Reproducible isolated scroll run

```sh
python3 scripts/test-private-perf.py --jwm target/debug/jwm \
  --tool target/debug/jwm-tool --backend x11rb --samples 3 --seconds 30 \
  --warmup-seconds 5 --refresh-hz 60 --require-recorded --check-timing \
  --output artifacts/private-perf-candidate
```

The default test owns a 1280×800 Xvfb server, private D-Bus, configuration
and the managed `private-scroll-workload.py` producer. It updates a 500×500
region at 60 Hz. For an accelerated run, append
`--dri3-render-node /dev/dri/renderD128` using an available device.
This selects a [private headless Sway and Xwayland](native-wayland-terminal-exit.md#private-dri3-host)
and checks DRI3 availability. Check the actual GPU and driver labels before
making comparisons. Compare runs on the same host type and render node.
The headless window's refresh rate does not describe a physical panel.

Preflight checks that the renderer produces new pixels. `seconds × refresh-hz`
pins the measured frame count for every repeat. The report retains actual
elapsed time and observed frame statistics. The orchestrator annotates each
recorded scenario with the workload identity and skips the concurrent
procfs sample for `idle` because
scrolling is active. Each run also includes `workload_process`. Its
`cpu_ms_per_counted_frame` divides the private JWM process's user and system
CPU ticks by its frame counter delta across the **whole command**, including
warmup and sampling. It includes all in-process Mesa software renderer threads.
Several threads can consume more CPU time than elapsed wall time. It excludes
the X server and scroll producer. Keep the CPU set, Mesa thread count and
workload identical for comparisons. This diagnostic is outside the v1 budgets.
Managed-window registration, frame-count progress and screenshot pixel changes
must pass before sampling. The fixture explicitly disables the optional shared
Shell table, warps the private pointer to the interior and settles before the
separate idle sample. Exact source/dependency, executable and config hashes, output
topology and raw logs accompany all repeats. It does not use the person's display
or infer physical input-to-photon, multiple physical outputs or LAN latency from this
isolated workload.

Use `--require-recorded` for regression gates. A skipped compositor sample,
incomplete measured window or interrupted run then exits nonzero, even when
the tool successfully wrote a diagnostic file. The optional idle and input
scenarios may still be skipped.

`--check-timing` also verifies the sample counts and time boundaries, then
runs two separate 90-frame measurements with a moving and a stationary
pointer. The first must collect fresh events. The second must skip input
even if `get_metrics` still has history. See `timing-motion.json`,
`timing-quiet.json` and `report.json`. Repeat with `--backend xcb` and a
different output directory. Omit the option for older binaries without
the timing fields.

Read-only idle sampling is available independently of frame benchmarks:

```sh
jwm-tool perf idle --seconds 30 > idle-core.json
# Include a known, observed Shell PID; omitted processes are not counted.
jwm-tool perf idle --seconds 30 --component-pid 12345 > idle-core-and-shell.json
```

Each PID is sampled over the same window and checked for start-time reuse;
CPU and RSS totals cover only those processes. The context-switch field names
main-thread voluntary context switches explicitly: it is a proxy, not measured
kernel wakeups. The command does not claim that the user left the desktop idle;
keep the workload quiet and retain its exact configuration with the result.

The 1,000-session typed-search diagnostic uses production matching and
visible-row formatting. Its cases include ordinary metadata and ASCII and
Unicode strings at the registry limits.

```sh
cargo run --locked --release --example launcher-search-perf -- --samples 200
```

It reports p50/p95/p99/max, index-build time, output bounds and debug/release
profile. The top-level percentiles for each case measure the final typed
character. `single_session_refresh` measures a separate status and revision
change in one row with the query still active. Both include ranking and
formatting the visible rows. Timings exclude provider requests and rendering.
The 50 ms typing p95 target is informational until reference workloads are
frozen.
