# Window switcher (Alt+Tab)

`Alt+Tab` is a hold-the-modifier, most-recently-used window switcher. Hold
`Alt`, tap `Tab` to walk the list, let go of `Alt` to switch to the
highlighted window. One tap is the classic "go back": the highlight opens
on the *previous* window, and a quick tap that is already over by the time
the panel is up commits it immediately.
Releasing one of two keys mapped to `Alt` does not count as releasing
`Alt` while the other is still held.

> **Default keybinding change.** `Alt+Tab` / `Alt+Shift+Tab` used to run
> `loopview` (workspace cycling). They now run `window_switcher(±1)`, and
> workspace cycling moved to `Alt+Page_Up` / `Alt+Page_Down`. Touchpad
> swipe bindings are unaffected — `loopview` remains an ordinary bindable
> command. To put the old arrangement back, edit the two `Tab` entries in
> the `[[keys]]` tables of your [configuration](startup.md):
>
> ```toml
> [[keys]]
> modifier = ["Mod1"]
> key = "Tab"
> function = "loopview"
> argument = 1
>
> [[keys]]
> modifier = ["Mod1", "Shift"]
> key = "Tab"
> function = "loopview"
> argument = -1
> ```

## Windows of the current application

Hold **Super** and tap the **grave** key (the backtick on a US keyboard)
to open **App Windows**. Tap it again to advance, or add **Shift** to
go back. Release **Super** to switch. **Esc** cancels. For example, when
a browser sits between two editor windows in the recent list, one tap
takes you directly to the other editor. **Alt** plus **grave** still
returns to the previous layout.

The starting window and its peers must all qualify for the regular list.
The switcher groups them by X11 class or Wayland app ID, ignoring ASCII
case. When both lack a class it uses matching nonempty instance names.
With no focused window or no eligible peer, the shortcut leaves focus
alone. The snapshot keeps its scope until the gesture ends, including
when you use Tab, the wheel, or a custom switcher binding.

Existing custom key tables stay as configured. To add the defaults, use
these entries in the keyboard section of your configuration.

```toml
[[keybindings.keys]]
modifier = ["Mod4"]
key = "grave"
function = "application_switcher"
argument = 1

[[keybindings.keys]]
modifier = ["Mod4", "Shift"]
key = "grave"
function = "application_switcher"
argument = -1
```

With no modifier held, `jwm-tool msg application_switcher` immediately
switches to the previous window in this group. Use
`jwm-tool msg application_switcher --args '{"value":-1}'` to jump to the
oldest one. Both gestures report `window_switcher` to existing panel clients.

The nested `wayland-winit` and `wayland-x11` hosts do not draw a switcher
panel. Both shortcuts switch immediately on each press there. No invisible
panel takes the keyboard or pointer, and releasing the modifier does
not switch again.

## The list

Rows are the most-recently-used windows, the monitor in front of you
first — the same order the [launcher's window list](launcher.md) uses. A
row leads with the window's application icon, resolved from its class then
instance (via `StartupWMClass`) through the same cached resolver the launcher
uses. When available, the generic window glyph holds the spot until
the application icon appears. Without an icon font, the window title
remains readable on its own. The class follows when it adds information,
and a `screen N` marker identifies windows on other displays.

The keyboard switcher header shows the total window count. In either
keyboard switcher the first nine fully visible rows have shortcuts
`1` through `9`. Small panels can hide the numbers to leave more room
for titles. The shortcuts still work.

A window earns a row only on an unlocked monitor and when it meets the
following conditions.

- not [swallowed](../README.md) by its terminal;
- not shell chrome: a managed dock or panel (`_NET_WM_WINDOW_TYPE_DOCK`,
  such as polybar or tint2) or a desktop icon layer
  (`_NET_WM_WINDOW_TYPE_DESKTOP`) never gets a row, just as it gets no tile in
  the tags overview and no slot in the minimized Dock. Such a window sits on
  every tag at the tail of the MRU order, which is exactly where
  `Alt+Shift+Tab` starts, so committing would otherwise focus the bar;
- sticky, or on one of its monitor's active tags — a scratchpad parked on
  no tag drops out.

Minimized windows keep their rows: they interleave with the visible ones
in MRU order, carry a `[minimised]` marker, and picking one restores it —
through the same transition the launcher and the Dock use — before it is
focused. When the window behind the current one in MRU order is minimized,
a single tap of `Alt+Tab` therefore restores it; that is intended.

The list is a snapshot taken when the switcher opens. New windows wait
until the next gesture. Before focusing, closing or previewing a window,
JWM checks that the row still points to the same window and that it still
qualifies for the list. For example, if a window moves to an inactive tag
or a locked monitor, releasing the modifier cancels the switch. `Delete`,
`BackSpace` or middle-click on that stale row removes only the row and
leaves the window running. The remaining rows keep their MRU order.
A failed restore also cancels the switch.

## Keys while the panel is up

| Key | Action |
| --- | --- |
| `Tab` / `Shift+Tab`, `Up` / `Down`, `Left` / `Right` | move the highlight, wrapping around both ends |
| `Home` / `End` | jump to the newest / oldest row |
| `Page Up` / `Page Down` | step by one visible page without wrapping |
| `1`–`9` | highlight the window beside the matching number on the current page |
| `Return` | commit the highlighted window |
| `Delete` / `BackSpace` | close the highlighted window without leaving the gesture — the next-oldest window slides under the highlight; closing the last row ends the gesture |
| `Esc` | cancel |
| release `Alt` (or `Super`/`Ctrl`) | commit the highlighted window |
| release `Shift` | nothing — letting Shift go first in `Alt+Shift+Tab` must not end the gesture early |

To reach a window directly in either switcher, keep the modifier held and
press the number shown beside the window. For example, after `End`, press
`1` to select the first window on that page. The page stays in place so
you can pick another number before releasing the modifier, pressing
`Return`, or cancelling with `Esc`. A digit with no corresponding row
does nothing. The footer names the modifier to release, even for a
custom binding. When a custom switcher binding uses a digit chord,
the panel hides that shortcut and the chord keeps stepping through the
list. The other rows keep their numbers.

Delete and BackSpace close at most one window per physical press. Holding either
key cannot close successive rows through keyboard auto-repeat; release and press
again to close the next window. Tab and arrow keys still repeat for browsing.

Wrapping is deliberate here, and opposite to [expose's](expose.md) clamp:
the gesture is a loop through recent windows, not a position on a grid.

The keyboard is grabbed and *every* key is consumed while the switcher is
up, so nothing leaks to the window underneath. Re-triggering the binding
(or calling `window_switcher` over IPC) while it is open steps the list
instead of rebuilding it, and the switcher never stacks on top of another
modal panel.

## Pointer

The switcher takes the same button grab every other clickable panel takes,
so every press reaches the panel rather than the window its rows are drawn
over — which matters because the row a click lands on is drawn over exactly
that window. A left click on a row commits it; a left click anywhere else
cancels. A middle click on a row closes that window without leaving the
gesture — the pointer twin of `Delete` / `BackSpace`, and the same
point-who-closes shape expose uses — while a middle click on blank is
inert so it cannot throw the Alt+Tab away. A right click, and any other
non-wheel button, still cancels.

Vertical and horizontal wheel steps over the panel move the highlight,
wrapping around the ends even when the whole list fits on screen. A
precision touchpad scroll advances one row once it crosses the navigation
threshold. Its remaining motion leaves that choice in place for modifier
release. A scroll on the dimmed area outside the panel does nothing.

If another client already holds the pointer — a drag in flight, a menu's own
grab — the gesture is not spent on it: `Alt+Tab` is a keyboard gesture first,
so the panel opens keyboard-only and a click then behaves as it did before
the grab existed (on X11 the server may deliver it to the window under the
panel).

Committing a row emits `monitor/bar` so occupancy subscribers see the new
`selected_id` (and any restore-from-minimized count flips) without polling.

## Where it lives

`src/jwm/features/switcher.rs` handles eligibility, selection, row text
and commit validation. The switcher and launcher share the window row
format and the shortcut labels in
`src/backend/compositor_common/panel_text/picker.rs`.

`jwm-tool health` prints compact `selected` for window switcher operators.
