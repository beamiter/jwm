# Resizing the focused window in any layout

The physical-axis resize actions work in every built-in layout, including a
workspace containing only one client. Windows stay tiled. True application
fullscreen, fixed-size windows, PiP and realized maximize keep their existing
state rules; leave that state before resizing. The `fullscreen` **layout** is
separate from true application fullscreen and supports layout resizing.

Layout transitions resume from each window's current visual rectangle, including
rapid Alt+J/K focus cycling in vstack. Wayland viewport clients resize against
the final configured size while continuing to refresh their committed content
during the animation.

## Controls

Default bindings:

| Binding | Action |
| --- | --- |
| Alt+Control+Left / Right | Shrink / grow focused window width by 2.5% |
| Alt+Control+Up / Down | Shrink / grow height by 2.5% of usable output height |
| Alt+Control+Home | Reset the current workspace/layout resize intention |
| Alt+H / L | Decrease / increase the master area's share by 2.5 percentage points |
| Alt+Shift+H / L | Grow / shrink height by 2.5% |
| Alt+J / K | Next / previous window; focus within the current scrolling column |
| Alt+Left / Right | Focus the left / right scrolling column; no-op outside scrolling |
| Alt+right mouse drag on a master | Resize its selected edge/corner in the layout |

A custom keybinding list is not rewritten on upgrade. To add these controls to
an existing configuration, bind `resize_horizontal` or `resize_vertical` with a
`Float` argument (`-0.025` or `0.025`), and `reset_layout_size` with `Int(0)`.
These actions are also available over IPC:

```sh
jwm-tool msg resize_horizontal --args '{"value":0.025}'
jwm-tool msg resize_vertical --args '{"value":-0.025}'
jwm-tool msg reset_layout_size
```

`resize_horizontal` and `resize_vertical` (keyboard or IPC) resize the focused
eligible window on both physical axes, including a tiled stack client. They do
not change focus or substitute another master as the resize anchor. Singletons,
equal-rank layouts and floating selections use the same focused-window rule.
Hidden, other-workspace, other-monitor, fullscreen, fixed-size, PiP and realized
maximize selections are ignored. Existing bindings to these actions get this
behavior without configuration changes.

Mouse admission is unchanged: eligible master drags resize within the layout;
non-master drags keep the existing floating path. Keyboard eligibility is
independent of that pointer policy.

Alt+H/L uses `setmfact`. In a side-by-side tile layout, Alt+H narrows the
master area and Alt+L widens it, even when a stack or floating window has
focus. A lone tile keeps its full width. Use Alt+Ctrl+Left/Right to resize
the focused window directly.

Layouts with a top/bottom split use the master factor for height. In scrolling,
`setmfact` adjusts the focused column's width and `setcfact` moves column focus.
Changing a layout factor or master count clears the physical resize override.

In scrolling, **Alt+Left/Right** continues from the centered column when
a floating dialog has focus. **Alt+J/K** stays within the selected tile's
column. Neither action wraps or moves to another monitor. The shortcuts
skip hidden and departed targets and respect `lock_fullscreen`. Minimizing
a tile or making it fullscreen temporarily removes its row from the strip.
Empty columns disappear from `get_scroll`. When the tile returns, it takes
its old row in the surviving column, including any width changes you made
while it was away. A column that disappeared returns at its previous
position and width. Closing the window or moving it to a different workspace
releases its place. These temporary positions last for the current session.
[Restart handoff](restart-state.md#committed-layout-shapes) keeps visible
groups only.

Alt+Enter (`zoom`) also clears the current layout's resize override when it
promotes another tiled client to master. Master and stack windows then take
their new native layout sizes, so a promoted stack window cannot retain its
old half-height. A zoom with no eligible replacement leaves resizing unchanged.

### Existing configuration files

Upgrading preserves your keybinding list. Edit `~/.config/jwm/config_x11.toml`
for X11 or `~/.config/jwm/config_wayland.toml` for Wayland. If you have set
`XDG_CONFIG_HOME`, look in `$XDG_CONFIG_HOME/jwm/`.

To restore the master split controls, replace only the two Alt+H/L entries
with the first two blocks below. The remaining blocks show the separate
height and scrolling shortcuts. Keep any custom bindings you already use
for those keys.

```toml
[[keybindings.keys]]
modifier = ["Mod1"]
key = "h"
function = "setmfact"
argument = -0.025

[[keybindings.keys]]
modifier = ["Mod1"]
key = "l"
function = "setmfact"
argument = 0.025

[[keybindings.keys]]
modifier = ["Mod1", "Shift"]
key = "h"
function = "resize_vertical"
argument = 0.025

[[keybindings.keys]]
modifier = ["Mod1", "Shift"]
key = "l"
function = "resize_vertical"
argument = -0.025

[[keybindings.keys]]
modifier = ["Mod1"]
key = "Left"
function = "scrolling_focus_column"
argument = -1

[[keybindings.keys]]
modifier = ["Mod1"]
key = "Right"
function = "scrolling_focus_column"
argument = 1
```

Save the file, then run `jwm-tool msg reload_config` in the running session.
An invalid configuration is rejected rather than partially replacing bindings.

Modifier mouse resizing now keeps eligible masters tiled. To retain the former
float-on-resize behavior for a custom mouse binding, change its action from
`resizemouse` to `resizemouse_float`; alternatively toggle that window floating
first. Non-master resize drags still use the original floating path. Client-side
resize requests continue to obey `behavior.client_moveresize`; its default
`floating-only` admission policy is unchanged.

## Geometry and layout identity

- A singleton can shrink with centered empty space and grow to its usable work
  area. This includes vstack: its initial half-size card is not a size ceiling.
- With multiple clients, increasing the focused tile's size reallocates space from
  neighbouring regions. A monotone coordinate transformation keeps each
  layout's existing rows, columns and ordering. Masters sharing a column can
  reflow together; only the selected target owns the resize intention.
- An axis with no neighbouring region, such as a single full-height master,
  shrinks the target with centered empty space on that axis. It does not shrink
  every other column's height.
- Keyboard and IPC resizing use the selected tiled client in every layout,
  regardless of its master/stack rank or `n_master`. In vstack it is the
  selected main card. The existing master-group restriction applies only to
  mouse admission in tile, fibonacci, centeredmaster, bstack, deck and threecol.
- Monocle, fullscreen, deck's stack and vstack keep their intentional overlapping
  presentation. Resizing never introduces overlap between originally separated
  outer window frames. It does not convert these layouts into a different one.
- Scrolling columns remain in their strip, and the final focused column is
  centered in the visible work area after resizing. Other columns may remain
  off-screen as they normally do in scrolling.
- Gaps and borders remain pixel-sized. Minimum/maximum, increment and aspect
  hints use the existing `resize_hints` setting. The planner fits every client
  before committing any geometry; it cannot enlarge a hinted window across a
  neighbour afterward. At a size limit it stops at the nearest feasible size.
  Tiny screens or contradictory hints can leave no feasible resize; in that
  case the original layout remains in control.

A centered edge moves at half the content-size rate, while a master's unpinned
edge moves one-to-one with the pointer. An edge pinned at the work-area boundary
cannot move outside it; dragging that edge adjusts size through the other edge.
Drag threshold, cancellation and fullscreen safety are preserved. Switching
focus during a drag never retargets the held window. Releasing after changing
workspace/layout, moving the window to another monitor, or invalidating the
resize target cancels the obsolete gesture.

## State and reset rules

Each monitor/workspace/layout has one active resize anchor and two normalized
size targets. Adjusting another eligible window explicitly replaces that anchor
starting from the new target's current dimensions. This avoids competing,
order-dependent saved preferences. Ordinary focus and repeated arrange do not
retarget or accumulate the transformation; every arrange starts with that
layout's newly computed native geometry.

Switching layouts or workspaces preserves their independent intentions.
Output size/origin changes use the current usable area and size constraints,
without stale absolute screen coordinates. Adding/removing/reordering neighbours
or changing scrolling column membership retains the same anchor's normalized
size targets while that anchor remains in the tiled topology. Each change is
replanned from fresh native geometry and may be limited by available space or
size hints. If the anchor leaves that topology, its intention is discarded;
returning later does not resurrect it. This includes hiding or moving the anchor
out of the current workspace or monitor.

When multiple tiled windows become a single tiled window (for example after a
neighbour closes, moves to another workspace/output, or is minimized), the old
resize intention is discarded. The survivor takes the layout's normal
single-window size. A new resize made while it is alone persists normally.

A membership or grouping change cancels an active resize gesture and restores
its pre-grab intention, provided the original anchor still belongs to the new
topology and the layout has not just become a singleton. It never commits an
unfinished drag or transfers its size to another client.

These intentions survive mouse release and subsequent arrange calls. Verified
X11 restarts can also hand off committed normalized intentions and scrolling
groups under the bounded, visible-membership rules in [restart state](restart-state.md).
An unfinished drag contributes only its pre-grab intention; unavailable anchors
or outputs are not assigned to another window. Alt+Control+Home (or
`reset_layout_size`) discards the current intention and restores the native
layout geometry, including vstack's original card size.
