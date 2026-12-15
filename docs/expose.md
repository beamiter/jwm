# Expose

`Alt+E` (`toggle_expose`) spreads every window currently visible on its
monitor into a live thumbnail grid, macOS Mission Control style, so you can
point at the window you mean instead of cycling to it. Windows qualify when
they are on an active tag (or sticky), not minimized or hidden, and not
[swallowed](../README.md) by a terminal; with no candidates the key does
nothing. The key is a toggle — pressing it again exits without changing
focus.

Every thumbnail carries its window's title, centered just inside the
thumbnail's top edge and ellipsized to the cell width in the system-UI
font — the same text pipeline and typography as the tab strip's and cube
overview's titles. A window without a usable name simply shows no label.
Labels fade with the grid, are pure overlay (hit-testing ignores them), and
their textures rebuild per activation and are freed on rebuild and at
compositor teardown.

On the Wayland compositor the highlighted cell's label also brightens with
the hover ease: a pre-brightened copy of the title texture — the ink mixed
a pinned 0.35 toward white, alpha untouched — draws over the normal label
at the grid's opacity scaled by the hover progress, so the title eases
brighter on the same envelope the cell lift and ring ride. Hover and the
keyboard selection are one highlight, so both get it. The X11 compositor
keeps its ring-only hover, per the standing rule that X11's existing visual
features are eased, not expanded.

Expose needs the compositor; in a deliberately non-composited session the
key reports an error rather than faking the grid.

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
| `Return` / keypad `Enter` | focus the highlighted window and exit |
| `Delete` / `BackSpace` | close one highlighted window per physical press; the grid stays up if any remain |
| `Esc` | exit without changing focus |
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
highlight to the new tail. Closing the last cell ends the gesture through
the same exit `Esc` uses, focusing nothing. A highlight naming a window
that already died mid-expose cannot close another window. JWM remembers
the order and identity of the published cells and rechecks visibility
before every close or focus action. Confirming a stale cell exits without
changing focus. Middle-click closes a cell the same way.

## Pointer interaction

Hover and the keyboard selection are one highlight: moving the pointer
across the grid takes it over, and the arrow keys pick up from wherever it
is. Clicking a thumbnail focuses that window and exits; clicking empty
space exits without changing focus. A stale thumbnail cannot focus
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
a stray keystroke does not leak to a window behind the grid.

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

- `src/jwm/features/expose_plan.rs` — the enter/exit/click/escape/close
  decisions as pure functions (keyboard and middle-click close included),
  unit-tested without a display.
- `src/backend/compositor_common/expose.rs` — the grid layout and the
  highlight movement (edge clamping included), shared by both compositors,
  so a cell is exactly where the click test thinks it is.

`jwm-tool health` prints compact `expose` for expose operators.
