# Tags overview

`Alt+O` (`toggle_tags_overview`) opens a grid of workspaces on the selected
monitor. With multiple displays, each unlocked display gets a labeled row.
[Locking a monitor](monitor-lock.md) closes the open grid. Reopen it to
work with the remaining displays. The locked display's row, previews and
drop targets return after unlock.

The **Workspaces** panel shows a live view of each display's primary
workspace. Other cells show tinted window outlines. A short accent line marks the
current workspace, while an outer border follows the selection. On a single
display the grid uses the fewest columns that preserve the row count for
its aspect ratio. Nine workspaces on a typical laptop form a 3×3 grid.
Press `Alt+O` again to close without changing the view. Disabling animations
skips the opening fade.

```toml
[behavior]
tags_overview_enabled = true   # default
```

Opening pre-selects the current tag (a multi-tag view pre-selects its lowest
one), so `Alt+O` then `Return` is a no-op round trip — a safe way to peek at
the grid. The overview needs the compositor; in a deliberately non-composited
session the panel starts one for its own lifetime and hands it back on close,
like the other shell cards.

## Keyboard navigation

| Key | Action |
| --- | --- |
| `Left` / `Right` / `Up` / `Down` | move the highlight through the grid |
| Type, `/` or `Ctrl+F` | find a workspace by window title or application |
| `Tab` / `Shift+Tab` | highlight the next / previous occupied workspace, restricted to matches during search |
| `Home` / `End` | jump to the first / last cell (no commit) |
| `Page Up` / `Page Down` | jump by one grid row (no commit) |
| `F2` or right-click a cell | [browse windows](#browse-windows-on-one-workspace) on that workspace, including minimized windows |
| `Return` / keypad `Enter` | open the chosen tag, or close an untouched overview without switching |
| `Ctrl+Tab` / `Ctrl+Shift+Tab` during search | preview the next / previous matching window on the highlighted workspace |
| `Ctrl+Enter` / `Ctrl+keypad Enter` during search | focus the chosen match on the highlighted workspace, restoring it if minimized |
| `Shift+Enter` / `Shift+keypad Enter` | move the focused window to the highlighted workspace and keep the grid open |
| `1`–`9` | jump to that tag on the highlighted display, or type digits in an active search |
| `Esc` | cancel a held press or drag, clear a search, or close without switching |
| `Alt+O` | close without switching (the key is a toggle) |

Use `Tab` to browse workspaces with windows. From the last occupied
workspace, `Tab` returns to the first. `Shift+Tab` wraps in reverse.
Press `Enter` to switch or `Esc` to leave the view unchanged.

Arrow keys stop at the grid's edges, and `Down` from a
full row into an incomplete bottom row stays put — the highlight only ever
sits on a real cell, so `Return` never surprises you. `Alt+1` through
`Alt+9` still jump directly while searching.

## Find a workspace

Type a window title, application class, app ID or instance name. For
example, type `report 3` to find workspaces with a window matching both
words, in any order and with any capitalization. Start with `/` or
`Ctrl+F` to enter a number first. `BackSpace` removes one character and
`Ctrl+BackSpace` or `Ctrl+W` removes a word. `Ctrl+U` clears the whole
field and keeps it ready for typing.

Use quotes for a phrase, a minus sign to exclude a term and `title:`,
`class:` or `instance:` to search a single field. For example,
`title:"Sales Report" -instance:personal` skips personal windows. Chinese
field names also work, as in `标题：“销售报告” -实例：个人`.
Use `app:editor` or `应用：editor` to check class or instance together,
and `-app:browser` to exclude browser identities without checking titles.

Use the [location and state filters](launcher.md#find-a-window-by-location-or-state)
to find, for example, `screen:other is:minimized` or `工作区：３ 状态：紧急`.
When a window belongs to workspaces 1 and 3, `tag:3` highlights only its
copy on workspace 3.

- `tag:current` or `工作区：当前` highlights copies on active workspaces
  of each screen, including minimized windows.
- `tag:other` or `工作区：其他` finds windows with no active workspace on
  their screen. If workspace 1 is active and a window belongs to both
  1 and 3, this filter skips the window on both workspaces.
- `tag:1,3` or `工作区：１、３` finds windows on **either** workspace.
  Only copies on those two workspaces count.
- `tag:1-3,5` or `工作区：１－３、５` covers workspaces 1, 2, 3 and 5.
  Overlapping ranges count each window once per workspace.
- `tag:1 tag:3` finds windows belonging to **both** workspaces.
- `tag:1-3 tag:5` requires membership in workspace 5 and at least one
  workspace from 1 through 3.
- `-tag:1,3` excludes windows on either workspace, including any copies
  on other workspaces.

The header shows your query and the number of matching workspaces.
Matches stay in place and get an accent tint. Where space permits, their
labels show a dot and the first matching application. The caption counts
matching windows on the selected workspace. Window titles are used for
matching and stay out of the labels.

`Tab` and `Shift+Tab` cycle through matches across unlocked displays.
`Enter` opens the highlighted workspace. With an empty field or no matches,
`Enter`, `Ctrl+Enter` and `Shift+Enter` leave your desktop alone. `Esc` clears the search and
restores the previous highlight. Press it again to leave the overview.
Pressing a cell ends the search so a click or drag can target any workspace.

To go straight to a window, search for `report`, use **Tab** to pick a
workspace and press **Ctrl+Enter** to focus its most recently used match.

If the workspace has several reports, use **Ctrl+Tab** to browse them in
order of recent use. **Ctrl+Shift+Tab** goes back. Both wrap around.
The caption now shows the position, document title, instance or application
and whether the window is minimized. Titles appear only after you start
browsing windows. Editing the query or choosing another workspace clears
this preview. **Ctrl+Enter** focuses the chosen window. A window on multiple
workspaces opens on the one you chose and keeps its other memberships.
If a different window replaces the match before the grid updates, check
the updated result and press **Ctrl+Enter** again.
Custom panel toggles take priority over these shortcuts.

Minimized windows stay minimized while browsing and when opening a
workspace with **Enter**. **Ctrl+Enter** restores the chosen match.
The search excludes
sticky windows, windows on every workspace, swallowed parents, docks and
desktop layers. Each workspace containing a match counts once.

## Browse windows on one workspace

Open **Alt+O**, highlight an occupied workspace and press **F2**, or
right-click the cell. The cards start with the most recently used window.
If you have already searched for a title or app, the cards show only
matches and start on your **Ctrl+Tab** choice. An empty search shows all
local windows. Empty cells and cells with no matches stay in the grid.

- Press **Tab**, **Shift+Tab**, an arrow key or scroll to browse.
  **Home** and **End** select the first and last windows.
  **Page Up** and **Page Down** move by a page.
- Press **Enter** to focus the selection, click a card, or press its
  number. Numbers belong to the visible page. A minimized window is
  restored only when you choose it.
- Press **Esc** or **F2**, right-click, or choose **Back to grid** on
  larger displays to return with the original search and highlight.
  Pressing a card and releasing outside it cancels the click.

The active workspace can show live previews. Inactive workspaces use
application initials and titles. Sticky windows and windows on locked
displays are excluded. If a window closes or moves away, its slot becomes
unavailable. Return to the grid and reopen the cards to refresh the order.
A custom panel shortcut on **F2** keeps priority.

## Move a window with the keyboard

Focus a window, press `Alt+O`, and choose a destination with the arrow
keys. On multiple displays, `Up` and `Down` change the display. Press
`Shift+Enter` to send the window there while both displays keep their
current views. Press `Enter` to follow it or `Esc` to stay where you are.
The move takes effect immediately. Closing the grid keeps the change.

As with a drag, the destination replaces the window's previous tags.
Selecting a tag the window already belongs to leaves its tags intact.
The move applies once to the window focused when the grid opened.
Reopen the grid to move another window. A change of focus, tag membership
or display layout can cancel the shortcut while browsing. Sticky windows
and pending pointer drags are left alone.

## Mouse

Press a window in a cell to outline it. Drag to a different cell and the
caption names the destination. A copy of a live window appears there. A
window on an inactive workspace uses an outline. This preview shows where
the window will go. The destination layout determines its final size and
position.

Release to move the window. The caption confirms the move, and the grid
stays open. Press `Enter` to follow the window or `Esc` to keep working on
the original workspace. The move remains in effect either way.

While holding the mouse button, press `Esc` or right-click to cancel only
the gesture. Releasing the left button afterward has no effect. The
navigation keys, digits and middle button cannot commit a second action
during the drag. On X11, closing the grid with `Esc` completes on key
release so the focused application does not receive an unmatched key-up.

The panel grabs the pointer while it is open, so no click can fall through
to the windows underneath. A press on a cell commits nothing by itself —
the release settles what the gesture meant. The vertical wheel browses the
highlight Up/Down like the arrows (no commit); the horizontal wheel browses
Left/Right. Middle-click confirms the selection like `Return`.

During search, hold **Ctrl** and scroll vertically to browse the matching
windows on the highlighted workspace. **Ctrl+middle-click** focuses the
chosen match, just like **Ctrl+Enter**.

- Moving the pointer over a cell highlights it. Mouse and keyboard share the
  one highlight, so you can mix them freely; the dead space between cells
  leaves the highlight where it is. The highlighted cell is drawn slightly
  lifted, and the hit-test reads it lifted too, so a press lands on the cell
  the eye sees rather than on the smaller rectangle underneath — including
  the sliver of gap the lift now covers. The focus ring leaves the
  neighbouring workspace numbers visible.
- Clicking a cell without dragging opens that tag and closes the overview.
- Middle-click anywhere on the grab works like Enter: it opens the chosen
  tag or closes an untouched overview without switching.
- Dragging a window's preview from its cell onto another cell moves the
  window to that tag and keeps the grid open, so several windows can be
  dealt out in one visit. The window goes straight to the selected display
  and workspace, without switching the current view. The target tag replaces
  the window's previous tags, just like `Mod1+Shift+N`. Releasing a drag
  back on its source cell, on the dimmed desktop, or in the panel's dead
  space cancels the drag and keeps the grid open. A sticky window's wireframe
  is the one that cannot be dragged: it draws in every cell, but tagging it
  would rewrite a mask stickiness ignores and the next `view` would put back,
  so a press on it settles as the cell's click instead of arming a drag that
  could not mean anything. A drag also cancels if the window leaves its
  source cell, becomes sticky or is minimized before you release.
- Clicking the dimmed desktop around the panel closes without switching,
  exactly like `Esc`. The cancel answers on the press; a release that lands
  on the scrim after starting on a cell never cancels, so a misdrag stays
  harmless.
- Clicking the panel's own dead space (the title, caption and hint bands,
  the gaps between cells) does nothing — the press is swallowed.

## What the cells show

- A label such as **2   Notes  +1** identifies workspace 2, the frontmost
  local application and one more window. The caption below the grid gives
  the total, including minimized windows. Sticky windows, windows on every
  tag and swallowed parents are excluded from the count. Document titles
  stay out of the labels. Narrow cells keep the workspace number first.
- Each display's primary on-screen tag shows the windows' own textures
  scaled to their outlines. A clock or video updates directly in the grid.
  A window whose texture is unavailable keeps its outline. Parked windows
  contribute no pixels. Nested Wayland clips each live client surface tree
  to its own miniature and paints the controls above it.
- Desktop icon layers, wallpaper surfaces and docks stay out of the grid.
- Windows parked on another tag are drawn at the position they will return
  to, not at their off-screen parking spot.
- Sticky windows (and clients spanning every tag) draw in every cell but,
  exactly like the status bar's tag mask, do not by themselves mark a tag
  occupied. Occupied cells — any window, minimized ones included — draw their
  wireframes in the bright ink; empty cells sit back in the dim tone.
- Minimized and swallowed windows draw no outline: they own no screen real
  estate. They still count toward the cell's occupied marker.
- A tag holding an urgent window draws a small dot in
  `behavior.attention_color` at the right end of the cell's label band — the
  same token the urgent window's own border breathes in. The marker follows
  the status bar's urgent mask: an urgent window marks every tag it sits on,
  minimized and swallowed urgent windows still count, and sticky or all-tags
  windows float above the tag axis and mark nothing.
- Floating windows may hang off the work area; their wireframes are clipped
  at the cell edge rather than poking through the card.

Until you move the highlight, it follows the active tag on the selected
monitor. If another app gains focus on a different monitor or IPC
`focus_monitor` moves the panel, a digit will target that monitor.

Once you move the highlight, it stays on your chosen display and tag
across window changes and display reordering. If that display disconnects
or a config reload removes the chosen tag, the highlight returns to the
current view. Pressing `Return` then closes the grid without switching.

## Limitations

- Only one cell per display is live. In a multi-tag view, that cell is the
  lowest active tag; other cells show position and shape, not live content.

Confirming a tag runs the ordinary `view` path, which emits `monitor/bar`
so occupancy subscribers see the new tag, layout knobs, and counts.

## Related surfaces

- [Expose](expose.md) (`Alt+E`) spreads the *current* tag's windows into a
  live thumbnail grid; the tags overview trades pixels for reach and shows
  every tag at once.
- The [window switcher](window-switcher.md) (`Alt+Tab`) is the
  hold-the-modifier MRU list for the windows you touched recently.
- The layout picker (`cyclelayout`) is the grid's one-dimensional sibling: a
  film strip of layout thumbnails sharing the same geometry toolkit.

## Where it lives

- `src/jwm/features/tags_overview.rs` — the snapshot (with the window id
  behind every wireframe kept parallel to it), cell building, selection walk,
  press/release gesture plan and commit as pure functions, unit-tested
  without a display.
- `src/backend/compositor_common/tags_grid.rs` — the grid geometry, the
  wireframe hit-test and the urgency badge anchor shared by both
  compositors, so a cell, its outlines and its marker are exactly where the
  WM thinks they are.

`jwm-tool health` prints compact `tabs` for tags overview operators.
