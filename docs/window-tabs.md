# Window tabs

A monitor whose tiling area holds more than one window gets a strip across
the top of that area, one cell per tiled window, in the monitor's tiling
order. It answers "what else is here" without cycling focus, and it doubles
as a mouse control surface: focus, close, and reorder.

The strip appears for two or more visible tiled application windows.
It skips floating windows, docks, desktop surfaces and stale entries for
windows that have moved to another monitor. A fullscreen
window (or the fullscreen layout) takes the strip down with the status bar
while it owns the output (`WindowInfo.owns_output` / monitor
`bar_visible` / `has_visible_fullscreen` on IPC; subscribe `bar` for
`monitor/bar` occupancy, including `tag` / `layout` / `gap` / `mfact` /
`nmaster` / `selected_id` / `sel_tags` / `previous_tags` /
`active_tags` / `window_count` / `on_view_count` / `floating_count` / `minimized_count` / `sticky_count` / `urgent_count` / `fullscreen_count` / `pip_count` / `maximized_count` / `above_count` / `below_count` / `scratchpad_count` / `tabbed_count` / `dock_count` / `desktop_count` / `never_focus_count` / `skip_taskbar_count` / `skip_pager_count` / `no_decorations_count` / `drag_float_count` / `swallowed_count` / `demands_attention_count` / `fixed_count` / `strut_count` / `maximize_promoted_count` / `status_bar_count` / `closed_placement_count` / `prev_layout`), and the strip's pixels
are reserved out of the
work area, so no window ever slides underneath it. Appearing eases in over
120 ms — alpha only, a clamped ease-out quad, so no overshoot — and a
window joining an already-shown strip eases its cell the same way;
disappearing stays instant, as everywhere in the shell, and with
animations disabled the first frame is full strength. The ease is a draw
multiplier only: geometry and hit-testing never see it.
`get_closed_placement` / `get_cp` return the focused monitor's
`closed_placement_count` without the full occupancy object.

## Configuration

```toml
[behavior]
window_tabs = true      # default
tab_bar_height = 28.0   # pixels, clamped to 1..=256
```

The strip is painted in the `appearance.ui_theme` palette like every other
surface JWM draws itself, so it has no colors of its own. Titles use the
same font stack as the rest of the shell UI, with CJK and emoji fallback —
a window named in Chinese or with an emoji shows its real title, not a row
of question marks.

## Pointer interaction

| Gesture | Action |
| --- | --- |
| hover | highlights the inactive cell under the pointer at half strength |
| rest ~500 ms on a cell whose title is ellipsized | floats the full title in a chip above the strip — below it when the strip hugs the screen's top edge |
| left-click | focuses the window (and raises it); emits `monitor/bar` |
| middle-click | closes the window, through the same path as `killclient` |
| left-drag past `behavior.drag_threshold_px` (default 12 px), then release | moves the window to the dropped slot in that monitor's tiling order; emits `monitor/bar` |

`focus_tab` (IPC / keybinding twin of a left-click) also emits `monitor/bar`.
After a click changes focus, subscribers receive the newly selected window's
`selected_id`. Clicking the already focused cell leaves the selection alone.

Dragging changes only the visible tabs. Minimized windows and windows on
other tags keep their slots in the tiling order when they reappear. Release
anywhere on the original monitor to choose the slot at that horizontal
position. Releasing over another output or a gap between displays cancels
the drag, as does locking or disconnecting the original output. The strip
updates on release. Below the threshold the gesture stays a plain click.
Only releasing the left button finishes the drag. Scrolling or pressing a
second button while dragging leaves the tabs alone. Opening a system-UI
panel abandons an in-flight drag.

A left press focuses its window immediately, so a reorder drag always
starts from the window you just made current — matching what the layout
does with the slot it lands in.

The tooltip chip appears only for titles actually ellipsized in their cell,
never covers the cell under the pointer, and takes no clicks off the strip;
its fade follows the global animation switch, but the 500 ms rest applies
either way — the dwell is information policy, not animation. The rest keys
on the window, not on the cell's position: a relayout — a tab inserted,
removed, or reordered — moves a showing chip with its window and never
hands an accumulated rest to a different window that slid under the pointer
(that one honestly restarts its own), and if the hovered window disappears
mid-dwell the chip drops the same frame. On an output narrower than the
chip's 500 px maximum the chip's text budget shrinks to fit, so the chip
itself never overflows the right edge — previously only its origin was
clamped.

## Where it lives

- `src/jwm/window_tabs.rs` — which windows are in the bar, the pixels the
  layout reserves for it, and what a click or drag means. Membership and
  reservation share one predicate: a strip reserved without being painted
  would strand a band of wallpaper, and one painted without being reserved
  would sit on top of the status bar.
- `src/backend/compositor_common/window_tabs.rs` — the strip's geometry
  and hit math, shared by the window manager and both compositors so the
  reserved band and the painted cells cannot drift apart — plus the
  tooltip's shared half: `TooltipDwell` keeps the rest-then-show policy,
  keyed on the window's session-stable id so a relayout moves the chip
  with its window instead of dropping it, `find_tab` re-resolves where
  that window's cell sits at draw time, and `tooltip_rect` with
  `tooltip_text_budget` keep the chip on the screen — all pure for the
  same reason; the chip's raster is cached per title and freed with the
  title textures. The appear ease is shared here too: `TabAppears` holds
  the fade-in envelopes for a strip that appears and for a cell joining
  one already shown, consumed as alpha multipliers only, so geometry,
  hit-testing and both backends stay in agreement.
  Hover state lives in the compositor rather than the window manager, so
  pointer motion never triggers a title-texture rebuild.

`jwm-tool health` prints compact `tabs` for window tabs operators.

## Testing navigation on X11

Build the default JWM binary, then run
`python3 scripts/test-window-navigation-x11.py`. It uses Xvfb with GLX,
`dbus-run-session`, `xmessage` and `xdotool` to open four windows on each
X11 backend. It checks focus cycling, bar events, reordering across a hidden
tab, multi-tag views, the Alt+Tab wheel and Expose. The test creates a fresh
display and home directory for each session.
