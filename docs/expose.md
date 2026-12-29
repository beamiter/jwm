# Expose

`Alt+E` (`toggle_expose`) spreads every window currently visible on its
monitor into a live thumbnail grid, macOS Mission Control style, so you can
point at the window you mean instead of cycling to it. Windows qualify when
they are on an active tag (or sticky), not minimized or hidden, and not
[swallowed](../README.md) by a terminal; with no candidates the key does
nothing. The key is a toggle — pressing it again exits without changing
focus. X11, direct Wayland and nested Wayland hosts share the same grid,
search and workspace controls.

Each thumbnail has a one-line title on a rounded, high-contrast background.
The title follows the system UI font and shortens to fit. A narrow portrait
window can use the empty space within its column for the title. Clicking
the visible title selects the same window as clicking the thumbnail.
The compositors keep the title textures while the pointer moves. A
thumbnail without a usable name shows **Untitled** when there is room.

## Finding a window

Type to filter the opening window set by title, application class or app ID,
and instance name. Matching ignores case and accepts several words, with
each word matching somewhere in those fields. The header shows the number
of matches and the total remaining windows in that opening set.

For example, type `title:"Sales Report" -instance:personal` to find the
report in a work window. Quotes keep the words together.
Try `app:editor -app:personal` to
search class and instance together, excluding personal application identities.
A title containing “editor” alone does not satisfy `app:editor`. A minus sign
excludes any window matching the term. The [window switcher](window-switcher.md#find-a-window-while-switching)
and [workspace grid](tags-overview.md#find-a-workspace) share these fields
and the [location and state filters](launcher.md#find-a-window-by-location-or-state).
Try `screen:other is:urgent` for a window requesting attention on another
display or `状态：浮动 -状态：画中画` to skip picture-in-picture windows
when looking for a floating window. Only visible windows qualify, so
`is:minimized` has no matches here.

List alternatives within a filter to compare windows across screens or
states. For example, `screen:0,2 is:urgent,fullscreen` finds visible
windows on screen 0 or 2 that are urgent or fullscreen. Try
`状态：紧急、全屏` to search all screens. Use `tag:1-3` or `工作区：１－３`
to limit the grid to visible windows on workspaces 1 through 3. Commas
and hyphens in titles remain literal.

Click the search field, press `/`, or press `Ctrl+F` to begin with an empty
query. These entry actions also let you search for a name starting with
`m`, since `M` keeps its workspace-move shortcut while the query is empty
and the field has not been activated. Once editing begins, letters,
spaces and digits enter the query. `BackSpace` removes a character and
`Ctrl+BackSpace` removes a word. Once the field is empty, further
`BackSpace` presses leave the windows intact. Outside search editing,
`BackSpace` retains its window-close shortcut.

Filtering preserves the opening order. A highlighted match stays selected
through further filtering. Clearing the query restores the full remaining
set and the window selected before searching, if that window is still
eligible. New windows wait until the next overview. A closed window leaves
the set immediately, even when its application takes time to exit. Moving
a window away from every active workspace also removes it from this set.

When no windows match, the overview stays open with the query visible.
`Enter` and navigation keys leave that state in place so you can edit the
query. `Esc` first cancels a pending workspace move, then clears a nonempty
query, then returns from a single application to the previous grid.
One more press exits when the search is empty. Closing or moving the only
match can leave zero results while other windows remain in the set.

## Seeing one application

Highlight a window and press `Ctrl+Tab`, or hold `Ctrl` and click its
thumbnail or title. The grid shows all remaining windows of that application
in their opening order, including windows hidden by your last search.
The header shows the application name and window count. Type to search
within those windows.

For example, search for a document title, press `Ctrl+Tab` to see the
editor's other documents, then press `Ctrl+Tab` again to restore the
original search and highlight. This works even with zero results in the
application. You can also click the application's **Back** button when
there is room for it in the header. Closing or moving the last window of
an application out of view returns you to the previous search if other
windows remain.

If you already use `Ctrl+Tab` for a key binding or chord leader, it
keeps that action. Use `Ctrl` and click to switch views.

Grouping uses the [window switcher](window-switcher.md) rule. It compares
application classes or app IDs first and falls back to an instance name.
A window without either identifier appears on its own.

## Compare two live windows

In **Alt+E**, highlight a thumbnail and press **F2**, or hold **Shift**
and click a window. On larger displays the **Compare** button also opens
the comparison. You need at least two matches. To compare documents from
one application, use **Ctrl+Tab** first.

The first window stays on the left, or on top on a portrait display.
The other side shows the next match in the opening order. The counter
tracks this second window among the alternatives. Comparing leaves the
desktop layout and focus unchanged.

- Use the arrows, the wheel or the header buttons to cycle through the
  other matches. **Home** and **End** jump to the first and last alternatives.
- **Tab** switches the highlight between the two windows. Press **Enter**
  to focus the highlighted window or click either preview to open it.
- Press **Esc** or **F2**, or click **Back to grid**, to return to the same
  search and highlight the first window. If either previewed window
  closes, the grid returns with the remaining matches.

Workspace moves, window closing and search edits are suspended during
comparison. A custom binding or chord leader on **F2** keeps its action.
**Shift+click** remains available.

## Moving windows between workspaces

Drag a thumbnail to a numbered workspace at the bottom of the overview.
The source dims while a live copy follows the pointer and previews the
destination. Release to move the window. The current workspace on each
display stays in view. The remaining thumbnails rearrange without replaying
the opening animation. The overview closes when its entire remaining
window set is empty. A filtered view can stay open with zero matches.

For keyboard control, highlight a window, press `M`, then use the arrow
keys to choose a workspace. `Home` and `End` select the first and last
destination. `Enter` moves the window. During either gesture, `Esc`
cancels the move and keeps the overview open.

Each unlocked display has its own group of workspaces. On several displays,
a label such as **2 · 3** means workspace 3 on display 2. The primary active
workspace on each display shows live window contents. Other workspaces show
outlines. Click a workspace to switch to it and exit.

Releasing outside the workspace tiles cancels a drag. Moving to an
existing membership on the same display preserves all of the window's tags.
A successful move replaces the old tags with the destination tag. Sticky
windows stay put. Changes to the source, a display being locked or a
display layout change can cancel a move. On very small outputs or when
the complete set of targets cannot fit, use [Tags overview](tags-overview.md)
with `Alt+O`.

Expose needs an overview renderer. Nested hosts supply one through their
existing surface renderer. A deliberately non-composited X11 session
reports that the overview is unavailable.

```toml
[behavior]
expose_enabled = true   # default
expose_gap = 20.0       # pixels between thumbnails
```

Entering pre-selects the window that had focus, so `Alt+E` then `Return`
is a no-op round trip — a safe way to peek at the grid.

## Keyboard navigation

| Key | Action |
| --- | --- |
| `Left` / `Right` / `Up` / `Down` | move the highlight through the grid |
| `Home` / `End` | jump to the first / last thumbnail |
| `Page Up` / `Page Down` | jump by one grid row |
| `Return` / keypad `Enter` | focus the highlighted window and exit, or keep the overview open when no window matches |
| `Delete` | close one highlighted window per physical press; the grid stays up if any remain in the opening set |
| `BackSpace` | remove a character while editing, or close one window outside search editing |
| `Ctrl+BackSpace` | remove the last query word |
| `/` / `Ctrl+F` | activate search without inserting text |
| `F2` or `Shift+click` | [compare two live windows](#compare-two-live-windows) |
| `Ctrl+Tab` | show this application's windows or restore the previous search and highlight |
| `Esc` | cancel a move, clear the query, return from an application, or exit without changing focus |
| `Alt+E` | exit without changing focus (the key is a toggle) |

Movement clamps at the grid's edges instead of wrapping, and `Down` from a
full row into an incomplete bottom row stays put — the highlight only ever
sits on a real thumbnail, so `Return` never surprises you.

`Home`, `End` and the page keys use the grid on screen even if a window
opens, moves in the stacking order or takes time to close. A page spans
one row of the full desktop across outputs and clamps at the first or
last cell. If there is no highlight, either page key starts at the first
eligible cell. A window hidden or moved to an inactive tag keeps its slot
until the grid rebuilds. Paging onto that slot stays put, while `Home`
and `End` skip it.

The close goes through the same `close_window` call `killclient` sends —
the graceful request with its forced fallback — and the grid rebuilds in
place from the survivors: their order is unchanged, the entry after the
closed one slides under the highlight, and closing the tail clamps the
highlight to the new tail. Closing the last window in the opening set ends
the gesture through the same exit `Esc` uses, focusing nothing. A highlight naming a window
that already died mid-expose cannot close another window. JWM remembers
the order and identity of the published cells and rechecks visibility
before every close or focus action. Confirming a stale cell exits without
changing focus. Middle-click closes a cell the same way.

## Pointer interaction

Hover and the keyboard selection are one highlight: moving the pointer
across the grid takes it over, and the arrow keys pick up from wherever it
is. Press and release on the same thumbnail to focus it and exit. Clicking
empty space outside the search field and workspace strip exits without
changing focus. Clicking the search field starts editing and consumes both
the press and release. A stale thumbnail cannot focus
or close a new window even if the backend reused the old window ID.

Middle-clicking a thumbnail closes that window instead — browser-tab
semantics: the clicked cell, not the highlighted one (the two may
differ) — through the same `close_window` and in-place rebuild the
keyboard close uses, and the gesture stays up. A middle-click on empty
space, or on a cell whose window already died mid-expose, is a no-op that
neither closes nor exits: the click never commits, so the grid simply
ignores it.

The vertical wheel steps the highlight Up / Down the same way the arrow
keys do (clamping at the grid edges); the horizontal wheel steps Left /
Right (the tags-overview twin). Unlike the switcher, the wheel never
commits or cancels.

While expose is up, the keyboard and the pointer's buttons are grabbed, so
a stray keystroke does not leak to a window behind the grid. On X11,
Enter and the final Esc finish on their matching physical key release.

Exiting with a focused thumbnail emits `monitor/bar` so occupancy
subscribers see the new `selected_id` without polling.

## Related surfaces

- The [window switcher](window-switcher.md) (`Alt+Tab`) is the
  hold-the-modifier MRU list — faster when you know the window is recent.
- The overview (`Alt+Ctrl+Tab`, `toggle_overview`) is the Compiz-style lit
  prism with labeled faces, documented in [cube effects](cube-effects.md).
  It skips panels and desktop windows, drops hidden faces on navigation,
  and leaves focus alone when the chosen window was hidden or moved away.
  The exposé grid labels its thumbnails the same way — titles above, one
  line each — so the two overview surfaces read alike.

## Where it lives

- `src/jwm/features/expose_compare.rs` keeps the first window fixed while
  the second steps through the current search.
- `src/jwm/features/expose_transfer.rs` validates each gesture and dispatches
  the same window move as Tags overview.
- `src/jwm/features/expose_search.rs` keeps the opening window identities,
  filters live metadata and handles query edits and confirmation releases.
- `src/backend/compositor_common/expose/search.rs` shares search-field
  geometry, materials and text across compositor renderers.
- `src/backend/wayland_nested/overview.rs` draws the grid, captions and
  live workspace previews in both nested hosts.
- `src/backend/compositor_common/expose/shelf.rs` shares the workspace
  geometry, display labels and transfer cues across X11 and Wayland.
- `src/jwm/features/expose_plan.rs` — the enter/exit/click/escape/close
  decisions as pure functions (keyboard and middle-click close included),
  unit-tested without a display.
- `src/backend/compositor_common/expose.rs` — the grid layout and the
  highlight movement (edge clamping included), shared by both compositors,
  so a cell is exactly where the click test thinks it is.

`jwm-tool health` prints compact `expose` for expose operators. Status
includes match and total counts without exposing the search text.
