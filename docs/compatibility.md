# Compatibility and support

JWM is under active development and has no stable published release. This is the
current development/testing contract, not a production-support promise.

## Platform matrix

| Surface | Current status | Important gaps |
| --- | --- | --- |
| Wayland DRM/KMS | **Primary production backend** | Needs DRM/GBM/EGL, input, seat permissions, and real-hardware validation ([hardware-validation](hardware-validation.md)) |
| Nested Wayland | CI/development smoke backends | Host presentation and capture vary. The built-in lock screen and wlr-output-management (kanshi/wlr-randr) require a desktop backend |
| X11RB | First-class compatibility; integrated compositor | Inherits X11's session-wide trust model; server/driver extensions vary |
| XCB | Differential policy coverage with X11RB | Parity tests cannot cover every server, extension, or GPU |
| Remote desktop | [Desktop sharing](remote-control.md#wayland-desktop-sharing) across x11rb, xcb and wayland-udev | Wayland desktop host requires a current compositor and a foreground one-session grant. X11 login services and XEmbed remain platform-specific |
| XWayland | Available in Wayland sessions | Inherits X11 isolation limits and application/driver quirks |
| Portal/bars | Optional, separate components | Portal needs PipeWire 1.2 metadata; some toolkit bars have narrower gates |

Both nested Wayland hosts render the control center, pickers, switcher and
workspace previews using the desktop's shared panel layout and hit targets.
Ctrl+Alt+Tab shows the selected group of up to six live windows in the
nested preview grid. DRM/KMS and composited X11 use the [3D prism](cube-effects.md).
Both views support keyboard navigation, paging, the wheel, horizontal drags,
double-click confirmation and right-click cancellation. The nested hosts
also run the same window-policy smoke scenario as the X11 hosts. For
physical monitor changes with wlr-output-management, use DRM/KMS.

The native Wayland session supports displays on multiple DRM cards. See
[output layout](output-layout.md#connecting-and-disconnecting-displays)
for card selection, PRIME sharing, CPU fallback, secondary HDR requirements,
hotplug and scaling.

The experimental `wayland-x11` backend refuses new `ext-session-lock-v1`
requests with `finished`. Its pinned Smithay host backend exposes only the
window ID for `PresentCompleted`, discarding the presentation serial and mode;
submitting a frame is not proof that it was displayed. This limitation does
not change DRM/KMS or `wayland-winit` lock handling, and does not unlock an
existing lock. Native host presentation validation remains required before
re-enabling this capability.

Native xdg fullscreen and minimize requests use the shared window policy, as do
XWayland fullscreen, minimize and activation requests. An xdg client or
wlr-foreign-toplevel taskbar can request fullscreen on a specific output.
For a focused, visible application, JWM moves the window to the destination's
active tags and keeps focus there. Leaving fullscreen restores the window
on that monitor. Background windows, locked monitors, and missing, disabled
or ambiguous outputs fall back to fullscreen on the window's own monitor.
Native set/unset requests receive a configure even when the state stays the same.

Activation can reveal another tag or restore a minimized window, and xdg activation keeps
the existing ten-second token freshness check. A token a client mints must
carry an input serial on JWM's seat that is no older than the latest keyboard
focus change (a key press or click in the focused app, or a click on a
notification since focus last moved); activating with any other token marks
the window as demanding attention instead of focusing it. Tokens JWM creates
itself are not subject to this check.

Maximize requests from native X11, xdg-shell, XWayland and wlr-foreign-toplevel
use the same shared policy. A maximized window fills its monitor's work area —
the monitor minus the status bar, docks and the tab bar — with its border inside
that area and no gaps. What each protocol can express differs:

| Protocol | Maximize support |
| --- | --- |
| Native X11 and XWayland | `_NET_WM_STATE_MAXIMIZED_VERT` and `_HORZ` are independent. One message naming both is a single request. Pager requests (`data[3] == 2`) may promote a tiled window. Application and unspecified requests (0/1) cannot. A client may change geometry along a free axis |
| xdg-shell | Clients request both axes together. JWM reports `Maximized` only while both are set. Even refused requests receive a configure. One configure can answer multiple pending requests |
| wlr-foreign-toplevel | Both axes; taskbar set/unset requests go through the same policy and are treated as pager/user origin (may promote a tiled window), and managed XWayland windows are listed and accept them too |

A maximize that an application requests, or that a window
already carries when JWM starts managing it, is refused for a window the
tiling layout manages, as in sway: the current state is republished, so the
client does not believe a maximize that did not happen, and pre-set maximized
atoms are cleared. An EWMH pager with source indication 2, and a
wlr-foreign-toplevel taskbar `set_maximized`, may promote a tiled window like
`togglemaximize`. The `togglemaximize` command takes a tiled window out of the
layout while it is maximized, and toggling again puts it back.
Floating windows and every window under the float layout accept client
requests; fixed-size windows and docks are never maximized. Native X11,
XWayland and xdg-shell interactive move/resize requests feed the shared drag
pipeline and unmaximize in place. See
[window placement](window-placement.md#maximize).

Native xdg-shell clients publish minimum and maximum sizes on commit. JWM
advertises fullscreen, minimize and, where allowed, maximize through xdg-shell
capabilities. Clients using xdg-shell version 6 or later receive the suspended
state when minimized and leave it when restored.
XWayland clients keep their ICCCM size increments, aspect ratios,
focus and urgency hints. Both X11 paths also import the initial sticky,
skip-taskbar, skip-pager and demands-attention states.

An xdg toplevel can withdraw its buffer and map again with the same role.
JWM answers the next bufferless commit with a fresh configure and returns
the window to policy once its new buffer arrives. The previous title, app ID,
size constraints and window modes are discarded. The taskbar gets a new
handle. Requests for maximize, fullscreen or minimize made before the new
buffer arrives take effect through the usual policy after remapping.

Wayland pointer and touch input follows committed surface regions. An empty
region lets the next surface receive the event. A click on a subsurface can
focus the application's toplevel and still deliver the click to the child.
JWM keeps its own window borders interactive. Menus stay above their parent
and below applications stacked above it. They use their committed window
geometry, including the offset for client-side shadows. A popup's
texture and frame callbacks belong to that surface even if another client
uses the same Wayland object number. See also
[input method candidates](virtual-keyboard.md#candidate-windows).

On Wayland a keyboard grab for a chord or the window overview takes effect
before the next key, even when both arrive in the same input batch. The
application never gets the release of a key that JWM consumed. A modifier
held by the application before the grab can still complete its key pair.
Both wheel axes navigate the overview even with a client under the cursor.
The overview grabs mouse buttons to keep clicks out of the windows behind
it. On X11, if the pointer is already grabbed, keyboard navigation still works.
An ordinary chord prefix leaves application scrolling alone.
The session lock, exclusive layers and shortcut inhibitors retain their
input routing.

On DRM/KMS, a configured `ClkClientWin` press belongs to JWM for the
whole hold. By default Alt+left moves a window, Alt+right resizes it and
Alt+middle toggles floating. Releasing Alt first or crossing another window
does not send an application click. A drag already started in the application
stays there. Wheel bindings use X11 button numbers 4/5 for up/down and
6/7 for left/right. Unbound axes and smooth touchpad scrolling stay with
the application.

Wayland move and resize use the original press position, including the
motion that crosses the drag threshold. Resizing from the top or left
keeps the opposite edge fixed at the minimum size. When JWM takes the
pointer for a panel or a selection, application popups and pointer locks
yield. On exit JWM restores pointer focus under the cursor even if the
mouse has stayed still. An eligible persistent lock can activate again.

Wayland layer-shell panels follow their output when the layout changes.
Positive exclusive zones reserve the declared edge, including offsets
from other panels. Zero and negative zones leave tiled work areas intact.
A soft-disabled head keeps its layer roles and releases their reservations
until it returns. Unplugging the head closes those roles. A centered overlay
keeps the active application selected. A layer requesting exclusive keyboard
input receives both key edges while it owns the seat.

XWayland uses the client's root position for floating and override-redirect
windows. A nonrectangular X11 bounding shape clips the window on both X11
and Wayland. The input region can further restrict clicks without changing
the visible pixels. An empty bounding shape hides the entire client until
the client changes or resets it. In the screenshot and recording selectors,
pointing through a hole in the bounding shape picks the visible window
underneath. An input-only hole leaves the visible window selectable. The
resulting capture is still a rectangle, including any background in its holes.

Closing a native Wayland window sends one `xdg_toplevel.close` event.
Native X11 and XWayland use `WM_DELETE_WINDOW` when the client supports
it. A client without that protocol can lose all windows on its X connection
when closed. The XWM targets that connection alone.

Native X11 and the DRM/KMS XWayland server support
[extended X11 frame feedback](x11-frame-feedback.md). Nested hosts do not
advertise this extension. Native Wayland clients use Wayland frame callbacks
and presentation feedback independently.

X11 pagers can read the current desktop, desktop count, names, viewports and
work areas on the root window in native X11 and XWayland sessions. A
`_NET_CURRENT_DESKTOP` request selects one tag on the selected monitor.
JWM ignores out-of-range indices and requests targeting a locked monitor.
Native Wayland workspace clients can target a specific output through
ext-workspace.

Desktop widgets follow the output they were placed on and stay behind
ordinary applications. The [desktop clock](../crates/jwm_desktop_clock/README.md)
uses a bottom-layer surface on Wayland. For X11-only clock builds JWM can
use the session's XWayland server. Transparency requires an ARGB visual on
that server. Both DRM/KMS and X11 preserve the transparent face even when
`detect_client_opacity` is off.

Managed-client Above/Below is handled consistently for XWayland and native X11
policy: conflicting flags resolve to Above, property writes are echoed back,
and the managed stack uses `Below < Normal < Above < focused fullscreen < PiP`.
`get_windows` / `get_clients` / `window/state` expose `is_above` and `is_below`, plus
`is_swallowed`, `is_on_view`, `is_scratchpad`, `border_w`, optional
`scratchpad` / `layout`, chrome / size-hint flags (`is_fixed`,
`is_dock`, `is_desktop`, `is_drag_floating`, `never_focus`,
`skip_taskbar`, `skip_pager`, `no_decorations`, `demands_attention`,
`has_strut`, `client_fact`), resting `float_rect`, and `old_geometry`.
`get_monitors` / `get_tree` report the work area as `wx` / `wy` / `ww` /
`wh`, plus `scale`, `refresh_mhz`, `hdr_capable`, optional `hdr_metadata`,
tiling `gap` / `m_fact` / `n_master`, `transform`, physical size
(`physical_width_mm` / `physical_height_mm`), and preferred mode
(`preferred_width` / `preferred_height` / `preferred_refresh_mhz`).
`get_config` accepts optional `keys` to return a field subset, including
`hdr_enabled`, `idle_dim_secs` / `idle_dim_level`, `night_light*` schedule
fields, `remember_closed_placement`, WaterLily env mirrors
(`waterlily_enabled` / `waterlily_opacity`), expose/peek/tags/magnifier/
tabs/VRR/swallow/idle/wallpaper/opacity/blur/recording keys, and polish
keys (`clipboard_history`, `border_glow_*`, `resource_rows`,
`new_client_position`, `compositor_api`, …) plus further polish sets
(border colors / gradient, edge glow, tilt, ripple, wallpaper crossfade,
wobbly details, wayland_enable_*, power commands, color grading,
particles, …). `get_tree` nodes also carry `selected_id`, `window_count`,
urgency / floating / minimized / sticky / fullscreen / pip / maximized /
above / below / scratchpad / tabbed / fixed / dock / desktop /
never_focus / demands_attention / skip_taskbar / skip_pager /
no_decorations / drag_float / swallowed / on_view / maximize_promoted /
strut / status_bar counts. `get_workspaces`
includes per-tag `gap` plus matching count fields (including scratchpad /
tabbed / dock / desktop / skip_* / drag_float / swallowed / on_view /
maximize_promoted / strut / status_bar); `get_monitors` report the
same count family plus `lt_symbol` / optional `output_id`. `get_layout` /
`get_gaps` / `get_nmaster` return the focused monitor's live layout
parameters; `setgaps` / `setnmaster` / `set_nmaster` / `set_layout` are
bindable over IPC. Window rows also report border-inclusive `total_w` /
`total_h` and optional `stack_index`. `get_status` nests compact tearing /
xwayland / scrolling / color_management / audio / wallpaper / bluetooth /
system_ui / layout / tabs / struts / scratchpads / gaps / mfact / nmaster /
show_bar / metrics / version_info / monitors / workspaces / windows / tree /
focused / cfact / prev_layout / effects / mic / capabilities / selected /
bench / floating / minimized / sticky / urgent / fullscreen / pip
summaries alongside earlier nests. `get_effect_status` /
`get_effects` reports shell picker flags, magnifier radius, and
`compositor_active`; short query aliases include `get_notif`, `get_ui`,
`get_lock`, `get_tabs`, `get_clip`, `get_network`, `get_tearing`,
`get_scrolling`, `get_scroll`, `get_xwayland`, `get_do_not_disturb`, `get_caps`,
`get_pads`, `get_mag`, `get_perf`, `get_res`, `get_wins`, `get_devices`,
`get_cfg`, `get_ver`, `get_bt`, `get_wl`, `get_nl`, `get_cm`, `get_sess`,
`get_strut`, `get_scratch`, `get_mons`, `get_ws`, `get_gap`, `get_nm`,
`get_mf`, `get_tab`, `get_bench`, `get_gest`, `get_wall`, `get_lt`,
`get_cf`, `get_sel`, `get_fw`, `get_pl`, `get_bar`, `get_tr`, `get_win`,
`get_conn`, `get_st`, `get_fx`, `get_mute`, `get_cli`, `get_wc`, `get_th`,
`get_pair`, `get_pk`, `get_bm`, `get_conf`, `get_rec`, `get_arec`,
`get_cap`, `get_xw`, `get_wly`, `get_idl`, `get_cp`. Command aliases
include `launcher`, `notif_center`, `screenshot`, `lock`, `layouts`,
`load_session`, `toggle_do_not_disturb`, `hub`, `switcher`, `tags`,
`overview`, `peek`, `mag`, `annotate`, `lily`, `night`, `caffeine`, `wifi`,
`bt`, `wall`, `session`, `floating`, `sticky`, `pip`, `maximize`, `cal`,
`clip`, `monlayout`, `aout`, `ain`, `unlock`, `snap`, `record`, `arecord`,
`bar`, `comp`, `play`, `next`, `prev`, `stop`, `unfocus`, `damage`,
`cycle`, `kill`, `last`, `loop`, `save`, `restore`, `pad`, `ftab`, `fwin`,
`case`, `palette`, `region`, `attach`, `scol`, `smov`, `swin`, `scons`,
`sexp`, `twifi`, `tbt`, `clayout`. Session snapshots are at v17
(`hidden_x`). Saved parking coordinates are diagnostic: restore recalculates
them for the current output topology. Minimized and fullscreen return rectangles
are clamped to the current monitor work area. New snapshots omit unset geometry;
historical old-geometry slots with both dimensions zero remain readable as unset,
while negative or partially zero dimensions are rejected. `get_magnifier` /
`get_mag` reports `radius`; `get_peek` reports `compositor_active`;
`get_tab_bar` / `get_tabs` reports `selected_id` when a tab group is focused.
Layer-shell background/top/overlay surfaces remain compositor-owned layers.

The binary-bundle design currently targets **x86_64 Linux built on Ubuntu
22.04**. The host must provide compatible graphics, input, seat, audio, D-Bus,
and font libraries. Other distributions/architectures should build the tagged
source with Rust 1.89 or newer. No binary promise exists for ARM, musl, BSD,
macOS, or Windows.

Hosted CI cannot certify a kernel/GPU/driver combination. Run `jwm --backend
wayland-udev --doctor` and validate modeset, hotplug, suspend/resume, VT switch,
multi-monitor, capture, and rendering on real hardware. HDR remains conditional
where output coherence is not guaranteed; VRR, direct scanout, color management,
and EGL/GBM behavior remain driver-sensitive. Live output layouts that would
grow or shrink the global framebuffer envelope require the experimental
modeset opt-in. See [output layout](output-layout.md).

## Variable refresh rate (VRR)

`[behavior]` carries `vrr_enabled` (default true), `vrr_min_fps` (30),
`vrr_max_fps` (240), and `game_classes` (window classes treated as games). What
they do depends on the backend:

- **Wayland DRM/KMS:** a per-output presentation policy runs once per frame.
  `VRR_ENABLED` is asserted while a mapped fullscreen window *covers that
  output*. A session lock or a monitor lock suspends automatic VRR on
  the affected heads. After unlock JWM follows the fullscreen client again.
  Pointer movement, an ordinary overlay or a color delivery retry leave
  the decision unchanged. Each transition needs a test buffer and commit
  and can cause visible flicker on some panels.

  JWM stages a change through Smithay's `use_vrr` on connectors that can
  switch without a modeset. The driver first tests the change. If it needs
  a modeset, JWM restores the previous value and withdraws VRR control on
  that head. If the real framebuffer commit is rejected, JWM attempts to
  restore the last confirmed value before retrying the frame. The affected
  head backs off independently. Reissuing the same `set_vrr` command
  permits another attempt after a rejection.

  `get_wayland_status` reports `outputs[].vrr.supported` using the same
  capability check. Connector discovery rechecks retained heads, including
  on VT return. Disabling Adaptive Sync in the monitor's menu can change
  this capability without changing its name or mode list. If the driver
  previously accepted VRR, JWM requests that it switch off on the next
  eligible frame. After a change, JWM waits for a matching page flip on
  that output and reads back the CRTC's `VRR_ENABLED` property. This value
  drives `current_enabled`, `render_decisions.vrr`, the HUD and the
  wlr-output-management adaptive sync state. An accepted KMS color
  commit also triggers a fresh VRR read after its flip. A missing read
  keeps the last observation. A missed read after a change schedules one additional
  synchronous frame. Powered-off and disabled heads and an
  inactive VT never count as active. The value reports the programmed
  setting. Actual panel refresh intervals can still vary.

  Use `vrr_enabled` to enable the fullscreen policy. The status fields
  `min_refresh_hz` and `max_refresh_hz` reflect the configured FPS bounds.
  They do not measure the panel's refresh range. Neither the class list
  nor these bounds determines whether a fullscreen window requests VRR.

  For a runtime override on one output, use [`set_vrr`](wayland/frame-pacing.md#per-output-vrr-control).
  The modes are `on`, `off` and `auto`. The last one restores the fullscreen
  policy. The command acknowledges the request. Check `outputs[].vrr.control`
  for progress and `current_enabled` for the last observed setting.

  wlr-output-management reports the applied adaptive sync state.
  Layout clients can omit this field, echo disabled on a fixed-rate
  connector, or [echo a confirmed explicit override](output-layout.md#fixed-rate-outputs-and-wlr-randr)
  while keeping that output in its current mode. JWM checks the echo
  again at Apply in case support or the active override has changed
  since Test. Use `set_vrr` to change the setting.

  `wayland_enable_tearing_control` (default true) publishes
  `wp_tearing_control_manager_v1`. Its double-buffered hints take effect on
  `wl_surface.commit`. A separate `wayland_allow_async_flip` opt-in (default
  false) permits an immediate atomic primary framebuffer replacement for the
  same eligible fullscreen surface. `jwm-tool msg get_tearing_hints` and
  `render_decisions.tearing` distinguish client demand, blockers and accepted
  async submissions. `submission_cannot_request_async_flip` applies to legacy
  KMS and all cross-device outputs. Driver refusals and synchronous retries
  are reported separately.

  `wayland_mixed_refresh` (default false) lets a ready fast output advance
  while slower outputs coalesce redraws. An output needs both current
  VRR support and a confirmed enabled setting for independent adaptive
  timing. Both controls and the per-output completion counters are
  described in [Frame pacing and presentation](wayland/frame-pacing.md).
- **X11:** the X server owns DRM master, so no per-output VRR toggle is
  reachable through RandR or any X extension; the X11 backends therefore
  refuse a VRR toggle with an explicit "unsupported" error instead of
  changing the HUD or metrics. `get_wayland_status` can expose the output's
  RandR `vrr_capable` property. JWM reports `current_enabled` and
  `vrr_active` as false. Driver-side configuration and
  `fullscreen_unredirect` can still let a game present directly. X11 frame
  pacing uses the fastest active RandR mode, independently of VRR policy.

## Independent component SemVer

The root `jwm`, bridge, portal, shared protocol, bar core/providers, and every
bar own their SemVer number. `jwm-v0.2.0` names a root JWM release and exact
source bundle; it does not imply every component is version 0.2.0. Before a
component reaches 1.0, minor versions may break compatibility. After 1.0,
breaking public changes require a major version.

## Schema and deprecation policy

- **Configuration:** additive keys with defaults are compatible. Renames,
  removals, type/meaning changes, or stricter validation require a warning and
  continued loading of the old form for at least one JWM minor-release cycle.
- **IPC:** additive commands/topics/fields are compatible and clients must
  ignore unknown object fields. Removing or changing commands, required
  arguments, response meaning, or events requires a warning/capability signal
  for at least one minor cycle. Query `jwm-tool capabilities --json`.
- **Versioned JSON:** incompatible envelope/field changes increment
  `schema_version`; readers must reject unsupported future versions.
- **Sessions:** JWM reads the current and at least previous format through a
  tested in-memory migration. It does not rewrite the old file until a later
  atomic save. A format is removed only after at least two minor cycles and the
  changelog identifies the last reader.

Cycle counts begin with the first published release introducing a deprecation.
Urgent security removals may shorten a window, but require an advisory,
changelog entry, and migration or disablement path.

Report failures with exact component versions, backend, distribution, kernel,
GPU, driver, and renderer. Review support bundles before sharing them; use the
private process in [SECURITY.md](../SECURITY.md) for sensitive failures.
evolve9h wave 18: Health compact `version_info` is diagnosable through `jwm-tool health`.
evolve9h wave 19: Health compact `metrics` is diagnosable through `jwm-tool health`.
evolve9h wave 20: Health compact `ipc_caps` is diagnosable through `jwm-tool health`.
evolve9h wave 21: Health compact `config` is diagnosable through `jwm-tool health`.
evolve9h wave 22: Health compact `status` is diagnosable through `jwm-tool health`.
evolve9h wave 23: Health compact `tree` is diagnosable through `jwm-tool health`.
evolve9h wave 24: Health compact `window` is diagnosable through `jwm-tool health`.
evolve9h wave 25: Health compact `session_lock` is diagnosable through `jwm-tool health`.
evolve9h wave 26: Health compact `tearing` is diagnosable through `jwm-tool health`.
evolve9h wave 27: Health compact `xwayland` is diagnosable through `jwm-tool health`.
evolve9h wave 28: Health compact `scrolling` is diagnosable through `jwm-tool health`.
evolve9h wave 29: Health compact `night_light` is diagnosable through `jwm-tool health`.
evolve9h wave 30: Health compact `magnifier` is diagnosable through `jwm-tool health`.
evolve9h wave 31: Health compact `peek` is diagnosable through `jwm-tool health`.
evolve9h wave 32: Health compact `gesture` is diagnosable through `jwm-tool health`.
evolve9h wave 33: Health compact `wayland` is diagnosable through `jwm-tool health`.
evolve9h wave 34: Health compact `recording` is diagnosable through `jwm-tool health`.
evolve9h wave 35: Health compact `capture` is diagnosable through `jwm-tool health`.
evolve9h wave 36: Health compact `waterlily` is diagnosable through `jwm-tool health`.
evolve9h wave 37: Health compact `audio` is diagnosable through `jwm-tool health`.
evolve9h wave 38: Health compact `wallpaper` is diagnosable through `jwm-tool health`.
evolve9h wave 39: Health compact `bluetooth` is diagnosable through `jwm-tool health`.
evolve9h wave 40: Health compact `resources` is diagnosable through `jwm-tool health`.
evolve9h wave 41: Health compact `connectivity` is diagnosable through `jwm-tool health`.
evolve9h wave 42: Health compact `power` is diagnosable through `jwm-tool health`.
evolve9h wave 43: Health compact `media` is diagnosable through `jwm-tool health`.
evolve9h wave 44: Health compact `clipboard` is diagnosable through `jwm-tool health`.
evolve9h wave 45: Health compact `idle` is diagnosable through `jwm-tool health`.
evolve9h wave 46: Health compact `notifications` is diagnosable through `jwm-tool health`.
evolve9h wave 47: Health compact `dnd` is diagnosable through `jwm-tool health`.
evolve9h wave 48: Health compact `system_ui` is diagnosable through `jwm-tool health`.
evolve9h wave 49: `jwm-tool capabilities` remains the catalog for `version_info` query aliases.
evolve9h wave 50: `jwm-tool capabilities` remains the catalog for `metrics` query aliases.
evolve9h wave 51: `jwm-tool capabilities` remains the catalog for `ipc_caps` query aliases.
evolve9h wave 52: `jwm-tool capabilities` remains the catalog for `config` query aliases.
evolve9h wave 53: `jwm-tool capabilities` remains the catalog for `status` query aliases.
evolve9h wave 54: `jwm-tool capabilities` remains the catalog for `tree` query aliases.
evolve9h wave 55: `jwm-tool capabilities` remains the catalog for `window` query aliases.
evolve9h wave 56: `jwm-tool capabilities` remains the catalog for `session_lock` query aliases.
evolve9h wave 57: `jwm-tool capabilities` remains the catalog for `tearing` query aliases.
evolve9h wave 58: `jwm-tool capabilities` remains the catalog for `xwayland` query aliases.
evolve9h wave 59: `jwm-tool capabilities` remains the catalog for `scrolling` query aliases.
evolve9h wave 60: `jwm-tool capabilities` remains the catalog for `night_light` query aliases.
evolve9h wave 61: `jwm-tool capabilities` remains the catalog for `magnifier` query aliases.
evolve9h wave 62: `jwm-tool capabilities` remains the catalog for `peek` query aliases.
evolve9h wave 63: `jwm-tool capabilities` remains the catalog for `gesture` query aliases.
evolve9h wave 64: `jwm-tool capabilities` remains the catalog for `wayland` query aliases.
evolve9h wave 65: `jwm-tool capabilities` remains the catalog for `recording` query aliases.
evolve9h wave 66: `jwm-tool capabilities` remains the catalog for `capture` query aliases.
evolve9h wave 67: `jwm-tool capabilities` remains the catalog for `waterlily` query aliases.
evolve9h wave 68: `jwm-tool capabilities` remains the catalog for `audio` query aliases.
evolve9h wave 69: `jwm-tool capabilities` remains the catalog for `wallpaper` query aliases.
evolve9h wave 70: `jwm-tool capabilities` remains the catalog for `bluetooth` query aliases.
evolve9h wave 71: `jwm-tool capabilities` remains the catalog for `resources` query aliases.
evolve9h wave 72: `jwm-tool capabilities` remains the catalog for `connectivity` query aliases.
evolve9h wave 73: `jwm-tool capabilities` remains the catalog for `power` query aliases.
evolve9h wave 74: `jwm-tool capabilities` remains the catalog for `media` query aliases.
evolve9h wave 75: `jwm-tool capabilities` remains the catalog for `clipboard` query aliases.
evolve9h wave 76: `jwm-tool capabilities` remains the catalog for `idle` query aliases.
evolve9h wave 77: `jwm-tool capabilities` remains the catalog for `notifications` query aliases.
evolve9h wave 78: `jwm-tool capabilities` remains the catalog for `dnd` query aliases.
evolve9h wave 79: `jwm-tool capabilities` remains the catalog for `system_ui` query aliases.
evolve9h wave 80: Support bundles should include `version_info` when health is degraded.
evolve9h wave 81: Support bundles should include `metrics` when health is degraded.
evolve9h wave 82: Support bundles should include `ipc_caps` when health is degraded.
evolve9h wave 83: Support bundles should include `config` when health is degraded.
evolve9h wave 84: Support bundles should include `status` when health is degraded.
evolve9h wave 85: Support bundles should include `tree` when health is degraded.
evolve9h wave 86: Support bundles should include `window` when health is degraded.
evolve9h wave 87: Support bundles should include `session_lock` when health is degraded.
evolve9h wave 88: Support bundles should include `tearing` when health is degraded.
evolve9h wave 89: Support bundles should include `xwayland` when health is degraded.
evolve9h wave 90: Support bundles should include `scrolling` when health is degraded.
evolve9h wave 91: Support bundles should include `night_light` when health is degraded.
evolve9h wave 92: Support bundles should include `magnifier` when health is degraded.
evolve9h wave 93: Support bundles should include `peek` when health is degraded.
evolve9h wave 94: Support bundles should include `gesture` when health is degraded.
evolve9h wave 95: Support bundles should include `wayland` when health is degraded.
evolve9h wave 96: Support bundles should include `recording` when health is degraded.
evolve9h wave 97: Support bundles should include `capture` when health is degraded.
evolve9h wave 98: Support bundles should include `waterlily` when health is degraded.
evolve9h wave 99: Support bundles should include `audio` when health is degraded.
evolve9h wave 100: Support bundles should include `wallpaper` when health is degraded.
evolve9h wave 101: Support bundles should include `bluetooth` when health is degraded.
evolve9h wave 102: Support bundles should include `resources` when health is degraded.
evolve9h wave 103: Support bundles should include `connectivity` when health is degraded.
evolve9h wave 104: Support bundles should include `power` when health is degraded.
evolve9h wave 105: Support bundles should include `media` when health is degraded.
evolve9h wave 106: Support bundles should include `clipboard` when health is degraded.
evolve9h wave 107: Support bundles should include `idle` when health is degraded.
evolve9h wave 108: Support bundles should include `notifications` when health is degraded.
evolve9h wave 109: Support bundles should include `dnd` when health is degraded.
evolve9h wave 110: Support bundles should include `system_ui` when health is degraded.
evolve9h wave 111: Nested smoke treats `version_info` as a read-only IPC probe.
evolve9h wave 112: Nested smoke treats `metrics` as a read-only IPC probe.
evolve9h wave 113: Nested smoke treats `ipc_caps` as a read-only IPC probe.
evolve9h wave 114: Nested smoke treats `config` as a read-only IPC probe.
evolve9h wave 115: Nested smoke treats `status` as a read-only IPC probe.
evolve9h wave 116: Nested smoke treats `tree` as a read-only IPC probe.
evolve9h wave 117: Nested smoke treats `window` as a read-only IPC probe.
evolve9h wave 118: Nested smoke treats `session_lock` as a read-only IPC probe.
evolve9h wave 119: Nested smoke treats `tearing` as a read-only IPC probe.
evolve9h wave 120: Nested smoke treats `xwayland` as a read-only IPC probe.
evolve9h wave 121: Nested smoke treats `scrolling` as a read-only IPC probe.
evolve9h wave 122: Nested smoke treats `night_light` as a read-only IPC probe.
evolve9h wave 123: Nested smoke treats `magnifier` as a read-only IPC probe.
evolve9h wave 124: Nested smoke treats `peek` as a read-only IPC probe.
evolve9h wave 125: Nested smoke treats `gesture` as a read-only IPC probe.
evolve9h wave 126: Nested smoke treats `wayland` as a read-only IPC probe.
evolve9h wave 127: Nested smoke treats `recording` as a read-only IPC probe.
evolve9h wave 128: Nested smoke treats `capture` as a read-only IPC probe.
evolve9h wave 129: Nested smoke treats `waterlily` as a read-only IPC probe.
evolve9h wave 130: Nested smoke treats `audio` as a read-only IPC probe.
evolve9h wave 131: Nested smoke treats `wallpaper` as a read-only IPC probe.
evolve9h wave 132: Nested smoke treats `bluetooth` as a read-only IPC probe.
evolve9h wave 133: Nested smoke treats `resources` as a read-only IPC probe.
evolve9h wave 134: Nested smoke treats `connectivity` as a read-only IPC probe.
evolve9h wave 135: Nested smoke treats `power` as a read-only IPC probe.
evolve9h wave 136: Nested smoke treats `media` as a read-only IPC probe.
evolve9h wave 137: Nested smoke treats `clipboard` as a read-only IPC probe.
evolve9h wave 138: Nested smoke treats `idle` as a read-only IPC probe.
evolve9h wave 139: Nested smoke treats `notifications` as a read-only IPC probe.
evolve9h wave 140: Nested smoke treats `dnd` as a read-only IPC probe.
evolve9h wave 141: Nested smoke treats `system_ui` as a read-only IPC probe.
evolve9h wave 142: Upgrade notes keep `version_info` beside occupancy on the health page.
evolve9h wave 143: Upgrade notes keep `metrics` beside occupancy on the health page.
evolve9h wave 144: Upgrade notes keep `ipc_caps` beside occupancy on the health page.
evolve9h wave 145: Upgrade notes keep `config` beside occupancy on the health page.
evolve9h wave 146: Upgrade notes keep `status` beside occupancy on the health page.
evolve9h wave 147: Upgrade notes keep `tree` beside occupancy on the health page.
evolve9h wave 148: Upgrade notes keep `window` beside occupancy on the health page.
evolve9h wave 149: Upgrade notes keep `session_lock` beside occupancy on the health page.
evolve9h wave 150: Upgrade notes keep `tearing` beside occupancy on the health page.
evolve9h wave 151: Upgrade notes keep `xwayland` beside occupancy on the health page.
evolve9h wave 152: Upgrade notes keep `scrolling` beside occupancy on the health page.
evolve9h wave 153: Upgrade notes keep `night_light` beside occupancy on the health page.
evolve9h wave 154: Upgrade notes keep `magnifier` beside occupancy on the health page.
evolve9h wave 155: Upgrade notes keep `peek` beside occupancy on the health page.
evolve9h wave 156: Upgrade notes keep `gesture` beside occupancy on the health page.
evolve9h wave 157: Upgrade notes keep `wayland` beside occupancy on the health page.
evolve9h wave 158: Upgrade notes keep `recording` beside occupancy on the health page.
evolve9h wave 159: Upgrade notes keep `capture` beside occupancy on the health page.
evolve9h wave 160: Upgrade notes keep `waterlily` beside occupancy on the health page.
evolve9h wave 161: Upgrade notes keep `audio` beside occupancy on the health page.
evolve9h wave 162: Upgrade notes keep `wallpaper` beside occupancy on the health page.
evolve9h wave 163: Upgrade notes keep `bluetooth` beside occupancy on the health page.
evolve9h wave 164: Upgrade notes keep `resources` beside occupancy on the health page.
evolve9h wave 165: Upgrade notes keep `connectivity` beside occupancy on the health page.
evolve9h wave 166: Upgrade notes keep `power` beside occupancy on the health page.
evolve9h wave 167: Upgrade notes keep `media` beside occupancy on the health page.
evolve9h wave 168: Upgrade notes keep `clipboard` beside occupancy on the health page.
evolve9h wave 169: Upgrade notes keep `idle` beside occupancy on the health page.
evolve9h wave 170: Upgrade notes keep `notifications` beside occupancy on the health page.
evolve9h wave 171: Upgrade notes keep `dnd` beside occupancy on the health page.
evolve9h wave 172: Upgrade notes keep `system_ui` beside occupancy on the health page.
evolve9h wave 173: Health compact `version_info` is diagnosable through `jwm-tool health`.
evolve9h wave 174: Health compact `metrics` is diagnosable through `jwm-tool health`.
evolve9h wave 175: Health compact `ipc_caps` is diagnosable through `jwm-tool health`.
evolve9h wave 176: Health compact `config` is diagnosable through `jwm-tool health`.
evolve9h wave 177: Health compact `status` is diagnosable through `jwm-tool health`.
evolve9h wave 178: Health compact `tree` is diagnosable through `jwm-tool health`.
evolve9h wave 179: Health compact `window` is diagnosable through `jwm-tool health`.
evolve9h wave 180: Health compact `session_lock` is diagnosable through `jwm-tool health`.
evolve9h wave 181: Health compact `tearing` is diagnosable through `jwm-tool health`.
evolve9h wave 182: Health compact `xwayland` is diagnosable through `jwm-tool health`.
evolve9h wave 183: Health compact `scrolling` is diagnosable through `jwm-tool health`.
evolve9h wave 184: Health compact `night_light` is diagnosable through `jwm-tool health`.
evolve9h wave 185: Health compact `magnifier` is diagnosable through `jwm-tool health`.
evolve9h wave 186: Health compact `peek` is diagnosable through `jwm-tool health`.
evolve9h wave 187: Health compact `gesture` is diagnosable through `jwm-tool health`.
evolve9h wave 188: Health compact `wayland` is diagnosable through `jwm-tool health`.
evolve9h wave 189: Health compact `recording` is diagnosable through `jwm-tool health`.
evolve9h wave 190: Health compact `capture` is diagnosable through `jwm-tool health`.
evolve9h wave 191: Health compact `waterlily` is diagnosable through `jwm-tool health`.
evolve9h wave 192: Health compact `audio` is diagnosable through `jwm-tool health`.
evolve9h wave 193: Health compact `wallpaper` is diagnosable through `jwm-tool health`.
evolve9h wave 194: Health compact `bluetooth` is diagnosable through `jwm-tool health`.
evolve9h wave 195: Health compact `resources` is diagnosable through `jwm-tool health`.
evolve9h wave 196: Health compact `connectivity` is diagnosable through `jwm-tool health`.
evolve9h wave 197: Health compact `power` is diagnosable through `jwm-tool health`.
evolve9h wave 198: Health compact `media` is diagnosable through `jwm-tool health`.
evolve9h wave 199: Health compact `clipboard` is diagnosable through `jwm-tool health`.
evolve9h wave 200: Health compact `idle` is diagnosable through `jwm-tool health`.
evolve9h wave 201: Health compact `notifications` is diagnosable through `jwm-tool health`.
evolve9h wave 202: Health compact `dnd` is diagnosable through `jwm-tool health`.
evolve9h wave 203: Health compact `system_ui` is diagnosable through `jwm-tool health`.
evolve9h wave 204: `jwm-tool capabilities` remains the catalog for `version_info` query aliases.
evolve9h wave 205: `jwm-tool capabilities` remains the catalog for `metrics` query aliases.
evolve9h wave 206: `jwm-tool capabilities` remains the catalog for `ipc_caps` query aliases.
evolve9h wave 207: `jwm-tool capabilities` remains the catalog for `config` query aliases.
evolve9h wave 208: `jwm-tool capabilities` remains the catalog for `status` query aliases.
evolve9h wave 209: `jwm-tool capabilities` remains the catalog for `tree` query aliases.
evolve9h wave 210: `jwm-tool capabilities` remains the catalog for `window` query aliases.
evolve9h wave 211: `jwm-tool capabilities` remains the catalog for `session_lock` query aliases.
evolve9h wave 212: `jwm-tool capabilities` remains the catalog for `tearing` query aliases.
evolve9h wave 213: `jwm-tool capabilities` remains the catalog for `xwayland` query aliases.
evolve9h wave 214: `jwm-tool capabilities` remains the catalog for `scrolling` query aliases.
evolve9h wave 215: `jwm-tool capabilities` remains the catalog for `night_light` query aliases.
evolve9h wave 216: `jwm-tool capabilities` remains the catalog for `magnifier` query aliases.
evolve9h wave 217: `jwm-tool capabilities` remains the catalog for `peek` query aliases.
evolve9h wave 218: `jwm-tool capabilities` remains the catalog for `gesture` query aliases.
evolve9h wave 219: `jwm-tool capabilities` remains the catalog for `wayland` query aliases.
evolve9h wave 220: `jwm-tool capabilities` remains the catalog for `recording` query aliases.
evolve9h wave 221: `jwm-tool capabilities` remains the catalog for `capture` query aliases.
evolve9h wave 222: `jwm-tool capabilities` remains the catalog for `waterlily` query aliases.
evolve9h wave 223: `jwm-tool capabilities` remains the catalog for `audio` query aliases.
evolve9h wave 224: `jwm-tool capabilities` remains the catalog for `wallpaper` query aliases.
evolve9h wave 225: `jwm-tool capabilities` remains the catalog for `bluetooth` query aliases.
evolve9h wave 226: `jwm-tool capabilities` remains the catalog for `resources` query aliases.
evolve9h wave 227: `jwm-tool capabilities` remains the catalog for `connectivity` query aliases.
evolve9h wave 228: `jwm-tool capabilities` remains the catalog for `power` query aliases.
evolve9h wave 229: `jwm-tool capabilities` remains the catalog for `media` query aliases.
evolve9h wave 230: `jwm-tool capabilities` remains the catalog for `clipboard` query aliases.
evolve9h wave 231: `jwm-tool capabilities` remains the catalog for `idle` query aliases.
evolve9h wave 232: `jwm-tool capabilities` remains the catalog for `notifications` query aliases.
evolve9h wave 233: `jwm-tool capabilities` remains the catalog for `dnd` query aliases.
evolve9h wave 234: `jwm-tool capabilities` remains the catalog for `system_ui` query aliases.
evolve9h wave 235: Support bundles should include `version_info` when health is degraded.
evolve9h wave 236: Support bundles should include `metrics` when health is degraded.
evolve9h wave 237: Support bundles should include `ipc_caps` when health is degraded.
evolve9h wave 238: Support bundles should include `config` when health is degraded.
evolve9h wave 239: Support bundles should include `status` when health is degraded.
evolve9h wave 240: Support bundles should include `tree` when health is degraded.
evolve9h wave 241: Support bundles should include `window` when health is degraded.
evolve9h wave 242: Support bundles should include `session_lock` when health is degraded.
evolve9h wave 243: Support bundles should include `tearing` when health is degraded.
evolve9h wave 244: Support bundles should include `xwayland` when health is degraded.
evolve9h wave 245: Support bundles should include `scrolling` when health is degraded.
evolve9h wave 246: Support bundles should include `night_light` when health is degraded.
evolve9h wave 247: Support bundles should include `magnifier` when health is degraded.
evolve9h wave 248: Support bundles should include `peek` when health is degraded.
evolve9h wave 249: Support bundles should include `gesture` when health is degraded.
evolve9h wave 250: Support bundles should include `wayland` when health is degraded.
evolve9h wave 251: Support bundles should include `recording` when health is degraded.
evolve9h wave 252: Support bundles should include `capture` when health is degraded.
evolve9h wave 253: Support bundles should include `waterlily` when health is degraded.
evolve9h wave 254: Support bundles should include `audio` when health is degraded.
evolve9h wave 255: Support bundles should include `wallpaper` when health is degraded.
evolve9h wave 256: Support bundles should include `bluetooth` when health is degraded.
evolve9h wave 257: Support bundles should include `resources` when health is degraded.
evolve9h wave 258: Support bundles should include `connectivity` when health is degraded.
evolve9h wave 259: Support bundles should include `power` when health is degraded.
evolve9h wave 260: Support bundles should include `media` when health is degraded.
evolve9h wave 261: Support bundles should include `clipboard` when health is degraded.
evolve9h wave 262: Support bundles should include `idle` when health is degraded.
evolve9h wave 263: Support bundles should include `notifications` when health is degraded.
evolve9h wave 264: Support bundles should include `dnd` when health is degraded.
evolve9h wave 265: Support bundles should include `system_ui` when health is degraded.
evolve9h wave 266: Nested smoke treats `version_info` as a read-only IPC probe.
evolve9h wave 267: Nested smoke treats `metrics` as a read-only IPC probe.
evolve9h wave 268: Nested smoke treats `ipc_caps` as a read-only IPC probe.
evolve9h wave 269: Nested smoke treats `config` as a read-only IPC probe.
evolve9h wave 270: Nested smoke treats `status` as a read-only IPC probe.
evolve9h wave 271: Nested smoke treats `tree` as a read-only IPC probe.
evolve9h wave 272: Nested smoke treats `window` as a read-only IPC probe.
evolve9h wave 273: Nested smoke treats `session_lock` as a read-only IPC probe.
evolve9h wave 274: Nested smoke treats `tearing` as a read-only IPC probe.
evolve9h wave 275: Nested smoke treats `xwayland` as a read-only IPC probe.
evolve9h wave 276: Nested smoke treats `scrolling` as a read-only IPC probe.
evolve9h wave 277: Nested smoke treats `night_light` as a read-only IPC probe.
evolve9h wave 278: Nested smoke treats `magnifier` as a read-only IPC probe.
evolve9h wave 279: Nested smoke treats `peek` as a read-only IPC probe.
evolve9h wave 280: Nested smoke treats `gesture` as a read-only IPC probe.
evolve9h wave 281: Nested smoke treats `wayland` as a read-only IPC probe.
evolve9h wave 282: Nested smoke treats `recording` as a read-only IPC probe.
evolve9h wave 283: Nested smoke treats `capture` as a read-only IPC probe.
evolve9h wave 284: Nested smoke treats `waterlily` as a read-only IPC probe.
evolve9h wave 285: Nested smoke treats `audio` as a read-only IPC probe.
evolve9h wave 286: Nested smoke treats `wallpaper` as a read-only IPC probe.
evolve9h wave 287: Nested smoke treats `bluetooth` as a read-only IPC probe.
evolve9h wave 288: Nested smoke treats `resources` as a read-only IPC probe.
evolve9h wave 289: Nested smoke treats `connectivity` as a read-only IPC probe.
evolve9h wave 290: Nested smoke treats `power` as a read-only IPC probe.
evolve9h wave 291: Nested smoke treats `media` as a read-only IPC probe.
evolve9h wave 292: Nested smoke treats `clipboard` as a read-only IPC probe.
evolve9h wave 293: Nested smoke treats `idle` as a read-only IPC probe.
evolve9h wave 294: Nested smoke treats `notifications` as a read-only IPC probe.
evolve9h wave 295: Nested smoke treats `dnd` as a read-only IPC probe.
evolve9h wave 296: Nested smoke treats `system_ui` as a read-only IPC probe.
evolve9h wave 297: Upgrade notes keep `version_info` beside occupancy on the health page.
evolve9h wave 298: Upgrade notes keep `metrics` beside occupancy on the health page.
evolve9h wave 299: Upgrade notes keep `ipc_caps` beside occupancy on the health page.
evolve9h wave 300: Upgrade notes keep `config` beside occupancy on the health page.
evolve9h wave 301: Upgrade notes keep `status` beside occupancy on the health page.
evolve9h wave 302: Upgrade notes keep `tree` beside occupancy on the health page.
evolve9h wave 303: Upgrade notes keep `window` beside occupancy on the health page.
evolve9h wave 304: Upgrade notes keep `session_lock` beside occupancy on the health page.
evolve9h wave 305: Upgrade notes keep `tearing` beside occupancy on the health page.
evolve9h wave 306: Upgrade notes keep `xwayland` beside occupancy on the health page.
evolve9h wave 307: Upgrade notes keep `scrolling` beside occupancy on the health page.
evolve9h wave 308: Upgrade notes keep `night_light` beside occupancy on the health page.
evolve9h wave 309: Upgrade notes keep `magnifier` beside occupancy on the health page.
evolve9h wave 310: Upgrade notes keep `peek` beside occupancy on the health page.
evolve9h wave 311: Upgrade notes keep `gesture` beside occupancy on the health page.
evolve9h wave 312: Upgrade notes keep `wayland` beside occupancy on the health page.
evolve9h wave 313: Upgrade notes keep `recording` beside occupancy on the health page.
evolve9h wave 314: Upgrade notes keep `capture` beside occupancy on the health page.
evolve9h wave 315: Upgrade notes keep `waterlily` beside occupancy on the health page.
evolve9h wave 316: Upgrade notes keep `audio` beside occupancy on the health page.
evolve9h wave 317: Upgrade notes keep `wallpaper` beside occupancy on the health page.
evolve9h wave 318: Upgrade notes keep `bluetooth` beside occupancy on the health page.
evolve9h wave 319: Upgrade notes keep `resources` beside occupancy on the health page.
evolve9h wave 320: Upgrade notes keep `connectivity` beside occupancy on the health page.
evolve9h wave 321: Upgrade notes keep `power` beside occupancy on the health page.
evolve9h wave 322: Upgrade notes keep `media` beside occupancy on the health page.
evolve9h wave 323: Upgrade notes keep `clipboard` beside occupancy on the health page.
evolve9h wave 324: Upgrade notes keep `idle` beside occupancy on the health page.
evolve9h wave 325: Upgrade notes keep `notifications` beside occupancy on the health page.
evolve9h wave 326: Upgrade notes keep `dnd` beside occupancy on the health page.
evolve9h wave 327: Upgrade notes keep `system_ui` beside occupancy on the health page.
evolve9h wave 328: Health compact `version_info` is diagnosable through `jwm-tool health`.
evolve9h wave 329: Health compact `metrics` is diagnosable through `jwm-tool health`.
evolve9h wave 330: Health compact `ipc_caps` is diagnosable through `jwm-tool health`.
evolve9h wave 331: Health compact `config` is diagnosable through `jwm-tool health`.
evolve9h wave 332: Health compact `status` is diagnosable through `jwm-tool health`.
evolve9h wave 333: Health compact `tree` is diagnosable through `jwm-tool health`.
evolve9h wave 334: Health compact `window` is diagnosable through `jwm-tool health`.
evolve9h wave 335: Health compact `session_lock` is diagnosable through `jwm-tool health`.
evolve9h wave 336: Health compact `tearing` is diagnosable through `jwm-tool health`.
evolve9h wave 337: Health compact `xwayland` is diagnosable through `jwm-tool health`.
evolve9h wave 338: Health compact `scrolling` is diagnosable through `jwm-tool health`.
evolve9h wave 339: Health compact `night_light` is diagnosable through `jwm-tool health`.
evolve9h wave 340: Health compact `magnifier` is diagnosable through `jwm-tool health`.
evolve9h wave 341: Health compact `peek` is diagnosable through `jwm-tool health`.
evolve9h wave 342: Health compact `gesture` is diagnosable through `jwm-tool health`.
evolve9h wave 343: Health compact `wayland` is diagnosable through `jwm-tool health`.
evolve9h wave 344: Health compact `recording` is diagnosable through `jwm-tool health`.
evolve9h wave 345: Health compact `capture` is diagnosable through `jwm-tool health`.
evolve9h wave 346: Health compact `waterlily` is diagnosable through `jwm-tool health`.
evolve9h wave 347: Health compact `audio` is diagnosable through `jwm-tool health`.
evolve9h wave 348: Health compact `wallpaper` is diagnosable through `jwm-tool health`.
evolve9h wave 349: Health compact `bluetooth` is diagnosable through `jwm-tool health`.


## Daemon restart ownership

`jwm-tool` force-restart waits for the verified daemon owner to finish stopping
and reaping its child. If identity, signaling, or bounded exit confirmation
fails, it preserves the old runtime files and reports an error instead of
launching another instance. Linux pidfds are required for this forced-stop
path; an unsupported kernel is an explicit error, without a PID-racy signal
fallback. Normal acknowledged daemon commands keep their existing interface.
