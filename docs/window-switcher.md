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
The placeholder `unknown` counts as missing in either field. Anonymous
windows stay separate even when their titles match.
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

The nested `wayland-winit` and `wayland-x11` hosts show the same keyboard
switcher panel. Pressing Tab while holding the modifier changes the
highlight. Focus changes when the modifier is released or a selection is
confirmed.

### Jump between windows of the highlighted app

While holding **Alt** in **Alt+Tab**, highlight any window and press the
**backtick** key to jump to the next window of that app. Hold **Shift** to
go back. For example, from a browser, tab to an editor and tap backtick
to cycle through its documents, even on other pages. **Tab** continues
through all windows from there. Release **Alt** to switch or press **Esc**
to cancel.

The jump skips unavailable windows and wraps in the original order. A
single window stays selected. The switcher outlines the position labels
of the highlighted app and its visible peers. If a custom switcher binding
owns the backtick chord, that binding keeps its action and the panel omits
the corresponding shortcut hint. Outside the panel, **Alt** plus backtick
keeps its existing layout action.

## Isolate the highlighted app

In **Alt+Tab**, hold **Alt**, highlight a window and press **F2** or click
**Only this app**. For example, from a browser you can highlight a text
editor and temporarily browse just its documents. The header shows the
application and window count. **Tab**, the wheel and numbered shortcuts
now stay within that application. Release **Alt** to switch or press
**Esc** to cancel.

Press **F2** again or choose **Show all** to restore the other windows in
their original recent order. You keep the highlighted window and any
search words. The app filter and text search work in either order.
**Ctrl+U** clears search words while keeping the app filter. When nothing
matches, use **Show all** to search across apps again.

The filter applies only to this gesture. It uses the same identity rules
as **App Windows**, and skips anonymous windows. The button shortens on
small screens and is hidden when space runs out. If **F2** with the held
modifier already steps the switcher, it keeps that binding and the button
omits the shortcut. **App Windows**, touchpad switching and Snap Assist
keep their existing scopes.

## Group windows by app

Hold **Alt** after **Alt+Tab** and press **F3** or click **Group apps**.
Each app gets one card in most-recent order. The highlighted window stays
selected, even if a different document from the same app appeared first.
Windows without a known app stay separate.

- **Tab**, the wheel and the numbered shortcuts browse apps.
- A badge such as **2 / 4** marks the second of four matching windows.
  Press **backtick** to change the window shown on that card, or add
  **Shift** to go back. Other cards stay in place.
- **F2** expands the highlighted app. Press it again to return to the
  grouped view. **F3** or **Windows** restores the full window list.
- Type to search every window, including the ones behind each card.
  Switching views preserves the search and the highlighted match.

Release **Alt** to focus the window shown on the highlighted card.
**Esc** cancels. Grouping lasts for this gesture. To close a window,
expand its app or return to the full list first. In grouped view middle
click does nothing and **Delete** only edits an active search.

On narrow screens the grouping button moves to the footer or hides when
space runs out. A custom switcher binding on **F3** takes precedence.
App Windows, Snap Assist and touchpad switching keep their existing views.

## Find a window while switching

Hold **Alt** after pressing **Alt+Tab** and start typing a title or app
name. Press `/` first to start with a number. For example,
type `editor notes` to find a document called *Notes* in *Editor*. Each
word can match a different part of the title, class, app ID or instance.
Matching ignores case. The same search works in **App Windows** while
you hold **Super**.

Type `"sales report" -draft` to keep the words together in one field
and skip drafts. Use `title:`, `class:` or `instance:` to check only
that field. For example, `class:editor -title:notes` excludes notes
from editor windows. Chinese forms work too, such as `标题：“工作报告” -草稿`.
Use `app:editor` or `应用：editor` to match class or instance together while
leaving document titles out of that condition. `-app:browser` excludes any
window whose class or instance contains “browser”. `application:` is an alias.
Start directly with a quote or minus sign. Until a quote is closed or
a missing field value is supplied, releasing the modifier cancels the
switch. If a window stops matching before you release the modifier,
focus stays put. Edit the query to refresh the results.

Use the [shared location and state filters](launcher.md#find-a-window-by-location-or-state)
to narrow the opening set. For example, type `screen:current is:floating`
or `屏幕：当前 状态：浮动` for floating windows on this screen.
`tag:2 -is:minimized` excludes minimized windows from workspace 2.
Full-width digits work too. Group counts and cycling within an application
follow the same conditions. If a highlighted window changes state and
stops matching, releasing the modifier keeps the original focus.

Type `-is:focused` or `－状态：聚焦` to skip the window you are working in.
For example, `class:editor -is:focused` finds your other editor windows.
`is:focused` matches only the window with input focus on the selected
screen. Moving the switcher highlight leaves this focus in place until
you confirm. Other screens may remember a selection but it will not
match. With no focused window, `is:focused` returns no results.

Use `is:focused,urgent` or `状态：聚焦、紧急` for the focused window and
any windows that need attention. The same filters work within the
existing lists in Exposé, the workspace overview and the launcher
(for example, `/-is:focused tag:current`).

Use `is:sameapp` or `状态：同应用` for the focused window and other
windows of its application. To keep only its peers, type
`is:sameapp -is:focused` or `状态：同应用 －状态：聚焦`. In the launcher,
try `/is:sameapp tag:other` to find that application's windows on
inactive workspaces. Each picker keeps its usual candidate set.

Matching follows **App Windows**. The full class or Wayland app ID wins,
ignoring surrounding whitespace and ASCII case. When both windows lack
a class, matching falls back to their instance names. Empty names and
`unknown` count as missing. An anonymous window matches only itself.
With no focused window, `is:sameapp` matches nothing and `-is:sameapp`
keeps all candidates. Moving the highlight leaves the reference window
unchanged. If focus changes externally and the highlighted result no
longer matches, select a new result before pressing Enter.

Use `is:multitag` or `状态：多工作区` to find windows assigned to two
or more workspaces. Try `tag:2 is:multitag` to find windows shared by
workspace 2 and at least one other workspace. Use `is:single` or
`状态：单工作区` for windows assigned to exactly one workspace. Both
filters count all configured memberships, including inactive workspaces.
Sticky windows match neither filter. Use `is:multitag,sticky` to include
them or `-is:multitag,sticky` to exclude both groups.

Use `tagcount:2` or `工作区数：２` for windows assigned to exactly two
workspaces. A window on 1 and 3 matches even when only 1 is active.
The workspace overview shows both copies. Add `tag:3` to show only
the copy on 3. Try `/tagcount:2 is:minimized` in the launcher.

| Search | Windows that match |
| --- | --- |
| `tagcount:2-4` or `标签数：２．．４` | Two to four configured workspaces, inclusive. |
| `tagcount:1,3-4` | One, three or four workspaces. |
| `tagcount:>=3` or `工作区数：≥３` | At least three workspaces. |
| `-tagcount:2` | Any other count, including sticky windows. |

Positive counts exclude sticky windows. Counts accept `=`, `<`, `<=`,
`>` and `>=` with bounds from 1 to 31. An incomplete condition like
`-tagcount:2-`, a reversed range or an impossible comparison like
`tagcount:>31` leaves no result to activate. To find the literal text
`tagcount:2` in a window title, type `"tagcount:2"`.

Use `is:fixed` or `状态：固定尺寸` to find fixed-size dialogs and tools.
Use `is:floating is:resizable` or `状态：浮动 状态：可调整大小` to find
floating windows without a fixed-size hint. The current window mode or
layout may still limit resizing.

Use `tag:=1,3` or `工作区：＝１、３` for an **exact set** of workspace
assignments. In the launcher, try `/tag:=1,3 is:minimized`. The equals sign
applies to the entire list. Compare these searches on the same windows.

| Search | Windows that match |
| --- | --- |
| `tag:1,3` | On workspace 1 or 3, including sticky windows. |
| `tag:1 tag:3` | On both, possibly on others too. Sticky windows also match. |
| `tag:=1,3` | Assigned to exactly 1 and 3, excluding sticky windows. |
| `-tag:=1,3` | Any other assignment, including sticky windows. |

Only configured assignments count. Numbers and inclusive ranges can
overlap or appear in any order. For example, `tag:=1-3,5` and
`标签：＝５、３、１－２` describe the same set. To add a relative test,
use a separate field like `tag:=1,3 tag:current`. A relative value inside
the exact list, a trailing comma or an unfinished range leaves no result
to activate, including with a leading minus sign.

Use `tag:focused` or `工作区：聚焦` to find windows sharing a workspace
with the focused window **on the same screen**. Try
`tag:focused -is:focused` or `工作区：聚焦 －状态：聚焦` to omit the
focused window itself. If it belongs to workspaces 1 and 2, a minimized
window on 2 and 3 also matches, even while only 1 is active. The workspace
overview shows that match on 2 alone. Each picker keeps its usual scope.

Sticky windows count on every configured workspace of their own screen.
A focused sticky window therefore includes all eligible windows on that
screen. Without focus, `tag:focused` matches nothing and `-tag:focused`
keeps the whole list. In the launcher, `/tag:focused,3` also includes
workspace 3 on any screen. Moving the highlight leaves the reference
window unchanged. Retagging the focused window updates the matches.

Use `tag:current is:minimized` or `工作区：当前 状态：最小化` to find
minimized windows on active workspaces. Each window uses the active
workspaces of **its own screen**. Add `screen:other` to find those windows
on another screen. A window on several workspaces counts as current if
any one is active. Sticky windows always count as current.

`tag:other` or `工作区：其他` finds windows with no active workspace on
their screen. Try `/tag:other` in the launcher or `tag:other` in the
workspace overview. Alt+Tab and Exposé already limit their opening lists
to active workspaces, so this filter alone leaves them empty. Use
`/tag:current,3-5` in the launcher to include active workspaces and
workspaces 3 through 5. `/-tag:current,3-5` excludes both groups.

To switch to either an urgent or a minimized window on this screen, type
`screen:current is:urgent,minimized` or `屏幕：当前 状态：紧急，最小化`.
Separate choices within `is:`, `screen:` or `tag:` with a comma and no
spaces. A minus sign excludes all listed choices. For example,
`-is:fullscreen,pip` skips both fullscreen and picture-in-picture windows.
Use `tag:1-3,5` to include workspaces 1 through 3 and workspace 5 within
the opening set. Releasing the modifier after a trailing comma, incomplete
range or invalid choice leaves focus where it was.

The header shows your query and the number of matches. On longer lists
the counter shows the visible range within the matches. The switcher keeps
your highlight if it still matches, otherwise it selects the most recent
match. Tab, page keys, backtick and the wheel browse just those results.
Clearing the search restores the recent order in the current scope. Newly
opened windows wait for the next gesture.

While searching, **BackSpace** and **Delete** edit the query, even when
it is already empty. Digits enter text. Hold **Ctrl** and press **U** to
clear the query or **W** to remove the last word. **Ctrl+F** also starts
search. These Ctrl shortcuts use an additional modifier, so a custom
switcher opened with Ctrl held can still type the letters. Custom
switcher bindings keep priority over text input.

Keep holding **Alt** and press **Ctrl+Z** to undo a search edit. **Ctrl+Y**
or **Ctrl+Shift+Z** redoes it. Typing, deleting a whole displayed character,
removing a word and clearing with **Ctrl+U** share the shell's undo history.
Quickly typed words and consecutive deletions form groups. A new edit after
undo discards the redo branch. Holding an undo or redo key performs one
revision until you release and press it again.

Undo changes the search words and keeps the app filter or grouped view you
chose. Results come from the current eligible members of the opening snapshot.
Closed windows and windows outside the eligible view stay unavailable, and
newly opened windows wait for the next gesture. Nothing is focused until you confirm or
release the opening modifier. The footer shows available history shortcuts
when there is room and omits a key assigned to a custom switcher binding.
If **Ctrl+Y** is assigned, it can show **Ctrl+Shift+Z** instead. A switcher
opened with Ctrl held keeps `z` and `y` as search letters.

The last 32 query revisions stay in memory only for this open switcher.
Closing it discards the history.

Release the opening modifier to switch, or press **Esc** to cancel.
With no matches, **Enter** keeps the search open for corrections and
releasing the modifier cancels without moving focus.

## Window cards

The keyboard switcher presents a horizontal page of window cards. The page
contains up to five cards, adapting to the output width, density and font.
A 740-pixel window normally fits three cards, while a narrow window or a
large font can use one. The header shows the total window count and, for
longer lists, the visible range, such as `6–10 / 14`. Home,
End and the page keys reach entries beyond the current page.

Cards keep the most-recently-used order, with the selected monitor first.
This matches the [launcher's window list](launcher.md). Each card shows a
live window preview when available, its title, application name and numbered
shortcut. Cards from another monitor include its screen number.
Applications with several windows show a position such as `2 / 5`
within that application's eligible windows. These positions describe the
existing MRU order. The App Windows shortcut limits the same presentation
to the current application.

Application icons use the launcher's cached resolver, checking class and
instance through `StartupWMClass`. A letter holds the icon's place while
it loads. Keyboard labels and fallback initials require no icon font.
The selected card has an accent border and a moving underline. Card bounds
and pointer targets stay fixed when the highlight changes.

An unreadable or unavailable preview keeps its card and metadata. A window
that no longer qualifies loses its old title, icon and pixels and becomes
an unavailable entry. Very small viewports use the ordinary list. Touchpad
switcher gestures retain their existing presentation and navigation.

A window qualifies when it belongs to an unlocked monitor, is sticky or on
an active tag, and has not been [swallowed](../README.md) by its terminal.
Managed docks, desktop layers and scratchpads parked on no tag are omitted.

Minimized windows interleave with visible ones in MRU order. A card shows
a Minimized badge and an application icon where available. Its window
stays minimized while browsing. Confirming it restores and focuses the
window through the same path used by the launcher and Dock. If the previous
MRU window is minimized, one tap of `Alt+Tab` restores it.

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
| `F2` in Alt+Tab | isolate the highlighted app or show all apps again |
| Backtick / Shift+Backtick in Alt+Tab | next / previous window of the highlighted app |
| `Home` / `End` | jump to the newest / oldest window |
| `Page Up` / `Page Down` | step by one visible page without wrapping |
| letter, `/` or `Ctrl+F` | filter by title or application |
| displayed digit | highlight the window beside that number on the current page |
| `Return` | commit the highlighted window |
| `Delete` / `BackSpace` | edit an active search, otherwise close the highlighted window and continue switching |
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

On X11, Enter and Esc finish on their physical key release so the
application beneath the panel receives no unmatched key-up. While a pointer
confirmation is held, releasing the modifier cannot commit another card.

Outside search, Delete and BackSpace close at most one window per physical
press. Press again to close the next window. Closing the last window ends
the gesture. Tab and arrow keys still repeat for browsing.

Wrapping is deliberate here, and opposite to [expose's](expose.md) clamp:
the gesture is a loop through recent windows, not a position on a grid.

The keyboard is grabbed and *every* key is consumed while the switcher is
up, so nothing leaks to the window underneath. Re-triggering the binding
(or calling `window_switcher` over IPC) while it is open steps the list
instead of rebuilding it, and the switcher never stacks on top of another
modal panel.

## Pointer

The switcher grabs pointer buttons while it is open. Press a card with the
left button and release on that same card to choose its window. The current
page stays in place through the press and release. Dragging away before
releasing cancels the gesture without changing focus. Clicking the blank
area or the dimmed desktop also cancels.

Middle-click a card to close that window and continue browsing. A middle
click on blank space does nothing. Right-click cancels. If another button
is pressed while a left-button decision is held, the first decision keeps
ownership. A right-click can cancel it, and releasing the first button
then ends the gesture safely.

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

`src/jwm/features/switcher.rs` handles eligibility, MRU selection,
application metadata and commit validation. The shared geometry and control
materials live in `src/backend/compositor_common/switcher_cards.rs`, with
static card labels in `panel_text/switcher.rs`. The compositors own texture
lifetime and live preview rendering. The ordinary list shares its row
format and shortcuts with the launcher.

`jwm-tool health` prints compact `selected` for window switcher operators.
