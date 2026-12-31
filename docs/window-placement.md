# Window placement

Where a new window lands is decided once, when JWM starts managing it, in
this order:

1. A transient window (a dialog with `WM_TRANSIENT_FOR`) follows its parent's
   monitor and tags and floats.
2. Everything else starts on the currently focused monitor, on that monitor's
   active tags.
3. A matching `[[rules]]` entry can pin the tags, the monitor, or both.
4. A spawn pin saved with `Alt+Ctrl+P` fixes both the output and tags for that
   application, overriding placement from `[[rules]]`.
5. If explicitly enabled, the closed-placement memory described below moves
   the window to where the same application was last closed, unless a rule
   already pinned that part, an explicit spawn pin applies, or JWM launched
   the window itself.

By default, new windows open on the currently focused tag, including windows
reopened from a terminal, by an agent (`claude`, `codex`), or by a running
application. For example, closing a browser on tag 3 and reopening it while
tag 7 is focused opens the new window on tag 7. Explicit window rules and
transient-parent placement still take precedence.

```toml
[behavior]
remember_closed_placement = false  # default
```

Omitting this key also disables the memory. Set it to `true` to opt into
returning applications to their last closed monitor and tags. Existing
configurations that explicitly set `true` keep that setting after an upgrade;
change it to `false` to use the current tag.

The key is hot-reloadable and accepts `set_config`. Switching it off also
forgets everything remembered so far — both the in-memory map and the on-disk
snapshot — so a later re-enable starts from what the user does next rather
than from stale history. While the feature is disabled the snapshot file is
deleted (or ignored); it is only loaded at startup when the feature is on.

## New dialogs on X11 and native Wayland

A new dialog with a managed, visible parent opens near the upper center of
that parent's visible area on the same monitor. It keeps the requested size;
if it is wider than the parent it may extend beside it. A dialog that fits the
usable output is kept entirely on it. This is initial placement only: restored geometry, ordinary
windows, menus, tooltips and notifications are not repositioned by this rule.
On native Wayland the compositor waits for the first client buffer before positioning the dialog. XWayland placement is not changed by this rule.

The native DRM backend can distinguish explicitly non-modal tools using the
client's `xdg-dialog-v1` hint. JWM first looks for a side gap or strip
that leaves the central 30% of the visible parent width clear. If neither
side fits, it tries the upper and lower edges, leaving the central 30%
of the visible height clear. It prefers a gap outside the parent over
a strip inside it, and the lower edge over the upper edge when the space
is equal. If no edge fits, or the client does not advertise the hint,
JWM uses the ordinary dialog position. Focusing the parent keeps an
edge-placed tool above that parent, not above other foreground windows.
These rules do not move an existing window or change its input modality.

## Pin an application's spawn location

Move a regular application window to the monitor and tag(s) where it should
open, focus it, then press **Alt+Ctrl+P**. A toast confirms the saved output
and tags. Future windows with exactly the same class and instance (the native
Wayland app identity on Wayland) open there, including windows started from
the launcher or another terminal. Window titles are not part of the match.
Press the shortcut again on a window of that identity to remove the pin;
moving it with **Alt+Shift+1…9** (or the tag overview) automatically updates
the pin to the destination. Toggling tag membership updates the saved tag
mask too. The pin stays enabled until explicitly toggled off; future spawns
use the latest destination, even before the debounced save completes.
Closing a window does not remove its pin. Transient dialogs follow their parent;
scratchpads, sticky windows, docks and popup windows cannot create pins.

The action is `toggle_spawn_placement`, also available with
`jwm-tool ipc toggle_spawn_placement`. Older key lists receive Alt+Ctrl+P
automatically when the key and action are unused; a custom binding or chord
leader takes precedence. The shortcut viewer shows the effective fallback.

Pins do not require `remember_closed_placement`. They survive JWM restarts in
`$XDG_STATE_HOME/jwm/window_preferences.json` (by default
`~/.local/state/jwm/window_preferences.json`). Output matching uses the stable
panel identity, with the monitor number as fallback. If that output and
monitor are unavailable, the pinned tags apply on the current output.
Windows placed outside the focused view request attention without switching
the user's monitor or tag. At most 256 identities can be pinned; reaching
the limit leaves existing pins intact.

## Dropdown terminal size

The terminal opened with **Alt+Shift+N** remembers its size after keyboard
resizing (`Alt+Shift+H/L`, `Alt+Ctrl+arrows`, or custom bindings
for `resize_horizontal` / `resize_vertical`) or a completed pointer resize.
Hiding and showing it, closing and launching it again, and restarting JWM
keep that size. Sizes are saved independently for each named scratchpad
(`term`, `music`, `calc`, etc.) in `window_preferences.json`.

The size is a fraction of the monitor's usable area: showing the terminal on
another monitor scales it to fit and centers it there. New scratchpads start
at 80% width and height. Fullscreen, maximized, PiP and hidden geometry do not
replace the remembered size. Writes are debounced for half a second while
resizing, and flushed on hide, close and exit; a failed save raises a toast.

Opening and closing share a vertical slide above the output's top edge.
Toggling again during the slide reverses from the current position and takes
only the remaining fraction of the animation time. A hiding terminal stops
accepting focus immediately while its visual finishes sliding upward.

The default dismissal uses a monotonic ease-in-out curve: it starts gently
instead of jumping through nearly a fifth of the path in its first 60 Hz frame,
and slows before settling off-screen. Opening still uses the configured curve.
For the `term` dropdown exit only, `ease-out`, `bounce` and `elastic` map to
`ease-in-out`; explicit `linear`, `ease-in` and `ease-in-out` remain unchanged.
The configured duration, speed/reduced-motion settings and remaining-distance
shortening on reversal are retained. Reversal preserves position, not velocity.
While the `term` dismissal is composited, its visual remains above managed
application windows (including Above/fullscreen/PiP) until completion. This is
only a temporary visual layer: focus and the input stack are released immediately,
and the visual disappears on completion. Status bars, menus and lock-screen
protection remain above it. The non-composited fallback has no independent visual
layer and retains its native stacking behavior.
This is the shortcut's hide/reveal animation, not a replacement for the generic
animation when a terminal process actually exits. Other named scratchpads and ordinary window transitions are unchanged.

## Dragging between outputs

A floating move or resize transfers the window to the output showing the
largest area of its border-inclusive rectangle when the drag ends. Equal
overlap keeps its current output; a drop outside every output also keeps that
ownership. This works with outputs above or left of the primary output and
with unequal output sizes.

The window adopts the destination's active tags and keeps the position chosen
by the drag. If focus changed during the drag, only the dragged window moves;
the selected window and monitor stay selected. A locked destination refuses
the transfer and pulls the window back onto its own unlocked output.

## What is remembered

With the feature enabled, when a regular top-level window is unmanaged,
closed by the user or by its process, JWM records its output identity and tag
mask under its `WM_CLASS` (class and instance, matched exactly). The output is
remembered by
`OutputIdentity.stable_key` (the connector name when EDID is absent), with
the monitor number kept as a fallback for older snapshots and for moments
when the output map has no identity. The newest close of an identity
replaces the previous one. Status bars, docks, scratchpads, sticky windows,
transients and popup-like window types (dialogs, tooltips, notifications,
splash screens, utility windows) are never recorded.

The memory holds up to 256 identities, evicts the oldest when full, and is
persisted to `closed_placement.json` (schema v2) beside `session.json` under
the XDG state directory (`$XDG_STATE_HOME/jwm/`, else `~/.local/state/jwm/`).
A restart of JWM reloads it so a browser reopened from a shell still returns
where it was last closed; v1 files without a connector still load and keep
using `monitor_num`. The JWM launch registry that attributes keybinding and
launcher windows is process-only and is not written to disk.

## Who gets the memory

When the feature is enabled, the exclusion is about who launched the window,
not what it is. JWM records the PID of every child it spawns itself: keybinding
`spawn` commands, the
application launcher, scratchpads, the session menu and other shell panels.
When a new window maps, JWM walks its process ancestry and stops at the
first process it recognises:

| First recognised process on the chain | Origin | Memory |
| --- | --- | --- |
| another managed window's process | launched from a window: a terminal, an agent inside one, or the application's own second window | applied |
| a child JWM spawned | keybinding, launcher, scratchpad, shell panel | not applied |
| none (a tmux server, a daemon, an SSH session, a D-Bus service) | external | applied |

A managed window's process wins over a spawn record at every step, so an
application started inside a terminal that JWM spawned is the terminal's
doing, not JWM's. A spawn record is matched by PID and, when readable,
by the process start time, so a recycled PID cannot claim it.

Two situations give no chain to walk. A D-Bus-activated application (for
example `gnome-terminal`, whose spawned wrapper exits while a long-lived
server maps the window) reaches nothing JWM knows. In that case the window
is blamed on the newest JWM spawn that has not produced a window yet,
provided that spawn is at most ten seconds old, and each spawn can be
blamed once. Outside that window such a window counts as external and gets
the memory. A first launch with no saved placement and an application with
a spawn pin both count as having produced a window. For example, opening a
new editor from the launcher and immediately reopening a document viewer
externally still restores the viewer to its saved output and tags. When a
process lookup reveals a different start time, JWM discards that spawn
record before trying the fallback.

On Wayland, native xdg clients expose their socket-peer PID and
XWayland windows expose `_NET_WM_PID`, so ancestry walks the same way as on
X11 when those values are present.

## Where the window goes

The remembered output and tags are applied after rules. A rule that pins
tags keeps its tags; a rule that pins a monitor keeps its monitor; the memory
fills in only what the rule left open. Apply prefers the saved connector /
stable key: it looks up the live output through `output_map` and
`enumerate_outputs`, then uses that output's current monitor number, so a
hotplug hole-fill that renumbers monitors still restores to the same panel.
If the connector is missing (v1 snapshot) or the output is gone, the saved
`monitor_num` is used; if that monitor is also gone, the window stays on the
selected monitor and only the remembered tags apply, because tags are the
user's workspaces and travel with them across outputs.

## Focus stays where it is

A window the memory sends to another monitor or tag than the focused
window never pulls focus or the view along, whatever
`behavior.focus_follows_new_window` says for windows the user launched
here. The user was typing somewhere; a window they did not launch at the
pointer must not take that away. Instead the window is laid out where it
belongs, pre-selected on its own tag so that viewing the tag opens on it,
and marked urgent so the status bar highlights the tag and, on a visible
monitor, its border says where it went. Focusing it clears the cue. Do Not
Disturb keeps the cue quiet like every other attention request.

A window that comes back into the current view, on the selected monitor and
an active tag, is focused exactly like any other new window.

## Diagnostics

Every decision is logged under the `[closed-placement]` prefix: a close
that was remembered, a window that was launched by JWM and kept its default
placement, and a window that returned to its remembered monitor and tags
together with the origin the chain resolved to.

## Maximize

Maximize is placement too, but a temporary one: a maximized window fills its
monitor's work area, and unmaximizing returns it to where it was. The work
area is the monitor minus the status bar, docks and the tab bar. The window's
border is drawn inside that area and there are no gaps, so a window maximized
on both axes covers exactly what the monocle layout would give it.

### Who may maximize what

Requests come from three origins. The user asks through `togglemaximize`,
`snap_window maximize` (`Alt+Shift+Up`), dropping a dragged window at the top
edge, `restore_session`, an EWMH `_NET_WM_STATE` maximize whose source
indication is pager (`data[3] == 2`), and a wlr-foreign-toplevel taskbar
`set_maximized` (mapped to the same pager origin). A client asks through
xdg-shell or EWMH with application or unspecified source (`data[3]` 0/1).
EWMH sources apply to both native X11 and XWayland.
Adoption is a window that already carries maximized state when JWM
starts managing it, including every window after a seamless restart. The first
matching row decides:

| Request | Window | Outcome |
| --- | --- | --- |
| only removes axes | any | applied |
| adds an axis | a dock, a fixed-size window, or one without a work area | refused |
| adds an axis | floating, including underneath fullscreen or PiP | applied |
| adds an axis | tiled underneath fullscreen or PiP | refused |
| adds an axis | tiled, float layout, any origin | promoted |
| adds an axis | tiled, tiling layout, user, EWMH pager, or wlr taskbar | promoted |
| adds an axis | tiled, tiling layout, client or adoption | refused |

A promoted window leaves the layout while it is maximized and goes back into
the slot it left when its last axis is cleared: in front of the window that
followed it, while that window is still tiled on the same monitor, so a
maximized master comes back as the master. Neighbours promoted one after the
other each go back into their own slot, in whichever order they return.
If that window closes, moves to another monitor or is moved to the front (by
zoom, by picking it in the overview, or by leaving the vstack layout with it
focused), the slot passes to the tiled window that followed it, so the
promoted window comes back where it would be had it stayed tiled: a maximized
master is still the master after the window behind it closes. A promoted
window picked in the overview or focused when leaving the vstack layout stays
out of the layout: like any floating window it only moves ahead of the other
floating windows, never in front of a tile, and passes nothing on, so it and
the neighbours promoted with it still go back into their own slots, in
whichever order they return. A promoted window goes back at the end of the
tiled windows instead when no tiled window followed it, while the window that
followed it floats for another reason (it went fullscreen, into
picture-in-picture or was floated by hand, and maximize is not holding it out
of the layout), and when it is unmaximized while it is fullscreen or in
picture-in-picture itself; it then rejoins the layout when that mode ends. A
window floating for one of those other reasons passes no slot on when it
closes or leaves. A neighbour that is still promoted keeps carrying the chain
even while it is fullscreen or in picture-in-picture, until it is unmaximized:
the window it followed still goes back into its own slot, and closing it
passes its slot on like any promoted window. A promoted window stays floating
and maximized across a switch from the float layout to a tiling one, until
something unmaximizes it.
An accepted maximize change (including promote / unmaximize / drag-cancel
reinstate) also broadcasts a `window/state` IPC event whose payload is the
same shape as one `get_windows` row (`is_maximized`, `is_maximized_vert`,
`is_maximized_horz`, geometry, floating, minimized, fullscreen, urgent, …).
The same event fires on fullscreen enter/leave, minimize/unminimize, a real
`togglefloating` flip, an `is_urgent` change (EWMH demands-attention or
ICCCM urgency), an `is_sticky` change, a real `tag` / `toggletag` mask change,
a cross-monitor `sendmon` / `tagmon`, an Above/Below stacking flip, a PiP
enter/leave, a real title or `WM_CLASS` change, a real focus change
(`is_focused` for the previous and new clients), a half/quarter float snap
(keyboard `snap_window` or mouse edge/corner drop), a free float move/resize
that actually changes the rectangle, a tiling reorder (`zoom` / `pop`,
`movestack`, scrolling column move/resize, vstack `focusstack`, scrolling
column focus), a layout-parameter change
(`incnmaster`, `setmfact`, `setgaps`, or `setlayout` / cycle / last via
`apply_layout_change`), a tag `view` / `toggleview`, and a scratchpad
hide/reveal, a `togglebar` / `setcfact` rearrange, a maximize work-area
refit, a strut / output topology rearrange for every affected client, or a
terminal swallow / unswallow (`is_swallowed` on the parent).
Refused or no-op requests do not emit it; subscribe to `window` or
`window/state` to follow flips without polling. A title change also emits
the lighter `window/title` event; focus still emits `window/focus`.
`get_windows` / `get_tree` / `window/state` also report `pid` when known,
and optional `connector` / `monitor_name` (`OutputIdentity.stable_key` /
connector name, and EDID name when known — the same fields as
`MonitorInfoIpc`) so scripts can key windows to panels across hotplug
renumbering. Both are omitted when the live output map has no identity for
that monitor. The same rows carry `is_swallowed` (a terminal hidden behind
its child), `is_on_view` (the window's tags intersect the monitor's
active tags, or it is sticky — on the current view, not merely mapped),
`is_scratchpad` / optional `scratchpad` name, `border_w`, and optional
`layout` (the monitor's current layout symbol, matching
`MonitorInfoIpc.layout`, omitted when the window has no monitor).
Chrome / size-hint flags on the same rows: `is_fixed` (size-hints refuse
resize), `is_dock`, `is_desktop`, `is_drag_floating` (user-promoted float),
`never_focus`, `skip_taskbar`, `skip_pager`, `no_decorations`,
`demands_attention` (EWMH demands-attention, distinct from `is_urgent`),
`has_strut` (contributes a `_NET_WM_STRUT(_PARTIAL)` reservation), and
`client_fact` (per-window tiled share). When size hints have been fetched,
optional `size_hints` carries `base_*` / `inc_*` / `min_*` / `max_*` /
`*_aspect`. Maximize detail: `maximize_promoted`
(`maximize_restore_tiled`), optional `maximize_restore` `{x,y,w,h}`, and
`minimized_order`. Swallow edges: optional `swallowing` (parent id this
child is swallowing) and `swallowed_by` (child id that swallowed this
terminal). Optional `transient_for` is the `WM_TRANSIENT_FOR` / xdg parent
id. Tab strip membership is `is_tabbed` plus optional `tab_index`.
Resting geometry beside live `x`/`y`/`w`/`h`: `float_rect`, `old_geometry`,
`old_border_w`, optional `hidden_restore`, optional `hidden_x` (park marker),
optional `maximize_restore_anchor`, `pip_restore_sticky`, `old_state`,
`remembers_closed_placement`, dock exclusive-zone / anchors, and
`is_status_bar`. XSync: optional `sync_counter` and `sync_value`.
`get_monitors` / `get_tree` expose the usable work area as `wx` / `wy` /
`ww` / `wh` beside the full-output `x` / `y` / `w` / `h`, plus `scale`
(fractional), `refresh_mhz` (mode refresh in millihertz; `60000` is
60 Hz), `hdr_capable`, live tiling `gap` / `m_fact` / `n_master`, and
`transform` (`wl_output` 0..=7). `get_workspaces` rows include per-tag
`gap` beside `m_fact` / `n_master`. `get_workspaces` / `get_monitors` /
`get_tree` also report `closed_placement_count`. `get_closed_placement` /
`get_cp` return the focused monitor's `closed_placement_count`.
`get_layout` / `get_gaps` / `get_nmaster` query the focused monitor's live
layout parameters; `setgaps` is an IPC command.

A refused request, like one that changes nothing, leaves the window alone:
JWM republishes the current state and replies with the current geometry, a
synthetic `ConfigureNotify` on X11 and a configure on xdg-shell, so the client
never believes in a maximize that did not happen. Refusing adoption clears the
window's pre-set maximized atoms. Fixed-size windows (equal minimum and maximum
size hints) do not advertise Resize or Maximize in `_NET_WM_ALLOWED_ACTIONS`.

### Axes

Native X11 and XWayland can maximize one axis at a time. Horizontal takes the work area's
x and width, vertical its y and height, and the other components keep their
values. A `_NET_WM_STATE` message naming both atoms is one request, not two.
xdg-shell and wlr-foreign-toplevel can only express both axes and
report the window as maximized only while both are set. Dropping one of two
axes restores only that axis's position and size; the window stays maximized
on the other. On xdg-shell, dual-axis maximize also clears the four `Tiled*`
edge states (and configure / focus paths keep them off while maximized or
fullscreen) so clients do not keep tile-edge CSD under a work-area fill.

The target respects size hints. A terminal with character-cell increments
on X11 or XWayland can leave a partial-cell gap. Native xdg-shell windows
use the last committed minimum and maximum sizes. A window with a maximum
size stays at the work area's top-left corner at that size.

### The restore rectangle

Maximizing records the window's rectangle in a restore slot of its own. No
other mode writes to it: fullscreen keeps its return rectangle, PiP and
`togglefloating` keep the floating rectangle, and minimizing keeps its parking
record, each in separate storage. Unmaximizing returns to the restore slot. A
window that already covered at least 90% of the work area in both directions
would look unchanged when unmaximized, so its restore rectangle becomes a
centered rectangle two thirds the size of the work area instead.

### Keeping it maximized

Every arrange refits maximized windows to their monitor's current work area.
A new strut, a dock or layer-shell panel, toggling the bar or the tab bar, and
an output resize therefore resize maximized windows with it. The refit is
idempotent: a window already at its target gets no configure. Moving a window
to another monitor, with `tagmon` or because its output was unplugged,
translates its restore rectangle into the target work area and maximizes it
there. A minimized or parked maximized window changes only its restore record
and is never configured on screen before it is shown again.

On X11 and XWayland a maximized window's `ConfigureRequest` loses the components on its
maximized axes: x and width horizontally, y and height vertically. A request
with no geometry component left, including one that only changes the border
width, is refused with the current geometry. The free components of an
accepted request move the restore rectangle along with the window.

### Drag and snap

Starting to move or resize a maximized window with the modifier drag
(`movemouse`/`resizemouse`), or with a native X11 or XWayland title-bar drag
(`_NET_WM_MOVERESIZE`), unmaximizes it in place. The window keeps its current
position and size, and the drag continues from there. xdg-shell title-bar and
edge drags are not honoured at all; see [compatibility](compatibility.md). A
cancelled drag puts the window back, maximized, with its original restore
rectangle. Dropping a window at the top edge maximizes it on the monitor it
was dropped on. `snap_window maximize` toggles: it maximizes a floating
window, and pressing it again restores the window. Snapping a maximized window
to a half or a quarter unmaximizes it in place first; halves and quarters fill
the same work area maximize uses (bar, docks and tab bar excluded). Drop-zone
proximity still uses the outer monitor edges.

Start moving a floating window (by default, hold `Alt` and drag with the
left mouse button). A placement preview shows the destination and its
size in pixels. When there is room, a small diagram shows the chosen
partition. Hold `Shift` during the move to choose a different split.

| Pointer position | Ordinary move | With Shift held |
| --- | --- | --- |
| Top edge, away from corners | Maximize | Left, center or right third according to the pointer position |
| Upper corner | Upper quarter | Left or right third |
| Left or right edge | Nearest half | Nearest two thirds |
| Lower corner | Lower quarter | Nearest two thirds |
| Bottom edge away from corners | Free placement | Free placement |

Releasing `Shift` restores the ordinary target even if the pointer stays
still. Adjacent zones share integer boundaries on odd-sized outputs.
Client size constraints still apply. Set `behavior.snap_preview = false`
to hide the overlay while keeping the drop actions. The overlay respects
the configured preview color and the desktop motion preference.

Press `Esc` to cancel a window manager move and restore its starting
geometry and maximize state, even with `Alt` and `Shift` held. Dropping
outside the edge zones keeps the moved floating position. Windows
temporarily floated out of a tiling layout retain their usual layout
insertion behavior.

The same partitions are available through custom bindings and the
`snap_window` command. Its direction values are `left`, `right`, `maximize`,
`top-left`, `top-right`, `bottom-left`, `bottom-right`, `left-third`,
`center-third`, `right-third`, `left-two-thirds` and `right-two-thirds`.
For example, place the focused floating window in the middle third with

```sh
jwm-tool msg snap_window --args '{"direction":"center-third"}'
```

Existing key tables retain their bindings. The new fractions add no global
shortcuts. Only `maximize` toggles back when repeated.

### Restore a snapped window

Press **Alt+Shift+Down** to restore the focused floating window after an
edge or corner drop or a `snap_window` command. Snapping left, then right,
then to a third preserves the original free position. A cross-screen drop
keeps the relative position on the receiving screen. JWM fits the result
to the available work area and respects the application's size increments.

On a maximized window the first press removes maximization. If that brings
back a snapped window, a second press restores the free position. A window
that has since moved or changed size stays where it is. Each window has its
own return position for this session. Restoring consumes it.

Dismiss Snap Assist with **Esc** before restoring. Confirmed split pairs,
fullscreen and picture-in-picture windows stay unchanged. The same command
is available through IPC and as a configurable action named `restore_snap`.

```sh
jwm-tool msg restore_snap
```

Older key lists pick up the shortcut only when the key is free and the
action has no custom binding.

`togglefloating` on a maximized window unmaximizes it first. A promoted
window then simply returns to the layout; any other window is unmaximized and
then tiled. Revealing a parked or minimized scratchpad exits fullscreen and
unmaximizes it before placing it at its centered floating position on the
selected monitor and tags. If exiting fullscreen fails, the scratchpad stays
in its previous state without moving or being revealed.

### Snap Assist

After dropping a floating window into a full-height left or right half,
third or two-thirds slot, Snap Assist offers another window for the
remaining space. The candidates appear as live window cards. A middle
third, a quarter or a maximized window does not start this choice.
The `snap_window` command places a window directly without opening the
candidate panel.

Use `Tab`, the arrow keys or a displayed number to choose a window, then
press `Enter` to fill the remaining space. A pointer press and release on
the same card also confirms it. Choose `1 : 2`, `1 : 1` or `2 : 1` with
the ratio controls, or use `[` and `]` to move between those choices.
The ratio always describes the left window followed by the right window,
regardless of which one was snapped first.

Changing the ratio previews both proposed slots. Neither window moves
until a candidate is confirmed. `Esc` or a click outside the panel skips
the choice, leaving the first window in its snapped position. Delete,
BackSpace and middle-click do not close windows in this panel.

Candidates must be resizable floating application windows on the same
unlocked display, sharing an active workspace with the first window.
Tiled, minimized, fixed-size, sticky, fullscreen, picture-in-picture,
scratchpad, swallowed and transient windows are excluded, as are docks
and desktop layers. New windows wait until the next offer. Confirmation
rechecks the original window identities and both size constraints. If
either window cannot fill its proposed slot, the choice leaves their
geometry unchanged. With no eligible candidate, the drop simply finishes.

Once confirmed, the two windows form a pair. A same-side `snap_window`
command adjusts both windows to complementary fractions. For example,
focus the left member and use `left-two-thirds`, or focus the right member
and use `right-third`, to choose a `2 : 1` split. Both halves keep using
the same integer boundary on odd output sizes.

An opposite-side, quarter or maximize command returns that window to
independent placement. Linked changes also stop when either window's
recorded geometry, display, visibility or eligibility no longer matches,
including after a manual move or resize. These pairs belong to the
current session.

Snap Assist is enabled by default. Disable the candidate panel and linked
fraction commands with

```toml
[behavior]
snap_assist = false
```

The ordinary snapping actions remain available. The separate
`snap_preview` setting controls the landing outline and size badge.

### Adjusting a window pair

A confirmed pair shows a short handle in the middle of its shared edge
while either window has focus. Drag the handle with the left button,
with or without `Alt`. The outlines show the proposed positions and the
label gives the two percentages in left-to-right order. Release to apply
the split or press `Esc` to keep both original frames.

The left pane can take 25% to 75% of the work area. Drag within ten pixels
of one third, one half or two thirds to select that exact split. Each
window retains its own size constraints. If either client cannot fit, both
windows keep their original placement. Double-click the handle to swap
windows while preserving the divider position.

Right-click the handle to open the pair controls. The panel shows both
window titles, the current split and three ratio choices. Use the arrow
keys to move between adjacent buttons, or `Tab` and `Shift+Tab` to cycle
through available actions. Hovering a ratio or selecting it with the
keyboard previews the split. Press `Enter` to apply the choice.

The panel also accepts `1`, `2` and `3` for the three ratios, `S` to swap,
`M` to minimize both, `U` to recall the previous split and `D` to detach.
`K` saves the current layout and `R` restores the saved layout when its
two app windows are available. These actions are also reachable through
the panel's normal keyboard traversal and pointer controls.
Press `Esc` or click outside to close the panel without changing either
window. A mouse action completes only when released on the control where
it started.

The following actions are also available in custom bindings and over IPC.
They affect the most recently confirmed pair in the current session.

| Action | Effect |
| --- | --- |
| `snap_pair_ratio` | Set the left pane's percentage using an integer from 25 to 75. Nearby presets use the same snapping rule as dragging. |
| `snap_pair_menu` | Open the pair controls while a visible pair is available. |
| `snap_pair_recall` | Restore the previous confirmed split. Repeat to switch back. |
| `snap_pair_swap` | Exchange the two windows. |
| `snap_pair_minimize` | Minimize both windows together. |
| `snap_pair_restore` | Restore the windows to their slots and return focus to the previously active member if possible. |
| `snap_pair_detach` | End linked adjustment without moving either window. |

For example, give the left window 40% of the work area with

```sh
jwm-tool msg snap_pair_ratio --args '{"value":40}'
```

Changing the divider or a same-side snap command remembers the preceding
confirmed split. Repeating the current ratio leaves that history intact.
Swapping the windows or minimizing and restoring the pair keeps the saved
split. Recall is available only while the same two windows still own their
recorded frames. A size constraint that prevents a recall leaves the
windows and saved split in place.

In `Alt+Tab`, select a minimized member and press `Shift+Enter` to restore the
whole pair and focus that member. The switcher shows this shortcut when it
is available. Ordinary Enter or modifier release restores only the selected
window, which ends its relationship with the member left minimized.

`get_status.snap_pair` reports activity, minimization, the current left width
and global split coordinate, the proposed split during a drag and the
previous split when available. The `menu` flag identifies an open panel.
`switcher_member` indicates that the selected switcher row can restore a
pair without exposing its window IDs or titles.

### Saving a split layout

Save one split explicitly using the pair panel's `Save` button or `K`.
The panel previews the saved applications and left-to-right ratio, and
`Recall` or `R` restores that layout when its windows are ready. Saving
again replaces the previous saved layout. The continuous divider position
is preserved as a fraction of the work area.

The launcher provides the following exact queries in its general search.
They share the same pointer and Enter actions. Scoped application and
window searches keep their usual behavior.

| Query | Action |
| --- | --- |
| `split` or `分屏` | Show `Restore saved split` and `Save current split`. |
| `restore split` or `恢复分屏` | Restore the saved layout. |
| `save split` or `保存分屏` | Replace the saved layout with the current confirmed pair. |
| `forget split` or `忘记分屏` | Remove the saved layout and keep current window positions. |

Restore works after the live pair ends or JWM restarts. Open the two apps
as floating windows on the selected display's current workspace. Each
saved class and instance must identify one eligible visible window.
Hidden, tiled, fullscreen, maximized, sticky and locked windows are
ineligible. A missing or duplicate match, or a window that cannot fit its
slot, leaves both windows in place. Restore does not open applications or
move windows from other workspaces. It projects the saved proportion onto
the selected display's current work area, accounting for its size and
origin, and creates a new linked pair after both windows pass validation.

Custom bindings and IPC expose `snap_pair_save`, `snap_pair_load` and
`snap_pair_forget`. For example, restore the saved layout with

```sh
jwm-tool msg snap_pair_load
```

`snap_pair_load` uses the saved application identities and proportion.
`snap_pair_recall` continues to toggle the previous divider boundary of
the current live pair. `snap_pair_restore` continues to unminimize that
pair. The three operations have separate state and eligibility checks.

The saved layout lives in `$XDG_STATE_HOME/jwm/split-layout.json`, with
`~/.local/state/jwm/split-layout.json` as the normal fallback. Its versioned
record stores application classes, instances and the relative boundary.
It omits window titles, process IDs and launch commands. Saving uses the
private atomic session-state writer. Automatic session checkpoints do not
replace this explicit choice. `get_status.snap_pair.memory` reports the
saved applications, ratio, readiness and a reason when restore is unavailable.

### Fullscreen and picture-in-picture

Fullscreen and PiP suspend maximize. The window keeps its maximize state and
restore rectangle, and leaving fullscreen or PiP returns it maximized and
refit to the current work area. A maximize request while the window is
fullscreen or in PiP changes only the rectangle it will return to. A window
promoted out of a tiling layout and unmaximized while fullscreen or in PiP
rejoins the layout when that mode ends, at the end of the tiled windows rather
than in the slot it left. Fullscreen and maximized may be reported together,
as EWMH and xdg-shell allow.
`togglemaximize` and `snap_window` leave fullscreen and PiP windows alone.
Moving or resizing PiP preserves the rectangle it returns to when PiP ends.
A cross-output drop carries that return rectangle to the destination work
area while keeping the PiP window at the user's chosen drop position.

### Restarts and sessions

Manual `restore_session` applies placement only when a saved and current
window are each other’s unique best match. The class must be nonempty and
match case-insensitively.
An exact nonempty instance outranks the older class-only fallback, which
still works for a unique pair. If multiple saved or live windows could
claim a placement, JWM leaves those windows in place, including a single
survivor of two saved windows. It logs the skipped-window count and skips
replaying saved tile order on monitors with an ambiguous window or a stale
ordering record. Unambiguous placements still restore and can change the
layout. If your application supports distinct instance names,
choose a stable name per window and save the session again. Titles, PIDs
and XIDs are not used to resolve this ambiguity. Existing snapshot files
need no conversion, but duplicate identities no longer restore by
occurrence. This does not change X11 managed restart handoff.

When a snapshot has no usable order for a monitor, your current tile
order survives, including a master window you moved to the front after
saving. Windows that change monitors or switch between tiled and floating
still join their destination group. With a valid order, JWM fills only
application slots and leaves bars, docks and scratchpads in place.

Session snapshots (v5+) store an output connector / `stable_key` on each
client entry and each monitor order list, alongside the numeric
`monitor_num`. `restore_session` resolves the connector through `output_map`
and `enumerate_outputs` to the current monitor number so hole-fill
renumbering after hotplug still restores windows (and tile order) to the
same panel; if the connector is missing (v4 and older) or the output is
gone, the saved `monitor_num` is used. Per-tag layouts in
`[[layout.tags]]` follow the same rule: JWM writes an optional `connector`
beside `monitor`, seeds by connector when the output identity is known
(including X11 `updategeom` / `createmon`, same key as Wayland
`add_monitor`), and falls back to the numeric index (with `monitor = -1`
still meaning any monitor). Older config files without `connector` keep
working. A tag's `gap`, `m_fact` and `n_master` are written only when they
differ from the configured defaults, so a later change to `gap_px`,
`m_fact` or `n_master` still reaches tags that were never tuned; a config
reload also moves every tag still on the old default to the new one, while
tags tuned with `setgaps`, `setmfact` or `incnmaster` keep their value.
Entries saved by earlier versions keep the values they recorded. Session
snapshots (v4+) also store maximize axes, the pre-maximize rectangle and
whether the window was promoted. `restore_session` unmaximizes every matched
window, applies the saved resting placement and tile order, then re-applies
maximize through `adopt_client_maximized` using the saved `promoted` bit
(same origin choice as seamless restart); the saved
restore rectangle is clamped into the destination monitor's work area so
absolute coords from another geometry cannot land off-screen after a
connector remap. Session snapshots (v6+) also store sticky
(`_NET_WM_STATE_STICKY`); `restore_session` re-applies it through
`set_client_sticky` after placement, and manage adopts a pre-map Sticky atom
the same way it adopts Above / Below / maximize across a seamless restart.
Session snapshots (v7+) also store Above / Below
(`_NET_WM_STATE_ABOVE` / `_BELOW`); `restore_session` re-applies them through
the same `apply_external_stacking_request` path client `_NET_WM_STATE`
requests use, with Above winning when both flags were somehow saved.
Session snapshots (v8+) also store minimized; `restore_session` re-applies
it through `set_client_minimized` after placement / maximize / stacking.
Session snapshots (v9+) also store fullscreen and picture-in-picture;
`restore_session` leaves any live FS/PiP first, restores resting placement,
then re-applies fullscreen (winning over PiP when both were somehow saved)
or PiP through `setfullscreen` / `set_client_pip` after stacking and before
minimized. Session snapshots (v10+) also store `client_fact`, hand-float
(`is_drag_floating`), and `no_decorations`; `restore_session` applies them
during resting placement (`client_fact` clamped to `0.25..=4.0`). Across a
seamless X11 restart the EWMH atoms carry the maximize state, and JWM's
private `_JWM_MAXIMIZE_RESTORE_V1` property carries the pre-maximize
rectangle and whether the window was promoted for a *visible* maximized
window. Minimized clients already embed that rectangle in
`_JWM_MINIMIZED_RESTORE_V1`. A visible window's plain hand-float flag is
remembered as layout membership in `_JWM_FLOATING_V1` (the float rectangle)
when the window is floating, not drag-floating, not fullscreen or PiP, and
not maximized — so a seamless X11 restart re-floats it at that rectangle
even without `WM_TRANSIENT_FOR`, a matching rule or a popup-like window
type. Transient / rule / dialog / fixed-size floats still win on manage and
do not need the property. A
promoted maximize recorded in the restore property is re-admitted under a
tiling layout (user promote); a plain tiled maximize without that flag is
still refused and its atoms cleared. Under FLOAT, adoption promotes either
way. When the restore property is present and maximize is admitted,
unmaximize returns to that exact rectangle instead of the centered fallback.
A minimized window keeps its resting floating state through its restore
snapshot, and a floating one outside PiP also keeps its exact pre-maximize
rectangle. A minimized promoted window is saved tiled, the state it rests
in, so it comes back like a visible one.

`jwm-tool health` prints compact `closed_placement` for window placement operators.

## Temporary changes in a scrolling workspace

Minimizing a tile, maximizing it, entering fullscreen or switching to
picture-in-picture leaves a temporary place for it in its column. This
also applies to terminals hidden while a child application runs. Focus
and the overview skip that row. A column with no visible rows takes up no
space. On return the tile keeps its row order and the column's current
width, even if you resized the column while it was away. Changing the
width rules only affects newly admitted windows.

Moving the whole column also moves its saved rows. Swapping two visible
tiles, dragging one out or moving one to another column leaves the saved
rows in their original columns. For example, minimize the top tile of a
two-row column and send the bottom tile to the left. Restoring the top
tile brings back its column at the width you last used.

These places belong to the live workspace. Closing a window releases its
place. Restart and session files continue to store the visible strip.

## Layout drag previews and reserved edges

Tiled drag previews use each client's decoration policy: a client with its
own decorations keeps zero compositor border, while other clients keep the
configured border. The FULLSCREEN layout previews the physical output;
other layouts preview the work area. This layout choice is separate from a
window's fullscreen state.

The default modifier move uses `Alt` and the left mouse button. Drag a
tiled window towards an output edge to preview its insertion into that layout.
With `[behavior] client_moveresize = "always"`, a move requested by a tiled
client also selects a new tile position while keeping the window tiled.
The cue shows the insertion position and total number of tiles. On the same
output, outlines show affected neighbours at their proposed destinations.
These previews use the drop planner, including saved layout resize intentions.
A cross-output cue also names the destination display when there is room.
Press `Esc` during a tiled drag to cancel before releasing the button.
The usual shortcuts return when you drop or cancel. Setting
`behavior.snap_preview = false` hides the cues without changing the drop.

Keyboard `movestack` and [`swap_direction`](keyboard-shortcuts.md#exchange-two-tiles)
exchanges and `zoom` promotions briefly outline their resulting slots.
They retain the usual layout order and focus rules.

Newly generated configurations use the spring curve for layout motion:

```toml
[animation]
layout_easing = "spring"
```

Existing configurations without `layout_easing` continue to use their
configured `easing`. An explicit `layout_easing` affects layout motion
independently of other window animations. Duration and speed retain their
usual meanings. Disabling animation or selecting instantaneous motion
places windows immediately and suppresses decorative exchange feedback.

Scrolling insertion is calculated after excluding the dragged window and
removing columns that would become empty. A column containing other windows
remains, using its first remaining window's current coordinates rather than
reflowing the strip before the drop. Scrolling retains its primary target
cue without the neighbour outlines or insertion-position badge.

Dock reservations require overlap with the physical output, so negative
monitor coordinates are valid and parked docks outside that output do not
reserve space. Padding extends the overlap test only perpendicular to the
chosen edge. If all four observed dock reservations are zero, the configured
bar offset is used only for the part not already reserved above the work
area by a strut. Observed stacked docks retain their reservation.
