# JWM architecture

JWM is split into a process shell, an application composition root, window
management policy, platform backends, and reusable state/layout code.

**Production surface:** `wayland-udev` (direct DRM/KMS) is the primary day-to-day
backend. X11 (`x11rb` / `xcb`) shares the same policy tree and remains fully
supported. Nested Wayland (`wayland-x11`, `wayland-winit`) is for CI and
development smoke only — not a substitute for real hardware validation.

Both windowed Wayland backends build client, layer, cursor, preview and
lock elements in `wayland_nested/scene.rs`. IME pointer regions become
active only after successful host submission. EGL binding, damage history
and presentation remain specific to each host. The [nested acceptance
test](native-wayland-terminal-exit.md) covers both Xvfb and private DRI3.

All three Wayland backends record real keyboard deliveries for popup
grabs. A toolkit can open a menu on key press or on the matching release,
as GTK does with Space and Return. Those serials share one history entry,
one use and the original five-second deadline. Pairing ends on a focus
change. An isolated release cannot start a grab.

GTK can request a menu with the original button-down serial after a
primary click or a quick right-click. A completed local click can open
one direct popup on the same focused, mapped XDG toplevel within 250 ms
of release and five seconds of press. The press and release must use
the same button and pointer resource. The direct backend also checks
the input device. Nested backends see a single host pointer. Changing
focus, moving beyond four logical pixels on either axis, another press,
or handing input to the shell cancels the click. The
implicit pointer grab still ends on release. A completed click cannot
start a move, resize or drag. Synthetic and remote button delivery never
create a completed local click.

```text
src/main.rs                 process setup (CLI, logging, locale, D-Bus)
    |
    +-------> src/doctor.rs read-only startup diagnostics
    |
    v
src/application.rs          backend selection and application lifecycle
    |                       default: wayland-udev when compiled in
    |
    +-------> src/jwm/      window-management policy and use cases
    |              |
    |              v
    +-------> src/core/     state, models, layout and animation
    |
    v
src/backend/api.rs          platform boundary
    |
    +-- wayland-udev (primary production)
    +-- x11rb / xcb / X11 compositor (compatibility)
    +-- Wayland nested X11 / winit (dev/CI)

tools/jwm_remote.rs         separate trusted-LAN X11 helper
    |
    +-------> src/remote/   authenticated transport, JPEG viewer, XTEST
                    |
                    +-----> X Composite overlay shared by x11rb / xcb JWM
```

## Dependency rules

1. `main` may depend on `application` and OS process services only. It parses
   process inputs into an immutable `ApplicationOptions` snapshot before the
   display server or worker threads start.
2. `application` is the composition root. Concrete backend constructors belong
   here; policy code must not select a concrete backend.
3. `jwm` implements window-management behavior against `backend::api::Backend`.
4. `core` contains state and deterministic policy. New core code should avoid
   concrete backend modules; platform-neutral IDs and events should gradually
   move from `backend` into `core`.
5. Backend implementations may depend on `core` and compositor-common code,
   but must not call JWM feature modules directly. Events cross the boundary
   through the backend event-handler interfaces.
6. `remote` is an out-of-process X11 client. Both backends observe its
   capture-owner lease to inhibit fullscreen unredirect while the Composite
   overlay is being read. The phone helper checks lock state over local IPC.
   On a verified JWM desktop, authorized phone input can select a shortcut
   from the host's fixed catalog over that same connection. The host owns
   all command names and arguments. Network messages must remain a closed
   screen/input protocol and must never forward arbitrary `jwm-tool`
   commands into the compositor.

## Shared UI components

JWM treats the component system as long-term infrastructure across the desktop
shell and built-in applications. Start with the smallest shared layer that
serves the affected surfaces. Features own content, permissions and command
execution. Components own reusable interaction and presentation rules.

| Change | Where it belongs |
| --- | --- |
| Shell colors, spacing, button states and contrast | [Semantic tokens](../crates/xbar_core/src/shell_palette.rs) and [control styles](../crates/xbar_core/src/components.rs) |
| Bar actions, accessible labels and geometry | [Control descriptions](../crates/xbar_core/src/controls.rs) and the [shared scene](../crates/xbar_core/src/presentation.rs) |
| Compositor menus, search fields and scrolling | [Panel geometry](../src/backend/compositor_common/system_ui_panel.rs) and [text layout](../src/backend/compositor_common/panel_text.rs) for X11 and Wayland |
| GTK form fields, response buttons, feedback and segmented controls | [Forms](../crates/jwm_content_ui/src/forms.rs) and [form styles](../crates/jwm_content_ui/src/forms.css) |
| GTK context menus | [Menus](../crates/jwm_content_ui/src/menu.rs) and [menu styles](../crates/jwm_content_ui/src/menu.css) |
| Command search | [Shortcut filters and ranking](../crates/jwm_content_core/src/commands.rs) serve the [GTK palette](../crates/jwm_content_ui/src/lib.rs) in Files, Knowledge, Music and Video and the [Cairo palette](../crates/jwm_apps/src/app/palette.rs) in Notes and Image Viewer. Files and Knowledge use fuzzy scoring. |
| Files and Knowledge | [Files chrome](../crates/jwm_files/src/browser_chrome.rs), [stylesheet](../crates/jwm_files/src/browser.css) and [Knowledge UI](../crates/jwm_files/src/knowledge_ui.rs). Keep the knowledge engine independent of GTK. |
| Native Notes and Image Viewer | [Cairo/Pango controls](../crates/jwm_apps/src/ui.rs) and the [native theme adapter](../crates/jwm_apps/src/theme.rs) |

Share behavior across toolkits while keeping their rendering dependencies
separate. For example, a search field can share the rule that clearing the
query keeps keyboard focus. GTK can use an entry, while a compositor draws
the field and derives its pointer target from the same layout. Each feature
still decides which results to show and what Enter does.

The [shell query editor](../src/jwm/features/system_ui/query.rs) owns
grapheme boundaries, selection, dragging and undo for non-secret fields.
[Search layout](../src/backend/compositor_common/panel_text/search.rs)
derives the visible slice, pointer stops and highlight from the same
font advances. Cursor motion within that slice reuses the text texture.
The compositor schedules the next caret transition on a monotonic clock.
[Caret wakeups](performance.md#idle-search-fields) stop when text is
selected or the field becomes inactive. Keep
window predicates in [window search](../src/jwm/features/window_query.rs).
Each picker checks the live client identity and its own eligibility rules
before applying those predicates to a target.

The [Appearance page](../src/jwm/features/system_ui/appearance.rs) and
launcher settings search share one filter. A selection is identified by its
stable preset key across filtering, scrolling and font changes. Both
compositors use the same list height calculation and the same button
rectangles for painting and hit testing. The [preview state](../src/jwm/features/theme_preview.rs)
tracks the configuration revision and original values. Save and Keep operate
on this state independently of the highlighted result.

Use `SystemUiButton` for fixed panel controls that activate on release.
The WM tracks the pressed control and compares it with the hit at the
release event's coordinates. Both renderers use `SystemUiButtonState` to
resolve hover and press independently of row selection. These changes
reuse text textures. Test cancellation across drag, typing and panel
replacement, including the scaled hit map.

The Appearance footer uses `PreviewAction::ALL` as its shared traversal and
paint order. `get_ui_theme` reports the list choice in `appearance_selection`
and the focused action in `appearance_focus` (`revert`, `keep`, `save` or
`null`). Focus is independent of row selection, query contents and pointer
hover. Verify the active revision and the last painted button geometry
before dispatching a keyboard action. Changing focus reuses the same
text textures and hit regions on both compositors.

The GTK command palette owns result position, empty-state recovery and
keyboard focus. Hosts supply localized labels and the command catalog.
Keep the search field editable while browsing. Home and End navigate
results only when the query is empty. An unmatched query exposes a
clear button. Its Enter gesture completes on release so key repeat cannot
run a newly restored command. Expose the button only for a recoverable
query and let the input method handle composition first.

For GTK forms, choose the response policy explicitly. A submit dialog can
default to Accept. A confirmation or destructive dialog starts on Cancel.
Use `forms::present_editor` to focus a field and validate its value before
closing. Returning `None` from the reader keeps the editor open. Use
`forms::present_confirmation` for a single decision. The completion callback
runs once, including when the parent goes away or another owner destroys
the dialog. It can set a new focus target. The previous control regains focus
only when it is still available and nothing else has taken focus.

`forms::set_field_feedback` updates the visible message, entry styling,
accessible invalid state and descriptive relation together. The shared
[accessibility adapter](../crates/jwm_content_ui/src/accessibility.rs) keeps
these features available at the existing GTK 4.0 minimum. Use
`GTK_A11Y=test` for the GTK state and relation checks.

Feature code still owns operation identity checks, cancellation and final
write guards. Use the GTK menu model
adapter for existing action groups and the typed menu for row-specific actions.
The [Files name editor](../crates/jwm_files/src/name_form.rs) and
[bookmark menu](../crates/jwm_files/src/gtk_bookmarks/manage.rs) show both
patterns.

The [Files and Knowledge catalog](../crates/jwm_files/src/command_palette.rs)
provides dynamic titles, navigation targets and bilingual fuzzy ranking.
The shared GTK palette renders borrowed row descriptions, maintains selection
and dispatches a typed item once. The host chooses the window type and
checks the action at execution time. Keep common visual rules in
[palette.css](../crates/jwm_content_ui/src/palette.css) and application-specific
category colors with the host. See the [shared controls](ui-theme.md#shared-controls)
and [validation guidance](../CONTRIBUTING.md#ui-changes).

## Current hotspots

- `backend/api.rs` is a broad interface. Split it by capability (windowing,
  input, outputs, rendering, capture) as implementations are migrated.
- `jwm::Jwm` owns both durable WM state and infrastructure caches. Move feature
  state behind focused services before adding more fields.
- X11RB and XCB backends duplicate substantial behavior. Extract protocol-free
  operations into `backend/x11` and retain only transport adapters in each.
- X11 and Wayland compositor trees contain parallel render/effect modules.
  Prefer `backend/compositor_common` for platform-neutral algorithms.
- `config.rs` is large and process-global. Separate schema, loading, validation,
  defaults and live-reload; pass an immutable configuration snapshot inward.

## Incremental migration order

1. Keep `cargo check --all-targets` and unit tests green as the safety baseline.
2. Introduce typed application events and split the backend API by capability.
3. Move JWM feature state into screenshot, recording, overview and magnifier
   services with explicit inputs/outputs.
4. Consolidate X11 transports and compositor-common algorithms.
5. Gate concrete backends with Cargo features so a production build compiles
   only the selected platform stack.

## Migration status

- Application composition root extracted from the process bootstrap.
- Startup backend and benchmark settings are represented by typed
  `ApplicationOptions` instead of being rediscovered from environment variables
  inside the lifecycle loop. Environment variables remain a compatibility
  adapter at the process edge.
- Configuration generation, path discovery and validation are exposed through
  application-level maintenance operations, so the binary does not reach into
  configuration implementation details.
- Configuration semantics now live in `config/validation.rs` as structured,
  serializable diagnostics shared by startup preflight, `--check-config`, the
  doctor, live reload, and IPC status. Blocking errors never replace the active
  runtime snapshot; generated files are atomically written and symlink-safe.
- Live reload combines backend-specific inotify notifications with a
  backend-neutral, low-frequency revision poll. Both paths share debounce and
  revision deduplication, so nested backends reload reliably without repeatedly
  parsing the same malformed edit.
- IPC command arguments use checked conversions and reject malformed shapes,
  empty spawn commands and numeric overflow instead of silently defaulting or
  narrowing. The CLI propagates server failures through its exit status.
- The IPC endpoint validates private runtime directories, preserves active
  instances and reclaims only unchanged stale sockets. Per-client buffering,
  connection intake and subscription state are bounded so control traffic
  cannot monopolize the compositor loop. Outbound partial writes advance a
  cursor and compact in batches, keeping the existing pending-byte limit and
  writable-readiness behavior without shifting the entire suffix per write.
- `backend::normal_hints`, `ewmh_properties` and `ewmh_state` translate X11
  hints and requests for both X11 transports and the Wayland XWM.
  `wayland_properties` also reads committed xdg-shell size constraints.
  `wayland_stack` mirrors policy geometry and stacking to XWayland, including
  stack-only requests. The keyboard seat and XWM synchronize focus when the
  corresponding Wayland surface becomes available. The XWM publishes the
  latest desktop and work area snapshot as soon as its connection is ready.
  X11 pager requests use the same tag bounds and monitor lock checks on all
  three transports. The nested hosts use the resolved X11 native frame
  schemes for focused, unfocused, urgent and picture-in-picture borders.
  An XWayland client can outlive its backing Wayland surface. Only the XWM
  reports withdrawal of the managed child.
- X11 bounding regions and input regions have separate lifetimes. Native
  transports read the client contour through `X11WindowResourceOps`. The
  XWM mirrors the effective input region to its reparenting frame, and
  `wayland_shape` clips surface trees and previews. Both renderers project
  shared pixel edges through `compositor_common::math`.
- `backend::x11_frame_sync` owns XSync watches for native X11 and KMS
  XWayland. Each backend supplies its own display, ownership check and
  [frame submission boundary](x11-frame-feedback.md). The Wayland adapter
  also checks the associated surface and the current desktop texture before
  acknowledging a composited frame.
- Native Wayland, XWayland and native X11 share fullscreen, minimize and
  activation policy. When an xdg client or wlr-foreign-toplevel taskbar names
  a live output, `FullscreenOnOutput` lets policy evaluate the requested move
  before applying the usual fullscreen transition. Policy handles monitor
  placement, saved geometry, minimized-window restoration and tag visibility
  before the backend publishes fullscreen or keyboard focus.
- Managed-client stacking follows `Below < Normal < Above < focused fullscreen <
  PiP`; selection promotion stays inside its current layer, and hidden selected
  clients are never reintroduced into the stack. Above/Below requests are
  mutually exclusive, adopt existing EWMH flags on manage, and roll back both
  protocol properties and the cached order when a property or restack fails.
- Maximize requests from native X11, xdg-shell, XWayland and
  wlr-foreign-toplevel enter one `WindowMaximizeRequest` event. The X11 and
  XWayland `_NET_WM_STATE` expander coalesces a message naming both atoms into
  one request instead of two per-axis transactions and carries EWMH source
  indication so a pager (`data[3] == 2`) maps to `MaximizeOrigin::User`;
  wlr-foreign-toplevel maximize requests use the same pager origin.
  `core::maximize` plans admission and geometry as pure functions, and
  `jwm::maximize` executes them as a snapshot/rollback transaction around a
  dedicated restore slot (`maximize_restore_rect`) that never shares storage
  with the fullscreen, floating/PiP or parking rectangles. Protocol callbacks
  do not pre-confirm: accepted state is published through
  `PropertyOps::set_maximized_state`, and a rolled-back transition republishes
  the previous axes. Every xdg set/unset request is answered with a configure —
  the request marks the reply as owed, and a backstop after each run loop's
  pending-event drain answers any request that policy dropped without
  replying. `arrange` refits maximized windows whenever the work area changes
  (struts, docks, the bar, the tab bar, output resize).
- `backend::compositor_common` owns the celestial scenes, WaterLily adapter
  and GL material helpers used by composited X11 and Wayland DRM/KMS.
  Each compositor owns its GL context, frame scheduling, damage, capture and
  resource teardown. The desktop picker checks compositor availability.
- The display layout panel edits named `OutputPlacement` values. The X11
  backend applies positions through RandR. The Wayland DRM/KMS backend
  revalidates the active heads and uses the same transaction as
  wlr-output-management. See [output layout](output-layout.md).
- Versioned runtime health and capability snapshots expose the actual selected
  backend and supported control surface without changing legacy IPC envelopes.
- Session snapshots use an atomic private state store, validate schema and
  payload limits, and restore monitor/tag placement, per-monitor tiled client
  order, and on-screen floating geometry while continuing to read the legacy
  cache location.
- `EventHandler` explicitly delegates immediate compositor rendering to JWM's
  render pump. X11 Damage events no longer fall through the trait's no-op
  default and wait for the periodic update tick.
- Startup health checks are represented as a versioned `DoctorReport`, keeping
  environment and filesystem inspection independent of display construction
  and machine-readable for support tooling.
- Restarts preserve the original OS-native argument vector and resolve the
  current executable once, avoiding repeated UTF-8 conversions and allocations.
- The experimental `[profile.release]` tuning block remains deliberately
  commented and reference-only. It must not be enabled without explicit
  maintainer approval and a dedicated benchmark/build/diagnostics review.
- Interactive move/resize transport state moved into the backend contract.
- Key-repeat policy is binding metadata produced by configuration; the Wayland
  input backend no longer inspects or imports concrete `Jwm` methods. Udev
  repeat is event-driven: a repeatable press owns a cancellable 400 ms/50 ms
  calloop timer, while config generations, exact modifiers, session locks and
  VT state prevent a stale timer from emitting into a new action or lock
  surface.
- Wayland xdg-toplevel configure fallback uses one 250 ms one-shot per new
  surface rather than a permanent 50 ms poll. `wp-commit-timing` and `wp-fifo`
  remain explicitly unmanaged: timestamps are consumed for protocol progress,
  no Smithay barriers are installed, and the compositor does not scan the
  scene for nonexistent barrier state.
- JWM owns a process-lifetime level-triggered epoll hub registered once by each
  X11 loop. It nests IPC's listener/client epoll and dynamically added per-bar
  command eventfds, so IPC reconnects and monitor hotplug do not mutate calloop
  registrations. IPC polls clients with a kernel event or buffered work,
  sharing one budget per client across both sources. It uses an eventfd to
  resume buffered frames and enables `EPOLLOUT` only for pending writes.
  If readiness tracking fails, it resumes polling all connected clients.
  The xbar command notifier preserves the futex wire
  protocol while bridging bar-to-WM commands to eventfd. Source eventfds and
  rings are drained before the aggregate ready list, and bar teardown removes
  its interest before destroying the ring and joining the waiter thread.
- X11RB/XCB share one calloop pacing policy: continuous handler/compositor work
  uses the fastest active cached RandR mode (60 Hz fallback). X damage renders immediately after
  dispatch. Timer-driven updates suppress a redundant post-dispatch swap and
  recording contributes its own deadline. Their update Timer is retained as a
  mutable calloop Dispatcher: non-update events may only tighten its promise,
  while a completed handler update may reset it in either direction. JWM's
  unified maintenance deadline covers child/bar supervision, scratchpad and
  layout persistence expiry, ping, idle, resources, battery, config and picker
  work. The 20 ms safety poll is retained only when the readiness hub is missing
  or unhealthy; an idle composited session sleeps on `compositor_frame_deadline`
  (toast/OSD envelopes and pixmap-refresh retries) plus maintenance wakeups.
- Compositor benchmarking is the first capability extracted from the monolithic
  `Backend` trait. Application startup now depends on `CompositorBenchmark`
  rather than the complete platform interface for benchmark configuration.
- Read-only compositor and protocol telemetry now lives in `BackendDiagnostics`:
  performance, direct scanout, presentation, capture, XWayland, session lock,
  tearing hints, color management and protocol-bind snapshots are separated
  from commands that mutate backend state.
- Compositor-wide visual mutations now live in `CompositorControl`: color
  temperature, saturation, brightness, contrast, inversion, grayscale, debug
  HUD, transition mode, WaterLily toggle and live config application no longer
  expand the core `Backend` method set.
- Capture and media workflows now live in `CompositorMedia`: full/region
  screenshots, static/live thumbnails, recording lifecycle and audio timing
  are isolated from window-management and general compositor controls.
- Workspace transition effects are moving into `CompositorWorkspaceEffects`.
  Tag transitions, magnifier state, snap-preview lifecycle, overview/expose and
  monitor-layout synchronization are isolated behind backend-specific ID and
  refresh-rate adapters.
- Per-window visual state is moving into `CompositorWindowEffects`. Frame
  extents, shaped-window flags, urgency, picture-in-picture, wobbly movement,
  pointer/edge-glow effects, dock targets, peek, tab groups and zoom-to-fit are
  isolated behind native window-ID adapters.
- Accessibility color correction and interactive screen drawing now live in
  `CompositorAnnotation`, separating annotation stroke state from the general
  backend lifecycle.
- Output hardware queries and mutations now live in `DisplayControl`, covering
  VRR capabilities/toggles, KMS color-pipeline capabilities and HDR metadata.
- Lightweight render scheduling now lives in `RenderScheduler`: render requests,
  compositor presence, pending-render state and overlay identity are separated
  from frame production and compositor resource initialization.
- `BackendError` supports backend-tagged structured contexts
  (`[backend/boundary] operation`, boundary ∈ display/device/renderer/ipc)
  while preserving the original error through the `source()` chain. The
  application composition root tags backend construction and window-manager
  selection at the display boundary, and IPC socket-bind failures are tagged
  at the IPC boundary. Inside the backends, udev startup tags libseat, udev
  enumeration, libinput seat assignment and the initial KMS output scan at the
  device boundary, and both X11 transports tag GPU-compositor initialization
  at the renderer boundary. New failure paths that cross the platform boundary
  should attach a context instead of stringifying the underlying error.
- Interactive screenshot completion is extracted into the
  `jwm::features::capture_plan` policy service: the completion decision
  (cancel / too-small / capture, clipboard staging, annotation baking) is a
  pure function, and capture execution depends only on the `CompositorMedia`
  capability so tests use a small fake instead of mocking the full backend.
  `Jwm::finish_screenshot_select` now only tears down interaction state and
  routes the plan's outcome to logging, clipboard, and annotation baking.
- Screen-recording policy lives in `jwm::features::recording_plan`: initial
  region normalization (clamping plus even encoder alignment), output-path
  validation, the output-directory fallback chain, and the segment
  finalization plan (validate-in-place, move for legacy callers, or ffmpeg
  concat) are pure functions shared by the key-binding and IPC entry points.
  The orchestration keeps only filesystem side effects, ffprobe/ffmpeg
  execution, and compositor calls.
- The event coalescer, workspace-transition timing, and wobbly-window
  simulation moved from the X11 namespace into `backend::compositor_common`,
  their platform-neutral home. `x11::compositor_common` re-exports them so
  the X11 tree keeps its paths, while the policy layer and the Wayland
  backends import the canonical location; `tests/architecture_boundaries.rs`
  now enforces both directions (no `x11::compositor_common` outside the X11
  tree, and no `backend::x11::` imports from the policy layer at all).
- Overview navigation policy lives in `jwm::features::overview_plan`. The
  prism sliding-window rule (`window_start`) is the single canonical
  implementation used by `OverviewState`, initial activation and cycling,
  replacing three divergent copies. `plan_activation` aligns the focused
  client, state index and first bounded six-window GPU subset;
  `plan_cycle` decides whether a navigation step only rotates the prism or
  must refresh it with a new subset. The matching protocol-free camera,
  regular-polygon construction and painter ordering live in
  `backend::compositor_common::prism` and are consumed by both render
  backends. The Wayland GLES adapter preserves that ordering across live and
  filler faces plus generated polygon caps, so missing textures and the spare
  slots of one- or two-window prisms remain closed without adding renderer
  state to the shared geometry. Its mirrored pass builds a second shared piece
  stream from `mirror_matrix(floor) * base_model`; the solid and reflection are
  therefore sorted independently without a depth buffer. An overview-only
  static skydome program owns the horizon and floor-light environment, leaving
  the simpler Expose/Peek background program untouched and avoiding idle-frame
  scheduling. Solid and reflected live faces share the ordinary window's
  per-surface color-transform plan. With a live FP16 target, described surfaces
  map into one normalized linear-sRGB workspace independently of output
  overlap. The overview therefore stays in common linear light as it crosses
  outputs; output gamut and transfer are applied only after its complete
  painter-sorted stream. Linear-tail-safe frames use either per-output software
  regions (nonnegative physical origin, unit scale, normal transform and no
  conflicting overlap) or one coherent all-output CRTC CTM+GAMMA_LUT pair.
  Encoded-only late overlays (see `compositor/tail_domain.rs`), capture,
  unsupported topology, a missing FP16 target, or a still-external session lock
  select the global sRGB fallback for the whole frame. KMS-external cursor,
  DnD, layer-top, and layer-overlay trees are internalized into the common
  linear workspace when importable. DRM HDR signalling is therefore
  **conditional**: intent latches across momentary blockers and is withdrawn
  while any encoded-only chrome class is visible; permanent refusals fail the
  enable command. Status IPC reports EDID profiles, last-frame delivery routes,
  and typed linear-tail blockers. The GLES adapters
  transform straight color
  (unpremultiply, decode, gamut matrix, optional encode, repremultiply), retain
  explicit PQ/HLG decode plans when entering the common workspace, and normalize
  runtime 3x3 uploads to column-major data with `GL_FALSE`; filler and legacy
  transition branches explicitly clear that state. Explicit non-D65 white
  points are Bradford-adapted into the destination white; explicit primaries
  are domain- and matrix-validated before an image description becomes ready.
  The workspace remains relative rather than absolute-luminance-normalized.
  Dynamic surface-description changes are not yet latched to the corresponding
  `wl_surface.commit`, and color properties plus framebuffer are not always
  committed as one atomic transaction. Remaining encoded-only chrome classes
  migrate one at a time via `TailOverlayClass` (tracked in
  [docs/sota-gap-queue.md](sota-gap-queue.md)). All
  close paths go through `OverviewState::deactivate`, which also resets the
  slide offset the inline Escape path used to leave stale.
- Session snapshots load through an explicit version-probed migration
  (`session::migrate_session_json`): version 1 parses through a tolerant
  representation whose invalid floating state is normalized rather than
  rejected, version 2 gains an empty per-monitor order list, and version 3
  introduced ordered class/instance identities for each monitor. Later
  versions through v17 add placement and window-state fields. Unknown
  versions fail without partial state, and
  loading never rewrites the on-disk snapshot, so a crash mid-restore or a
  downgrade always finds the previous file intact. Recorded v1–v4 fixtures
  and migration tests cover older snapshots.
  Placement accepts a match only when both sides have a unique best
  candidate. ASCII case is ignored. A missing instance allows class-only
  matching, while monitor order requires an exact class and instance pair.
  When both lists exceed 16 entries, temporary indexes over borrowed
  fields resolve both directions without scanning every pair. Smaller
  lists use a bounded scan to avoid building indexes for a few windows.

Each step should be behavior-preserving and land independently. Avoid moving a
module and changing its behavior in the same change unless tests cover it.

`jwm-tool health` prints compact `tree` for architecture operators.
