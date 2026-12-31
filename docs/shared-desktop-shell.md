# Shared desktop shell

JWM supervises one `jwm-shell` process per session. Each output has a left
application/workspace panel, right sound/display panel, and bottom media/window
Dock. The selected status bar keeps its own toolkit and renders the primary
bar. The built-in and source-installer default is `winit_softbuffer_bar`.

Click the bottom Dock's media artwork or title to open or raise **JWM Player**.
With no running media player, its play button also opens JWM Player so you can
choose files; previous/next stay disabled until a player is available. When a
player is running, play/pause and previous/next control the active MPRIS player.

Implementation and acceptance are tracked separately. The authoritative frontend
inventory is [shared-shell-coverage.json](shared-shell-coverage.json); `pending`
means no current-build runtime acceptance exists. Historical binaries, compile
checks and mock browser tests do not prove native frontend integration.

## Using the four edges

The default horizontal header keeps the numbered workspaces and compact
clock visible as space tightens. CPU, memory, network, audio and battery
readings can shrink to their symbols. When the center has room, hover a
compact symbol to see its reading in place of the window title. Moving
away restores the title. Changing readings leave the click targets in place.

The **left panel** keeps all nine workspaces in view when there is
room for a column or a two-column grid. Click a number to select it.
Scroll over the numbers or the gap between columns to step from the
current workspace, wrapping at either end. Clicking the gap does nothing.
On shorter panels, numbered arrows take you to another page. A dot under
a number marks an occupied workspace. A diamond marks an urgent window,
including on another page. The music note opens or raises JWM Player.

On the **right panel**, click the speaker icon to toggle mute. Scroll
anywhere on a sound or brightness card to adjust the level in five-point
steps. Drag the grip to set a level, including at 0% and 100%. The grip
and percentage follow the pointer during the drag. The wheel is ignored
until you release, when the card shows the device reading again.
A dashed track without a grip means the device is unavailable. If only
one slider fits, an available device takes priority.

The shortcuts below the sliders use two columns when space allows,
leaving more room for precise adjustments. The pulse, half-circle,
calendar and display buttons open Live Activities, Appearance, Calendar
and Wallpaper. The gear opens Control Center.

On **native Wayland**, select the keyboard button to enter keyboard mode.
Tab and Shift+Tab visit enabled controls in reading order. The arrow keys
follow the rows and columns. On the left, the number keys 1–9 select a
workspace on that output, even if it is on another page. On a slider,
Left and Right adjust the level by five percentage points. Hold Shift
for one-point adjustments. Home and End jump to the first and last
enabled controls. Space, Enter and keypad Enter activate buttons. Escape
dismisses the panel and returns keyboard control to the desktop.

## Live activities

The horizontal Relm and GTK headers show a compact live-activity capsule.
They read the shared `get_live_activity` summary about every 700 ms. Screen
recording and its elapsed time take priority, followed by connected remote
sharing, agents needing input, Eva listening, media playback, running agents
and focus modes. The capsule follows the configured theme and motion setting.

Left-click the capsule to expand the activity list. Right-click invokes its
primary action. Open the list from `Alt+F10`, then `L`, or search
`settings: live` in `Alt+R`. Use `Up`, `Down` or `Tab` to select,
then `Enter` to act. Media rows also accept `Left` and `Right` when
the player supports previous and next. A paused player retains a Resume
action while the list is open.

Stopping a screen recording asks for a second confirmation. Press `Enter`
again to stop and save, or `Esc` to cancel. The confirmation expires after
five seconds and cannot apply to a replacement recording.

Activities describe the desktop session. Their actions run on the selected
unlocked output and can open the relevant window or session on another
workspace. Locking the session or an output hides activity metadata. Remote
counts reflect connected streams reported by newly started local sharing
hosts. Starting a sharing process or registering a relay alone adds no count;
older hosts without reporting are absent from this summary.

This integration covers the horizontal Relm and GTK headers and the shared
activity list. Other headers retain their existing controls. Runtime evidence
applies only to the backends, themes and input paths actually exercised.

## Dock tasks and previews

The bottom Dock shortens task labels as the window count grows. If
windows overflow, scroll over a task or the **+N** button to move one
window at a time. Click **+N** to advance a page. The line below the count
shows the current position. A dot marks the focused task if you browse
away from it. Browsing wraps around and leaves the active window focused.
Narrow Docks keep play/pause first, then add the player shortcut, previous
and next buttons, and track details as space permits.

When you switch windows, the Dock brings the newly focused task into
view. Title and media changes leave the page alone. If the first task
closes, its neighbour takes its place. Once every task fits, the Dock
restores the full list in its original order.

The bottom Dock follows the pointer continuously as it moves within a task
button. Nearby icons scale and lift with a spring, then settle when the
pointer leaves. Click targets stay fixed. Reduced motion disables the scaling
and lift. A running window has a solid dot, the focused window a short line,
and a minimized window a hollow dot.

Hold the pointer over a running task for 240 ms to see a read-only preview
above the Dock. Up to three windows with the same nonempty application class
appear together. Unknown classes stay separate. Members must belong to the
same output and its current workspace, and the output must be unlocked.
The hovered task has an accent outline. Use the corresponding task button
to focus a window. The preview cards do not accept input.

Moving away or hiding the panel withdraws the preview. The WM also retires
it when a member closes, becomes ineligible, or the source output changes.
Minimized tasks retain their existing single-window preview and restore
behavior. Previews follow the configured theme and system UI font.

The shared motion and group-layout tests cover the deterministic behavior.
Runtime evidence remains specific to the backends, themes and layouts
actually exercised. These changes do not mark pending entries in the
[frontend acceptance inventory](shared-shell-coverage.json) as complete.

## Edge panel motion

In `hover` mode, rest the pointer on the left, right or bottom edge for
220 ms to reveal that panel. The default trigger is two physical pixels wide
and runs along the full edge apart from the corners. Small back-and-forth
movements are fine. The timer restarts if you move more than six physical
pixels from the dwell origin or keep moving along the edge in one direction
for three successive steps of at least one physical pixel each. Leaving
the strip cancels the dwell.

On X11 and native Wayland, clicking or scrolling on a hidden trigger
cancels the dwell until you leave and return. This includes a quick click
that finishes before the reveal delay expires. On native Wayland, touchpad
scrolling also cancels the dwell. A touchpad gesture that starts over a
hidden trigger, between controls or during a drag cannot adjust volume
or brightness, switch workspaces or browse the Dock as it continues
over those controls. Each mouse wheel notch still takes effect immediately.
Dragging from a panel into the desktop and releasing starts the hide delay
even if the pointer stays still.
If you dismiss keyboard mode with Escape after moving away, the next
visit to that edge starts a fresh dwell.

Once a panel opens, moving away starts the hide delay (400 ms by default).
Returning during the slide out reverses it immediately. Existing explicit
`reveal_delay_ms` values are preserved. To use the new timing, remove an old
`reveal_delay_ms = 80` override or set it to `220`. Set it to `0` for immediate
activation without a dwell.

Press a moving control to hold it in place. Release on the same button to
activate it, or drag away before releasing to cancel. Sliders continue to
track a drag. The hide button dismisses the panel immediately. On native
Wayland, entering keyboard mode finishes the slide before moving focus.

The slide uses the desktop animation duration. The return takes 85% of that
time. Setting `enabled = false` or `speed = "instant"` under `[animation]`
keeps the configured hover delays and removes the slide. Pinned panels and
hosts without inherited motion settings retain immediate visibility changes.
Hiding the shell for a lock or a fullscreen window cancels pending movement.

Both hosts use the same reveal state and physical offsets. X11 copies the
cached panel pixmap when composited and keeps the wallpaper stationary in
the opaque fallback. Native Wayland moves the viewport over a padded buffer.
The panel and its Dock restore targets remain on the same output throughout.

## System panels in nested Wayland sessions

`wayland-winit` and `wayland-x11` can open the same system panels as the
desktop shell. Try `Alt+R` for application search, window previews and the
calculator, or `Alt+F10` for Control Center. From Control Center press `T`
for Appearance or `N` for notifications. In Appearance, use `F6` to reach
the preview actions and `Tab` to move between them. Press `Esc` to cancel
a temporary change.

An open panel owns pointer, wheel and keyboard input. Pressing the clear
button or a preview action and releasing elsewhere cancels that action.
An outside click can dismiss a panel without passing its release to the
application below. The nested hosts only publish the hit map of a successfully
submitted frame. Replacing results or scrolling retires stale targets.

Both hosts share panel geometry, text rasters and control styles with the
desktop compositors. The launcher draws live client surfaces when available.
The [workspace overview](tags-overview.md) opens with `Alt+O`. It shows
live windows in the primary workspace and outlines in the other cells.
Drag a window across cells or use `Shift+Enter` to move the focused window.
The layout filmstrip continues to show window outlines.

To [snap a floating window](window-placement.md#drag-and-snap), start an
`Alt` drag and hold `Shift`. The top edge offers three equal columns.
The left and right edges offer two thirds of the work area. Release to
place the window or press `Esc` to restore it. Custom mouse bindings
continue to control which action starts the move.

After a left or right full-height split, [Snap Assist](window-placement.md#snap-assist)
offers compatible floating windows for the remaining space. Pick a live
card and confirm with `Enter`, or press and release on that card. The
`1 : 2`, `1 : 1` and `2 : 1` controls preview the two slots before
confirmation. `Esc` skips the offer while keeping the first window in
place. A confirmed pair responds together to same-side fractional snap
commands while both windows keep their recorded placement. Set
`behavior.snap_assist = false` to turn off this continuation.

A confirmed pair has a shared divider handle. Right-click it for the pair
controls, with its two window titles, ratios, swap, minimize, previous split
and detach actions. Tab and Enter navigate these controls. Esc or an outside
click closes the panel. The previous split can be recalled repeatedly to
switch between the last two confirmed ratios. In Alt+Tab, Shift+Enter on a
minimized member restores the whole pair. The normal confirmation keeps
its single-window restore behavior.

The pair controls also offer `Save` (`K`) and `Recall` (`R`) for one saved
split layout. This memory survives restarting JWM. To restore after the
live pair has ended, open the launcher and search `split` or `分屏`, then
choose `Restore saved split`. Restore matches two distinct floating apps
on the current workspace and fits the saved proportion to the selected
display. Missing or ambiguous matches leave the windows in place. See
[saved split layouts](window-placement.md#saving-a-split-layout) for the
search phrases, persistence and IPC actions.

Press `Alt+E` for the [live window overview](expose.md). Type part of a
title or application name to filter the grid. Drag a matching window to
the workspace strip to move it without following. Press `Esc` to cancel
a drag, clear the query or leave the overview. The search field and grid
share the same keyboard and pointer grab until the overview closes.

Hold `Alt` and tap `Tab` to browse [window cards](window-switcher.md), then
release `Alt` to focus the selected window. `Super` plus the grave key
opens cards for the current application. The card page adapts to the output
width and font, with live previews, application names, group positions and
numbered shortcuts. Press and release on the same card to choose it, or
press `Esc` to cancel. Very small viewports use the ordinary list.
The panel capability is independent of capture, hardware output and desktop
effects.

### Glass and motion

With `appearance.ui_theme` set to `glass`, `glass-dark` or `aurora`, the
primary card softens desktop content behind it. Moving or updating a window
refreshes the background. Text, controls, the pointer and the launcher's
window preview stay sharp. The card uses a directional highlight and a soft
outer shadow. `appearance.ui_surface_opacity` changes the surface tint while
preserving text opacity.

Set `appearance.control_center_solid = true` to make Control Center opaque.
The separate `behavior.blur_enabled` setting controls client windows. Flat
themes and unavailable GPU effects use a denser fill. Lock prompts always
use opaque surfaces.

Changing panels starts a short transition. Typing, moving through results
and dragging a scrollbar keep the active panel in place. Closing it removes
its text, previews and hit targets immediately. Only an empty shell retracts.
Setting `animation.enabled = false` or `animation.speed = "instant"` skips
the transitions. Locking cancels them and releases the cached backdrop.

## Configuration and rollback

Merge into the existing JWM configuration for the active backend:

```toml
[status_bar]
name = "winit_softbuffer_bar"

[desktop_shell]
enabled = true
left = "hover"
right = "hover"
bottom = "hover"
reveal_delay_ms = 220
hide_delay_ms = 400
```

Without this table or legacy settings, the shared host is enabled with all
three panels in `hover` mode. Explicit settings take precedence over legacy
`status_bar.layout = "four-edge"` and the old Tao `[edge_shell]` configuration.
Coordinated mode places the primary bar at the top and retains saved single-edge
positions for rollback. Set `[desktop_shell] enabled = false` to disable the
shared host. Installers preserve existing user configuration; `--bar NAME`
explicitly changes the selected frontend and backs up modified configuration.

New shared-shell configurations auto-hide all three panels. **Super+Shift+B**
toggles every enabled edge between auto-hide and pinned mode and saves the
configuration without restarting JWM. Disabled edges stay disabled. A mixed
configuration first pins all enabled edges; the next press auto-hides them.
Existing explicit modes and legacy four-edge pinned layouts remain respected.
The IPC equivalent is `jwm-tool msg toggle_desktop_shell_mode --raw`.

Each panel also has an outward-arrow hide button: at the foot of the left and
right panels, and at the right end of the bottom panel. A click immediately
hides only that panel on that output. Move back to its screen edge to reveal it
again. This does not change the saved mode; a pinned panel retains its workspace
reservation while temporarily hidden. Dock previews and restore anchors are
withdrawn when the bottom panel is dismissed.

The default Glass and GlassDark menus share the edge panels' cool glass palette,
blue accent and ink hierarchy. Text-heavy menus use a denser veil for contrast;
the edge controls retain their lighter backdrop. Selected menu rows keep a
translucent blue wash so their text remains readable. Edge controls distinguish
hover and press without moving their click targets, and sliders keep a visible
handle even at zero.

The default Relm header, GTK header and shared edge panels follow live
`appearance.ui_theme` changes, including Theme menu previews. Updates normally
arrive within a second. Explicit local overrides are described under
[semantic appearance](#semantic-appearance-and-agent-activity). Transparent
headers still choose readable text against the wallpaper. Changing the
global font remeasures the header inside its reserved height and updates the
reported workspace targets. The control labels expose their actions and
workspace state to tooltips and accessibility clients.

Top bars share the `tao_glow_bar` header profile with a launcher, nine numbered
workspaces, a centered client title and compact status indicators. The numbers
stay in place as windows open and close. Empty workspaces have translucent
outlines. Active workspaces stay highlighted even when empty. Minimized windows
count toward occupancy on their own monitor. Click to switch, right-click to
toggle a workspace in the current view, or scroll to step through the numbers.

Hold **Alt** and drag a window with the left button. Release over a numbered
button to move the window to that workspace, including on another unlocked
monitor. Both monitors keep their current views. A drop preserves the original
tiling or floating mode. The compositor previews the destination when snap
previews are enabled. The bar sends its visible button rectangles through
`SetTagGeometry` in bar-local physical pixels. A hidden bar, gaps between buttons
and an old bar without geometry reports leave normal edge snapping in effect.

For an older running JWM that already supports shared-shell configuration,
`jwm-toggle-sidebar-mode` uses its existing IPC commands and persists the same
mode change. This compatibility helper requires Python 3.11+, or Python 3 with
`tomli` (Debian/Ubuntu: `python3-tomli`). It never restarts the desktop session.

The host's GUI dependencies have an independent Cargo boundary at
`crates/jwm_shell`. They do not enter JWM or the GUI-independent shared core.
Legacy Tao entry points reuse the extracted implementation, and a JWM-managed
Tao top bar cannot create private companions while the shared host owns them.

The right brightness slider controls panel backlights, never keyboard or network
LEDs. Debian/Ubuntu bootstrap installs `brightnessctl` and `brightness-udev`.
When the tool is absent, the host can read `/sys/class/backlight`; when a write
is denied, it uses `busctl` and the current logind session's
[`SetBrightness`](https://www.freedesktop.org/software/systemd/man/252/org.freedesktop.login1.html)
method. This works in an active local systemd session without adding the user
to the `video` group or running the host as root. Systems without logind still
need ordinary backlight write permissions. External displays without a kernel
backlight device remain unavailable. Check the detected hardware with
`jwm-shell --inspect-providers` and slider targets with `--inspect-controls`.

For an explicit legacy rollback on X11, disable `[desktop_shell]` and launch
JWM with `XBAR_LEGACY_PRIVATE_SHELL=1` plus `status_bar.name = "tao_glow_bar"`.
This opt-in re-enables the original independent Tao companion adapter only when
the new shared host is disabled. It cannot override active shared ownership.

## Protocol and ownership

Protocol version 1 uses an independent Unix IPC connection, never the primary
bar's shared message queue. `get_desktop_shell` supplies a full versioned snapshot
with session identity, monotonic revision, per-output geometry/visibility and
model state. Host registration binds its PID, session and panel roles. A reconnect
starts from a new full snapshot. Replaceable state is coalesced; commands have
bounded frames and deadlines. Stale sessions and window projection identities
must be rejected before actions alter JWM state.

The supervisor owns retries, health checks and cleanup. Changing or crashing the
primary bar must leave the shared host PID unchanged. Host failure must release
its reservations and recover with backoff. JWM visibility, fullscreen, lock and
output topology govern every panel; a mapped overlay alone must never reserve
workspace. Pinned reservations count external struts only once.

## Acceptance gates

| Stage | Required evidence |
|---|---|
| P0 | Contract, 28 frontend inventory, clean-baseline captures and measurements |
| P1 | Shared rendering/geometry/actions; legacy native regressions and deterministic tests |
| P2 | Independent host, bounded state channel/reconnect and process shutdown |
| P3 | Tao pilots, stable host across frontend replacement, crash and workspace recovery |
| P4 | Current build and actual process/interaction for each of 28 frontends on XCB and X11RB |
| P5 | Source install, bundle install/upgrade/rollback, diagnostics, CI and archived logs/captures |
| P6 | Native Wayland panel surfaces/input/exclusive zones and a separately recorded hardware matrix |

XWayland results must not be reported as native Wayland validation. Screenshots
must come from JWM's compositor. Missing hardware or toolkit dependencies remain
explicit unverified gates until exercised on the required environment.

To check hover behavior in a private nested Wayland session, build JWM with
`backend-wayland-nested`, the shell and the primary bar. For debug builds run

```sh
python3 scripts/test-shared-sidebar-shell-wayland.py --hover-only \
  --bar winit_softbuffer_bar --bin-dir target/debug
```

This checks slow motion, wheel input, stationary hover and drag release on
all three edges using compositor screenshots. By default Xvfb and xdotool
provide the outer window and pointer input. JWM delivers native Wayland
events to the panels. No second bar or native app fixture is required in
this mode.

For `--backend wayland-x11`, add `--dri3-render-node /dev/dri/renderD128`
using a render node accessible on the test machine. This starts a private
headless Sway and Xwayland host with DRI3. The host does not exercise KMS.

The nested checks request an orderly compositor exit via the private IPC
socket and require a zero exit code. Full runs also close the native test
application after the shell rollback. Check `session_exit` and, for full
runs, `native_exit` in `result.json`. A successful screenshot alone cannot
detect a failure while the compositor releases the last EGL client buffers.

For a full run with the horizontal Relm header, add `--agent-summary` to
either sidebar fixture. The fixture registers a session against a real test
window. It locates the activity capsule as its painted state changes, then
checks sidebar activation, left-click followed by Enter, right-click, Escape
and notification deduplication. These runs use the second bar and, on
Wayland, the native shell test client.

The X11 fixture accepts the following frontend and backend selections.

```sh
python3 scripts/test-shared-sidebar-shell-x11.py --bar tao_pixels_bar --backend xcb
python3 scripts/test-shared-sidebar-shell-x11.py --bar tauri_leptos_bar --backend x11rb
```

Add `--submenu-themes --theme light` (or `dark`) to capture the Hub, Theme,
Applications, Notifications and Calendar menus, exercise native back navigation,
and verify a persisted Theme-menu change updates the managed edge snapshot
without replacing its host. The fixture changes only its private configuration.
Menu captures require ImageMagick `import` and read the final composited X11
display: ordinary compositor IPC screenshots deliberately exclude modal chrome.
The evidence records each capture's source.
Install the configured UI and icon fonts for visual acceptance. On a test host
without the configured family, `--ui-font 'DejaVu Sans 11'` selects an installed
TrueType family in the private fixture only; symbol fallback still needs an
installed Font Awesome or Nerd Font.

The fixture uses a private Xvfb, Unix socket and configuration. Evidence includes
actual process IDs, registered output/roles, compositor screenshots, test steps
and failure reasons. The full matrix must retain individual rows rather than
folding experimental toolkits into a blanket pass.

## Unified search, named scenes and explicit keyboard interaction

Alt+R preserves `/` window search, `>` commands and arithmetic answers. It now
also searches typed Settings, Agent and Scene rows. `settings:` (or `设置:`),
`sessions:` / `agent:` (or `会话:`), and `scenes:` (or `场景:`) filter those
providers. Application and session updates preserve the highlighted object's
identity; removing that object disables Enter until another selection is made.
Agent status comes from registered terminal adapters. Unknown/disconnected
providers are shown as such, and focusing a terminal is separate from the
provider's acknowledged pane reveal.

Alt+O shows every output in its own row. A cell label is `display · tag` on
multi-output desktops; its caption names the target. Enter and digit shortcuts
act on the highlighted output, and dragging uses captured generational monitor
and window identities. Disconnecting/replacing a target cancels its pending drag.

Named scenes are editable in the main configuration. Omission supplies four
starter names; `workscenes = []` disables them. A scene is previewed before any
workspace or application action. For example:

```toml
[[workscenes]]
name = "JWM 开发"
sessions = ["provider-registered-session-id"]
applications = ["Firefox"] # exact application catalog name

[[workscenes.outputs]]
output = "DP-1" # stable EDID key or connector; empty means selected at preview
tag = 1
layout = "tile"
```

`tag` is a one-based workspace number. Layout is optional;
omitting it preserves the workspace's layout. Each preview offers workspace
layout, session reveal and missing-application startup as separate actions.
Applying the layout keeps your active display; if its new workspace hides the
focused window, focus moves to a visible window on that display if there is one.
Omit `workscenes.outputs` for an application- or session-only scene. Such a
preview has no layout action and starts on its first available action.
Only a specifically selected missing application is requested, once per preview.
Its window follows JWM's normal placement rules, not the scene's output list.
Already-open applications are shown without moving or relaunching them.
For registered terminal sessions, JWM focuses the terminal and requests a
reveal; the provider still needs to confirm the pane switch.
A configuration change invalidates the preview. Each connector or stable key
must resolve to one JWM monitor when you preview the scene and to the same
monitor when you apply the layout. If a display disconnects, changes assignment
or becomes ambiguous, JWM leaves all workspaces untouched. Reopen the preview
after reconnecting.
When undocked, a scene that also lists sessions or applications still opens
with the unavailable layout highlighted. Select a session or application to
use it independently.
Scenes do not recover arbitrary application content or unsupported cloud sessions.

On native Wayland, ordinary hover keeps the application focused. Select
the `⌨` button to [navigate the sidebar](#using-the-four-edges). Focus
follows a control across layout changes when its identity is unambiguous.
Hiding the panel, removing the seat, locking the session or destroying the
layer releases focus. X11 sidebars use pointer interaction.

### Semantic appearance and Agent activity

The Relm, GTK and Xilem headers and shared sidebars inherit all seven named desktop
palettes through bounded `get_ui_theme` snapshots. Socket work runs on a worker;
render/input threads take the latest validated snapshot without waiting. Missing
or incompatible replies retain the last valid appearance. Font family/size and
surface alpha are separate from text alpha; density changes spacing and control
geometry while retaining the selected point size and matching pointer regions.

Header-only updates such as the clock leave the sidebars untouched.
Visible panels repaint when their own content or style changes. A hidden
Wayland panel draws the latest state when it opens. Its transparent trigger
reuses its buffer until the surface changes size.

For shared appearance, use top-level `ui_theme = "inherit"` in the bar's TOML.
`ui_theme = "nord"` (or another named desktop theme) is a frontend override;
`ui_theme = "standalone"` preserves the local light/dark palette. Existing
explicit `theme = "dark"`/`"light"` settings without `ui_theme` retain their local
override. `JWM_BAR_THEME` and `JWM_SHELL_THEME` provide explicit process overrides.
Nondefault frontend font settings remain overrides. New installer-created bar
configuration opts into inheritance; existing configuration is preserved.

Agent counts come from the terminal-owned registry, including leases and live
window generations. The left Agent section starts collapsed. Expand it to
open the same registered-session picker as the [activity capsule](#live-activities).
Waiting updates one notification per session, including repeated heartbeats.
Unknown and disconnected states remain explicit.

`get_agent_summary` reports `picker_available` based on the backend's ability
to render the launcher. Both nested Wayland hosts provide this capability,
as do composited X11 and DRM sessions. A backend without a system UI renderer
keeps the status visible and returns `picker_unavailable_reason`. A displayed
summary never claims that a provider revealed a pane until the terminal's
correlated receipt confirms it.
