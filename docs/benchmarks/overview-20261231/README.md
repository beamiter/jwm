# 3D window overview acceptance and measurement

Scope is the Ctrl+Alt+Tab window switcher. The workspace grid, Expose and
WaterLily have separate activation, input and rendering paths.

## Evidence

The [starting revision](https://github.com/beamiter/jwm/commit/1a8563a7fda717dc12bb1753385710139e698902)
passed the [WaterLily job](https://github.com/beamiter/jwm/actions/runs/52934221006/job/163884235784).
Its two filtered suites ran 56 and 4 tests and filtered out 10,851 and 10,903
respectively. Neither opened this switcher on a desktop.

The [first overview run](https://github.com/beamiter/jwm/actions/runs/52955895802)
failed one shared assertion on each backend. The withdrawal hook had already
published the pruned faces when the test started counting. The revised test
checks the new list immediately on withdrawal, checks deferred pruning on a
visibility change without withdrawal, and requires exactly one publication
across the change and the next navigation in all eight cases.

## Isolated X11 measurements

[5ab0327](https://github.com/beamiter/jwm/actions/runs/52956666568) passed
110 selected X11 tests, 120 selected Wayland tests and both X11 input
sessions. The two suites have overlapping tests, including policy checks.
The [original artifact](https://github.com/beamiter/jwm/actions/runs/52956666568/artifacts/18327295408)
and re-indented JSON below contain the same report fields. Each session measured
one eight-client drag after withdrawing one of nine clients.
The motion generator requested 121 positions at 16 ms intervals.
The benchmark counts only successful frames after three warmups and
at most one fresh pointer sample per frame. Coalescing is visible in
the counts. Frame, interval, pointer and effects columns are milliseconds.

[1c3b148](https://github.com/beamiter/jwm/actions/runs/52957735410)
adds a guard after the tab animation clocks. It skips the covered tab
strip, tooltip and backdrop blur while a fully opaque sky covers the
exact framebuffer. Even a one-row gap keeps the pass. Neighbouring heads,
fades and closing transitions retain their regular path. The visible
prism caption still captures its own backdrop. The [X11 job](https://github.com/beamiter/jwm/actions/runs/52957735410/job/163962759965)
passed 122 tests including the expanded glass checks, then produced the
[second pair of reports](https://github.com/beamiter/jwm/actions/runs/52957735410/artifacts/18325334944).
The [Wayland job](https://github.com/beamiter/jwm/actions/runs/52957735410/job/163962760282)
passed 128 selected tests with mandatory surfaceless EGL, including the
two-output pixels, fractional seat coordinates and full-frame guard.

| Revision and transport | Frames / inputs | Frame P50 / P95 | Interval P50 / P95 | Pointer P50 / P95 | Effects P50 | Draws/frame |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| [5ab0327 x11rb](5ab0327/overview-x11rb.json) | 26 / 26 | 65.663 / 90.985 | 66.267 / 91.992 | 65.766 / 91.056 | 18.541 | 40.38 |
| [5ab0327 xcb](5ab0327/overview-xcb.json) | 28 / 28 | 63.420 / 67.172 | 64.355 / 68.204 | 63.473 / 67.224 | 18.773 | 40.00 |
| [1c3b148 x11rb](1c3b148/overview-x11rb.json) | 44 / 44 | 43.812 / 57.165 | 44.750 / 57.590 | 43.814 / 57.237 | 0.018 | 17.43 |
| [1c3b148 xcb](1c3b148/overview-xcb.json) | 46 / 46 | 43.632 / 46.982 | 44.618 / 47.784 | 43.915 / 47.655 | 0.018 | 17.57 |

The two idle windows each last approximately one second. Each cell below
gives additional frames, WM process CPU milliseconds and RSS change in KiB.
A zero in the CPU column means no tick was observed.

| Revision and transport | Settled | Held still |
| --- | ---: | ---: |
| [5ab0327 x11rb](5ab0327/overview-x11rb.json) | 0 / 20 / 0 | 0 / 10 / 0 |
| [5ab0327 xcb](5ab0327/overview-xcb.json) | 0 / 0 / 0 | 0 / 20 / 0 |
| [1c3b148 x11rb](1c3b148/overview-x11rb.json) | 0 / 10 / 0 | 0 / 10 / 0 |
| [1c3b148 xcb](1c3b148/overview-xcb.json) | 0 / 0 / 0 | 0 / 0 / 0 |

These are debug builds without debug symbols on hosted Linux runners,
1280×800 GLX and llvmpipe with two worker threads. The runs are independent
and unpaired. The earlier run already includes the snapshot, caption, sky,
focus and scheduling changes. It is only a reference for the hidden-tab
change. The effects zone includes more than the tab strip. The overlays
zone includes more than the prism. There was no per-pass GPU timing in
these sessions. The raw blur cache field exceeds one in the earlier run,
so it is excluded from interpretation. X11 state-change and texture-bind
counts in this benchmark are unpopulated. Preserve the JSON for inspection.

Both transports recorded roughly 17–18 draws per frame after the guard
and about 40 before it. The effects median dropped to 0.018 ms in both
traces. Frame and pointer medians are still above a 60 Hz frame interval
on this software renderer. The results establish neither hardware
latency nor a causal percentage improvement.

## Where work is saved

* The WM owns input, ordered client keys, the opening monitor and the
  six-window subset. Signed travel and the fractional remainder go to
  `OverviewMotion`. Both renderers rebase a sliding subset on the previous
  window, so a single event can cross several faces without intermediate
  layout submissions. The spring, hysteresis and configured duration are
  unchanged. Motion pending, opacity, input damage and unrelated timers
  still request frames. An open switcher alone no longer requests WM ticks.
* X11 reuses the thumbnail FBO attachment. It avoids RGBA readback, CPU
  row reversal and a second upload per new snapshot. The CPU thumbnail
  API used by other consumers keeps its original contract. The X11 title
  cache moves with matching window, title and face width. Wayland keeps
  live window textures and invalidates positional labels on subset changes.
  Both paths request the selected label only. The caches are bounded by
  the visible subset. X11 skips a window only when the overview covers
  its entire visible extent, including on an off-centre framebuffer.
* The shared sky computes the distance to the floor axis once and skips
  the ring lighting where fog is zero. Derivatives run before the branch.
  A divergent branch may have different costs across GPUs.

## What each test exercises

| Path | Exercised boundary | Remaining boundary |
| --- | --- | --- |
| WM grab spy | Ten windows plus a foreign output at negative X, fractional coordinates, five steps in one event, identity and order across a slide, withdrawal, reused ID, stale release, last client, lost owner, both grabs | Actual server focus and output events |
| X11 renderer | One-column and one-row overlaps, clipping, FBO versus fallback UV, focus and pointer tests below | Physical display edges, vendor GLX/EGL drivers |
| Wayland seat | Smithay seat with a protocol client, modelled 1.25× and 1.50× outputs, crossing X=1920 in both directions, no button leak, resumed delivery | Kernel input devices, real scale configuration, hotplug and KMS |
| Wayland surfaceless GLES | Production render pass, live face above tabs, caption cache, fractional drag, adjacent output, restoration and colour routing | Physical scanout, input-to-light latency |

For the focused suites use the [workflow](../../../.github/workflows/overview-acceptance.yml).
It makes missing EGL fail the Wayland job. The two X11 transports each run
a separate JWM instance and nine xmessage clients under Xvfb with GLX,
software Mesa, a powered-on DPMS fixture and an isolated configuration.
XTEST sends the mapped shortcut, Home, button motion, release and Enter.
The check compares tab selection, server keyboard focus and EWMH active
window, including after rearrangement. It terminates the selected process
during a second held swipe, checks stale confirmation, pages forward by
six, confirms with Space, then checks right-click cancellation. To repeat
from the repository root with the workflow dependencies installed, run

```sh
cargo build --locked -p jwm --no-default-features --features backend-x11rb,backend-xcb --bin jwm
for backend in x11rb xcb; do
  python3 scripts/test-overview.py --jwm target/debug/jwm --backend "$backend" \
    --output "overview-$backend.json" || exit 1
done
```

## Paired sky draw

[All 36 pairs](sky-pairs.csv) were measured with Mesa 25.0.7-2+deb13u1
llvmpipe (LLVM 19.1.7, 256 bits), two worker threads and surfaceless
desktop GL 4.5 core. The local run built the production shaders and EGL
test helpers in an isolated Rust test harness. The desktop and GLES sky
regressions also passed there. The full local test binary exceeded the
available build memory. The combined X11 and Wayland library check passed
using Rust 1.92.0. The workspace has no DRM device or desktop session.

Each pair draws the same 1280×720 RGBA8 scene twice. `first=0` draws the
baseline first, `first=1` draws the patch first. The angle is 0.17 times
the zero-based pair number, with spin equal to the absolute sine of twice
the angle. No samples were removed. All maximum channel differences were
zero. The baseline shader blob matches the starting revision byte for byte
(`182cf4894bbed6b0708866043393c8f014d02deb`). GL_TIME_ELAPSED brackets
one sky draw. Pixel readback runs outside the query. Median query results
were 24,841 ns before and 26,623.5 ns after. The ranges were 12,747–11,781,119
and 15,698–6,146,398 ns respectively. The median did not improve on this
software renderer. These timers cannot establish a hardware speedup or a
full compositor frame cost.

To repeat on a hardware EGL device, keep the renderer and version line,
verify the renderer and keep all pairs. The test requires desktop GL timer
queries. Use a checkout that contains the baseline commit.

```sh
baseline=$(mktemp)
git show 1a8563a7fda717dc12bb1753385710139e698902:src/backend/compositor_common/overview_sky.glsl > "$baseline"
JWM_OVERVIEW_SKY_BASELINE="$baseline" JWM_REQUIRE_HEADLESS_GL=1 EGL_PLATFORM=surfaceless \
  cargo test --locked -p jwm --lib --no-default-features \
  --features backend-x11rb,backend-xcb,backend-wayland-udev overview_sky_paired_timer \
  -- --ignored --nocapture --test-threads=1
rm -f "$baseline"
```

## Physical desktop protocol

No physical desktop or hardware GPU result is available in this record.
Use a dedicated JWM session, with no other benchmark running. Build the
baseline and candidate in release mode with the same features. Record
the revision, binary digest, GPU and driver, power mode, refresh rates,
scale settings, VRR, HDR, motion settings and window geometry. Keep the
desktop quiet. Repeat with 2, 6, 9 and 24 clients, a mix of tiled and
floating clients, and a window spanning the seam. Separate cold opening
and first slide from repeated turns. Run at least ten paired trials per
configuration with alternating order. Preserve failed trials and raw JSON.
Compare paired differences of per-run P50 and P95, grouped by backend
and output configuration. Do not pool frames across runs or backends.

On a logged-in X11 or Wayland DRM/KMS desktop run one command per phase
from a terminal. There are five seconds to open the switcher and prepare
the gesture. Close it after each sample. The live path sends no synthetic
input and does not start, stop or reconfigure the desktop.

```sh
ipc="$XDG_RUNTIME_DIR/jwm-ipc.sock"
python3 scripts/test-overview.py --session "$ipc" --phase settled --seconds 30 --output settled.json
python3 scripts/test-overview.py --session "$ipc" --phase held --seconds 30 --output held.json
python3 scripts/test-overview.py --session "$ipc" --phase drag --seconds 10 --output drag.json
```

* For settled, open the switcher and leave it untouched. For held, drag a
  quarter face and stop with the button down. The sampler reads successful
  frame counts, WM process ticks and RSS pages at the endpoints. It issues
  no IPC requests between them. Inspect external damage and other timers
  before attributing any frame to the switcher. Process CPU excludes the
  X server. Zero tick deltas are limited by clock resolution.
* For drag, move back and forth across at least five faces per sweep.
  Three frames warm up the compositor benchmark. Each measured frame
  supplies CPU-side elapsed work, including swap on X11. N frames supply
  N−1 intervals between X11 swap returns or Wayland render starts. Input
  samples use the latest pointer dispatch through swap return on X11 and
  render end on Wayland. Coalesced events do not each receive a sample.
  These intervals exclude earlier device input and later scanout. Capture
  full GPU pass time separately with hardware timestamp queries or a vendor
  GPU trace. For physical input-to-light latency use an external sensor.
* Check 1.25× and 1.50× heads in both orders and with a negative origin.
  Hold a drag while crossing the seam, withdrawing a different window,
  then the selected one. Confirm that release and Enter leave the survivor
  order unchanged. Repeat with the last client, display reconfiguration
  and owner disconnect. Verify focus in the actual client, pointer return,
  no leaked clicks, correct orientation of asymmetric content, the adjacent
  display and resumption after a stationary hold. Collect server-side
  focus observations separately from the timed motion stream.
