# Calendar

Press **Alt+F9** or click the status bar clock to open the calendar.
Select a day to see its weekday, ISO week number and distance from today.
Choose **Copy date**, **Enter** or **Ctrl+C** to copy a date such as
`2026-12-31`. The card stays open so you can check another date. Moving
the selection or browsing a month leaves the clipboard untouched.

The calendar opens on today. Its clock and date reflect the time it
opened. Reopen it to update them. The month stays six weeks tall, with
Monday first, so the controls stay put as you browse. A ring marks today
and a filled circle marks your selection. The dimmer dates belong to
adjacent months. Selecting one takes you to that date.

## Browse a year

Click the month heading or press **Y** to see all twelve months. Use
the arrow keys to move by one month or one row. **Page Up**, **Page Down**
and the wheel change years. The **Today** button highlights the current
date. **Enter** opens the highlighted month without copying.
Press **Esc** or click **Back** to leave the date and any range unchanged.

On larger screens, click a numbered day to select it directly. Click the
month name to keep your preferred day of the month. Moving from January 31
to February shows its last day, and opening March brings back the 31st.
On smaller screens each tile opens a month and dots show its calendar.
The smallest text-only panels keep the month navigation keys.

To compare dates several months apart, mark a day with **Space**, open
the year and browse. The highlight previews the interval from the marked
day. Open the month or pick a numbered day to set the other end, then use
**Enter** in the month view to copy the range.

## Select a whole week

In the month view, click a week number to select that row from Monday
through Sunday. Press **W** to select the week of the highlighted day.
**Ctrl+Up** and **Ctrl+Down** select the preceding or following week.
These actions replace any existing range and leave the clipboard untouched.

Week numbers follow ISO 8601. For example, January 1, 2027 falls in
**2026-W53**. The month stays in view when the week crosses its boundary.
Press **Enter** to copy `2026-12-28/2027-01-03`. Press **Space** or
click **Clear** to return to a single date.

## Select a whole month or quarter

In the month view, press **M** for the month containing the highlighted
day or **Q** for its calendar quarter. Quarters start in January, April,
July and October. The first day becomes the range anchor and the last
day is highlighted. These shortcuts replace the current range without
copying it.

Use **Ctrl+Left** or **Ctrl+Right** for the previous or next whole month.
Use **Ctrl+Page Up** or **Ctrl+Page Down** for the previous or next whole
quarter. These keys also work from a single day. For example, from
February 2024, **M** selects February 1–29. Press **Q** and then **Enter**
to copy `2024-01-01/2024-03-31`. Press **Ctrl+Page Up** and then **Ctrl+C**
to copy `2023-10-01/2023-12-31`.

Use **Shift+Left** to shorten the range by one day, or **Space** to keep
only the highlighted day. Plain arrows and the wheel still move the
highlight while keeping the anchor in place.

## Copy a date range

Choose a date and press **Space** or click **Range** to mark one end.
Click another day, use **Shift** with an arrow key, or change months or
years to move the other end. The highlighted interval includes both dates.
The footer counts calendar days and, when space permits, weekdays
(Monday through Friday, including any holidays).

Press **Enter**, **Ctrl+C** or the copy button to copy an ISO 8601 interval.
For example, starting on January 1, 2027 and pressing **Shift+Left** selects
two days. Copying gives `2026-12-31/2027-01-01`, with the earlier date first.
The range stays selected so you can adjust it. **Space** or **Clear** returns
to a single day without changing the clipboard. Closing the card discards
the range.

## Keyboard

| Key | Action |
| --- | --- |
| `Shift+Left` / `Shift+Right` | Select the previous or next day. |
| `Shift+Up` / `Shift+Down` | Select the same weekday one week earlier or later. |
| `Left` / `Right` | Browse the previous or next month. |
| `Up` / `Down`, `Page Up` / `Page Down` | Browse the previous or next year. |
| `t`, `Home` or `End` | Select today. |
| `Y` | Open the year view or leave it without changing your selection. |
| `W` | Select the whole week, Monday through Sunday. |
| `Ctrl+Up` / `Ctrl+Down` | Select the previous or next whole week. |
| `M` / `Q` | Select the whole month or calendar quarter. |
| `Ctrl+Left` / `Ctrl+Right` | Select the previous or next whole month. |
| `Ctrl+Page Up` / `Ctrl+Page Down` | Select the previous or next whole quarter. |
| `Space` | Mark the current day as a range endpoint, or clear that mark. |
| `Enter` or `Ctrl+C` | Copy the selected day or range in ISO format. |
| `Esc` | Return to Control Center if you opened the calendar there, or close the card. |
| `Alt+F9` | Toggle the calendar. |

Monthly and yearly navigation remember the day you chose. For example,
starting on January 31 in a leap year, press **Right** twice to visit
February 29 and March 31. Choosing a specific day sets a new preference.

## Pointer

Use the arrows next to **Today** or the vertical or horizontal wheel to
change months. Hold **Shift** while scrolling to change years. The weekday
headers **Mo** through **We** go back one year and **Fr** through **Su**
go forward one year. Click **Today** or the clock to return to today.
Press a date or a button and release on the same target to choose it.
Move away before releasing to cancel.

On very small outputs the calendar falls back to text with the selected
date in the heading. Its blank edge cells change the month. All keyboard
gestures remain available.

The status bar clock's right button toggles seconds on the clock itself.
`jwm-tool health` shows the open panel in its compact `system_ui` summary.
