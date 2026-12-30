# Application launcher

`Alt+R` (`app_launcher`) opens the launcher. Type to filter, `Up`/`Down` (or
`Tab`/`Shift+Tab`) to move, `Page Up`/`Page Down` to move a screen at a time,
`Home`/`End` to jump, `Enter` to launch, and `Esc` — or `Alt+R` again — to
close. Direct Unicode keysyms are accepted, so an international keyboard can
search with the characters it produces.

On short displays and at larger font sizes the launcher shows fewer
results per page. `Page Up` and `Page Down` move by the number of rows
that fit.

On wider displays, the pane beside the results follows the keyboard
selection. It shows the app icon and localized description when available,
the workspace and display for a window, or details for a setting, work scene
or agent session. Hovering over another row leaves the selection in place.
Clicking inside the detail pane keeps the launcher open. Short or narrow
displays retain the full-width list.

Type `/` or `windows:` and move between windows with the arrow keys.
When a window title is a file path under `/` or `~/`, the result lists
the filename before the directory so that similar paths are easier to
tell apart. Search still matches the original title.

On X11 and Wayland the pane shows the selected window's live contents
when it belongs to an active workspace on an unlocked display. A minimized
window can show its last retained image without restoring it. Windows on
other workspaces and windows without a usable image keep their location
and title. Press `Enter` to focus the selection.

Use `Ctrl+1` through `Ctrl+9` to open a numbered result directly. Only
fully visible rows receive numbers as you scroll.
Keypad keys work when the keyboard layout reports a digit. An unused
number leaves the search unchanged. If a custom panel or screenshot
shortcut owns a digit, its label is omitted and the other results keep
their numbers.
Calculator results, commands typed with `>` and restore previews still
require explicit confirmation. Digits without Ctrl remain search text.

With an empty search, pinned applications come first. Within each group
the launcher sorts by launch history, then puts desktop entries ahead of
PATH commands at the same history score. Typing searches the complete
catalog, and `apps:` lists both sources.

Highlight a window result and press **Ctrl+C** to copy its full original
title, including a long document path shortened in the row. This closes the
launcher after a successful copy and leaves focus, workspaces and minimized
windows unchanged. It does not launch an application or change launch history.
Titles above the clipboard's 256 KiB text limit are unavailable for copying.

Selected text in the search field takes priority. **Ctrl+C** copies that
original text and keeps the field open for editing. With no selected text,
application rows, commands, calculations and restore previews keep their
existing controls. A changed window result is refreshed before copying, and
an unavailable window cannot supply a title. A failed clipboard write keeps
the launcher open. Custom panel and screenshot bindings for **Ctrl+C** keep
priority.

## Edit a search

Search and command input accept up to 256 Unicode code points. Press
`Backspace` once to remove a whole character, including a letter with
combining accents or an emoji made of several code points.

Searching for `Café` also finds a name written with an `e` and a separate
combining acute accent. The launcher compares equivalent Unicode forms
without changing the original name, file path or command arguments.
Wallpaper, music, video, notification and clipboard searches also recognize
these spellings.

| Key | Action |
| --- | --- |
| `Left` / `Right` | Move by one displayed character |
| `Ctrl+Left` / `Ctrl+Right` | Move by one word, using Unicode whitespace as the separator |
| `Ctrl+Home` / `Ctrl+End` | Jump to the start or end of the query. Plain `Home` and `End` still navigate results |
| Hold `Shift` while moving | Extend the selection. `Shift+Home` and `Shift+End` select to the start or end |
| `Backspace` / `Delete` | Remove the selection or the character before / after the caret |
| `Ctrl+Backspace` or `Ctrl+W` / `Ctrl+Delete` | Remove the previous / next word |
| `Ctrl+A` / `Ctrl+U` | Select or clear the whole query |

Click the field to select the whole query. Click again or hold `Ctrl`
while clicking to place the caret. Drag to select text or `Shift`+click
to extend a selection. Typing replaces the selection. Long queries scroll
to keep the caret in view. Click the × to clear the field and keep typing.

`Ctrl+Z` undoes a search edit and
`Ctrl+Shift+Z` or `Ctrl+Y` redoes it. Quickly typed words and consecutive
deletions form groups. Undo also restores the caret or a selected range
after a replacement, a clear or a filter change. The panel keeps up to
32 changes in memory until you leave it. Restoring a query refreshes its
results. Press `Enter` to act on the displayed choice.

Keybinding help, Appearance, wallpaper, music, video, Shell Hub and
notification searches share these editing controls. In clipboard history
`Ctrl+A` [marks matching text copies](clipboard.md#combine-text-copies)
and `Ctrl+Delete` still asks to clear history. At the end of a query,
`Delete` retains its clipboard and notification actions. Horizontal keys
that navigate panels or adjust a preview keep their existing actions.
Configured panel shortcuts retain priority.

## Search scopes

Choose **All**, **Apps**, **Windows**, **Settings**, **Scenes**, **Sessions** or **Pinned**
above the search field. Press `Ctrl+Tab` to move forward and `Ctrl+Shift+Tab`
to move back. Regular `Tab` still moves between results. For example, type
`Firefox` and choose **Windows** to switch to an existing browser window.
Choose **Apps** to look for the application instead. Switching scopes keeps
the words you typed, updates the editable prefix and returns to the first
result. Press `Enter` to activate it.

On narrow screens the arrows beside the current scope cycle through the same
choices. If even that control won't fit, the keyboard shortcuts still work.
You can change scopes with an empty result list. A switch that would exceed
the 256-character input limit leaves your query intact. Commands, calculations
and the separate restore picker keep their own controls.

| Query | Results |
| --- | --- |
| `apps: studio visual` or `应用：studio visual` | Applications only, even if the first word names an executable |
| `apps: is:desktop -is:pinned name:studio` or `应用：状态：桌面 －状态：收藏 名称：studio` | Unpinned desktop applications with studio in the displayed name |
| `pinned: studio`, `favorites: studio`, `收藏：studio` or `固定：studio` | Pinned applications matching studio |
| `/github firefox`, `windows: github firefox` or `窗口：github firefox` | Open windows matching both terms |
| `/class:firefox title:项目` or `窗口：类名：Firefox 标题：项目` | Firefox windows with 项目 in the title |
| `/"build report" -draft` or `窗口：“构建 报告” -草稿` | Windows containing the phrase and no occurrence of the excluded word |
| `/screen:other tag:3 is:minimized` or `窗口：屏幕：其他 工作区：3 状态：最小化` | Minimized windows on workspace 3 that would open on another screen |
| `/tag:1,3 is:urgent,minimized` or `窗口：工作区：１、３ 状态：紧急，最小化` | Urgent or minimized windows on workspace 1 or 3 |
| `/tagcount:2` or `窗口：工作区数：２` | Windows assigned to exactly two workspaces, regardless of their numbers |
| `settings: dnd` or `设置：勿扰` | Do Not Disturb in Control Center |
| `settings: brightness` or `设置：亮度` | Display brightness, when available |
| `settings: bar size` or `设置：状态栏大小` | Status bar size on all screens |
| `settings: remote desktop` or `设置：远控` | Shell Hub controls |
| `settings: motion` or `设置：字体 18` | [Appearance](ui-theme.md#appearance-settings) with the filter already applied |
| `sessions: project` or `会话：project` | Registered agent sessions |
| `scenes: work` or `场景：work` | Saved work scenes |
| `5 km to mi` or `5公里转英里` | Convert a quantity and copy the number with Enter |
| `base: 255 to hex` or `进制：２５５转十六进制` | [Convert an integer](#convert-an-integer) and copy `0xFF` with Enter |
| `contrast: #172554 on #DBEAFE` or `对比度：#777 #fff` | Preview [text contrast](#color-contrast) and copy the ratio with Enter |
| `time: 09:00 New York to Paris, Tokyo` or `时间：北京、伦敦、纽约` | Compare cities in the [meeting planner](#meeting-planner) and copy all local times |
| `date: today + 2w` or `日期：今天加2周` | Find a [calendar date](#calendar-dates) and copy it with Enter |
| `> xterm` | Run a program directly |

English prefixes ignore case. Both `:` and `：` work after any named
prefix. A search scope on its own lists that provider. Searches return up to
128 rows. In **All**, sessions, scenes, windows and applications compete for
the same 128 places. A whole name or field ranks above a prefix, followed by
a match elsewhere in the field. For text with several words, the full phrase
beats matching all words in any order, followed by fuzzy letter matches.
Each word can come from a different field on the same result.
For example, a translated keyword and the original application name can
both contribute. A single word must match within one field. For example,
if an app named `Fox` runs `browser`, `apps: fox browser` finds it, while
`apps: fxbr` only finds entries with those letters in order in one name,
command or alias. Window titles, classes and instances are also searched
separately.

### Filter applications

Choose **Apps** or **Pinned** to narrow the catalog. For example, enter
`apps: is:desktop name:"Visual Studio" -beta` to skip PATH commands and
beta builds. Use `pinned: alias:photo` to find pinned apps that list
photo as a keyword or alternate name.

| Filter | What it checks |
| --- | --- |
| `name:` / `名称：` | The visible, localized name |
| `alias:` / `别名：` / `关键词：` | One alternate name, generic name or keyword from a desktop file |
| `is:desktop` / `状态：桌面` | An application discovered from a desktop file |
| `is:path` / `状态：命令` | An executable discovered on PATH |
| `is:pinned` / `状态：收藏` | A pinned application |
| `is:unpinned` / `状态：未收藏` | An application you have not pinned |

All conditions must match. Use `-` or `－` to exclude one. Named text
fields and quoted phrases require a consecutive, case-insensitive match.
A phrase without a field can match the display name, command or one alias.
Quote a complete term to find literal text such as `"-beta"` or `"is:path"`.
The remaining words keep their usual ranking. **Pinned** keeps manual order.

An incomplete filter clears the results until you finish typing. If you
pin a result under `apps: is:unpinned`, use an arrow key to select another
application before pressing Enter. **All** keeps its usual free-text and
command handling.

### Pin an application

Highlight an application and press `Ctrl+P`, or right-click its row.
A star marks the pin. The launcher stays open and the highlight follows
the application as it moves. Repeat the action to unpin it. Configured
panel and screenshot shortcuts keep priority over `Ctrl+P`.

From **All**, press `Ctrl+Shift+Tab` to jump to **Pinned**. Type to narrow
the list. New pins appear at the top. Unpinning here clears the highlight
so an immediate `Enter` cannot launch a different application. Use an arrow
key to choose another row. Windows, commands and other results have no
pin action.

### Arrange pinned applications

In **Pinned**, highlight an application and press **Ctrl+Up** or
**Ctrl+Down**, or click **Move up** or **Move down**. The highlight
follows the application. Moving stops at the top or bottom of the list.
Custom panel and screenshot bindings keep priority.

Search within **Pinned** to swap two matching applications without moving
the ones between them. For example, if the order is Music Studio, Calendar,
Music Player, type `music` and move Music Studio down. Clear the search
text after `pinned:` to see Music Player, Calendar, Music Studio.
**All** and **Apps** continue to rank results by relevance, pin
membership and launch history.

The launcher saves up to 500 pins in `$XDG_DATA_HOME/jwm/launcher-pins`
(usually `~/.local/share/jwm/launcher-pins`). It stores desktop IDs or
program names in your chosen order, separately from launch history. Older
pin files open in their existing line order. A pin appears only while its
application is in the catalog. If saving fails, the list stays as it was.

### Find a control

Choose **Settings** and type a control name. Results use the controls
available in Control Center. The preview shows the current value where
available and explains which keys to use after opening the control.
For example, search for `settings: bar size` and press `Enter` to highlight
**Bar size** in Control Center. Use `Left` or `Right` there to resize the bar.

Opening a control by click, `Enter` or `Ctrl+1` through `Ctrl+9` leaves
its value unchanged. Press `Esc` in Control Center to return to your
search and selection. If a device disappears, choose another result before
activating it.

## Pointer

With a pointer, hover previews the row that a click will use, left-click or
middle-click opens it (the same Enter path), the vertical or horizontal wheel
browses the result list, and clicking outside the card closes the launcher. Keyboard selection
stays where it was until a click commits, so moving the pointer across a
windowed result list does not make the list jump. Middle-click does not
close a window row the way the window switcher or expose do — use those
surfaces (or the tab strip) to close.

## Application catalog

Applications come from the desktop entries in `$XDG_DATA_HOME/applications` and
`$XDG_DATA_DIRS`, plus every executable on `PATH` that no desktop entry already
named. Entries marked `Hidden=true` or `NoDisplay=true` are left out, because
their author asked for that.

The launcher chooses a translated desktop name using the first nonempty
`LC_ALL`, `LC_MESSAGES` or `LANG`. For example, `zh_CN.UTF-8` tries
`Name[zh_CN]`, then `Name[zh]`, then `Name`. The displayed name also supplies
`%c` and the alphabetical sort key. The original name remains searchable
and continues to identify launch history. When a file supplies a blank
`Name=`, its desktop ID supplies the history key and the fallback label.
A matching translation still takes precedence. Localized names, generic names
and keywords share a limit of 64 search aliases per entry, with priority
for the current locale.

Data directories must be absolute. An unset, empty or relative `XDG_DATA_HOME`
falls back to an absolute home directory's `.local/share`; without one, only
system directories are scanned. An unset or empty `XDG_DATA_DIRS` uses
`/usr/local/share:/usr/share`. Relative entries are ignored, and duplicate roots
are scanned once so they cannot spend the catalog's budget repeatedly.

Higher-priority directories override lower-priority entries by desktop file
ID, including deletion stubs with only `Hidden=true`. Renaming an override's
display name does not bring the old system entry back. IDs use the path
relative to `applications`, with `/` replaced by `-`, following the
[desktop entry specification](https://specifications.freedesktop.org/desktop-entry/latest/file-naming.html).

`Exec` is decoded the way the specification layers it: string escapes
(`\s`, `\n`, `\t`, `\r`, `\\`) first, then quoting, so Wine shortcuts written as
`C:\\\\windows` and `Start\\ Menu` launch. Inside double quotes only `\"`,
`` \` ``, `\$` and `\\` are escapes; single quotes are literal.

`Exec` expands `%%` to a literal percent sign, `%c` to the selected application
name, `%k` to the desktop file path, and a standalone `%i` to `--icon` plus
the entry's icon. Inserted values stay within their argument and are expanded
once. File/URL fields are removed when launching without files or URLs;
unknown fields and embedded multi-argument fields are rejected, following the
[Exec field rules](https://specifications.freedesktop.org/desktop-entry/latest/exec-variables.html).

An invalid command or empty executable name is omitted without suppressing a
different desktop entry with the same display name. It still overrides a
lower-priority entry with the same desktop file ID. Explicit empty arguments
after a valid executable are preserved.

Rows show the application's icon beside its name: icons come from the
entry's `Icon=` key, resolved through the icon theme by the same cached
resolver the status bars use, and decode on a worker thread. When no explicit
icon theme is configured, a miss in `hicolor` and the pixmaps directories also
checks for an exact-size Adwaita or Yaru PNG. Unresolved icons leave the text
visible, and an in-flight decode can finish without moving the text. A window row leads with the generic window glyph until its icon
is on screen; the glyph disappears in the same frame the real icon draws —
the two never sit side by side — and a row whose icon is still decoding or
resolves to nothing keeps the glyph, so there is never an empty hole.

Directory and `PATH` discovery runs on a worker rather than the compositor
event loop. The first opening appears immediately with an indexing row; later
openings reuse an immutable catalog. A five-minute stale catalog stays usable
while its replacement is built, so installing an application never turns the
next launcher key press into a filesystem pause.

When the catalog or agent sessions refresh, the highlighted row follows
its identity. If it disappears, Enter stays inactive until you navigate,
click a result or edit the query. Installing a program during a search
cannot turn an already highlighted window into a command.

## The list is ordered by what you actually run

Launches are remembered, and the ranking is *frecency*: how often, weighted by
how recently.

- **What you typed decides first.** For equal matches, sessions come first,
  then scenes, open windows in recent-focus order and applications. Pins
  and history break ties between equally good application matches. A close
  match still outranks a weaker match even when the latter is pinned.
- **With an empty query**, the most frequently and recently used pinned
  application sits one `Enter` away. Without pins, history leads.
- Recency is bucketed — this hour, today, this week, this month, older — rather
  than decayed continuously. When a row moves, the reason should be something
  you can state, and "I used it today" is easier to reason about than a
  half-life.
- Launch counts stop counting past 50. Otherwise an editor opened ten thousand
  times would sit at the top for months after you stopped using it.

The history lives in `$XDG_DATA_HOME/jwm/launcher-usage` (usually
`~/.local/share/jwm/launcher-usage`), one `count last_used name` per line. It is
written on each launch rather than on exit, so an abrupt end to the session does
not lose it, and it is capped at 500 entries — the least useful go first.
An unset, empty, or relative `XDG_DATA_HOME` uses `~/.local/share` instead.
If neither an absolute data directory nor an absolute home directory is
available, history stays in memory for the session; it is never saved in the
working directory or a shared `/tmp/jwm` directory.
Deleting the history file clears usage scores and leaves pins intact. The
launcher skips corrupt lines.
Application identifiers containing control characters are not recorded, so an
embedded newline cannot inject additional entries into the history format.

Usage saves atomically replace the history with a private file. An occupied
temporary name is skipped without removing another writer's file; after 128
occupied candidates, the save fails and leaves the previous history intact.
A directory-sync error after replacement does not clean up a temporary name
another writer could have reused.

## Arithmetic

Press `Alt+R` and type an expression such as `1920*0.6` to see the answer
`1152`. Combine operators, functions and units in the same query.

| Query | Result |
| --- | --- |
| `sqrt(3^2 + 4^2)` | 5 |
| `＝立方根（−２７）` | −3 |
| `abs(-5) + round(2.5)` | 8 |
| `ceil(120 / 7)` | 18 |
| `floor(-1.2)` | −2 |
| `2 * pi * 5` | 31.4159265359 |
| `平方根（８１）米转厘米` | 900 cm |
| `max(2^3, min(10, 6), -2)` | 8 |
| `sum(2, 3*4, 5)` | 19 |
| `平均（１０，２０，３０）分钟转秒` | 1200 s |

Use `min` (最小值), `max` (最大值), `sum` (求和) or `avg` (平均值) with
two or more expressions. Separate arguments with a comma or a full-width
comma. Use a decimal point for fractions. Put a shared unit after the
closing parenthesis, as in `avg(10,20,30) min to s`. Here `min` means
minutes. To find the shortest duration, use `min(10,20,30) min to s`.

The following functions take one argument. English names ignore case. Both
`sqrt` (平方根, √) and `cbrt` (立方根, ∛) accept expressions. Only the
cube root accepts negative arguments. `abs` (绝对值) returns the absolute
value. `ceil` (向上取整) rounds toward positive infinity and `floor`
(向下取整) toward negative infinity. `round` (四舍五入) rounds to the
nearest integer, with ties away from zero.

Use `pi`, `π` or `圆周率` in expressions. Include a multiplication sign in
`2*pi`. To copy the constant itself, type `=pi`. A plain `pi` still
searches for applications.

`Enter` copies the result to the clipboard (and to the [clipboard
history](clipboard.md)). `+ - * / % ^` work (`x` also multiplies), with
parentheses, unary minus, and the usual precedence; `^` associates to the
right, so `2^3^2` is 512.
Powers bind before unary signs: `-2^2` is -4, `(-2)^2` is 4, and `2^-2` is
0.25. Non-finite intermediate results are rejected even when a later operation
could hide them. Nonzero answers below `1e-10` use scientific notation rather
than rounding to a displayed zero. Scientific operands such as `1e-11*2`
and `1.5E+3/2` are accepted, so a formatted result can be reused in another
calculation. An exponent sign alone does not make a bare number an expression.

When space permits, the launcher shows the answer on the left and the
steps in evaluation order on the right. For `(84+36)*1.25-8`, the pane
shows how 120 becomes 150 and then 142. Longer calculations keep the
first two steps and the final step, with a count of omitted steps.
A step marked `≈` uses a shortened decimal. Calculations use the full
floating-point value. For example, in `floor(0.29*100)` the product is
`28.999999999999996`. The final step shows those digits to explain why
rounding down gives 28.

Click the answer or press `Enter` to copy it. The steps are read-only.

Calculator expressions are limited to 256 characters, including parentheses
and operators, to bound recursive parsing work.

Bare numbers such as `42` remain searches. Queries like
`gtk+`, `c++` and `re-search` also stay searches. Start with `=` or
`＝` to keep the calculator open while editing. With this prefix an
incomplete or invalid calculation, including division by zero, shows a
hint and disables activation. Clear with `Ctrl+U` to search again.

### Percentages and discounts

Type `15% of 240` to find the discount amount, or `15% off 240` to find
the price after the discount. Press `Enter` to copy the number.

| Query | Result | Meaning |
| --- | --- | --- |
| `15% of 240` | 36 | The part corresponding to 15 percent |
| `15% off (200+40)` | 204 | The amount left after a 15 percent discount |
| `25% of 2 h to min` | 30 min | A quarter of two hours |
| `pct(30,200)` | 15 | What percentage of 200 is 30? |
| `change(100,80)` | -20 | The percentage change from 100 to 80 |
| `adjust(240,15)` | 276 | A 15 percent increase |
| `调整（２４０，－１５）` | 204 | A 15 percent decrease |

`pct(part,whole)` (占比) requires a nonzero whole. `change(before,after)`
(变化率) requires a positive starting value. Both return a number you can
reuse as a rate in `adjust(base,rate)` (调整).

`% of` and `% off` have the same precedence as multiplication and evaluate
from left to right. Put a space or opening parenthesis after the word.
Discounts range from 0 to 100 percent. A bare `%` still calculates the
remainder, so `7%4` gives 3. While editing `=15%`, finish the expression
before pressing `Enter`. If the rate or starting value is invalid, the
calculator gives a hint. For example, `=change(0,25)` asks for a positive
starting value.

## Convert an integer

Open **Alt+R** and enter `base: 0xFF to dec`. Press **Enter** or click
the result to copy `255`. On wide panels the other three representations
appear alongside the result. A long binary result can span two lines.
The clipboard receives one continuous number, including its sign and prefix.

| Query | Text copied with Enter |
| --- | --- |
| `base: 0o755 to decimal` | `493` |
| `base: 0b1111_0000 -> 16` | `0xF0` |
| `base: 9_007_199_254_740_993 → hex` | `0x20000000000001` |
| `进制：－５转二进制` | `-0b101` |
| `进制：０ｘＦＦ转八进制` | `0o377` |

Start with `base:` or `进制：`. An input without a prefix is decimal,
even with a leading zero. Use `0b` for binary, `0o` for octal or `0x`
for hexadecimal. Put an optional `+` or `-` before the prefix. A single
underscore can separate adjacent digits.

Use spaces around `to`. The separators `->`, `→` and `转` also work
without spaces. Choose a target by name, abbreviation (`bin`, `oct`,
`dec` or `hex`), number (`2`, `8`, `10` or `16`) or Chinese
name (`二进制`, `八进制`, `十进制` or `十六进制`). Conversion is exact
for magnitudes through `18446744073709551615` (64 bits). Negative zero
loses its sign. A larger number, incomplete input or invalid digit
leaves the launcher open and the clipboard unchanged.

## Color contrast

Open **Alt+R** and type `contrast: #172554 on #DBEAFE`. The first color is
the text and the second is its background. Press **Enter** or click the
answer to copy `12.04:1`. Wider panels also show a sample in the two colors,
their resolved HEX values and four WCAG 2.2 text contrast checks.

| Query | Ratio | Highest level for normal and large text |
| --- | --- | --- |
| `contrast: #000 #fff` | 21.00:1 | AAA for both |
| `contrast: rgb(118, 118, 118) on #fff` | 4.54:1 | AA normal, AAA large |
| `对比度：＃７７７ ＃ｆｆｆ` | 4.48:1 | Large text only, AA |

The colors use the [clipboard color formats](clipboard.md#copy-a-color-in-another-format).
Separate them with spaces or `on`. A transparent foreground is composited
onto the opaque background in 8-bit sRGB. Incomplete inputs and transparent
backgrounds show a hint and leave the clipboard untouched.

Normal text needs 4.5:1 for AA and 7:1 for AAA. Large text (at least
18 pt regular or 14 pt bold) needs 3:1 for AA and 4.5:1 for AAA. The
checks use the unrounded ratio. A result just below a cutoff can read
`<4.50:1` to avoid displaying a passing value. This checks one pair of
colors locally. It does not assess the rest of a page or application.

### Find a passing text color

Keep the background fixed and add `to AA`, `to AAA`, `to AA large` or
`to AAA large`. **Enter** copies the suggested opaque HEX color. Omit the
target to copy the ratio as usual.

| Query | Text copied with Enter |
| --- | --- |
| `contrast: #777 on #fff to AA` | `#767676` (4.48:1 becomes 4.54:1) |
| `对比度：＃７７７ ＃ｆｆｆ调至ＡＡＡ` | `#595959` |
| `contrast: #777 on #fff to AA large` | `#777777` (already passes) |
| `contrast: #000 on #000 to AA` | `#757575` |

Start from the text color as it appears on the background. If it needs
adjusting, JWM checks two paths in 8-bit sRGB, one towards black and one
towards white. On each path it finds the first passing color in 255 steps.
Of those candidates it chooses the smaller RGB distance, preferring the
darker one on a tie. It does not search the entire color space.

If neither black nor white can meet the target, as in
`contrast: #777 on #777 to AAA`, the launcher suggests changing the
background and leaves the clipboard untouched.

## World clock

Open `Alt+R` and type `time: Tokyo` to see the time there now. To schedule
a call, enter a date, a time, the starting city and a destination.
Click the answer or press `Enter` to copy the destination date, time and
UTC offset. The clock takes a snapshot on each edit, so the minute you
copy always matches the card. Add a space to refresh a current-time query.

| Query | Text copied with Enter |
| --- | --- |
| `time: 2026-07-14 17:30 San Francisco to Tokyo` | `2026-07-15 09:30 +09:00` |
| `time: 2026-07-14 5:30 PM San Francisco to Tokyo` | `2026-07-15 09:30 +09:00` |
| `时间：２０２６－０７－１４ 下午５：３０ 北京到东京` | `2026-07-14 18:30 +09:00` |
| `time: 2026-07-14 midnight Tokyo to UTC` | `2026-07-13 15:00 +00:00` |
| `time: 2026-07-14 09:00 Europe/London to Shanghai` | `2026-07-14 16:00 +08:00` |
| `时间：２０２４－０２－２９ ２３：４５ 北京到东京` | `2024-03-01 00:45 +09:00` |
| `time: 2024-12-31 19:00 UTC to UTC+05:45` | `2025-01-01 00:45 +05:45` |

Use a 24-hour time such as `17:30` or an hour from 1 to 12 with `am` or
`pm`. Try `5pm`, `5 PM` or `5:30pm`. For Chinese, put `上午` or `下午` first,
as in `上午 9:15` or `下午5点`. Whole hours also accept `下午5` or `下午5时`.
Leave a space before the starting city. A bare hour such as `5` or
unfinished minutes such as `5:3pm` leave the clipboard unchanged.

`12am`, `midnight` and `午夜` mean 00:00 at the start of the chosen day.
`12pm`, `noon`, `中午` and `正午` mean 12:00. Results use the 24-hour clock.

Omit the date for today in the starting city, or use `today`, `tomorrow`
or `yesterday` (`今天`, `明天`, `昨天`). Try `时间：明天 09:00 北京到纽约`.
You can also use a [weekday or ISO week date](#calendar-dates).
For example, `time: next Fri 5pm London to Tokyo` uses Friday of the
next Monday–Sunday week in London. Try `时间：下周五 下午５点 伦敦到东京`
or `time: 2026-W29-2 5:30pm Beijing to Tokyo`. A scheduled meeting
takes one date expression before the time. It can include shifts and a
[period boundary](#find-period-boundaries).

Use `to`, `->`, `→`, `到` or `至` between places. Without a time,
`time: London to Sydney` compares the two cities at the current instant.

Use a region and city such as `America/New_York`, a unique city such as
`New York`, or an explicit UTC offset up to ±14:00. English zone names
ignore case. The clock also understands common aliases such as `Beijing`,
`NYC`, `旧金山`, `香港` and `伦敦`. JWM uses the time zone data bundled
with `chrono-tz` and works offline for years 1970–2099. Changes in local
law after the bundled database was released may affect future times.

When the starting clock skips or repeats a time during a daylight saving
transition, the launcher shows a hint and leaves the clipboard unchanged.
For a repeated hour, give the offset you mean. For example, New York's
`2025-11-02 01:30` occurs at both `UTC-04:00` and `UTC-05:00`.

### Meeting planner

To compare the current time in several cities, type `time: Tokyo, London, Beijing`.
To plan a meeting, add the date, time and starting city before `to`. Try
`time: 2026-07-14 5:30pm San Francisco to Tokyo, London, Beijing`
or `时间：2026-07-14 下午5:30 旧金山到东京、伦敦，北京`.

The first city sets the meeting time. Wide panels show each destination's
date relative to the starting city and mark local time on a 24-hour
scale. Larger dots highlight the hours from 09:00 up to 18:00. Compact
panels show local dates or day changes such as `+1d` for the next day.

Press **Left** or **Right** to try a time 15 minutes earlier or later.
Hold **Shift** with either arrow to move by one hour. **Home** restores
the original plan, including the original instant for a current-time query.
The buttons below the cities also step by 15 minutes or reset the plan.

To reschedule at the same local time in the first city, press **Page Up**
or **Page Down** to go back or forward one day. Add **Shift** to move by
one week. For example, start at `time: 2026-03-07 09:00 New York to London, Tokyo`
and press **Page Down**. New York stays at 09:00 on March 8. London moves
from 14:00 to 13:00 and Tokyo from 23:00 to 22:00. The heading shows
`+23 h` because New York has entered daylight saving time.

If the new local time is skipped or occurs twice, the planner keeps the
previous meeting and shows **Plan unchanged**. This also happens if
any city would leave the supported date range. **Enter** copies the
unchanged plan. Use the arrow keys to choose a different time or **Home**
to reset.

The heading shows how far you moved. Each city follows its own daylight
saving rules. For example, starting at `time: 2026-03-08 01:45 New York to London, Mumbai`,
one step forward shows 03:00 in New York as its clocks spring ahead.
The query stays unchanged. Editing it starts a new plan. A custom panel
shortcut takes precedence over the corresponding adjustment key.

Click the result or press **Enter** to copy the displayed plan in query
order. The San Francisco example above copies these four lines.

```text
San Francisco 2026-07-14 17:30 -07:00
Tokyo 2026-07-15 09:30 +09:00
London 2026-07-15 01:30 +01:00
Beijing 2026-07-15 08:30 +08:00
```

Compare up to six places including the starting city. A trailing comma,
unrecognized place or ambiguous starting time leaves the clipboard
untouched. A single destination after `to` keeps the world clock's
one-line result.

## Calendar dates

In `Alt+R`, start with `date:` or `日期：` to look up a weekday, shift a
date or count the days between two dates. Use `today`, `tomorrow` or
`yesterday` (`今天`, `明天`, `昨天`) for local dates, or enter a date as
`YYYY-MM-DD`. Without the prefix, `2026-09-01` is still subtraction.

| Query | Text copied with Enter |
| --- | --- |
| `date: 2024-060` | `2024-02-29` |
| `日期：２０２４－０６０加１天` | `2024-03-01` |
| `date: 2024-366 to 2025-001` | `1` |
| `time: 2024-060 5pm London to Tokyo` | `2024-03-01 02:00 +09:00` |
| `date: 2020-W53-5` | `2021-01-01` |
| `日期：本周一到下周五` | `11` |
| `date: this Mon to next Fri -1wd` | `10` |
| `date: 2024-01-31 +1mo +1wd` | `2024-03-01` |
| `日期：２０２４－０１－３１加１个季度` | `2024-04-30` |
| `date: 2026-09-01 + 2 weeks` | `2026-09-15` |
| `日期：２０２４－０３－０７减１个星期` | `2024-02-29` |
| `日期：２０２４－０３－０１减１天` | `2024-02-29` |
| `date: 2024-01-31 + 1 month` | `2024-02-29` |
| `日期：２０２４－０２－２９减１年` | `2023-02-28` |
| `date: 2024-03-01 + 1 weekday` | `2024-03-04` |
| `日期：２０２４－０３－０３减１个工作日` | `2024-03-01` |
| `date: 2026-09-01 to 2026-10-01` | `30` |
| `日期：明天到今天` | `-1` |

Use `last`, `this` or `next` with a full weekday name or a three-letter
abbreviation, as in `last Saturday` or `this Wed`. Weeks start on Monday.
On Tuesday, `this Fri` is three days away and `next Fri` is ten days away.
In Chinese, try `上周六`, `本周三`, `下星期五` or `周日`. Without a prefix,
`周日` means Sunday of this week.

For the day of the year, use an ISO ordinal date (`YYYY-DDD`). Enter
exactly three digits after the hyphen. January 1 is `001`, and December 31
is `365` in a common year or `366` in a leap year. You can use this
format on either side of a range or as the starting date for a
[meeting](#meeting-planner). For example, `2023-060` means March 1
and `2024-060` means February 29. Keep the `date:` or `日期：` prefix
when looking up a date. On its own, `2024-060` computes `1964`.

For an ISO week date, use `YYYY-Www-D` with a two-digit week number and
a weekday from 1 (Monday) through 7 (Sunday). The week year can differ
from the calendar year, as in the [calendar's week view](calendar.md#select-a-whole-week).
An invalid week number shows a hint and disables copying.

For each shift, enter `+` or `-` (`加`, `减`), a whole number and a unit.
Full-width digits, operators and letters work too. Shifts apply from
left to right. For example, `2024-01-31 +1mo +1mo` goes through February 29
and lands on March 29. A single `+2mo` reaches March 31 directly.

- **Days and weeks** accept `d`, `day`, `days`, `天`, `日` and
  `w`, `week`, `weeks`, `周`, `星期`, `个星期`.
- **Months and years** accept `mo`, `month`, `months`, `月`, `个月` and
  `y`, `yr`, `year`, `years`, `年`. The result keeps the day of the month
  when possible and otherwise uses the last day of the destination month.
- **Quarters** accept `q`, `quarter`, `quarters`, `季度` and `个季度`.
  One quarter shifts a date by three months. To select the entire quarter,
  use [Q in the calendar](calendar.md#select-a-whole-month-or-quarter).
- **Weekdays** accept `wd`, `工作日`, `个工作日` and the singular or plural forms
  of `weekday`, `workday` and `business day`. Counting starts after or before
  the given date. From Saturday or Sunday, adding one weekday gives Monday and
  subtracting one gives Friday. Zero keeps the original date. Only
  Monday through Friday count, including public holidays. Weekend
  make-up workdays are skipped.

For a range, put `to` between spaces, or use `到` or `至`. You can shift
either or both dates before counting. The result counts calendar days
from the first date to the second, so identical dates give zero and an
earlier end date gives a negative number. A 23-hour or 25-hour day
still counts as one day.

On a wide screen the preview shows weekdays and ISO weeks. A single
date also shows the day of the year and quarter. For month, year and
weekday shifts, compare the requested offset with the calendar days
between the dates. On a narrow screen the weekday appears beside the
date. Click the answer or press `Enter`
to copy only the date or signed day count. An unfinished query, invalid
date or result outside years 0001–9999 shows a hint and leaves the
clipboard unchanged. Press `Ctrl+U` to clear the query.

### Count weekdays in a range

Put `weekdays`, `workdays` or `business days` before the two dates. In
Chinese, use `工作日`. The launcher walks in the direction of the second
date, skipping the starting date and counting the destination if it falls
on Monday through Friday. It uses the same weekend rules as `+1wd`.
Press **Enter** to copy the signed number alone.

| Query | Result | Counted days |
| --- | ---: | --- |
| `date: weekdays 2024-03-01 to 2024-03-04` | 1 | Monday |
| `日期：工作日２０２４－０３－０１到２０２４－０３－０３` | 0 | Neither Saturday nor Sunday counts |
| `date: workdays 2024-03-03 to 2024-03-01` | -1 | Friday, going backwards |
| `date: weekdays start of week to end of week` | 4 | Tuesday through Friday |

To count a whole workweek, start on Sunday and end on Friday, as in
`date: weekdays last Sun to this Fri`. To count calendar days, omit the
keyword. Weekday counts ignore public holidays and weekend work schedules.

### Find period boundaries

Use `start of` or `end of` with `week`, `month`, `quarter` or `year`.
Weeks run from Monday through Sunday. Calendar quarters start in January,
April, July and October. Without a date, JWM uses today. In a meeting
query it uses the date in the first city.

Add `last`, `this` or `next` before the period to choose a calendar
period relative to that date. For example, `end of next month` from
January 31 finds the last day of February, including in leap years.
Chinese forms include `上周初`, `下月底`, `上季度末` and `明年初`.

| Query | Text copied with Enter |
| --- | --- |
| `date: end of month 2024-02-14 +1wd` | `2024-03-01` |
| `日期：２０２４－０１－３１下月底` | `2024-02-29` |
| `date: start of last quarter 2024-01-15` | `2023-10-01` |
| `date: 2024-04-22 start of quarter` | `2024-04-01` |
| `日期：２０２４－０７－０１季度末` | `2024-09-30` |
| `date: start of week to end of week` | `6` |
| `time: end of next month 2024-01-31 5pm London to Tokyo` | `2024-03-01 02:00 +09:00` |

Each end of a range can use one boundary. You can put it before the date
or include it among shifts. For example, `2024-01-15 +1mo end of month -1d`
moves to February 15, then February 29, then February 28. Chinese forms
include `周初`, `周末`, `月初`, `月底`, `季初`, `季度末`, `年初` and `年底`.

### Look up a specific month

Use `of YYYY-MM` to select a date in a known month. For example,
`end of 2024-02` finds leap day. In Chinese, put the year and month
before the selector, as in `2024年2月初`, `2024年2月底` or `2024年2月末`.
Use four digits for the year and two for the month. With `年` and `月`,
a single digit also works for months 1 through 9.

| Query | Text copied with Enter |
| --- | --- |
| `date: end of 2024-02` | `2024-02-29` |
| `date: last Fri of 2024-02` | `2024-02-23` |
| `日期：２０２４年２月最后一个工作日` | `2024-02-29` |
| `date: last workday of 2024-03 +1wd` | `2024-04-01` |
| `date: start of 2024-02 to end of 2024-02` | `28` |
| `date: weekdays 2024-01-31 to last workday of 2024-02` | `21` |
| `time: last Friday of 2024-02 5pm London to Tokyo` | `2024-02-24 02:00 +09:00` |

Shifts apply after the selected date. To count every weekday in a
month, start on the previous month's last day. A month by itself
(`date: 2024-02` or `日期：2024年2月`) leaves the launcher open for
editing. The same applies to a missing day such as `5th Fri of 2024-02`.

### Find a weekday within a month

Use `first` through `fifth`, `1st` through `5th`, or `last` with a weekday
and `of month`. Without a date, the search uses the current month.
Use `of last month` or `of next month` to move the search one month.
`last Fri` by itself still means Friday of the previous week.

| Query | Text copied with Enter |
| --- | --- |
| `date: 2nd Tuesday of month 2024-02-01` | `2024-02-13` |
| `日期：２０２４－０２－０１本月第二个星期二` | `2024-02-13` |
| `date: 5th Thu of month 2024-02-14` | `2024-02-29` |
| `date: last Fri of month 2024-02-14` | `2024-02-23` |
| `time: last Fri of month 2024-02-14 5pm London to Tokyo` | `2024-02-24 02:00 +09:00` |

To count Monday through Friday, use `weekday`, `workday` or `business day`
in place of a weekday name. Choose `1st` through `23rd` or `last`.
The first day of the month counts if it falls on a weekday. Public
holidays and weekend make-up days do not change the count.

| Query | Text copied with Enter |
| --- | --- |
| `date: 3rd weekday of month 2024-06-15` | `2024-06-05` |
| `日期：２０２４－０７－１５本月第２３个工作日` | `2024-07-31` |
| `date: last workday of next month 2024-02-29` | `2024-03-29` |
| `date: last workday of month 2024-03-01` | `2024-03-29` |
| `日期：２０２４－０３－０１本月最后一个工作日` | `2024-03-29` |

June 2024 has only 20 weekdays. Asking for the 21st leaves the query
open for editing and keeps your clipboard unchanged.

Use one weekday occurrence or period boundary per end of a range.
You can add shifts after the weekday. A missing fifth occurrence, such
as the fifth Friday of February 2024, leaves the query open for editing.
In a meeting query, JWM finds the weekday in the first city's calendar
before converting the time.

## Unit conversions

Open the launcher with `Alt+R` and type a quantity, its unit and the
target unit. Use `to` or `in` between spaces, or use `→`, `->` or `转`.
Full-width digits and operators work here too. The entire expression
before the source unit supplies the quantity.

| Query | Result |
| --- | --- |
| `(4+8)*2 in to cm` | 60.96 cm |
| `2 lb to g` | 907.18474 g |
| `＝９８．６℉转摄氏度` | 37 °C |
| `1.5 hours in minutes` | 90 min |
| `1小时30分转秒` | 5400 s |
| `5 ft 10 in to cm` | 177.8 cm |
| `1 GiB 512 MiB to MiB` | 1536 MiB |
| `1 m3 2 L to L` | 1002 L |
| `2^10 MiB → GiB` | 1 GiB |
| `90 km/h to m/s` | 25 m/s |
| `60 mph转公里/小时` | 96.56064 km/h |
| `3亩转平方米` | 2000 m² |
| `144 in2 in square feet` | 1 ft² |
| `2^3 ft^3 to L` | 226.534772736 L |
| `2.5升转立方厘米` | 2500 cm³ |

For durations, lengths, mass, volume and bytes, enter multiple decimal
amounts in descending unit size. Spaces are optional. For example,
`1h30min` and `1 h 30 min` both represent 1.5 hours. A leading sign
applies to the entire amount, so `-1h15min to min` gives −75. Use one
kind of quantity and each unit size only once per mixed amount.

The answer appears in place of the list. Click it or press `Enter` to
copy the number alone, ready for a spreadsheet. Typing keeps the
clipboard unchanged. All calculations run locally. Confirmed copies
use the same [clipboard history](clipboard.md) as arithmetic.

For a single quantity on a wide display, the pane shows the source and up to
three other equivalent values. For `5公里转英里`, the answer is in miles
and the pane shows kilometres, metres and feet. The converter uses the
original quantity for each unit and marks rounded equivalents with `≈`.

| Quantity | Supported symbols |
| --- | --- |
| Length | mm, cm, m, km, in, ft, yd, mi |
| Area | All length symbols squared, ha, 亩, acre |
| Volume | All length symbols cubed, µL, mL, cL, dL, L, US gal, imp gal, US fl oz, imp fl oz |
| Speed | m/s, km/h, mph, ft/s, kn |
| Mass | mg, g, kg, oz, lb |
| Temperature | C, F, °C, °F, K |
| Duration | ms, s, min, h, d, wk (7 days) |
| Data size | B, kB, MB, GB, TB, KiB, MiB, GiB, TiB, bit, kbit, Mbit, Gbit, Tbit |
| Data rate | Any data size followed by `/s`, or bit rates such as kbps, Mbps and Gbps |

Type `m2`, `m^2` or `m²` for square metres, and `ft3`, `ft^3` or `ft³`
for cubic feet. Words such as `sq ft`, `cubic yards`, `平方米` and `立方米`
also work. One hectare equals 15 亩. For speed, `kph` and `公里每小时`
both mean km/h. A knot (`kn` or `节`) is 1.852 km/h.

Specify the gallon or fluid ounce system explicitly. One `US gal` (美制加仑)
is 3.785411784 L and one `imp gal` (英制加仑) is 4.54609 L. Use `US fl oz`
or `imp fl oz` for fluid ounces. Plain `oz` measures mass.

Use a capital `B` for bytes. `1 MB` is 1,000,000 bytes and `1 MiB` is
1,048,576 bytes. Conversions require compatible quantities and absolute
temperatures at or above zero kelvin. Prefix with `=` for a hint if a
conversion is invalid, or use `apps:` for literal application searches.

### Add or subtract quantities

Put a unit on each amount and the target unit at the end. Amounts can
use different units of the same kind, in any order. For example, `-1h30min`
means negative 90 minutes, while `-1h + 30min` means negative 30 minutes.

| Query | Result |
| --- | --- |
| `1h30min + 45min to min` | 135 min |
| `1h - 30min + 90s to min` | 31.5 min |
| `２公里－３５０米转米` | 1650 m |
| `5 ft 10 in + 2 in to ft` | 6 ft |
| `1 GiB - 256 MiB to MiB` | 768 MiB |
| `15% of 2 h + 5 min to min` | 23 min |

Use parentheses for arithmetic within an amount, as in
`2 h - (10 + 5) min to min`. On wide screens the detail pane shows
each signed amount in the target unit, abbreviating lists longer than
four terms. Press `Enter` to copy the numeric total. Absolute temperatures
and travel or transfer queries still take individual quantities.

### Calculate travel time, distance or speed

Enter two quantities and the unit you want back. Use `at` to find the time
for a journey, `for` to find the distance covered, or `over` for the average
speed. In Chinese, use `按`, `持续` or `用时` respectively.

| Query | Result |
| --- | --- |
| `150 km at 60 km/h to min` | 150 min |
| `1 km 500 m at 5 m/s in min` | 5 min |
| `1 mi at 60 mph to s` | 60 s |
| `90 km/h for 1h30min to km` | 135 km |
| `８０公里每小时持续１小时１５分转公里` | 100 km |
| `5 km over 25min to km/h` | 12 km/h |
| `５公里用时２５分钟转公里／小时` | 12 km/h |

The calculation uses a constant speed. To include stops in an average,
give the total elapsed time. Both inputs must be nonnegative, and the
quantity you divide by must be positive. Prefix the query with `=` to keep
the launcher in calculator mode while correcting incompatible units or an
incomplete expression. **Enter** copies only the number.

### Estimate a file transfer

Enter a file size and a rate with `at` to estimate the time. To solve for
the amount transferred, use a rate `for` a duration. To find the average
rate, use a size `over` a duration. Include the desired unit after `to`.

| Query | Result |
| --- | --- |
| `100 Mbps to MB/s` | 12.5 MB/s |
| `1 MiB/s to Mbps` | 8.388608 Mbps |
| `1 GB at 100 Mbps to s` | 80 s |
| `1 GiB at avg(80,120) Mbps to s` | 85.89934592 s |
| `２ＧｉＢ按１６ＭｉＢ／ｓ转秒` | 128 s |
| `8 Mbps for 1min30s to MB` | 90 MB |
| `８兆比特每秒持续１分３０秒转兆字节` | 90 MB |
| `1 GB over 80s to Mbps` | 100 Mbps |
| `１吉字节用时８０秒转兆比特每秒` | 100 Mbps |

A byte contains eight bits. `Mbps`, `Mb/s` and `Mbit/s` are megabits per
second. `MB/s` and `MBps` are megabytes per second. For a size in bits,
spell out `bit` as in `8 Mbit to MB`. A bare `Mb` is ambiguous and gives
no conversion. `GB` uses powers of 1,000 and `GiB` uses powers of 1,024.

Estimates assume a constant rate with no protocol overhead. They do not
measure your connection or contact a server. Both inputs must be
nonnegative. A divisor must be greater than zero. As with other
conversions, **Enter** copies the number alone.

## Command mode

Prefixing the query with `>` runs a command line directly. The list collapses
to a single COMMAND row naming what will run, and `Enter` — or a click on the
row — spawns it as argv, never through a shell:

```
> xterm -e htop
```

An incomplete or unknown `>` command displays a hint. Enter and clicks
have no effect until the command is valid. A valid command replaces all
search results, including matching windows and sessions.

The query is split the way a shell would read it — quotes group, backslash
escapes — and the program must resolve: a desktop-entry or `PATH` name from
the catalog, or an executable file path. The launch is recorded in the
frecency history like any other.

Without the prefix the same recognition applies, but conservatively: typed
text becomes a command only when its first word is a known executable *and*
at least one argument follows (`feh --scale-down x.png`), so a multi-word
application search stays a search. The explicit prefix lifts the two-word
rule — `> xterm` runs — and is also the only way to start one with an
absolute path, because a leading `/` means window search: `> /opt/tool/bin/run
--flag`.

Search ranking gives every contiguous substring match priority over scattered
letter matches. Earlier substring positions rank higher even in very long
window titles; an unusually long title cannot overflow the score.

Desktop-entry commands preserve explicitly quoted empty arguments, so
`tool --name "" --safe` keeps the empty name separate from the following option.

## Open windows

Once you type something, the list also matches the windows that are already
open, marked with a  glyph:

```
  Beta window — xmessage
  Alpha window — xmessage  [tag 1]
 xmessage
```

`Enter` on one of those **focuses** it rather than starting a second copy:
JWM moves to its monitor, switches to its tag, un-minimises it if it was
minimised, and raises it. Nothing is spawned and the launch ranking is not
touched — focusing Firefox must not promote the Firefox application row.

`/` on its own lists open windows and no applications at all, which is the
window switcher when you want one — for a hold-the-modifier gesture, see
the [Alt+Tab window switcher](window-switcher.md):

```
/            every window
/git         windows matching "git" by title, class or instance
/class:firefox title:git   Firefox windows with "git" in the title
/instance:work report     work instances also matching "report"
```

The prefix cannot collide with the calculator, because no expression starts
with an operator: `/1+1` filters windows and does not compute 2.

Inside `/`, `windows:` or `窗口：` searches, use `title:` (`标题：`),
`class:` (`类名：`) or `instance:` (`实例：`) to narrow a search to one
field. Attach a word or quoted phrase directly to each prefix. These filters match
case-insensitive substrings and can be combined or repeated. For example,
`/title:build title:linux` requires both words in the same title, while
`/title:"linux build"` requires them together in that order.

Use `/app:firefox` or `窗口：应用：Firefox` when the application identity
may appear in either class or instance. `application:` is an alias for `app:`.
The value matches a substring in either identity field and leaves the title
out of that condition. For example, `/app:editor -title:draft` finds editor
windows, while `/report -app:browser` skips browsers even if another window
has “browser” in its document title. Repeat the field to require several
identity terms. A quoted phrase must fit within one identity field.

In the launcher, keep the initial `/`, `windows:` or `窗口：` scope.
A top-level `app:` or `应用：` still selects the application-launching provider.
Alt+Tab, Exposé and the workspace overview accept `app:` directly.

### Narrow a window search

- Use `/"sales report"` to require the phrase in any single field. Double
  quotes also let you search for literal text like `"-draft"`.
- Use `/report -draft` to skip windows containing “draft” in the title,
  class or instance. Use `/report -title:draft` to check just the title.
- Combine exclusions with location and state filters. For example,
  `/is:hidden -is:minimized` finds windows on inactive workspaces that
  have not been minimized. Try `窗口：工作区：3 -状态：最小化` for workspace 3.

Quoted phrases and exclusions use case-insensitive substring matching.
The same text filters work in **Alt+Tab**, **Alt+E** and **Alt+O**.
Use straight double quotes or a pair of Chinese quotes (`“”`). Both
`-` and `－` exclude a term. Other words keep the usual launcher ranking.
A missing value, an unclosed quote or
an invalid state or location leaves no window to activate, even after a
minus sign. The separate restore picker and **All** treat window fields
as ordinary text. **Apps** and **Pinned** have their own
[application filters](#filter-applications).

The Windows scope suggests completions for an unfinished state, screen or workspace
filter. For example, `/is:m` offers `is:minimized`, `is:multitag` and
`is:maximized`.
`窗口：-状态：最` offers `-状态：最小化` and `-状态：最大化`.
After `/tag:1,3-`, the hint offers `tag:1,3-5`. The suggestions leave
the query unchanged until you accept one. With no matching results, press
`Tab` to accept the first displayed suggestion or `Shift+Tab` to accept the
last one. For example, `/is:m` becomes `/is:minimized` with `Tab`, or
`/is:maximized` with `Shift+Tab`. The footer lists candidates in that order.
For `/tagcount:`, press `Tab` for `/tagcount:2` or
`Shift+Tab` for `/tagcount:2-4`.
Press `Ctrl+Z` to undo the completion and try the other choice.

Completion requires the caret at the end of the query with no text selected.
It preserves the scope prefix, field spelling, exclusions, quotes and existing
list entries. It never activates a window. Press `Enter` or choose a result
to confirm. Once results exist, `Tab` and `Shift+Tab` navigate them as usual.
Configured panel and screenshot shortcuts keep priority. A completion that
would exceed the input limit leaves the query and undo history intact.

### Find a window by location or state

Use these filters with the text fields above. For instance,
`/screen:current is:visible class:editor` finds editors already showing
on the current display. Every condition must match. In **Alt+Tab**,
**Alt+E** and **Alt+O**, type the same terms without the launcher's
leading slash. Each view keeps its usual set of eligible windows.
Screen and workspace numbers accept ordinary and full-width digits.

Separate alternatives within a single `tag:`, `tagcount:`, `screen:` or `is:` filter
with `,`, `，` or `、` and no spaces. For example, `/tag:1,3 -is:urgent,sticky`
includes windows from either workspace and excludes both urgent and sticky
windows. Repeating `tag:1 tag:3` requires membership in both workspaces.
An empty value, including a trailing comma, leaves no window to activate.

Use `/tag:=1,3` to require **exactly** workspaces 1 and 3. A window on
1, 2 and 3 matches `/tag:1 tag:3` but drops out of `/tag:=1,3`. Sticky
windows have no exact assignment. The same filter accepts ranges
(`/tag:=1-3,5`), exclusions (`/-tag:=1,3`) and Chinese input
(`窗口：工作区：＝１、３`). Keep relative choices like `tag:current`
in a separate field.

To search by the **number of workspaces**, use `/tagcount:2` for any
two or `/tagcount:2-4` for two through four. Add `tag:1` to require that
one of them is workspace 1. `/tagcount:>=2` and `窗口：工作区数：≥２`
select windows on two or more workspaces. Sticky windows have no count,
so `/-tagcount:2` keeps them. A partial range such as `/-tagcount:2-`
leaves no result to activate.

Changing a window's workspace assignments updates open search results.
If the highlighted window leaves the results, use the arrow keys to choose
a window before pressing `Enter`, even if the original window returns.

Use `/class:editor -is:focused` to find other editors without including
the window you are using. `/is:focused,urgent` includes both the focused
window and any urgent windows. With no focused window, `is:focused` alone
finds nothing.

Try `/is:sameapp -is:focused` to switch to another window of the app
you are using. Combine it with `tag:other` to look on inactive workspaces.
The [window switcher](window-switcher.md) uses the same application
identity. Moving the highlight keeps the original app as the reference.

Try `/tag:focused -is:focused` to find other windows that share at
least one workspace with the focused window on the same screen.
For example, if the focused window belongs to 1 and 2 while only 1 is
active, a window on 2 still matches. Without a focused window, `tag:focused`
matches nothing and `-tag:focused` keeps every candidate.

Use `/tag:current is:minimized` to find minimized windows on active
workspaces. To see windows on inactive workspaces, try `/tag:other` or
`窗口：工作区：其他`. You can combine names and numbers. For example,
`/tag:current,3-5` includes active workspaces and workspaces 3 through 5.

Use a hyphen between workspace numbers to include both ends and every
workspace in between. Try `/tag:1-3,5` or `窗口：工作区：１－３、５` for
workspaces 1, 2, 3 and 5. Use `/-tag:2-4` to exclude any window belonging
to workspace 2, 3 or 4, including windows that also belong to other
workspaces. Both numbers must be in the range 1–31. An unfinished or
reversed range such as `-tag:4-` or `-tag:4-2` leaves no window to activate.

| Filter | Meaning |
| --- | --- |
| `screen:0`, `screen:current`, `screen:other` | Destination screen by JWM monitor number, selected screen or any other screen. Chinese forms include `屏幕：0`, `屏幕：当前` and `屏幕：其他`. |
| `tag:3`, `标签：3`, `工作区：3` | One-based workspace number. A window on more than one tag matches each of them. Sticky windows match every configured tag. |
| `tag:current`, `工作区：当前` | On at least one active workspace of the window's own screen. Includes minimized and sticky windows. |
| `tag:focused`, `工作区：聚焦` | Shares a workspace on the focused window's screen. Sticky windows count on every configured workspace of their screen. |
| `tag:other`, `工作区：其他` | On no active workspace of the window's own screen. |
| `is:single`, `状态：单工作区` | Assigned to exactly one configured workspace. Excludes sticky windows. |
| `is:multitag`, `状态：多工作区` | Assigned to at least two configured workspaces. Excludes sticky windows. |
| `is:focused`, `状态：聚焦` | The window with input focus on the selected screen. A remembered selection on another screen does not match. |
| `is:sameapp`, `状态：同应用` | Windows of the focused application, including the focused window. With no focus there are no matches. |
| `is:visible`, `状态：可见` | Showing on an active tag of its own screen, including another screen. |
| `is:hidden`, `状态：隐藏` | Minimized or on an inactive tag. |
| `is:minimized`, `状态：最小化` | Minimized windows only. |
| `is:sticky`, `状态：粘滞` | Windows set to appear on every tag. |
| `is:floating`, `状态：浮动` | Windows with floating placement, including floating modes such as picture in picture. |
| `is:tiled`, `状态：平铺` | Windows with floating placement turned off. |
| `is:fixed`, `状态：固定尺寸` | Windows whose size hints require a fixed width and height. |
| `is:resizable`, `状态：可调整大小` | Windows without a fixed width and height requirement. Layout and other constraints still apply. |
| `is:fullscreen`, `状态：全屏` | Fullscreen windows. |
| `is:maximized`, `状态：最大化` | Windows currently maximized on at least one axis. |
| `is:pip`, `状态：画中画` | Picture-in-picture windows. |
| `is:urgent`, `状态：紧急` | Windows marked urgent or requesting attention. |

For example, `/is:urgent -is:fullscreen` skips fullscreen windows.
`窗口：屏幕：当前 工作区：３ 状态：浮动` finds floating windows on
workspace 3 of the current screen.
Use `/is:floating is:resizable` to find floating windows that allow resizing,
or `/is:fixed` to find fixed-size dialogs and tools. These filters follow
the latest size hints and work in Alt+Tab and both window grids as well.

The launcher takes its window list when it opens. Existing rows update
when a window changes title, class, instance, workspace, screen or visibility.
Switching screens also updates `screen:current` and `screen:other`.
If the highlighted window stops matching, choose a result again before
pressing Enter. A click during a pending refresh shows the updated list
first. Locking a screen closes any launcher or restore panel containing
its windows, even when a search hides those rows.

For a window on several workspaces, the detail pane lists its memberships.
Focusing a visible window keeps the current view. To choose a specific
workspace as well as a window, use [the workspace grid](tags-overview.md#find-a-workspace).

### How the two kinds are ordered

1. **What you typed decides**, across both kinds. A better-matching
   application still beats a worse-matching window.
2. **On an equal score the window comes first.** Focusing something that
   already exists is one keystroke to undo; a second copy of a browser or an
   IDE may not be.
3. **Windows keep most-recently-focused order**, and the monitor you are
   looking at comes before the other one.
4. **Applications with matching scores** sort by pin status and then frecency.

With an **empty query the list is applications only**. Type `/` to bring
up windows in one keystroke.

A row says what will change when you press `Enter`: `[tag 3]` for a
different workspace, `[minimised]` for a window that needs restoring, and
`[screen 1]` for a different monitor. These combine when needed, for example
`[tag 3, screen 1]` or `[minimised, screen 1]`.

Each search word matches the window title, class or instance independently.
`foxgithub` finds nothing, because a match spanning `GitHub` and
`firefox` is a match in neither.

Two kinds of window are deliberately absent: one hidden by the scratchpad
(it sits on no tag at all, and revealing it means duplicating the
scratchpad's own logic) and a terminal that has been
[swallowed](../README.md) by its child, which is standing in for that child
rather than being a window of its own.

Activating a window row emits `monitor/bar` after `reveal_and_focus` settles,
so occupancy subscribers see the new `selected_id` (and any restore-from-
minimized count flips) without polling.

## Terminal applications

A desktop entry with `Terminal=true` — an editor, a system monitor, a package
manager front end — draws no window of its own. Launched directly it would exit
instantly and look like a launcher that did nothing, so JWM hands it a terminal:

```
forge -e htop
# or, for a terminal with a different protocol:
gnome-terminal -- htop
```

Those rows are marked with a `` glyph in the list. `JWM_TERMINAL` may name a
terminal plus quoted launch options (for example
`JWM_TERMINAL='alacritty --class tools'`); JWM parses that value directly into
argv and never sends it through a shell. Otherwise the terminal prober chooses
one from `PATH`.

Selection is capability-aware. Opening an interactive terminal and asking one
to execute another program are different operations: forge and anvil accept
`-e`, Terminator consumes argv after `-x`, and gnome-terminal uses `--`; frost
and ember currently open interactive shells only. If `JWM_TERMINAL` names an interactive-only terminal, ordinary
terminal shortcuts still use it but `Terminal=true` launcher rows fall back to
the first execution-capable terminal. `jwm --doctor` reports all three terminal
paths separately, including the PID-stable terminal needed by scratchpads.
Likewise, a known `JWM_SCRATCHPAD_TERMINAL` whose launcher PID does not own its
window (such as gnome-terminal) is replaced by a PID-stable fallback; custom
terminal commands remain allowed because JWM cannot infer their process model.

An executable found on `PATH` rather than in a desktop entry declares nothing
about whether it needs a terminal, so it is launched as-is rather than guessed
at.

`jwm-tool health` prints compact `system_ui` for launcher operators.

## Ranking benchmark

Run `cargo bench --locked --bench wm_benchmark -- 'Launcher ranking'` to
measure the ranker with 4,096 synthetic applications, both with and without
localized aliases. The benchmark excludes directory discovery, painting,
window snapshots and input delivery.

To check window filters and focus on both X11 backends, build `jwm` with
`backend-x11rb` and `backend-xcb` enabled and run
`python3 scripts/test-window-navigation-x11.py`. This uses private Xvfb
displays and opens two windows with the same title to verify that an
instance filter focuses the intended one.
