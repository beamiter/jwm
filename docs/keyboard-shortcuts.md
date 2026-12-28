# Find a keyboard shortcut

Press **Alt+Shift+/** to open the shortcut guide. Type an action such as
`clipboard` or `剪贴板` to find its keys. To look up a combination, type its
name, including the plus signs, into the search field. **Enter** leaves
the guide open. To use a shortcut, close the guide with **Esc** first.

| Try typing | What the guide looks for |
| --- | --- |
| `ctrl+alt+v` | A binding with exactly Ctrl, Alt and V in either modifier order |
| `alt record` | Recording actions with Alt, including combinations with other modifiers |
| `alt+1` | A binding for the first workspace if Alt is your workspace modifier |
| `super+` | Combinations that include Super |
| `swipe left` | Configured leftward swipes |
| `"screen recording" -key:print` | Screen recording shortcuts without the Print key |
| `action:recording -"screen recording"` | Recording actions other than starting or stopping a screen recording |
| `快捷键：Ctrl＋Alt＋V 操作：剪贴板` | The clipboard action bound to Ctrl+Alt+V |
| `show_keybindings` | The guide's own configured shortcut |

## Directional window focus

Press **Super+Left**, **Super+Right**, **Super+Up** or **Super+Down** to
focus a window on the current monitor. Each press moves once, even in
V-stack where the newly focused window moves to the center. At an edge
focus stays in place. **Alt+J/K** still cycles the window stack.

For horizontal movement JWM prefers windows that overlap the current
window vertically. For vertical movement it prefers horizontal overlap.
It then compares the distance between edges, using the visible portion
of each window on this monitor. Equally placed windows follow recent
focus order. Windows with identical centers are skipped. Use **Alt+J/K**
in monocle. In the scrolling layout, left and right move between columns,
and up and down select a window in the current column.

Older key lists gain the available Super arrow shortcuts in memory. A
configured shortcut or chord leader keeps its key. Binding
`focus_direction` yourself replaces the default group, so include each
direction you want. The following entry binds one direction.

```toml
[[keybindings.keys]]
modifier = ["Mod4"]
key = "Right"
function = "focus_direction"
argument = "right"
```

The command accepts `left`, `right`, `up` and `down` over IPC as well.

```sh
jwm-tool msg focus_direction --args '{"direction":"right"}'
```

## Exchange two tiles

Press **Super+Shift+Left**, **Super+Shift+Right**, **Super+Shift+Up** or
**Super+Shift+Down** to exchange the focused tile with a neighbour. Focus
stays on the window you moved. The action preserves Alt+Tab history, tag
membership and the current view. It leaves floating windows and other
monitors alone. A window visible on several tags shares its monitor's tile
order across those tags.

JWM uses the same directional search as Super+arrow, skipping floating
windows. There is no wrap at the edge. In scrolling, left and right
exchange the selected window with the remembered window in the next column.
Up and down exchange two rows within one column. Each column keeps its
width and number of windows. Use `scrolling_move_column` to move an entire
column.

The action has no effect on floating or fullscreen windows, or in the
Float, Monocle, Fullscreen and V-stack layouts. V-stack always places the
focused window in the center. Finish any active drag, picker or overview
before exchanging tiles.

The four directions use a separate `swap_direction` binding group.
Existing key lists gain only free combinations. A custom binding for this
action replaces the group without changing the focus shortcuts. For
example, the IPC equivalent of **Super+Shift+Down** is

```sh
jwm-tool msg swap_direction --args '{"direction":"down"}'
```

## Navigate between monitors

Press **Super+Ctrl+Left**, **Right**, **Up** or **Down** to focus a
neighbouring display. Hold **Shift** as well to send the selected window
there and keep keyboard focus on the original display. The window takes
the destination's active tags. Both displays keep their current views.
Sticky windows stay where they are.

The direction follows the live screen arrangement, including a display
above the main screen or to its left. A candidate must start beyond the
requested edge. JWM prefers screens that overlap the same row or column,
then the shortest gap. It skips locked screens and stops at the edge.
You can switch to or from an empty workspace. The existing `focusmon`
and `tagmon` commands still cycle through monitors in their configured order.

The IPC commands use the same four directions. For example, to send the
selected window to the screen above you and then focus that screen, run

```sh
jwm-tool msg send_monitor_direction --args '{"direction":"up"}'
jwm-tool msg focus_monitor_direction --args '{"direction":"up"}'
```

Custom keybindings and chord leaders take priority. Binding one of these
actions yourself replaces just its group of four default shortcuts.

## Browse shortcut groups

Click **Windows**, **Workspaces**, **Layouts**, **Apps**, **System** or
**Gestures** to browse a group. **Ctrl+Tab** moves to the next group and
**Ctrl+Shift+Tab** moves back. On compact displays, click the arrows beside
the current group. A custom panel or screenshot binding keeps its key.

Switching groups keeps the query and starts at the top of the results.
For example, type `ctrl+alt+v` in **Windows** and choose **Apps** to find
the default clipboard shortcut. Use **All** to search across groups.
**Ctrl+U** or the clear button removes the query and keeps the group.

**Workspaces** includes generated workspace numbers and monitor navigation.
**Layouts** contains tiling and sizing commands. **Apps** includes app
launchers, the clipboard and the calendar. **System** includes capture,
sound and session controls. Two-step shortcuts follow the action they run.
**Gestures** lists configured swipes, even those that switch windows or
workspaces. Try `swipe left` there. With the default gestures, three fingers
go to the previous workspace and four switch windows backward.

## Search and browse results

When space permits, the count above the search field shows matches
within the current group. A single word supports fuzzy search. With
several words, each must appear in the action, keys or search aliases.
For example, `audio recording` narrows the list to actions containing both
words.

Use `key:` (`按键：` or `快捷键：`) to search the keys or swipe label.
Use `action:` (`操作：` or `动作：`) to search the action label, configured
name or aliases. Put quotes around words that must appear together in one
field, as in `key:"swipe left"`. Prefix a term with `-` to leave out its
matches. For example, `操作：录屏 －按键：Print` leaves the default
**Alt+Ctrl+R** binding.

Quotes, exclusions and field filters use literal text or a key combination.
A single ordinary word still supports fuzzy search alongside these filters.
A missing field value, lone minus or unclosed quote gives no results until
you finish typing. Use `key:comma` to look for the comma key.

The guide uses the active configuration, including custom bindings,
fallbacks for older configurations, generated workspace keys, leader
sequences and swipe gestures. `Mod1` and `Alt` refer to the
same modifier. So do `Mod4`, `Super` and `Win`. For a two-step sequence,
search either combination or quote the whole sequence in order, for example
`key:"Win+X then Ctrl+S"`. Quote multiword key names inside a filter, as
in `key:“Ctrl+Volume up”`.

Use **Up** and **Down** to scroll a row, **Page Up** and **Page Down** for
a page, and **Home** and **End** for the first and last pages. The page
size follows the font and available height. On narrow screens the keys
appear below each action. Use **Ctrl+U** or the clear button to start
another search. Click outside the panel to close it.

The guide lists desktop bindings. For shortcuts inside a panel, see
[workspace search](tags-overview.md#find-a-workspace),
[launcher](launcher.md), [clipboard](clipboard.md) and
[appearance](ui-theme.md#appearance-settings).
