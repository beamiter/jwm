# Native notes and image viewer

JWM includes two native Rust applications with Cairo/Pango rendering. Both run
on X11 and Wayland and appear in the application launcher. The source installer builds and installs both,
then registers their defaults in `$XDG_CONFIG_HOME/jwm-mimeapps.list` (normally
`~/.config/jwm-mimeapps.list`). These defaults apply when
`XDG_CURRENT_DESKTOP=jwm`, as set by JWM's session entries. Shared desktop
preferences are preserved. Release bundles register Open With entries; as with
the player, they do not modify user MIME preferences.

Both apps follow the sidebars' self-drawn GUI route: Cairo paints surfaces and
line icons, Pango shapes and lays out text, and shared scene/hit-region code
handles interaction. Ordinary application windows use winit for native X11 and
Wayland xdg-shell events and softbuffer for software presentation. They do not
link GTK, GDK, WebKit, Lua or mpv. GIO is used for atomic file saves, etags and
the system trash; it does not create GUI widgets.

The dark header contains the app name, document title and window controls; the
toolbar below contains file/view actions. Drag empty header space to move the
window, double-click it to maximize/restore, or drag a window edge to resize.
Right-click the header for the window menu. Close follows the same
save/prompt path as Ctrl+W. Window requests go through the native window system.
Rendering and pointer coordinates account for the window's display scale.

Press **Ctrl+K** in either app to search the commands available in the current
window. Search by title, alternate wording or shortcut, then select with
Up/Down or Page Up/Page Down and press Enter, or click a result. Escape
restores the preceding editing or viewing state.

Type `key:any` to browse commands with shortcuts or `key:none` for commands
without one. Try `快捷键：有 全屏` in Image Viewer or `快捷键：无 最小化` in
either app.

Start with `key:Ctrl` to see actions with a Ctrl shortcut. Add words to
narrow the list, such as `key:Ctrl+Shift preview` in Notes. A complete
shortcut matches exactly. For example, `key:Ctrl+S`
selects Save, while `快捷键：Shift＋Ctrl＋Ｓ` selects Save As.
In Image Viewer, try `key:F11` for fullscreen. The document outline and
line jump keep their own search rules.

The command palette and document outline show the selected position and
total matches. With an empty query, Home and End select the first and last
results. Otherwise they move the text cursor. Press **Ctrl+U** or click the
clear button to reset the field in either panel or in **Go to line**.
Ctrl+Z restores the cleared text. Builds with the optional accessibility
feature expose the query focus, current result, position, available actions
and empty results through AT-SPI.

Text editing supports selection, clipboard shortcuts, Unicode grapheme deletion,
undo/redo, wrapping, scrolling and platform IME composition/candidate placement.
The shared self-drawn file picker supports directory browsing and a path field
(with `~/` expansion); Enter opens the path or directory, and Escape cancels.
Tab moves through dialog buttons; Enter activates the focused button.
Saving over an existing file requires confirmation. It uses the same rendering
stack as the apps. Clipboard access on Wayland requires compositor data-control
support. File drops use the window backend's drop events.

## Notes

Run `jwm-notes` for the notebook, or `jwm-notes -- FILE…` to edit text files.
The notebook stores individual UTF-8 files under
`$XDG_DATA_HOME/jwm/notes` (normally `~/.local/share/jwm/notes`), with private
file permissions. New notes use Markdown (`.md`). The notebook also discovers
existing `.txt` and `.markdown` files, with case-insensitive extensions. Titles
come from the first nonempty line. Changes save after
700 ms of inactivity, and before switching notes or closing. Search matches the
full text. Delete moves a note to the system trash after confirmation.

Run `jwm-notes --notebook DIR` to open an existing local directory as a managed
notebook. To open a particular member, use `jwm-notes --notebook DIR -- FILE`.
`FILE` may be relative to `DIR` or an absolute path within it. Notes checks the
directory identity and accepts member paths through real directories. Each
notebook has its own search, attachments, and history. Repeated launches of the
same notebook use its Notes instance on the current display. If the notebook
directory is replaced while editing, Notes keeps pending edits for recovery.
Moving a scoped note to the trash requires a source directory controlled by
the current user.

Save As preserves an opened Markdown file’s extension and defaults new managed
notes to `.md`. External plain text files default to `.txt`.

Externally opened files use explicit save and prompt before closing unsaved
changes. Saving checks the file's etag to detect external modifications;
conflicts keep the editor open so the user can save a separate copy. UTF-8 BOM
and Windows CRLF line endings are preserved. Editing does not silently
normalize unrelated lines in mixed LF/CRLF files. Enter follows the current
line's terminator, or inherits the preceding line's terminator on an unterminated
last line. Without an existing line break it defaults to LF. Invalid UTF-8,
directories and files over 8 MiB are rejected. Automatic note saves use atomic replacement and
retain a previous version as a `~` backup beside the file. In-place saves
confirm file and directory sync before marking the editor clean. If confirmation
fails, the editor keeps the pending changes available for retry or recovery.

Portable tags use standalone Markdown comments, for example
`<!-- jwm-tags: work, 中文 -->`. Edit the footer in the normal source editor and
save as usual. Ctrl+F accepts leading filters such as `tag:work tag:中文 invoice`.
Every named tag must match, and the remaining text uses the existing
case-insensitive literal substring search. Queries without leading tag filters
retain that ordinary full-text behavior. Tag names use letters, numbers, combining accent marks and
`-`, `_`, `/`, `.` with at most 64 characters each. Matching ignores case.
Duplicate names collapse. A document supports at most 64 distinct tags.
Malformed metadata lines, fenced/inline code examples and unsupported names
contribute no tags. An invalid `tag:` query yields no results. Metadata remains
in the Markdown file through renames, moves and copying.

Notebook search updates a private SQLite FTS5 index on a background worker.
The index lives in `$XDG_CACHE_HOME/jwm/notes-search` (normally
`~/.cache/jwm/notes-search`) and can be rebuilt from the Markdown files. Each
search checks current file versions, refreshes changed content and removes stale
entries. Very short searches scan cached text. If the cache is unavailable,
search scans the notebook files. Notes checks a result's file version again
when opening it.

The notebook supports stable wiki links. Ctrl+Shift+L explicitly appends a
`<!-- jwm-document-id: 32-hex-digits -->` metadata footer when needed and copies
`[[id:…|title]]` to the clipboard. Paste that link into another note and press
Ctrl+Enter with the caret inside it to open its target. Ctrl+Shift+B shows notes
that contain links to the current document in the result list. Enter opens a
selected result. Markdown bytes preceding the added footer are preserved.

Files excerpt citations also open with Ctrl+Enter or **打开链接**. Notes sends
the citation to Files on the current display, where the saved excerpt opens
in its owning knowledge space. Any unsaved edits stay in the Notes editor.

Document IDs travel with Markdown through renames, moves and version control.
Targets must remain within the notebook root, including its subfolders. A copied
note with the same ID creates an explicit ambiguity error. Remove the copied
note’s ID footer and generate a fresh link for its new identity. Missing targets,
malformed IDs and incomplete indexes produce errors. The explicit actions use a
private SQLite cache under `$XDG_CACHE_HOME/jwm/notes-knowledge` and leave any
legacy notebook cache in place. The background worker supports notebooks such as
the tested 10,000-note fixture, checks up to 250,000 directory entries and 32
subfolder levels, and reads each eligible note up to 8 MiB. Symlinks are excluded.
It reuses parsed IDs and links when the file version matches and reconciles
changed, added, removed and moved notes on the next action. One knowledge worker
and one latest pending request are
allowed. Editing, navigation or closing cancels obsolete requests, and results
are checked against the current document version and editor revision before
changing navigation or the clipboard. Saves keep their existing ordered durability
confirmation. Fenced and inline code examples are excluded from knowledge links
and document-ID metadata.

In a managed notebook, **Ctrl+Shift+D** opens the note for the current local
date under `Daily`. The first open creates the file and subsequent opens reuse
it. Use **Ctrl+Shift+T** to select **研究记录**, **工程验证**, or a read-only
Markdown template from `$XDG_CONFIG_HOME/jwm/notes/templates`. The built-in
templates open a new draft at the research question or engineering claim.
An optional `daily.md` template seeds
new daily notes. Template drafts expand `{{date}}`, `{{time}}` and `{{cursor}}`
and can use templates up to 256 KiB. **Ctrl+Shift+Q** saves a separate note under
`Captures`, keeping the current document, edits and caret available.

In a managed notebook, use **Ctrl+Shift+A** to import a file and insert a
portable relative Markdown link at the caret. The private `.jwm-attachments`
directory stores immutable SHA-256 objects. Files with identical bytes share
one object. Keep this directory with the notebook when moving its Markdown.
Ctrl+Enter inside a link opens a verified read-only text or byte preview. The
background import and open jobs check source identity and can be cancelled.
Each attachment can be up to 64 MiB. The notebook store is limited to 256 MiB
and 1024 objects. Stored objects are retained for history and external links.

| Shortcut | Action |
| --- | --- |
| Ctrl+Shift+L | Copy stable wiki link, adding document metadata on first use |
| Ctrl+Enter | Open the wiki link, attachment, or Files excerpt citation at the caret |
| Ctrl+Shift+B | Show backlinks in notebook results |
| Ctrl+Shift+A | Import a managed notebook attachment |
| Ctrl+Shift+D | Open today's managed daily note |
| Ctrl+Shift+T | Create a separate draft from a built-in or configured template |
| Ctrl+Shift+Q | Capture a separate note without changing the current editor |
| Ctrl+N | New note |
| Ctrl+O | Open text file in another window |
| Ctrl+S | Save |
| Ctrl+Shift+S | Export note / save text file as |
| Ctrl+F | Search the notebook, or find text in an external document |
| F5 | Refresh the notebook list, or reload a clean external file from disk |
| Enter / Shift+Enter in find, F3 / Shift+F3 | Next / previous document match (wraps) |
| Escape | Close document find and return to the selected source match |
| Ctrl+G | Jump to a source line or to a line and column |
| Ctrl+Shift+O | Search the current document's Markdown headings and jump to the source |
| Ctrl+Shift+P | Toggle Markdown split preview |
| F6 | Switch focus between the source and visible Markdown preview |
| Ctrl+Backspace / Ctrl+Delete | Delete the previous / next word (or the selection) |
| Ctrl+Z / Ctrl+Shift+Z | Undo / redo |
| Ctrl+W | Close, checking unsaved changes |

### Go to line

Press **Ctrl+G** in a notebook note or external document. You can also open
the command palette with **Ctrl+K** and search for **行号** or **goto**.
Enter `12` to reach the start of line 12, or `12:3` for the third column.
Full-width input such as `１２：３` works too. Paste one position at a time.
The field ignores surrounding whitespace and rejects embedded line breaks.
Press Enter or click the highlighted destination to move the caret in the
source editor.

Positions start at one and include unsaved changes. Soft wraps do not add
lines. Each CR, LF or CRLF starts a new line. A tab, a letter with a combining
accent or a joined emoji each counts as one column. You can move to the end
of a line, including column one on an empty line. For an invalid address,
the panel shows a correction and keeps the field open. Escape preserves your
original focus and selection. Jumping leaves the document and undo history
intact.

### Document outline

Press **Ctrl+Shift+O** in a notebook note or external file, or search **大纲**
or **outline** in the command palette. The outline starts at the heading
above the caret and includes unsaved text. Each row shows the heading level
and source line so that repeated titles remain distinguishable. The list
follows document order. Type words in any order to filter by title, level or
line number. For example, `h2 计划` finds second-level headings containing 计划.

Use Up/Down, Page Up/Page Down or the wheel to browse. Press Enter or click
a heading to place the caret at its source. Escape preserves the original
selection and focus, including in the preview. Navigation leaves the text
and undo history untouched. The outline parses documents up to 256 KiB
and displays the first 256 nonempty headings, with up to 160 characters
per title. Text in code fences and front matter is excluded.

### Markdown preview

Use **MD 预览** in the toolbar or Ctrl+Shift+P for a live, independently
scrollable source/preview split. The preview follows unsaved edits and never
changes the document. With the split visible, press **F6** to switch between the
editor and preview without moving the caret or selection. In the preview, use
Up/Down, Page Up/Down, or Home/End to navigate; press Escape or F6 to resume
editing. Clicks and IME commits in the read-only preview do not edit the source.
Opening another note resets preview state and scroll position.

The native Pango renderer supports headings, emphasis, inline/fenced code,
lists, task markers, quotes and basic table text (not a browser table layout).
Raw HTML is displayed literally; links are underlined but not opened, and images
show alt-text placeholders without reading local files or contacting the network.
Preview parsing is cached by document revision and limited to 256 KiB. Larger
sources remain editable. Opening, saving and Save As enforce an 8 MiB limit on
actual encoded file bytes, including UTF-8 BOM and CRLF expansion. Reads are
bounded even if the file grows after the initial metadata check; changes during
reading are rejected. If edits exceed the save limit, saving reports an error
without modifying the original/destination file or discarding the unsaved buffer.
Shorten the content before retrying; oversized input is never silently truncated.

Top-level fenced `mermaid` blocks render offline in the normal preview. The
current renderer supports flowchart, sequence, class, ER and state diagrams;
up to four diagrams are composed with the surrounding Markdown and share its
scroll position. Editing, opening another note, hiding preview, resizing or
changing display scale cancels obsolete work and invalidates its raster cache.
Malformed, unsupported, forbidden or expired diagrams retain readable source
in the preview. Rendering never changes note bytes or runs a browser/script.
Interactive links and diagram configuration directives are disabled. Each
request is limited to 64 KiB, 256 nodes, 512 edges and four million output pixels,
with bounded worker time/memory. HTML/image output and external SVG resource
resolution are rejected. This is a tested subset of Mermaid syntax, not full
upstream conformance. The own-executable worker is Linux-specific and prepares
bounded regular DejaVu/Noto CJK system fonts before denying further file and
socket access; missing required fonts leaves the source fallback visible.

This is Markdown rendering, **not TSX execution**. React/TSX live preview needs a
separate isolated runtime and remains planned; the editor does not run project
scripts, install npm dependencies or execute embedded JavaScript.

## Image viewer

Run `jwm-image-viewer -- FILE…`, use Ctrl+O, or drop files onto its window.
Opening one file also lists supported images in its directory; opening several
files browses only those files. Directory scanning and image decoding happen on
a worker thread. Rapid navigation keeps one active decoder and coalesces pending
requests. The viewer applies EXIF orientation and limits images to 64 million
pixels and 256 MiB of application-managed decode, rotation and conversion pixel
buffers. It rechecks the source file on completion. The worker prefetches up to
two neighboring images within a 64 MiB speculative pixel budget and validates a
cached image against the current file before displaying it.

`JWM_IMAGE_DISK_CACHE=1` enables a shared raster disk cache in the viewer and
Files. Compatible PNG/JPEG originals can be reused across process launches.
Quick Preview and thumbnails also store fitted rasters by exact decode recipe.
Each application opens and revalidates the source before presenting cached
pixels. Corrupt records are discarded and written again on a later decode.

Cached pixels remain in the private `jwm-image-rasters-v1` directory under
`$XDG_CACHE_HOME` or `~/.cache`. The directory is limited to 128 MiB and
256 records, with at most 4 MiB of pixels per record. Applications continue
through the memory/decode path when disk persistence is disabled or unavailable.

The normal viewer passes a verified read-only file descriptor to a separate
Linux decoder process. It bounds CPU, address space and reply size, rejects
opening additional paths and sockets, and cancels obsolete decode requests. The
parent seals the result buffer and checks dimensions and byte length before
mapping the pixels privately into Cairo. Compatible static PNG and JPEG
share their decode implementation with Files Quick Preview. The sandbox runs
on Linux x86-64 and AArch64 with seccomp
and close-range support. Current verification covers Linux x86-64.
PNG, JPEG, WebP, GIF, BMP, TIFF, ICO and PNM/PPM/PGM/PBM/PAM are supported.
Animated formats display their first frame. Rotation and mirroring change only
the view.

PNG and JPEG decoding converts supported embedded RGB and grayscale ICC
profiles to sRGB for both Viewer and Files Quick Preview. TIFF profiles are
also handled in the Viewer's worker. Profile evaluation is limited to 1 MiB.
Unsupported or invalid profiles fall back to ordinary sample display. Shared
rasters use new cache recipes for the normalized pixels, and cropped PNG
exports include their sRGB profile while preserving straight alpha.

Press **C** to start a crop with a centered selection. Drag a new selection over
the image, or use the arrow keys to move it one pixel at a time. Hold Shift with
the arrow keys to resize. The selection stays tied to the image when zooming,
panning, rotating or mirroring. Press Enter or Ctrl+Shift+S to save an RGBA PNG
with the current rotation and mirroring, or press Escape to leave crop mode.
Export checks the source version again, writes a separate file and rejects an
existing destination. The crop budget is 64 MiB of RGBA pixels. The destination
filesystem needs anonymous temporary file and hard-link support for atomic publication.

Use **G** for the thumbnail grid or **T** for the filmstrip. The grid scrolls
with the wheel. Its arrow keys, Page Up/Down and Home/End move focus without
decoding a full-size image. Enter or a click opens the chosen tile. Escape
returns to the current image. On the filmstrip, click a tile or scroll over
the strip to move between images.

At most two thumbnail workers prioritize visible items, cancel obsolete pages,
and use the decoder sandbox. Thumbnails are at most 192 pixels on their longest edge.
Compatible JPEGs can use reduced decoding when the native JPEG backend is
available. The viewer periodically rechecks the visible page's file versions
and uses at most 12 MiB for its in-memory thumbnail cache.

| Shortcut | Action |
| --- | --- |
| Ctrl+O | Open images |
| Left / Right, Page Up / Page Down | Previous / next (wraps) |
| Home / End | First / last image in the current order (no reload at the endpoint) |
| Space | Next image |
| + / - or Ctrl+wheel | Zoom (5%–1600%) |
| 1 | Original size (one image pixel per backing pixel, including HiDPI) |
| F / 0 | Fit to window |
| R | Rotate clockwise |
| H / V | Mirror horizontally / vertically in the view |
| C / Enter / Esc | Start crop / save cropped PNG / leave crop mode |
| G / T | Toggle grid / filmstrip |
| F11 / Escape | Toggle / leave fullscreen |
| Ctrl + scroll | Zoom around the pointer; image edges limit panning |
| Drag image or two-axis scroll | Pan a zoomed image |
| Ctrl+W | Close |

## Build separately

The apps use a separate Cargo package and lockfile, like JWM's shared shell and
bars, to keep application dependencies out of the compositor workspace. Building
these apps requires Rust 1.92+ and the same Cairo/Pango/GLib development libraries
as the shared sidebars, plus X11/Wayland and xkbcommon runtime libraries. GTK4
and Ubuntu 24.04 are not required.

```bash
sudo apt-get install libcairo2-dev libpango1.0-dev libglib2.0-dev libxkbcommon-dev pkg-config
cargo build --locked --release --manifest-path crates/jwm_apps/Cargo.toml \
  --target-dir target/native-apps
target/native-apps/release/jwm-notes
target/native-apps/release/jwm-image-viewer -- /path/to/photo.jpg
```

The full installer is `bash scripts/install-jwm.sh`. Its `--skip-jwm` option
also skips these apps. The desktop IDs are `org.jwm.Notes.desktop` and
`org.jwm.ImageViewer.desktop`, matching their Wayland application identities.

To install only these two apps for the current user, without rebuilding JWM or
requiring sudo, run `bash scripts/install-native-apps.sh`. This installs binaries
to `~/.local/bin`, desktop entries to the user's applications directory, and
sets JWM-specific text/image defaults. Use `--debug` for a development build.

Add `--with-media` to install the native GTK4/GStreamer
[Music](../crates/jwm_music/README.md) and [Video](../crates/jwm_video/README.md)
desktop entries as well. These entries are offered in application menus and
file manager Open With lists. The media build requires GTK4/GStreamer
development packages, playback plugins and `ffprobe` for catalog metadata.

## Verification

Run the data-model/editor tests and isolated native-window regressions:

```bash
cargo test --locked --manifest-path crates/jwm_apps/Cargo.toml --target-dir target/native-apps
python3 scripts/test-native-apps.py
python3 scripts/test-native-apps-wayland.py --scale 1
python3 scripts/test-native-apps-wayland.py --scale 2
```

The X11 test needs Xvfb, xdotool, xclip, ImageMagick and Pillow; the Wayland test needs
Sway, wtype, grim and Pillow. Each creates a private display, session bus and
application-data directory, and never controls an existing desktop.

### External-document find

External UTF-8 documents have a **查找 Ctrl+F** toolbar button and a single-line
find bar with match count, previous/next and close controls. Search is literal,
case-sensitive and non-overlapping (not regular expressions). Unicode matches
are selected and scrolled into view; query input, including IME, never dirties
the source or enters its undo history. Escape retains the selected match so
ordinary editing can continue. Empty and missing queries do not change source
selection. To search the selected text without copying it, select a short,
single-line term in the document and press Ctrl+E. The selected occurrence
stays current and the clipboard is unchanged. In the notebook, Ctrl+F
focuses the notebook filter. Press Down
(or Up to start at the last result) to highlight a matching note, then Up/Down
to move and Enter to open it. If you scroll the highlighted note out of view,
the first Enter only brings it back into view. Ctrl+F returns to the filter;
Escape returns focus to the editor without opening the highlighted note.
After changing notebook files from another editor, use **刷新列表 F5** to
refresh the current filter without reloading or saving the document you are editing.

In an external document, F5 or the circular-arrow toolbar button reloads the
current path, including external atomic replacements. It never writes to disk
or discards unsaved edits. If saving conflicts, save a separate copy and reopen
the original; use a genuinely different filename. Saving to the original through
a symbolic link still checks for outside edits, and Save As refuses a destination
already open in another Notes window. When the disk text changes,
reloading resets the selection, undo history and find state but keeps the code-font
and Markdown-preview toggles. A failed reload leaves the existing buffer unchanged.

### Code-text view and document status

External documents have an **等宽代码** button to switch the source pane to
Pango's `monospace` font family. The **主题正文** button restores the theme font.
Theme font size, soft wrapping, selection and UTF-8 editing remain unchanged;
notebook prose keeps its theme font. This is a presentation toggle, not syntax
highlighting or TSX execution. No project scripts, packages or network requests
are run.

The external-document status bar reports one-based logical line and Unicode
extended-grapheme column (字素列), UTF-8/BOM and saved newline convention. CRLF
is one line break; CR and LF also delimit logical lines. Soft wraps do not add
logical lines, and a tab counts as one grapheme, not its visual screen width.
Mixed newline text is identified without conversion. Statistics are cached by
document revision and cursor location. Moving the cursor recalculates its logical
position from the text prefix, so very large files can incur extra work per move.
Home/End use the same logical line boundaries, including bare CR. Changing
views does not dirty the file.
Line-number gutters and an unwrapped horizontal-scroll mode are not included.

### Code-view indentation

Only in the external document's **等宽代码** view, Tab with a selection prefixes
each touched logical line with one tab. A selection ending exactly at the next
line's start excludes that line. The selection expands to the affected whole
lines and keeps its direction. Shift+Tab removes one leading tab or up to four
leading ASCII spaces per selected line, or just the current line without a
selection. Tab without a selection inserts a tab at the caret. Each multiline
indent/outdent is one undo transaction; existing LF, CRLF and CR separators
are retained and CRLF counts as one break.

Enter uses the document's line-break policy and copies the current line's
leading spaces and tabs up to the insertion point. It does not copy indentation
after the caret, add bracket-dependent indentation, or reformat the document.
Automatic indentation is specific to code view. None of these operations
execute source code.

### Experimental Notes accessibility

Build the native app with `--features accessibility` in `crates/jwm_apps` to
enable its AccessKit adapter. This is opt-in; neither the default build nor the
image viewer exposes a new accessibility tree.

The Notes tree exposes focus on the notebook search field, activation of named
result buttons currently visible in the sidebar, and focus on the editor after
a successful document switch. Scroll the sidebar to expose more results. A
result retains its identity while visible even if it is reordered; a result
that leaves the viewport is published as a new node if it later comes back.
Result names are the same visible note titles shown by the sidebar. The
accessibility tree does not provide the note body, editable text protocol,
selection, deletion, overwrite, or file chooser actions. Dialogs replace the
normal accessible controls with a separate named scope, rather than leaving
underlying result buttons available. The regular keyboard and pointer controls
still work. This MVP is not a claim of full screen-reader support.
