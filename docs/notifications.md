# Notifications

JWM is the notification service, not just its renderer. Toast cards are drawn
natively by both compositors, a bounded history keeps what scrolled past, and
`jwm-bridge` puts a freedesktop D-Bus face on the whole thing so ordinary
applications — `notify-send`, Thunderbird, Firefox — reach it without dunst or
mako running.

```
application --Notify()--> jwm-bridge --IPC notify--> jwm --> toast card
                                                        \--> history
    ActionInvoked / NotificationClosed <--IPC events----/
```

The compositor stays synchronous and D-Bus-free: the bridge is a separate
process, so a wedged session bus can never stall a frame.

## Upgrading a running bridge

The source and release installers run `jwm-bridge reload` after a successful
bridge installation. This checks the owner of `org.freedesktop.Notifications`
on the desktop user's existing session bus. Only a `jwm-bridge` process owned by
that user and running a replaced executable is retired. A pidfd pins the exact
process; no process-name-wide kill is used. D-Bus then activates the installed
binary and a `GetCapabilities` call confirms that it responds. Other notification
servers, an already-current bridge, and systems without a session bus are left
alone. Release installations under `--destdir` never reload the live service.

For a manually updated installation, run this as the desktop user:

```bash
/usr/local/bin/jwm-bridge reload
```

A stuck old bridge can affect application startup even while the desktop
continues rendering normally: Feishu synchronously asks for notification
capabilities before completing its meeting preview and waits about 25 seconds
if the old service never replies. In the verified case, the bridge still ran a
deleted executable after an upgrade; restarting only the bridge reduced preview
loading from about 25.6 seconds to 0.64 seconds with compositing still enabled.
Notification discovery is covered by a private-bus regression test while a
`Notify` call is blocked waiting for JWM IPC.

## Toast cards

Cards dock under the status bar, centred on it like a dynamic island: the top
card sits flush with the bar's bottom edge and springs open from a narrow
seed, and newer cards stack downward beneath it — a visible OSD owns the slot
directly under the bar, so the stack starts below its reserved height. On an
output with no bar the stack hangs from the top edge of the screen instead.
Styling matches the modal system UI: an urgency accent stripe, a bright title
over a dimmer body, and a fade in/out envelope. At most four cards are
visible; older cards are evicted first.

When the sending application is known the card leads with a dim sender line
above the title — the label ink at 0.72 alpha, so the attribution reads
quieter than the message in every theme. The sender rides the title's
sanitation: one line, control characters stripped, ellipsized at 80
characters. A card whose sender is unknown draws no line and keeps its
pre-attribution geometry pixel for pixel.

While any toast is visible the scene keeps compositing (direct scanout and
KMS color offload resume once the last card fades out). The frames
themselves flow only while a card's envelope is actually changing — the
fade-in, the fade-out, a dismiss, the open spring: a fully settled card
arms nothing, and the loop wakes at the scheduled envelope boundary to
start the fade-out on time. Hover pause, the fade timings and dismissal
are unaffected. The modal system UI draws above toasts, and the lock
screen hides them entirely.

Cards answer the pointer. Hovering one freezes its countdown — the timer
resumes from the frozen point when the pointer leaves, so reading a long
body never races the fade. A click on the card body dismisses it with a
quick 120 ms fade-out; the click is swallowed before window dispatch, so it
never falls through to the client underneath the card. Every button
dismisses, not only the left one: the stack docks exactly where a monitor's
tab strip lies, so a middle or right press falling past the card would close
or focus the strip cell hidden under it. Only the left button invokes an
action chip. The wheel (X11 buttons 4-7, vertical or horizontal; on Wayland the axis events and the
physical buttons whose codes map there) is not a click — it dismisses
nothing and goes to whatever is under the card. Dismissing a card is not
closing the notification: the row stays in the center (see
[closes](#the-d-bus-bridge)).

A notification that replaces one still on screen updates that card in place
rather than stacking a second copy — same slot, same open spring, countdown
restarted on the new text — which is how a progress notification stays one
card. A hovered card being replaced stays frozen under the pointer.

## Notification center

`Alt+F11` (`notification_center`) opens recent notifications, newest first.
When the output has room, each card shows the sender, title and age beside
a reading pane. Click **›** on a card to read it without opening or dismissing
it. Clicking the card body still invokes its selected action or dismisses
a notification with no actions. The reading pane shows the message kept in
history, subject to the same text limits as before.

Press **Ctrl+C** to copy the highlighted message while keeping the center open.
The copy contains its sender, title and body on separate lines, skipping empty
fields. It uses the text retained in history, including any truncation already
applied there. Action labels, action keys and timestamps stay out of the copy.
This works in recent, grouped and search views and never runs a notification
action or dismisses a message. In a collapsed group, it copies the highlighted
message alone.

If you select text in the search field, **Ctrl+C** copies that original text
instead, preserving its case and Unicode spelling. Otherwise it copies the
highlighted result. With no selection or matching result it does nothing.
After an unseen history update, the first press refreshes the view. Choose a
result again when its highlight has cleared. Copying waits while a clear-group
question is open and is unavailable behind a session or monitor lock. A custom
panel or screenshot shortcut for **Ctrl+C** keeps priority. Successful copies
enter clipboard history only when that feature is enabled. The center reports
a clipboard failure without closing or changing a notification.

Choose **Group by app** or press `G` to collect notifications by exact sender
name. Groups follow the newest message in each group. Unknown or truncated
sender names stay separate. The count beside a sender includes the messages
hidden in its stack. Choose **Show** or press `E` to expand one sender,
then **Collapse** or `E` to fold it again. **Recent** or `G` restores
chronological order. The history on disk keeps its original order.

To find an alert inside a collapsed group, choose **Urgent** or press
`U`. Choose **Actions** or press `A` to see messages with buttons.
The toolbar shows each shortcut when it has matches. Its count includes
every matching message, even when several are grouped under one sender.
A message can count towards both totals.

Both shortcuts start an editable search. For example, press `A` and type
`app:mail` to find mail with action buttons. Choosing a filter never runs
an action or dismisses a message. Press `Esc` or choose **Done** to
return to the previous view. The keys also work in the compact list.

Choose **Dismiss** for one notification. **Clear group** or `Ctrl+Delete`
asks before removing every notification from the selected sender. Check
the name and count, then confirm or press `Esc` to cancel. A history change
cancels the question. Clearing a group is unavailable in search. The
existing `C` shortcut clears the entire history immediately outside search.

Short or narrow outputs use the compact scrolling list and its numbered
action strip. The sender's app icon appears when the icon resolver finds
one. A quiet marker identifies notifications whose toast was suppressed.

Choose **Search** or press `/` or `Ctrl+F` to search individual messages
by sender, title and body. For example,
`backup completed` finds a message saying “Completed” from “Backup”.
Terms match in any order, ignoring case. New and updated notifications
are checked against the current filter. Use `Up` and `Down` to select a
result, then `Left` and `Right` to choose an action. `Enter` invokes that
action. **If the selected notification has no actions, `Enter` dismisses
it.** With no matches, `Enter` and `Delete` do nothing.

Combine fields with ordinary words to narrow the search. For example,
`app:mail title:backup has:actions` finds actionable mail notifications
whose titles mention a backup. Every condition must match.

| Filter | What it matches |
| --- | --- |
| `app:mail`, `应用：mail`, `发送者：mail` | Sending application's name |
| `title:backup`, `标题：备份` | Title |
| `body:failed`, `正文：失败` | Message body, including text beyond the preview |
| `action:retry`, `操作：重试` | Button label. Show only matching buttons on matching notifications |
| `age:<15m`, `距今：＜１５分钟` | Posted or updated less than 15 minutes ago |
| `age:1h-2d`, `时间：１小时－２天` | Between one hour and two days old, inclusive |
| `is:critical`, `状态：紧急` | Critical urgency |
| `is:normal`, `状态：普通` | Normal urgency |
| `is:low`, `状态：低` | Low urgency |
| `is:muted`, `状态：免打扰` | Toast suppressed by Do Not Disturb or a temporary sender mute |
| `has:actions`, `有：操作` | At least one action button |
| `has:body`, `有：正文` | A nonempty message body |
| `text:app:mail`, `文本：app:mail` | Literal `app:mail` anywhere in the sender, title or body |

Quote a phrase to match the words together in one field. Prefix a term
with `-` or `－` to exclude it. For example,
`app:"Build System" -title:draft -is:muted` finds messages from Build System
whose titles omit “draft” and whose toasts were not suppressed.
Chinese punctuation works too, as in `应用：“构建 服务” －标题：草稿`.

Try `app:build age:>=1h -age:>=1d action:retry` to find jobs you can retry
from the past day, skipping the most recent hour. Use whole numbers with
`s`, `m`, `h` or `d` (seconds, minutes, hours or 24-hour days). Chinese
units include `秒`, `分`, `分钟`, `时`, `小时`, `日` and `天`. Comparisons
accept `<`, `<=`, `=`, `>=` and `>`, their full-width forms, `≤` and `≥`.
Both `age:1-3h` and `距今：１．．３小时` include the two endpoints.
A single trailing unit applies to both ends. When the first number has a
unit, the second needs one too.

Age uses whole seconds since the most recent post or replacement.
`age:1m` means exactly 60 whole seconds. Age stays fixed while you read.
The next search edit, new message or sender update refreshes the results
using one timestamp for every row. To refresh a complete query manually,
append a space. If a background refresh puts the selected message outside
the requested interval, use `Up` or `Down` to pick another before pressing
`Enter` or `Delete`. Age filters skip messages with a zero or future
timestamp even in exclusions. Incomplete, reversed or overflowing intervals (above
4,294,967,295 seconds) leave no result selected.

To find a button, type `app:build action:"retry job"` or
`应用：构建 操作：“重试任务”`. Only the matching buttons appear, in
the sender's original order. **Enter** invokes the highlighted button.
You can still press **Left** and **Right** to switch between matches.
Clearing the search brings back the other buttons. A search never
changes the notification stored in history.

Repeated `action:` conditions must match the same button. For example,
`action:send action:later` finds “Send later” but skips a notification
that has separate “Send” and “Later” buttons. An exclusion such as
`-action:delete` skips the entire notification if any button matches.
The search uses only the displayed label. Plain words still search the
sender, title and body.

Within `is:` and `has:`, separate alternatives with `,`, `，` or `、`
without spaces. Try `is:critical,normal -is:muted` or
`状态：紧急、普通 －状态：免打扰`. Use `has:actions,body` for messages
with buttons or body text, and `has:actions has:body` to require both.
A trailing comma or an unknown choice leaves no result selected.

Repeat a field to match words in any order. URLs and unknown prefixes
remain ordinary text. Quote the whole term to find a literal `"-draft"`
or `"app:mail"`. An unfinished phrase, a bare minus, an empty field or
an unsupported `is` or `has` value leaves no result selected, even in
an exclusion.

If a sender withdraws or updates the selected notification and it drops
out of the results, the highlight clears. Select another result with
`Up` or `Down`, or edit the search, before using `Enter` or `Delete`.

While searching, letters, digits and spaces enter text. In particular,
`1`–`6` enter digits even when action buttons are numbered. `Backspace` edits
the filter, `Ctrl+W` or `Ctrl+Backspace` removes the word before the caret, and
`Ctrl+U` clears the filter. `Ctrl+A` selects the query for replacement.
Press `Ctrl+Z` to undo a search edit or `Ctrl+Shift+Z` to redo it. The list
always uses the current notifications. Drag over part of the text or use
the [shared selection keys](launcher.md#edit-a-search) to replace it.
`Delete` removes selected text or the next character. At the end of the
query with no text selected, it dismisses the highlighted result.
Press `Esc` once to return to the full history and its shortcuts below.

| Key | Action |
| --- | --- |
| `Up` / `Down` | move between notifications |
| `Page Up` / `Page Down` | move one visible page without wrapping |
| `Home` / `End` | jump to the newest / oldest notification |
| `Tab` / `Shift+Tab` | move forward / backward between notifications |
| `Left` / `Right` | move between the selected notification's buttons |
| `1` - `6` | invoke that button directly |
| `Enter` | invoke the button under the cursor, or dismiss when there is none |
| `Ctrl+C` | copy selected search text, or the highlighted notification |
| `d` / `Delete` / middle click | dismiss the selected (or pointed) notification |
| `m` | mute the selected sender for one hour or unmute it early |
| `F4` | see only the selected sender or return to the previous view |
| `u` / `a` | start a search for `is:critical` / `has:actions` |
| `c` | clear the whole history outside search. Modified `c` shortcuts do not clear it |
| `Esc` or `Alt+F11` | close the panel — the key that opened it also dismisses it |
| another panel key | hand the screen to that panel, closing this one |

Pointer input follows the same model: hover highlights a notification, left
click invokes its current/default action (or dismisses an action-less row),
the vertical or horizontal wheel browses history (Up/Down twins), and left-clicking outside closes the card. Middle
click on a notification row selects that row and dismisses it in one shot —
the pointer twin of `d` / `Delete`, not of `Enter`. A middle click on blank
space (panel chrome, outside, or a miss) is inert. The numbered action strip
is left-click only. In the reading pane, press and release the same
button to run it. Dragging off the button or releasing over a different
one cancels the action. The gaps between buttons are inert. A middle click on the strip is likewise inert (chips do not
dismiss). Hovering a button moves the action cursor onto it, so a following
`Enter` invokes it. Digit keys always refer to the numbered action.

`Up`/`Down` always move *between* rows and `Left`/`Right` always move *within*
the highlighted one — the same rule the control center and the calendar follow.

The history holds 64 records; the oldest is evicted beyond that, and its
sender is told (see [closes](#the-d-bus-bridge)) because nothing else would
ever close it. The history survives a restart: every change (post, replace,
dismiss, clear) is queued to `$XDG_DATA_HOME/jwm/notification-history` —
`~/.local/share/jwm/` when `XDG_DATA_HOME` is unset, empty or relative — and
read back on startup. Without an absolute home directory the history stays in
memory for the session; it is never written to the working directory or a
shared `/tmp` path. A writer thread owns the file: changes falling inside a one-second
window share one write, so a progress notification updating ten times a
second costs one rename-and-fsync rather than ten and the compositor thread
never waits on an fsync. Shutdown and restart flush the pending snapshot
before the process leaves, so the next one reads what you just saw; a crash
loses at most that one-second window. The file is a compact JSON document
carrying a `version` field (currently `1`) and the identifier counter
alongside the records, written atomically with `0600` permissions. A missing,
oversized, or malformed file simply starts an empty history rather than
failing startup.
When persisted records reuse an identifier, loading keeps the newest occurrence
in the file's oldest-first order. Closing that identifier therefore cannot
leave an older duplicate behind.
Identifier allocation skips both zero and every identifier still in the
64-record history when the counter wraps, including after restoring a snapshot.

## Browse one sender

In **Alt+F11**, highlight a message and press **F4** or choose
**Only this app** beside the sender in the reading pane. This opens all
messages from that exact sender, including older ones hidden by grouping
or search. For example, opening **Work Mail** excludes **Work Mail Pro**.
Messages with unknown or truncated sender names have no filter.

Type to search within the sender. **Ctrl+U** clears only these search
words. New messages from that sender appear as they arrive. **F4**,
**Esc** or **Back to results** restores the previous search or grouping,
the original selection and its action. If the original has disappeared
or no longer matches, use the arrow keys to select a message before
invoking or dismissing it.

On compact panels use **F4** or **Esc** to go back. A custom panel
shortcut on **F4** takes precedence.

## Mute one sender

Open the notification center with `Alt+F11`, select a notification and
press `m`. Messages from that sender still reach the history, including
their buttons. Low and normal priority toasts stay quiet for an hour.
Critical alerts still appear unless blocked by global Do Not Disturb.
Already visible cards finish normally. If a muted update replaces one,
clicking the old card dismisses it without invoking the updated action.
The updated buttons remain available in the notification center.

The sender's rows show the local end time, for example `[quiet until 15:30]`.
Press `m` on any of those rows to resume toasts immediately. During a search,
`m` types a letter. Press `Esc` to leave search before using the shortcut.
The historical `[muted]` marker remains on messages that arrived silently.

JWM matches the exact displayed sender name, including case. Apps that
report the same name share a mute. Anonymous and truncated names have no
mute shortcut. The list is limited to 64 names. Mutes survive clearing
history and end on expiry or JWM restart. They do not change global Do
Not Disturb or the configuration file.

## Action buttons

An application may offer actions with a notification — *Reply*, *Open folder*,
*Restart now*. The selected row shows them as a numbered strip on the line
beneath it, with a mark on the one `Enter` would invoke:

```
  [updater] Update ready — jwm 0.2.1 is available   now
       1 Later   ✓2 Restart now   3 Release notes
```

Invoking one sends the sender `ActionInvoked` and then closes the notification,
in that order, which is what the specification expects.

A toast card for a notification with actions shows up to three of them as
chips along its bottom edge, accent-outlined, with an accent wash on the
chip under the pointer. Left-clicking a chip invokes the action through the
same pipeline as the notification center — `ActionInvoked`, then the record
closes as dismissed — while clicking the card body still just dismisses the
toast. A click on a card that is already fading out is swallowed without
invoking anything twice. Chips follow their own sanitation: an action with
no key is dropped before the cap is counted, and a blank label falls back
to its key.

Rules worth knowing, all unit tested:

- **The cursor starts on the reserved `default` key** wherever the sender put
  it, so a notification offering one action, or an explicit `default`, behaves
  exactly as it did before buttons were drawn. Several actions with no
  `default` start on the first — the one deliberate change, and safe only
  because the strip shows which one is selected.
- **Six buttons at most, twenty characters per label.** The card is as wide as
  its widest line and the strip is one line; a client offering a dozen would
  otherwise push the panel off the screen. A `default`-keyed action beyond the
  cap displaces the last kept one rather than being dropped, since it is the
  key `Enter` runs.
- **An action with no key is dropped** — invoking it would hand the sender an
  empty string, which tells it nothing. A key longer than 64 characters is
  dropped as well, rather than truncated: the key goes back out over
  `ActionInvoked` verbatim, so a shortened one would name an action the sender
  never offered. A blank label falls back to its key, because a chip with no
  text cannot be aimed at. Repeated keys are kept, both of them: dropping one
  would slide every later label onto the wrong chip.
- **A digit beyond the offered count does nothing.**
- **Replacing a notification replaces its buttons**, so a progress
  notification that stops offering *Cancel* stops showing it. If the sender
  reorders or relabels the buttons while the row is selected, the cursor
  follows the same action key. For repeated keys it prefers the same label,
  then the nearest position. If the key disappears or an update introduces
  buttons for the first time, the cursor uses the new row's usual default.
  Digit keys always refer to the current display order.
- jwm refuses to emit `ActionInvoked` for a key the record never offered.

A notification arriving while you are choosing does not move your place: the
panel rebuild keeps the selected row and its cursor.

GIF completion notifications offer **Open**, **Show in Files**, and **Copy
path**. If export fails and the completed source video is still available,
the actions target that video. The buttons remain available in notification
history for the current JWM session.

## The D-Bus bridge

`bridge/` is a small separate crate implementing `org.freedesktop.Notifications`
(`Notify`, `CloseNotification`, `GetCapabilities`, `GetServerInformation`, and
the `NotificationClosed` / `ActionInvoked` signals). The same process also
watches MPRIS players for the shell's [media controls](media-controls.md).
Build and install it, then let D-Bus activate it:

```sh
cd bridge && cargo build --release
sudo install -Dm755 target/release/jwm-bridge /usr/local/bin/jwm-bridge
install -Dm644 dist/org.freedesktop.Notifications.service \
  ~/.local/share/dbus-1/services/org.freedesktop.Notifications.service
```

Only one process may own `org.freedesktop.Notifications`; disable dunst, mako,
or a desktop environment's own daemon first.

Mapping rules, all unit tested in `bridge/src/notifications.rs`:

- the `urgency` hint maps onto jwm's 0/1/2 scale, defaulting to normal;
- `expire_timeout` `-1` takes jwm's default, `0` ("never expire") becomes the
  longest card jwm draws (30 s) while the record stays in the history;
- `replaces_id` updates a record in place, so progress notifications stay one
  row and keep their identifier;
- the whole action list is forwarded in the order it was sent, which the
  specification requires to be the display order;
- `default_action` is still sent beside it, carrying the reserved `default`
  key or a lone action. It is what an older jwm reads: the bridge is installed
  separately from the compositor, so a new bridge talking to an older jwm is a
  real deployment, and a jwm new enough to read `actions` ignores the field.

jwm owns the identifiers and every close: a record emits exactly one
`NotificationClosed`, carrying the specification's reason code.

| Reason | What closed the record |
| --- | --- |
| `2` dismissed | the user dismissed the row in the notification center, or invoked one of its actions (`ActionInvoked` first, then the close) |
| `3` requested | `CloseNotification`, or the `close_notification` IPC with no explicit reason |
| `4` undefined | the history was cleared, or the 64-record cap evicted the record |
| `1` expired | only when a caller asks for it — `close_notification` with `"reason": 1` |

The *record* is what closes, not the card. A toast reaching the end of its
timeout — or clicked away — takes the card off the screen and leaves the
notification in the center, where its buttons still work. That is deliberate:
the center exists to act on what scrolled past, and a sender that has been
told "closed" is entitled to forget the notification and ignore a later
`ActionInvoked` for it, so closing every card as it faded would quietly
disarm the history's action chips. The visible consequence is that
`notify-send --wait` returns when the row leaves the center — dismissed,
cleared, or pushed out by the cap — rather than when the card fades; the
cap's close is what bounds that wait.

## Posting a toast directly

Scripts with access to the IPC socket can skip D-Bus entirely:

```sh
jwm-tool msg notify --args '{
  "title": "Build finished",
  "body": "jwm 0.2.0 · 0 warnings",
  "urgency": 1,
  "timeout_ms": 4000
}'
```

- `title` / `body` — either may be empty, not both. The body keeps at most
  3 lines; long lines are ellipsized at 80 characters.
- `urgency` — `0` low (muted stripe), `1` normal (border-gradient accent
  stripe), `2` critical (red stripe). Defaults to `1`.
- `timeout_ms` — display time, clamped to 800..30000; `0` selects the
  default 4000.
- `app`, `replaces_id` — optional; what the bridge forwards.
- `actions` — optional; the flat `[key, label, key, label, …]` list D-Bus uses.
- `default_action` — optional legacy single key, read only when `actions` is
  absent. An empty `actions` array removes every button on replacement.
  A malformed non-array value also leaves the row without buttons.

The response carries the identifier: `{"success": true, "data": {"id": 12}}`.

Related IPC: `close_notification` (`id`, optional `reason`),
`clear_notifications`, the `get_notifications` query, and the `notification`
subscription topic carrying `notification/posted`, `notification/closed`, and
`notification/action`.

## Do Not Disturb

Open the notification center with **Alt+F11**. Choose **15m**, **30m** or
**1h** next to **Quiet** to pause banners. These controls also work with an
empty history. For example, press **F2** before a half-hour meeting. The
header shows the local end time. Closing the center leaves the timer running.

| Key | Action |
|---|---|
| `F1` | Start 15 minutes of quiet |
| `F2` | Start 30 minutes of quiet |
| `F3` | Start one hour of quiet |
| `Q` or **End** | End this timer early |

Leave search or a pending group-clear confirmation with **Esc** before
using these shortcuts. Narrow displays keep the keyboard shortcuts even
when there is too little room for the buttons.

A timer can start only when Do Not Disturb is off. If **DND on** appears,
the existing manual or configured setting stays in charge. The regular
control-center switch and IPC toggle cancel a running timer. A configuration
reload that changes the setting also cancels the timer, including a change
to `true` while quiet is active. Reloading unrelated settings keeps the
deadline. Timers last for the current session only.

The timer uses the same notification rules as global Do Not Disturb.
Suppressed messages remain in history. Ending the timer leaves individual
sender mutes in place and does not replay old banners.

`toggle_dnd` (also a control-center row) suppresses toast cards and unmaps
X11 notification windows from external daemons. Suppressed notifications are
still recorded, marked in the notification center, and still emit their
`notification/posted` event.

Flipping it — from the key or the row — raises a labeled OSD card carrying
the new state. The OSD rather than a toast, precisely: toasts are DND-gated,
so a "Do Not Disturb On" toast would be swallowed by the very state it
announces.

The runtime toggle is your most recent word: a configuration reload that left
`behavior.do_not_disturb` where it was keeps the toggle, while a reload whose
value moved adopts the file and tells the bars with a `dnd/toggle` event.

jwm's own configuration-reload toast follows the same rule as any normal
notification — a quiet screen stays quiet, and the `config/reload` event
still reaches the bars. A *failed* reload is critical (urgency 2) and shows
anyway: it is the one piece of news you would rather have now than find in a
log.

## Built-in events

JWM posts its own toasts for a few state changes:

- configuration reload succeeded (short, normal) or failed (critical, with
  the parse error in the body),
- screen recording stopped (with the output path),
- GIF export completed or failed,
- audio recording started or stopped (both with the output path, once the
  recorder is actually running), and its failures (critical, so they break
  through Do Not Disturb) — see
  [audio recording](audio-recording.md).

`jwm-tool health` prints compact `notifications` for notifications operators.
