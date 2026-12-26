# Layout picker

`Alt+Space` previews the next layout on the desktop. A single tap applies
it automatically after 2.6 seconds. Keep tapping to cycle through the strip,
or use `Alt+Shift+Space` to step back. Each step resets the countdown.

Press **P** to pause while you browse layouts. Press **1–9** to preview
a numbered layout, for example **5** for Grid. Press **Enter** to keep the
result, **Esc** to undo it, or **P** again to start a fresh 2.6-second countdown.

With the mouse, move over the strip to pause. Hover over a thumbnail or
its label to preview that layout, then click to apply it. Moving across
the gaps keeps the strip open. Leaving the panel restarts the countdown
unless you paused with **P** or used a comparison control. Opening the
strip under a stationary pointer still gives you the usual single-tap
behavior.

The dim behind the strip fades in on the same `opened²` envelope the other
shell panels' scrims ride — instantly full when animations are disabled —
while closing stays instant, since no panel fades out.

On a multi-monitor desktop the strip is laid out in the selected monitor's
global viewport, its scrim covers that output only, and pointer hit-testing
uses the same offset geometry. A monitor left of or above the primary is not
treated as if it began at `(0, 0)`.

```
    ┌───────────────────────────────────────────────────────────────┐
    │  Layouts · Paused      [Original · Tile]  [Preview · Centered] │
    │  ░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░  │
    │  ░ ┌──┬─┐ ░ ┌──┬─┐ ░╔══╦══╗░ ┌────┐ ░ ┌──┬─┐ ░ ┌────┐ ░ ...  │
    │  ░ │  ├─┤ ░ │  ├┬┤ ░║  ║  ║░ ├─┬─┬┤ ░ │  │ │ ░ │    │ ░      │
    │  ░ └──┴─┘ ░ └──┴┴┘ ░╚══╩══╝░ └─┴─┴┘ ░ └──┴─┘ ░ └────┘ ░      │
    │  ░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░  │
    │   1 Tile    2 Fibonacci   3 Centered  4 B-Stack  5 Grid  ...  │
    │                  3 / 13   ·   Centered Master                 │
    │  ▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁                                   │
    │  C  compare   P  resume   Enter  apply   Esc  cancel          │
    └───────────────────────────────────────────────────────────────┘
```

## Browse layout pages

On narrow screens the strip shows fewer, larger thumbnails at a time.
Use **Page Up** or **Page Down**, or click an arrow beside the layout
name, to preview the first layout on the previous or next page. Paging
wraps at the ends and pauses auto-apply. Press **P** to resume the timer.
Press and release on the same arrow to turn a page. Drag off to cancel.

The layout numbers stay the same across pages. For example, **5** goes
straight to Grid. **Home** and **End** jump to the first and last layout.
Comparing two layouts takes you to the page containing each one.

## Compare two layouts

Press **Alt+Space**, release **Alt** and press **5** to try Grid. If Grid
was already active, try **1** for Tile. Press **C** to see the original
layout, then press **C** again to return to the preview. **Ctrl+Tab** does
the same without a letter key. Each press shows one side and pauses the
countdown. You can release the keys while inspecting the desktop.
If you bound either shortcut to another panel, that binding takes priority.
Opening that panel restores the original layout and its history.

You can also click **Original** or **Preview** in the heading. The active
button has an underline. Press and release on the same button to choose
a side. Drag away before releasing to cancel. On small screens the buttons
shorten or disappear, and the keyboard shortcuts still work.

The original stays fixed for the entire session. Browsing another layout
updates the preview, and visiting the original leaves the last alternative
available. The comparison appears once you preview a different layout.
Choose **Enter** to keep the visible side, **Esc** to cancel, or **P** to
restart auto-apply. Returning to the original through comparison also
restores its layout history and status bar preference.

## Browsing is live

Every step applies the layout to the real desktop behind the panel. There is no
"preview" that can disagree with the result: what the strip highlights is what
the windows are already doing, and confirming only takes the panel down.

`Esc` puts back the layout and previous-layout history from when the picker
opened, so `lastlayout` still returns to the same earlier layout after cancel.
This also holds when browsing already returned to the opening layout. The
restore belongs to the opening monitor and tag; a newer independent layout or
history change wins, and another monitor or tag is never overwritten.
If you switch monitors or tags while browsing, JWM cancels the old strip.
A wheel or key step that reaches it during the switch cannot change the
destination layout. Press `Alt+Space` again to browse on the new desktop.

## Controls

| Input | Result |
|---|---|
| `C` or `Ctrl+Tab` | Compare the original and last preview, pausing auto-apply |
| Click **Original** or **Preview** | Show that layout and pause auto-apply |
| `P` | Pause or restart the countdown |
| `1` through `9` | Preview that position in the strip |
| Arrow keys, wheel, `Tab` / `Shift+Tab`, `Space` / `Shift+Space` | Step through layouts, wrapping at the ends |
| `Home` / `End` | Preview the first or last layout |
| `Page Up` / `Page Down` | Browse [pages](#browse-layout-pages) or, if everything fits, step a quarter of the strip without wrapping |
| `Enter` or middle-click | Apply the highlighted layout |
| Click outside the comparison and page buttons | Apply the layout under the pointer, or the highlighted layout elsewhere |
| `Esc` or right-click | Cancel and restore the previous state |

The heading shows when auto-apply is paused. A progress bar tracks the
running countdown. On narrow displays the strip shortens or hides individual
labels and keeps the selected layout in the caption.

## What the thumbnails show

The strip uses the current work area, gaps and tiled windows. It samples
up to 64 clients and reports the total in the heading. When no windows
are tiled, **Example** marks sample arrangements made by the layout engine.
The strip switches to the actual windows as soon as one is tiled.
When space permits, the caption estimates the smallest tile for the
selected layout, with special notes for Deck, Scrolling and Float.
A line above the frame shows whether the layout leaves room for the
status bar.

## Configuration

```toml
[behavior]
layout_picker = true   # default
```

Turning it off makes `cyclelayout` switch silently again. In a deliberately
non-composited X11 session the picker temporarily leases JWM's compositor for
the panel and restores native mode when it closes. If the renderer cannot be
started, the layout still cycles silently, so the key never becomes a no-op.

`layout_picker` is bindable and dispatchable in its own right; its integer
argument is the step taken as it opens, so `0` opens the strip on the current
layout without changing anything:

```toml
[[keys]]
modifier = ["Mod1"]
key = "space"
function = "layout_picker"
argument = 0
```

```
jwm-tool msg layout_picker --args 0
```

Every live apply (and cancel restore) goes through `apply_layout_change`,
which emits `monitor/bar` so occupancy subscribers see `layout` /
`prev_layout` without polling.

## Where it lives

- `core/layout.rs` — `contextual_preview` builds the thumbnails from the layout
  functions themselves.
- `jwm/features/layout_picker.rs` — selection, the auto-confirm clock.
- `jwm/layout/picker.rs` — opening, stepping, committing, cancelling.
- `backend/compositor_common/layout_strip.rs` — the strip's geometry, shared by
  both compositors and by the window manager's hit test, which is why a click
  lands on the cell it looks like it lands on.

`jwm-tool health` prints compact `layout` for layout picker operators.
