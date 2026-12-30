# Clipboard history

`Alt+Ctrl+V` (`clipboard_picker`) lists pinned copies first, followed by
recent copies. Choose an entry to put it back on the clipboard.

Each row shows a preview beside a text, link, image or pin icon. When
space allows, the right column shows the copy’s position in the full
history and its character count, line count or image size. Pinned copies
keep their pin icon even when the column is hidden. If the icon font
is unavailable, an asterisk marks a pinned copy.

On wider displays, use the arrow keys to preview a copy beside the list.
The detail pane preserves line breaks and indentation in a short excerpt.
Searching brings the matching passage into view, including matches deep
inside a long copy. Images show a larger thumbnail when available.
Click a row or press `Enter` to copy the full original. Use **Ctrl+Space**
to [combine several text copies](#combine-text-copies).

| Key | Action |
| --- | --- |
| `Up` / `Down` or `Shift+Tab` / `Tab` | move the selection |
| `Page Up` / `Page Down` | move by one page, sized for the current display and font |
| `Home` / `End` | select the first or last matching copy |
| `Ctrl+Tab` / `Ctrl+Shift+Tab` | cycle filters forward / backward and keep your search words |
| type (including `c`, `d`, and spaces) | [filter the list](#find-a-copy) by phrase, marks, pin state, content type, recency, length, size or image dimensions |
| `BackSpace` | delete one whole character from the filter, including a combined accent or emoji |
| `Ctrl+BackSpace` or `Ctrl+W` | delete the selection or the word before the caret |
| `Ctrl+U` | clear the filter and show the full history |
| `Ctrl+Z` | undo the last filter edit, including a change to the filter prefix |
| `Ctrl+Shift+Z` / `Ctrl+Y` | redo a filter edit |
| `Enter` / keypad `Enter` | copy the marked entries in order, or the highlighted entry if none are marked |
| `Ctrl+Space` / Shift+click | mark or unmark text for an ordered copy |
| `Ctrl+A` | add all matching text entries to the selection |
| `Ctrl+R` with two or more marks | reverse the entire copy order, including hidden marks |
| `Ctrl+Up` / `Ctrl+Down` with marks | [move the highlighted copy earlier or later](#reorder-marked-copies) |
| `Ctrl+Shift+Up` / `Ctrl+Shift+Down` with marks | [move the highlighted copy to the start or end](#reorder-marked-copies) |
| `F1` / `F2` / `F3` with marks | choose line breaks, spaces or commas between entries |
| `F4` / `F5` with marks | [separate entries with tabs or format one CSV row](#copy-a-table-row) |
| `F6` with marks | [format a JSON array of strings](#copy-a-json-array) |
| `F1` / `F2` | [copy a clean link or host](#copy-a-clean-link-or-host) for a selected web address |
| `F1` / `F2` / `F3` | [join lines, remove shared indentation or remove duplicate lines](#join-lines-or-remove-shared-indentation) from multiline text |
| `F4` / `F5` without marks | [format or compact one JSON array or object](#format-or-compact-json) |
| `F1` / `F2` / `F3` | copy the selected color as HEX / RGB / HSL |
| `Ctrl+P` / right click on a row | pin or unpin a copy for this session |
| `Delete` | delete selected search text or the next character. At the end of the filter with no text selected, forget the highlighted entry |
| middle click | forget the pointed entry |
| `Ctrl+Shift+Delete`, then `Enter` | clear unpinned copies across the whole history and keep pins |
| `Ctrl+Delete`, then `Enter` | clear the whole history, including pins and filtered-out entries |
| `Esc` | cancel a question, reset the marks, or close when neither is active |
| `Alt+Ctrl+V` | close the picker and discard marks |

Click inside the search field to replace the entire query, or drag to
select just part of it. Use `Left` / `Right` to move through the text
and hold `Shift` to extend the selection. The
[shared editing keys](launcher.md#edit-a-search) apply except for
`Ctrl+A` and `Ctrl+Delete`, which keep the clipboard actions above.
Undo and redo
reapply the text to the current clipboard history. They leave marks and pins
alone and cannot recover a deleted copy. The last 32 filter edits stay in
memory only while this picker is open.

## Combine text copies

Highlight a text entry and press **Ctrl+Space**, or hold **Shift** and
click the row. A number shows its place in the selection. Mark more
copies in the order you want to paste them. While any marks are active,
a plain click on a row also toggles its mark. Unmark and mark an entry
again to move it to the end.

Use the search field or filter tabs to find more entries. Marks stay in
order across filters, pin changes and new arrivals. On wider displays the
reading pane shows the order, a short preview and a **Copy** button.
**Enter** works at every width, even if the current filter hides all the
marked entries.

Press **Ctrl+A** to add every matching text entry, including those below
the visible rows. JWM keeps earlier marks in place and appends the rest in
list order, with pins first. It skips images and duplicates. For example,
filter by `type:color`, press **Ctrl+A**, then **F3** and **Enter** to copy
a comma-separated palette. If the combined result including separators would
exceed 256 KiB, the selection stays unchanged. A custom panel binding for
**Ctrl+A** takes priority.

With marks active, press **F1** for **Lines** (one line feed, the default),
**F2** for **Space**, **F3** for **Comma** (a comma and a space),
**F4** for **Tab**, **F5** for **CSV** or **F6** for **JSON**. On wider
displays you can click the same choices and check the preview. A custom
panel shortcut keeps its key. Changing the format leaves the clipboard
untouched until you copy.

For example, mark `Paris`, `Tokyo` and `Lima`, then press **F3** followed
by **Enter** to copy `Paris, Tokyo, Lima`. All spaces and line endings
inside each original are preserved. JWM adds the result to clipboard
history just like an ordinary copy. If a mark or a separator change would
put the result over 256 KiB, the previous selection and separator stay
in effect. Images cannot be marked. Removing a history entry removes its
mark too. Once the last mark is gone, the next selection starts with
**Lines**.

**Esc** resets the marks and keeps the current search. This restores
single-entry actions such as **F1** for cleaning a link. Closing the
picker discards all marks. If a custom panel binding uses **Ctrl+Space**,
use **Shift** and click instead.

### Copy a table row

Mark the cells in the order you want to paste them. The current format
appears beside the count. Choose a format, then press **Enter**.

- **F4 Tab** puts a single tab between copies. The preview shows each
  separator as an arrow. Tabs and line breaks already in the originals
  pass through unchanged and can create extra cells or rows when pasted.
- **F5 CSV** makes one comma-separated record. It wraps every field in
  double quotes and doubles any quotes inside. It keeps spaces, tabs and
  embedded line breaks, with no extra line break after the last field.
  The 256 KiB limit includes all added quotes and commas.

For example, marking `Paris, France`, `He said "hi"` and `東京` in that order
and choosing **CSV** produces `"Paris, France","He said ""hi""","東京"`.
The preview shortens long copies and shows only the host for recognized
web links. Copying uses the original fields.

**Both formats preserve formulas.** A spreadsheet may evaluate a field
such as `=2+2` when you paste or import it. For untrusted data, import the
columns as plain text. JWM copies the text without evaluating it.

### Copy a JSON array

Mark one or more texts, press **F6** and then **Enter**. Each copy becomes
a string in a compact JSON array, in mark order. For example, marking
`He said "hi"`, `東京` and `42` produces `["He said \"hi\"","東京","42"]`.
Even one marked entry produces an array. Filtered-out marks stay included.
To find the result again, open the picker and type [`is:array`](#find-json-copies).

The preview shortens long entries and hides web link paths and queries.
The copied array contains the full originals. Decoding it restores spaces,
backslashes, tabs and line endings, including CRLF. The 256 KiB limit
includes brackets, commas, quotes and escape sequences. If the encoded
result is too large, JWM keeps your previous format and marks.

### Review marked copies

Type `is:marked` or `状态：已标记` to see only the copies you have lined
up. The list keeps pins first, and the numbers on the rows show the order
you will paste. To check just the links in your selection, try
`is:marked type:link`. **Enter** still copies every marked item, including
items hidden by the current search.

To pick up the remaining text, type `type:text is:unmarked` and press
**Ctrl+A**. The newly marked rows disappear from these results. Earlier
marks keep their place. `is:unmarked` on its own also includes images,
which **Ctrl+A** skips. Both mark filters support exclusions such as
`类型：文本 －状态：已标记`.

If a mark change hides the highlighted row, use **Up** or **Down** to
choose another. **Esc** or a click outside clears all marks and keeps
the search. Even when that brings the whole list back, you can choose a
row before copying or deleting anything. These custom searches keep
**Ctrl+Tab** inactive. Incomplete filters such as `-is:mark` show no rows.
Use `literal:is:marked` to search for the field text itself.

### Reorder marked copies

Press **Ctrl+R** to reverse the whole selection. Press it again to restore
the previous order. For example, filter by `is:unpinned type:text -type:link`
and press **Ctrl+A** with no marks active. The newest copy comes first.
Press **Ctrl+R** and **Enter** to copy the results oldest first. Reversing
keeps the separator, the search and the highlighted row unchanged. A custom
panel binding for **Ctrl+R** takes priority.

With two or more marks, use **Up** and **Down** or the wheel to highlight
a numbered row. Press **Ctrl+Up** to move that copy one place earlier in
the output or **Ctrl+Down** to move it later. On wide displays, the arrow
buttons beside **Copy** show the number of the item they move. At either
end, **First** or **Last** replaces the unavailable direction.

To move a numbered copy straight to the **first** or **last** position,
press **Ctrl+Shift+Up** or **Ctrl+Shift+Down**. The other copies keep their
relative order, including any hidden by the filter. The highlighted row
stays in place. An unmarked row or a copy already at the requested end
stays unchanged. Custom panel shortcuts take priority.

The numbers and preview follow the new order, even if a filter hides some
of the marked copies. History and the clipboard stay unchanged until you
copy. For example, after marking `Paris`, `Tokyo` and `Lima`, leave `Lima`
highlighted. Press **Ctrl+Up**, **F3**, then **Enter** to copy
`Paris, Lima, Tokyo`. To put `Lima` first instead, press **Ctrl+Shift+Up**,
**F3**, then **Enter** to copy `Lima, Paris, Tokyo`.

## Join lines or remove shared indentation

Choose **Multiline** or type `is:multiline` to find a paragraph or code
snippet. Select text with at least two nonblank lines. The preview shows
the original. Click an action or press its key to copy the full result,
including lines outside the preview. **Enter** keeps the original formatting.

- **F1** joins lines. JWM trims each line, skips blank lines and inserts
  one space between lines. It keeps spacing inside each line. Adjacent
  Chinese or Japanese characters join directly, so `桌面` followed by
  `体验` on the next line becomes `桌面体验`.
- **F2** removes the exact prefix of spaces and tabs shared by every
  nonblank line. For example, lines starting with two and six spaces
  become lines with zero and four. Line endings and blank lines stay in
  place. The action appears only when the lines share indentation.
- **F3** keeps the first occurrence of each distinct line in its original
  order. For example, a list of `Paris`, `Tokyo`, `Paris` becomes two lines,
  `Paris` followed by `Tokyo`. **Unique lines** appears only for repeats
  and shows the line counts before and after, such as **3 → 2**. Case,
  spaces, tabs and exact Unicode characters matter. Repeated empty lines
  collapse to one. LF and CRLF count as the same separator for comparison.
  Each retained line keeps its original separator unless it becomes the
  last line of a copy that had no final newline.

To find lists you can deduplicate, type `is:duplicates` or `状态：重复行`.
Add `lines:3..20` to keep lists with 3 through 20 lines, including the
repeats. The filter checks each full copy independently, using the same
rules as **Unique lines**. It ignores repeats across different copies.

These keys also work on narrow screens. Custom panel and screenshot
shortcuts take priority. With marks active, **F3** still selects the comma
separator. Press **Esc** to clear the marks and return to single-copy
actions.

These actions work with LF and CRLF line breaks. Text with bidirectional
controls, other control characters besides tabs and line breaks, or
Unicode line or paragraph separators has no line actions.
A recognized color or single web address keeps its own actions.

## Format or compact JSON

Type `is:json` and select one complete array or object with no marks.
The preview shows the original. Press **Enter** to copy it unchanged,
or use a button on wide screens or its key on any screen.

- **F4 Format JSON** indents each level by two spaces, adds a space after
  each colon and uses LF line breaks with no final newline. Empty arrays
  and objects stay on one line.
- **F5 Compact JSON** removes whitespace outside strings. For example,
  `{ "id": 1e+30, "id": "a  b" }` becomes `{"id":1e+30,"id":"a  b"}`.

Both actions preserve key order, duplicate keys, number spelling, escapes
and spaces inside strings. They process the full copy, including text
outside the preview. A button appears only when its output differs from
the original and fits in 256 KiB including indentation. The new copy
enters history separately from the original.

**F1** through **F3** still apply to lines of text and can change the JSON
content. With marks active, **F4** and **F5** choose Tab and CSV instead.
Press **Esc** to clear marks. Custom panel and screenshot bindings take
priority over these keys.

## Copy a clean link or host

Select a single HTTP or HTTPS address. The preview shows the host, an
excerpt of the original address and the available actions. A taller pane
also shows the result of cleaning before you copy it. Click an action
or press its key, even on a narrow screen. **Enter** and clicking the
history row always copy the original. JWM parses the text locally and
never visits the address.

Try selecting `https://example.org/a?x=1&utm_source=mail#part`.

- **F1** copies `https://example.org/a?x=1#part`. **Clean link** appears
  when JWM recognizes tracking parameters such as `utm_source`,
  `utm_campaign`, `gclid` or `fbclid`. It preserves the spelling, order and
  encoding of the remaining fields, path and fragment.
- **F2** copies `example.org`. **Host** omits the port and uses the
  normalized host name, including Punycode for international names.

Only the original copy is available if a link exceeds 8192 bytes or
contains login credentials or bidirectional text controls. Common signature
and token fields disable cleaning and hide parameters in the detail pane.
The history row can still show sensitive text. Tracking and signature names
vary between sites. Use **Enter** when sharing a signed link or when every
field matters.

Each successful action closes the picker and records the new copy. A
shortcut assigned to a panel or screenshot still takes precedence.

## Copy a color in another format

Choose **Colors** or type `类型：颜色` to find standalone color values
from your history. A note mentioning a color, such as `border: #abc`,
stays in **Text**. To narrow the list, try `type:color #` for hex codes
or `is:pinned type:color` for colors you pinned.

Select a color to see its swatch and opacity. Click one of the three
values under the swatch, or use **F1** for HEX, **F2** for RGB
or **F3** for HSL. The keys also work when the screen is too narrow for
the preview. A custom panel or screenshot shortcut takes precedence.

For example, select `rgba(255, 0, 0, 0.5)` and press **F1** to copy
`#FF000080`, or **F3** to copy `hsla(0, 100%, 50%, 0.5)`. HEX rounds
opacity to the nearest byte. RGB and HSL include alpha for translucent
and fully transparent colors. The picker accepts three, four, six or
eight hex digits after `#`, comma-separated RGB(A) with integer channels,
and HSL(A) with numeric degrees and percentage saturation and lightness.

A successful conversion closes the picker and records the result in
history. The original follows the usual retention rules. Press and release
on the same format to copy it. Moving to another format, typing or a new
clipboard entry arriving during the click cancels it.

## Keep a copy handy

Pin text or a screenshot with **Ctrl+P**. Pinned rows appear first, newest
first within each group. Filtering still searches both groups. New copies
and recopying an older entry keep the highlight on the same item while it
remains available. Pinning alone leaves the system clipboard unchanged.

Pins last until you unpin, forget, clear history or exit JWM. Automatic
eviction skips pins. JWM reserves one slot and enough space for a maximum
size screenshot, so you can keep copying. If a pin would exhaust that
reserve, unpin another item first. The normal count and memory limits apply.

If a confirmation needs more room, it temporarily replaces the list.
Press **Esc** to return to the same search and scroll position.

Use **Ctrl+Shift+Delete** to tidy up. The question shows how many unpinned
copies will be removed and how many pins will remain. Both counts include
copies outside your current search. If everything is pinned or nothing is
pinned, the shortcut leaves history alone. After confirmation the picker
keeps your filter and the system clipboard stays unchanged.

## Find a copy

Choose **All**, **Pinned**, **Links**, **Images**, **Multiline**, **Colors**,
**Text** or **Unpinned** above the search box. On narrow screens, use the arrows
beside the current filter. The controls stay available when nothing
matches. Press and release on the same control to apply it. Drag away
or start typing to cancel the click.

For example, type `guide` and click **Links** to see copied web addresses
containing “guide”. Choose **All** to search the same words across every
copy. The highlighted copy stays selected if it still matches. Changing
filters leaves the system clipboard untouched.

Press **Ctrl+Tab** to show pinned copies, then press it again to show
links. Keep going for images, multiline text, colors, all text, unpinned
copies and finally all copies. **Ctrl+Shift+Tab** goes back one filter. The active
field appears in the search box, so you can keep typing.

Both controls change a single field at the start of the query. The filter
buttons hide during a clear-history confirmation and for custom searches
such as literal text, fields after search words or combinations of fields.
These searches stay intact. Press **Ctrl+U** for a fresh search. Switching
filters never cuts off your words to fit a field.

Type `is:pinned type:text project notes` to find pinned text containing
“project notes”. Try `type:image 1920x1080` for screenshots of that size.
Combine any of these fields with a phrase. Every field must match.

| Filter | Chinese equivalent | Matches |
| --- | --- | --- |
| `age:<15m` | `距今：＜１５分钟` | [Copied less than 15 minutes ago](#find-copies-by-age) |
| `age:1h-2d` | `时间：１小时－２天` | Copied between one hour and two days ago, inclusive |
| `is:pinned` | `状态：置顶` | Pinned copies |
| `is:unpinned` | `状态：未置顶` | Copies without a pin |
| `is:marked` | `状态：已标记` | Text [marked for a combined copy](#review-marked-copies) |
| `is:unmarked` | `状态：未标记` | Remaining text copies and all images |
| `text:error` | `文本：错误` | Text copies containing this word anywhere, ignoring case |
| `type:image` | `类型：图片` | PNG images |
| `type:text` | `类型：文本` | Text, including text that mentions an image |
| `type:link` | `类型：链接` | A single HTTP or HTTPS address |
| `host:docs.example.org` | `主机：docs.example.org` | Links on this exact host, on any port |
| `domain:example.org` | `域名：example.org` | Links on this domain or any of its subdomains |
| `is:cleanable` | `状态：可清理` | Links eligible for [Clean link](#copy-a-clean-link-or-host) |
| `type:color` | `类型：颜色` | A standalone HEX, RGB(A) or HSL(A) value with a [color preview](#copy-a-color-in-another-format) |
| `is:multiline` | `状态：多行` | Copies with two or more lines, as counted in the row label |
| `is:duplicates` | `状态：重复行` | Text eligible for [Unique lines](#join-lines-or-remove-shared-indentation) |
| `is:json` | `状态：JSON` | [One complete JSON array or object](#find-json-copies) |
| `is:array` | `状态：数组` | A JSON array, including copies made with **F6** |
| `is:object` | `状态：对象` | A JSON object |

Use `type:link guide` to find a copied web address or `状态：多行 项目`
to find a passage containing 项目. Link matching checks the text locally.
It ignores surrounding whitespace and never visits the address. The line
count ignores a single trailing line break.

Prefix a known field with `-` or `－` to exclude matches. Try
`type:text -type:link -is:multiline` to find single-line text without
standalone web links, or `类型：文本 －类型：链接 －状态：多行` in Chinese.
Exclusions are custom searches, so the filter buttons and **Ctrl+Tab**
stay inactive. `-type:link` alone still includes images. Use
`literal:-type:link` to find that exact string. A dash before an ordinary
word or an unknown field stays in the phrase.

Use repeated `text:` conditions when you remember words from different parts
of a long copy. For example, `text:timeout text:api -text:draft` finds text
containing both “timeout” and “api” in either order, with any text between
them, and excludes copies containing “draft”. The Chinese form is
`文本：超时 文本：接口 －文本：草稿`. Each value is one word without spaces.
You can combine these conditions with pins, marks, types and size filters.

A positive `text:` condition searches actual text, so it skips images even
when their displayed dimensions contain the word. An exclusion alone still
includes images. Add `type:text` when you only want text copies. The preview
can show a matching passage deep inside the original. Empty values, including
`-text:`, leave no selectable results. Use `literal:text:timeout` or
`原文：text:timeout` to find that field spelling itself. These are custom
searches, so the filter buttons and **Ctrl+Tab** leave them intact.

Fields are separate words. Both colon styles work. Other words remain
one case-insensitive phrase in the order you typed them. To find the
words `is:pinned` themselves, use `literal:is:pinned` or `原文：is:pinned`.

If a pin change or removal takes the highlighted copy out of the results,
choose another row with the arrows or edit the query. Until then, Enter,
Delete and Ctrl+P leave the remaining copies alone.

### Find JSON copies

Try `is:array text:東京` to find a [combined copy](#copy-a-json-array)
containing 東京, or `is:object age:<1h` to find objects copied in the
last hour. Use `type:text -is:json` to leave out arrays and objects.
These filters use the outermost value. For example, `[{"id":1}]` matches
`is:array` and `is:json`, while `{"ids":[1]}` matches `is:object` and `is:json`.

JWM checks the syntax of the entire copy locally. Spaces, tabs and line
breaks may surround the value. Plain numbers, booleans, strings, `null`,
trailing commas and extra content after the value do not match.
The check does not enforce a schema, unique keys or Unicode surrogate
pairing. Text searches still use the original spelling, including escape
sequences. **Enter** keeps the original formatting. Use **F4** or **F5**
for a [formatted or compact copy](#format-or-compact-json).

### Find copies by age

Try `age:<15m text:error pos:<=10` for text containing “error” among the
ten most recent copies from the past 15 minutes. Use `type:image -age:<1h`
for screenshots at least an hour old. Recopying text or an image resets
its age even if it was already the newest entry. Pinning keeps its original
capture time.

Use whole numbers with `s`, `m`, `h` or `d` for seconds, minutes, hours or
24-hour days. The [notification search](notifications.md) units work here too,
including `秒`, `分`, `分钟`, `时`, `小时`, `日` and `天`. Compare with `<`,
`<=`, `=`, `>=` or `>`, their full-width forms, `≤` or `≥`. Ranges include
both endpoints. A trailing unit applies to both numbers, so `age:1..3h`
and `距今：１－３小时` are equivalent. If the first number has a unit,
the second needs one too.

Age counts whole seconds. For example, `age:1m` matches exactly 60 elapsed
seconds. The row shows a compact age when space allows. Results and labels
stay fixed while browsing or marking rows. Editing the search or updating
history refreshes all ages together. If a background update removes the
highlighted copy from the results, use an arrow key to choose another.
**Enter** still copies any marked text in full, including hidden marks.

An incomplete or reversed range or a value above 4,294,967,295 seconds
leaves no matching rows. Age filters skip unknown and future timestamps
even in exclusions. Use `literal:age:1h` to search for the field itself.

### Find links by site

Try `domain:example.org -host:example.org is:cleanable` to find links
on subdomains such as `docs.example.org` that have removable trackers.
Select one and press **F1** to copy the cleaned link. Searching leaves
every original intact. A signed link may match the host and still have
only **F2** available.

Both site filters check the host parsed for **F2**. A match in the path,
query or fragment does not count. `domain:example.org` skips
`notexample.org` and `example.org.invalid`. Use `type:link` for a broader
search that also includes long or credentialed links.

Enter a bare host without a scheme, port, path or wildcard. Names ignore
case and a final DNS dot. International names and Punycode both work,
for example `域名：例子。测试` or `host:xn--bcher-kva.example` for
`bücher.example`. Use dotted decimal IPv4 or bracketed IPv6 such as
`host:[::1]`. Both filters match IP addresses exactly. An empty or
malformed host such as `-host:example.org:80` leaves no selectable rows.

### Filter by position, length or size

To collect short snippets, type `pos:<=5 lines:1 chars:<80` and press
**Ctrl+A**. This marks single-line text shorter than 80 characters among
the five most recent copies. With no earlier marks, **Enter** copies
just those snippets. Pins still appear first. The same query in Chinese
is `位置：≤５ 行数：１ 字符数：＜８０`.

| Filter | Chinese equivalent | Matches |
| --- | --- | --- |
| `pos:<=5` | `位置：≤5` | The five most recent entries across the whole history, including images |
| `lines:>=3` | `行数：≥3` | Text with at least three lines, ignoring one final line break |
| `chars:<80` | `字符数：<80` | Fewer than 80 Unicode code points in the original text, including line breaks |
| `words:2-4` | `词数：２－４` | Text with two to four whitespace-separated words |
| `size:>1MiB` | `大小：>1MiB` | More than one MiB of UTF-8 text or encoded PNG data |
| `width:1920` | `宽度：1920` | Images exactly 1920 pixels wide |
| `height:>=1080` | `高度：≥1080` | Images at least 1080 pixels tall |

Use `lines:1 words:2..4` to find short titles or names. JWM counts runs
of text separated by Unicode whitespace across the entire original copy.
Spaces, tabs, line breaks and nonbreaking or full-width spaces separate
words. Repeated whitespace adds nothing. Punctuation stays with the text,
so `上海，桌面` counts as one word and `上海 桌面` counts as two.
Use `type:text -words:1` to skip single words and images. On its own,
`-words:1` keeps images because they have no word count. To find the
literal text `words:2`, search for `literal:words:2`.

Use a whole number for an exact match, or put `=`, `<`, `<=`, `>`, `>=`,
`≤` or `≥` before it with no spaces. Size defaults to bytes. Append `B`
or `字节` for bytes, `K` or `KiB` for 1024 bytes, or `M` or `MiB` for
1024 KiB. Comparisons use the exact byte count even when the label rounds
it. For example, `width:>=1920 height:>=1080 size:<1M` finds large images
that take up less than one MiB.

All seven fields accept inclusive ranges. Join two whole numbers with `-`
or `..` and omit spaces and comparison signs. For example,
`pos:2-5 lines:2..4 chars:5-20` finds copies in positions 2 through 5
with 2 to 4 lines and 5 to 20 characters. The same search in Chinese is
`位置：２－５ 行数：２．．４ 字符数：５－２０`. Use `width:1280-1920 height:720..1080`
to narrow an image search or `-pos:1-3` to skip the newest three copies.

For size ranges, a single unit at the end applies to both numbers.
`size:1-2MiB` covers 1 MiB through 2 MiB. With a unit on the first
number, include a unit on the second as well. For example, use
`size:1KiB-2MiB` or `size:1KiB-2048B`. With no units, both values are bytes.

These fields use the custom search mode. Missing, invalid or reversed
bounds show no results, even in exclusions such as `-size:>`,
`-pos:2-` or `-lines:4..2`. Values must fit within 0 to 4,294,967,295
after converting any size units to bytes. Prefix the
query with `literal:` to search for the field text itself. A copy without
the requested measurement fails a positive comparison and survives an
exclusion. For example, `-width:1920` keeps text and images of unknown size.

## Pointer

With no marks active, left click on a row copies it back. The vertical or horizontal wheel browses the list (Up/Down keyboard twins). Middle click on a row selects that row and forgets it in one shot
(the pointer twin of `Delete`; no arm, and never clear-all). A middle
click on blank space is inert. Wi-Fi and Bluetooth pickers use the same
middle-click hit shape, but keep their two-press armed confirm (first
press arms, second deletes — the pointer twin of `d`).

The filter bar mirrors the launcher's, caret included, and starts empty on
every open. Row numbers keep their history positions, so a filtered list
shows gaps; with nothing matching, the panel says so instead of going blank.
The filter accepts up to 256 Unicode code points. Remove characters to
enter more after reaching the limit. Clipboard payload limits are separate.

Search covers the full text, including the part beyond the preview. When
a match would be hidden, the picker shows a short excerpt around it with
an ellipsis for omitted text. Clearing the query restores the original
previews. IPC previews always show the original prefix. Excerpts keep
combining accents and joined emoji together at the truncation point.

Searching for `café` finds the word whether the accent is part of the
letter or a separate combining mark. A space matches a run of whitespace,
control characters or hidden text direction overrides, so
`project notes` finds those words on consecutive lines or separated
by tabs. Leading and trailing spaces still count. The preview uses
the same separators, and copying the entry back preserves every
original character.

For screenshots, try `png 1920x1080`, `image 1920×1080` or the displayed
size, such as `1.2M`. Both `x` and `×` work in dimensions.

Printable characters always belong to the filter: typing `cd documents` cannot
delete entries or close the picker. The former bare `c` / `d` actions now use
`Ctrl+Delete` / `Delete`, and Space is search text. Holding Delete removes only
one entry per physical press. Both bulk actions ask for confirmation.
`Esc` or clicking outside cancels the question and preserves the
query and selection. A second Escape follows the usual close / return-to-Hub
path. If the history changes while the question is open, the confirmation is
cancelled so newly copied entries are never cleared by an older confirmation.

The list collapses whitespace into a single line. PNG rows show dimensions
when known. A background worker decodes each visible image into a thumbnail
with a maximum long edge of 256 pixels. Both panes share that texture.
The thumbnail worker only needs copies of the encoded bytes for visible
rows, including the extra row used for smooth scrolling. The original
images stay in the bounded, memory-only history.

Copying something already in the history moves it back to the top instead of
adding a duplicate — the list is "what I might paste next", so recency is the
useful order. Text and PNG share one newest-first list; identical PNG bytes
are reordered the same way. The history retains at most 50 entries and 32 MiB
of combined text/encoded PNG payloads, evicting the oldest unpinned copies first when
either limit would be exceeded. Recopying an existing entry moves it to the
front without charging its bytes twice. This is a history payload budget, not
a limit on separate backend clipboard offers or decoded thumbnail memory.
The `get_clipboard` query reports `pinned` on each entry. Its indices stay
in copy order so existing scripts can continue to use them.

## Privacy

This is a feature that remembers what you copy, so what it *refuses* to
remember matters as much as what it keeps:

- **Nothing is written to disk.** The history is in memory only (text and
  PNG alike) and does not survive a restart. A clipboard manager that
  persisted passwords to a file would be a liability, not a feature.
- **Offers marked as secrets are never recorded.** Password managers tag the
  clipboard with `x-kde-passwordManagerHint`; JWM drops those before reading
  the payload, so the password never reaches the compositor's memory at all.
  `application/x-secret` and `x-secret` are honored the same way.
- **The IPC hands out previews, not contents.** `get_clipboard` returns
  truncated, whitespace-collapsed text previews and PNG metadata (kind,
  byte size, dimensions, label) — never raw image bytes. A compromised IPC
  client cannot ask for every password or screenshot you have copied in one
  request.
- **Payloads over the caps are ignored.** Text over 256 KiB and PNG (or the
  PNG produced by decoding a JPEG/WebP/GIF/BMP/TIFF/AVIF offer) over 4 MiB are
  dropped. Other non-PNG image types beyond those six are never captured.
  Remote clipboard sharing (`jwm-remote --clipboard`) is separate: it shares
  text, images up to 32 MiB and copied files; see `docs/remote-control.md`.
- **Incoming image dimensions are bounded before decoding.** Each edge may be
  at most 16,384 pixels and the total may be at most 16,777,216 pixels. The
  decoder also receives a 64 MiB allocation budget; decoder-internal memory
  accounting depends on the format implementation. PNG offers must actually
  identify as PNG to pass through unchanged. These checks prevent a small
  compressed offer from requesting an enormous raster.

Turn it off entirely with:

```toml
[behavior]
clipboard_history = false
```

With it off, nothing is recorded and the picker refuses to open.

## How capture works

Policy is shared across backends: secret → drop; else preferred text MIME
wins when present; else `image/png`, then `image/jpeg`, then `image/webp`,
then `image/gif`, then `image/bmp`, then `image/tiff`, then `image/avif`.
JPEG/WebP/GIF/BMP/TIFF/AVIF payloads are decoded into PNG under the image
history cap before the history stores them (the picker still re-offers PNG
only). AVIF decode needs a native decoder in the `image` crate build; when
absent the offer is dropped like any undecodable payload. HEIC/HEIF and
JPEG XL (`image/heic`, `image/heif`, `image/jxl`) are not accepted: the
bundled `image` crate has no decoder for those formats, so preferring the
MIME would only drop every such offer.

On X11 the clipboard is not storage but a protocol: the copying application
keeps the data and hands it over on request. JWM therefore watches CLIPBOARD
ownership through XFIXES, asks each new owner for its target list, and only
requests the payload when that list is text or PNG and carries no secret
marker. Putting an entry back means *becoming* the owner and answering
requests for as long as JWM holds the selection. Each external owner is read
through a new temporary requestor window, so a late reply from an older owner
cannot cross into a newer password-manager offer and bypass its secret
marker.

In Wayland sessions, copies from XWayland applications enter the same
history as copies from native clients. JWM checks the session's X server
and the external owner, then requests a fresh target list on a private
connection. A secret marker on either list suppresses capture. The reader
stops if ownership changes and leaves paste requests to the XWayland
bridge. Selecting text for middle-click paste (PRIMARY) does not add it to
clipboard history.

Screenshots published to the clipboard are also recorded into history. On
X11, JWM ignores its own selection ownership for capture (so serving an entry
back does not loop), which means screenshot PNG must be recorded explicitly
after a successful publish — otherwise those images would never appear in the
picker. On Wayland, `wl-copy` becomes an external owner, so capture may also
see the same bytes; byte-identical dedup makes the double record a reorder or
no-op.

On X11 with a `clipboard_image_sender`, the screenshot completion worker
offers the PNG immediately and tags the completion as already offered. The
main-loop poll still re-offers (reclaim / history gate) before recording; if
that second offer fails, the toast stays a success — the clipboard already
holds the PNG — and history is still recorded. Without a sender (Wayland), the
worker only returns bytes; the poll makes the first offer, and a failed land
keeps the honest Failed toast.

The native X11 owner implements the required ICCCM `TARGETS`, `TIMESTAMP`, and
`MULTIPLE` conversions. It obtains a real server timestamp before every
ownership change and rejects requests from an older ownership period. Large
text and `image/png` data uses INCR in both directions: outgoing chunks follow
the server's advertised request limit, while incoming text is retained only up
to 256 KiB, incoming history PNG up to 4 MiB, and oversized transfers are
still drained to their terminator so the source application is never left
blocked. Concurrent and stalled transfers have per-client, count, byte, and
inactivity bounds.

On Wayland JWM *is* the selection owner's counterpart: a client setting the
clipboard is announced through smithay's selection handler, and JWM asks that
client for the text or PNG over a pipe. The announcement arrives one step
before smithay records the selection, so the read is deferred by one turn of
the event loop — asking inside the handler always answers "no selection".
Reading and writing both happen on threads: the other end is another process
that writes at its own pace, and a compositor that waited would stall every
client with it. Re-offering a PNG (and picker activate / `clipboard_copy`)
uses the compositor-native data-device `image/png` offer; `wl-copy` remains
the fallback when that path is unavailable. Asynchronous screenshot publish
returns PNG bytes from the worker and defers the *first* offer to the
main-loop completion poll when no X11 image sender is present
(`offer_clipboard_png` → `set_clipboard_png`, then `wl-copy`). When an X11
sender already offered on the worker, the poll re-offers but soft-succeeds
on re-offer failure so the toast stays honest. Nested Wayland backends share
the same native path as activate/IPC. Completed native copies enter history in
selection order, even if several arrive before the next history update. A JWM
offer or XWayland ownership change retires older pending native reads, so a
slow predecessor cannot replace the entry the user just selected or copied.

The X11 watcher runs on **its own X connection and thread**, not the window
manager's.
Selection traffic is a conversation with other clients — a conversion waits
for the owner to answer — and a slow or hostile clipboard owner must never be
able to delay a frame. The worker sleeps in one poll over its X socket and an
internal eventfd, so an idle clipboard has no periodic wakeup. On JWM restart
or exit it uses `CLIPBOARD_MANAGER`/`SAVE_TARGETS` when a desktop clipboard
manager exists, continuing to serve direct or INCR requests until that manager
has taken ownership. The handoff and worker join are bounded, so a broken
manager or X connection cannot block shutdown indefinitely.

Support by backend:

| Backend | Capture | Serve |
| --- | --- | --- |
| `x11rb`, `xcb` | yes (text + PNG) | yes (text + PNG) |
| `wayland-udev`, `wayland-x11`, `wayland-winit` | yes (text + PNG) | yes (text + PNG native; `wl-copy` fallback) |

Every backend is wired. A backend that could not start its watcher logs the
reason and runs without a history rather than failing the session; activating
a row then reports that the backend cannot set the clipboard rather than
pretending to have done it. Text entries can still arrive through
`clipboard_record` (text-only).

Native X11 clipboard contract tests (`native_*` in the x11rb and xcb clipboard
modules) spawn their own isolated Xvfb and pass that display into
`Clipboard::start` / `connect`, so they run in the default `cargo test` suite
when the `xvfb` package is installed.

## IPC

```sh
jwm-tool msg get_clipboard
jwm-tool msg clipboard_copy --args '{"index": 1}'
jwm-tool msg clipboard_record --args '{"text": "hello"}'
jwm-tool msg clear_clipboard
```

`clipboard_copy` puts a history entry back on the clipboard by index — the
same thing the picker's `Enter` does, available to bars and scripts. Image
entries are re-offered as PNG; `get_clipboard` still returns metadata only.

`clipboard_record` is how a backend helper or a script feeds **text** into the
history; callers are responsible for dropping secret-marked offers before
calling it. The `clipboard` subscription topic carries `clipboard/changed`
whenever the history actually changed.

`jwm-tool health` prints compact `clipboard` for clipboard operators.
