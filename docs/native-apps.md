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

Run `jwm-notes` for the notebook, or `jwm-notes -- FILE…` to edit UTF-8
documents and preview local media.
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

External HTML (`.html`, `.htm`, `.xhtml`), TSX/JSX and checksum files open with
split preview and a monospace source pane. Checksum detection accepts `.md5`,
`.sha1`, `.sha256`, `.sha512`, matching `*SUMS` names such as `MD5SUMS`, and
extensions such as `.md5sum`. Other recognized source files open in monospace
and offer a source preview. Plain `.txt` files retain Markdown preview.
Markdown notes containing supported local images, audio or video open with split preview.
Ctrl+Shift+P toggles the preview for the current format.

Save As preserves recognized external source extensions, including Markdown,
HTML, TSX and checksum files. Compound names such as `report.canvas.tsx` and names such as `MD5SUMS`
are preserved. New managed notes default to `.md`, and external
plain text files default to `.txt`.

Externally opened text files use explicit save and prompt before closing unsaved
changes. Saving checks the file's etag to detect external modifications;
conflicts keep the editor open so the user can save a separate copy. UTF-8 BOM
and Windows CRLF line endings are preserved. Editing does not silently
normalize unrelated lines in mixed LF/CRLF files. Enter follows the current
line's terminator, or inherits the preceding line's terminator on an unterminated
last line. Without an existing line break it defaults to LF. Invalid UTF-8,
NUL-containing text, directories and files over 8 MiB are rejected. Automatic note saves use atomic replacement and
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
Ctrl+Enter inside a link opens verified media or a read-only text/byte preview. The
background import and open jobs check source identity and can be cancelled.
Imported images use Markdown image syntax and open the inline preview.
Each attachment can be up to 64 MiB. The notebook store is limited to 256 MiB
and 1024 objects. Stored objects are retained for history and external links.

### Media and voice notes

Open images, audio or video through the command line, Ctrl+O or file drop for a
read-only media preview. In a managed notebook, Ctrl+Shift+A imports the same
files as attachments. Ctrl+Enter opens media attachments and local Markdown
media links at the caret, including `![image](photos/example.png)`. Relative
links resolve inside the document's directory and subdirectories. Remote URLs,
absolute paths, parent traversal, symlinks and unrelated hidden paths are
excluded. The private `.jwm-attachments` store is handled separately with
content verification. Opening media preserves pending source edits.

Paste an image with Ctrl+V in a managed note or an external `.md`/`.markdown`
source pane. Notes stores it as a PNG attachment and inserts an image link,
opens preview and scrolls to the new image. Managed notes save the link
automatically. External Markdown uses a sibling `.jwm-attachments` directory
and keeps the document dirty until Ctrl+S. Text clipboard content keeps its
usual paste behavior. Keep the Markdown file and attachment directory together.

Markdown previews show local pictures, audio waveform cards and video first-frame
cards with names and duration. They accept `![]` relative image paths, local
audio/video links and verified attachment objects. Earlier regular attachment
links such as `[photo.png](.jwm-attachments/<digest>)` also render when their
label identifies a supported media format. Opening a note and loading a card do
not start playback. Click a card to open its media controls, then press Space
to play. Click an image for its larger preview; use the wheel or +/− to zoom,
drag to pan, and press 0 or **适应** to fit it again.

Inline media loading runs in the background without network access. A preview
shows at most 16 pictures and cards combined, retains at most 48 MiB of decoded
media data, and accepts local inputs up to 64 MiB each. Unsupported, unavailable
or oversized entries keep readable labels.

Space starts, pauses or resumes audio/video through `ffplay`. Use ←/→ or the
−5/+5-second buttons to seek, click the timeline for a position, and press S or
**停止** to stop. Moving the playhead while stopped does not start playback.
The displayed playhead is a local time estimate and does not track controls
used directly in ffplay's separate video window. `ffmpeg` and `ffprobe` provide
video first frames, waveforms for the first 30 seconds of audio, and duration
metadata. Preview work runs in the background. External media is limited to
4 GiB, with a 64 MiB image limit. Managed attachments retain the 64 MiB import
limit. Missing decoder or player tools produce an actionable error.

In a managed note, Ctrl+Shift+R explicitly starts microphone recording. Press
Enter to stop and insert a WAV attachment, or Escape to discard it. Recording
stops after five minutes and is limited to 32 MiB. It uses `ffmpeg` with PulseAudio
input, including PipeWire's PulseAudio compatibility server. If `ffmpeg` is
absent, it falls back to ALSA `arecord`. A working default microphone and its
normal session permissions are required. Temporary recordings use a private
directory and are removed after import, cancellation or failure.

| Shortcut | Action |
| --- | --- |
| Ctrl+Shift+L | Copy stable wiki link, adding document metadata on first use |
| Ctrl+Enter | Open a wiki link, attachment, relative media link or Files excerpt citation at the caret |
| Ctrl+Shift+B | Show backlinks in notebook results |
| Ctrl+Shift+A | Import a managed notebook attachment |
| Ctrl+Shift+R | Record a voice attachment in a managed note |
| Ctrl+Shift+D | Open today's managed daily note |
| Ctrl+Shift+T | Create a separate draft from a built-in or configured template |
| Ctrl+Shift+Q | Capture a separate note without changing the current editor |
| Ctrl+N | New note |
| Ctrl+O | Open a text file or read-only media preview |
| Ctrl+S | Save |
| Ctrl+Shift+S | Export note / save text file as |
| Ctrl+F | Search the notebook, or find text in an external document |
| Ctrl+H | Find and replace in the current document; seed a selected term |
| Alt+C / Alt+W in find | Toggle case-sensitive / whole-word matching |
| Tab in expanded find | Switch between query and replacement fields |
| Enter / Ctrl+Enter in replacement | Replace current / replace all |
| F5 | Refresh the notebook list, or reload a clean external file from disk |
| Enter / Shift+Enter in find, F3 / Shift+F3 | Next / previous document match (wraps) |
| Escape | Close document find and return to the selected source match |
| Ctrl+G | Jump to a source line or to a line and column |
| Ctrl+Shift+O | Search the current format's headings, declarations or checksum entries |
| Ctrl+Shift+P | Toggle split preview for the current document format |
| Ctrl+Shift+M in Markdown | Show or hide the formatting toolbar |
| Ctrl+B / Ctrl+I / Ctrl+&#96; in Markdown | Toggle bold / italic / inline code |
| Ctrl+Shift+X in Markdown | Toggle task completion |
| F8 | Enter or leave full-width read-only reading |
| Escape in reading | Restore the normal document view |
| F6 | Switch focus between the source and visible document preview |
| Alt+← / Alt+→ / Alt+0 | Adjust the split / restore equal panes |
| Ctrl+V in a Markdown source pane | Paste a clipboard image as a PNG attachment |
| Space in media preview | Start, pause or resume audio/video |
| ← / → in media preview | Seek backward / forward by five seconds |
| S in media preview | Stop playback |
| + / − / 0 in image preview | Zoom in / out / fit |
| Enter / Escape while recording | Stop and insert / discard the recording |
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

### Markdown writing

In a managed Markdown note or external `.md`/`.markdown` source pane, press
Ctrl+Shift+M to show the formatting toolbar. Its eight actions toggle bold,
italic, inline code, second-level headings, bullets, quotes, tasks and task
completion. The same commands are available through Ctrl+K. Ctrl+B, Ctrl+I
and Ctrl+backtick apply inline formatting. Ctrl+Shift+X toggles completion.

Press Enter at the end of a bullet, task or numbered list item to continue
the list. New tasks start unchecked. Enter on an empty item removes the marker.
Shift+Enter inserts a plain line break. Automatic continuation is limited to
Markdown source up to 256 KiB in the regular text view. It skips code fences
and respects the current line ending.

Inline actions wrap the selection, or insert markers around the caret when
nothing is selected. Repeating an action removes its matching markers. Line
actions apply to touched lines while preserving indentation, selection direction
and existing line endings. Each action is one undo transaction. Inline formatting
requires a single-line selection, batch actions accept at most 100,000 lines,
and changes respect the document's 8 MiB encoded limit. Complete IME composition
before applying a format. Managed notes autosave. External Markdown uses Ctrl+S.

### Document outline

Press **Ctrl+Shift+O** in a notebook note or external file, or search **大纲**
or **outline** in the command palette. The outline includes unsaved text and
starts at the entry above the caret. Entries follow source order and show their
kind and source line so repeated titles remain distinguishable.

| Format | Outline entries |
| --- | --- |
| Markdown | Headings outside code fences and front matter |
| HTML | Visible headings, with entities decoded |
| TSX/JSX, TypeScript, JavaScript | Functions, components and named declarations |
| Rust, Python, Go | Supported function, type and module declarations |
| MD5 and SHA manifests | Filenames and malformed records |

Type words in any order to filter by title, kind or line number. For example,
`h2 计划` finds matching second-level headings. Use Up/Down, Page Up/Page Down
or the wheel to browse. Enter or a click moves the caret to the source.
Escape preserves the selection and focus, including preview focus. Navigation
leaves document bytes and undo history intact. The parser ignores supported
string and comment forms in source declarations. It reads up to 256 KiB and
shows the first 256 entries, with up to 160 characters per title. Other source
formats may have no outline.

### Document preview

Use the format-specific preview button or Ctrl+Shift+P for a live, independently
scrollable source/preview split. The preview follows unsaved edits and never
changes the document. With the split visible, press **F6** to switch between the
editor and preview without moving the caret or selection. In the preview, use
Up/Down, Page Up/Down, or Home/End to navigate; press Escape or F6 to resume
editing. Clicks and IME commits in the read-only preview do not edit the source.
Opening another note resets preview state and scroll position.

Press F8 for a full-width read-only view of the current live preview. It includes
unsaved changes, pictures and media cards. F8 or Escape restores the normal
view, source selection and prior split state. Reading does not insert typed or
IME text into the document. Its scroll keys match the split preview.

Drag the divider to give either pane more space. Ctrl+click the divider or
Alt+0 restores equal panes. Alt+←/→ adjusts the split in steps while the source
or preview has focus. The split follows window resizing and display scale.

The native Markdown renderer supports headings, emphasis, inline/fenced code,
lists, task markers, quotes and basic table text (not a browser table layout).
Raw HTML within Markdown is displayed literally. Links are underlined. Supported
local images render inline, and supported audio/video links render media cards.
Remote or unavailable media retain readable labels. Use Ctrl+Enter in the source
or click a rendered card to open local media controls.

HTML files render headings, paragraphs, inline formatting, lists, table text,
entities, preformatted code and image alt text. Their preview ignores CSS and
embedded programs and does not fetch resources. TSX/JSX previews show the first
complete static JSX structure, replace dynamic expressions with placeholders and
fall back to highlighted source when extraction fails. Components, hooks and
project imports are not evaluated. Both static renderers cap nesting at 128
levels. React execution and browser layout are outside this preview's scope.

Checksum previews list filenames and digests, identify malformed rows and display
up to 1024 records. They check manifest syntax only, without opening listed files
or verifying their contents. Source previews share the editor's theme-aware
lexical highlighting. Unknown languages and inputs exceeding 4096 styled spans
retain a plain source display.

Preview parsing is cached by document revision, format and relevant theme colors,
and limited to 256 KiB. Larger sources remain editable. Opening, saving and Save As
enforce an 8 MiB limit on actual encoded file bytes, including UTF-8 BOM and CRLF expansion. Reads are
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

All document previews are offline and read-only. Opening a document never runs
project scripts, installs packages or executes embedded JavaScript.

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
sets JWM-specific text/image defaults. Notes is also offered in Open With for
source files, HTML and media. These additional associations leave existing default
handlers in place. Use `--debug` for a development build.

Add `--with-media` to install the native GTK4/GStreamer
[Music](../crates/jwm_music/README.md) and [Video](../crates/jwm_video/README.md)
desktop entries as well. These entries are offered in application menus and
file manager Open With lists. The media build requires GTK4/GStreamer
development packages, playback plugins and `ffprobe` for catalog metadata.

## Verification

Run the data-model/editor tests and isolated native-window regressions:

```bash
cargo test --locked --manifest-path crates/jwm_apps/Cargo.toml --target-dir target/native-apps
cargo build --locked --manifest-path crates/jwm_apps/Cargo.toml --target-dir target/native-apps
python3 scripts/test-native-notes-formats.py
python3 scripts/test-native-notes-replace.py
python3 scripts/test-native-notes-writing.py
python3 scripts/test-native-notes-media-cards.py
python3 scripts/test-native-notes-images.py
python3 scripts/test-native-notes-images-wayland.py --scale 1
python3 scripts/test-native-notes-images-wayland.py --scale 2
python3 scripts/test-native-apps.py
python3 scripts/test-native-apps-wayland.py --scale 1
python3 scripts/test-native-apps-wayland.py --scale 2
```

X11 checks need Xvfb, xdotool, xprop, xclip, ImageMagick and Pillow. Wayland
checks use Sway, wtype, grim and Pillow; image clipboard checks also need
wl-copy and wl-paste. Format/media checks exercise playback with dummy audio
when FFmpeg tools are installed. Each check creates a private display, session
bus and application-data directory. Run these checks locally for JWM.

For a microphone-free recording check, use the accessibility build and
the system Python with PyGObject and AT-SPI. The test substitutes a private
recorder that produces a known WAV and checks both import and cancellation.

```bash
cargo build --locked --manifest-path crates/jwm_apps/Cargo.toml --target-dir target/native-apps --features accessibility --bin jwm-notes
/usr/bin/python3 scripts/test-native-notes-voice.py
```

### External-document find

External UTF-8 documents have a **查找 Ctrl+F** toolbar button and a single-line
find bar with match count, previous/next and close controls. Search is literal,
case-sensitive and non-overlapping by default. Alt+C toggles case sensitivity.
Alt+W toggles whole-word matching. Matching uses original UTF-8 source ranges,
including when Unicode lowercase mapping changes the number of bytes or
characters. Whole-word mode uses Unicode word boundaries, which can separate
adjacent Chinese characters. Case-insensitive mode applies Unicode lowercase
mapping without locale-specific rules, normalization or full case folding such
as `ß` to `ss`.

Matches are selected and scrolled into view. Query and mode changes, including
IME input, do not dirty the source or enter its undo history. Escape retains
the selected match for normal editing. Empty and
missing queries preserve the source selection. Ctrl+E seeds find from a short,
single-line selection while keeping the clipboard unchanged. F3 and Shift+F3
reuse the document's match cache and wrap forward or backward. The cache is
invalidated by document, query or mode changes and retains the first 100,000
matches. Mode toggles wait for IME composition to finish.

Ctrl+H opens find and replace for the current document, including a managed
note. A selected single-line term seeds the query and focuses replacement.
Otherwise enter a query, then press Tab to reach replacement. Enter replaces
the selected current match; Ctrl+Enter replaces all matches. The buttons offer
the same actions. An empty replacement deletes matches. A stale or unrelated
selection first reveals a match without changing text. Each current or all
replacement is one undo transaction and reports the number of changed matches.
Press Escape to return to the source,
then Ctrl+Z or Ctrl+Shift+Z to undo or redo. Managed notes autosave replacements;
external files use Ctrl+S.

Queries are limited to 4096 bytes. Queries and replacements must be single-line
and contain no NUL bytes. Complete IME composition before replacing. Replacement
uses each match's actual source range, preserves BOM and existing LF/CRLF/CR
separators, and checks the final encoded 8 MiB document limit before editing.
More than 100,000 matches disables replace all until the query is narrowed.

In the notebook, Ctrl+F focuses the notebook filter. Press Down (or Up to start
at the last result) to highlight a matching note, then Up/Down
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
and document-preview toggles. A failed reload leaves the existing buffer unchanged.

### Code-text view and document status

External documents have an **等宽代码** button to switch the source pane to
Pango's `monospace` font family. The **主题正文** button restores the theme font.
Theme font size, soft wrapping, selection and UTF-8 editing remain unchanged;
notebook prose keeps its theme font. Recognized external source files default
to monospace. This view applies lexical highlighting for supported languages,
including HTML, TSX/JSX, TypeScript, JavaScript, JSON, Rust and Python, plus MD5
manifest accents. Colors follow the active theme and explicit app overrides.
Highlighting is limited to 256 KiB and 4096 styled spans; larger inputs retain
ordinary source text. Switching language, preview or font leaves the source
bytes, undo history, caret and IME composition intact.

The external-document status bar reports one-based logical line and Unicode
extended-grapheme column (字素列), UTF-8/BOM and saved newline convention. CRLF
is one line break; CR and LF also delimit logical lines. Soft wraps do not add
logical lines, and a tab counts as one grapheme, not its visual screen width.
Mixed newline text is identified without conversion. Statistics are cached by
document revision and cursor location. Moving the cursor recalculates its logical
position from the text prefix, so very large files can incur extra work per move.
Home/End use the same logical line boundaries, including bare CR. Changing
views does not dirty the file.
Recognized source files up to 256 KiB show logical line numbers in code view.
The current line uses the theme accent. Soft wraps leave the number blank and
narrow panes hide the gutter to preserve editing space.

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

Build the native apps with `--features accessibility` in `crates/jwm_apps` to
enable their opt-in AccessKit adapter and AT-SPI controls.

Notes exposes notebook search, visible result buttons, source-editor focus,
document navigation, find/replace modes, writing actions, reading controls,
media actions and inline-media buttons. Find and replacement fields expose their own current values and
receive native keyboard focus. Their descriptions contain match statistics.
Input identities persist while typing and navigating matches. Replacement actions validate the document version, revisions and
selection before acting. Stale image and media actions are scoped to the current
source or preview session.

Media progress is an accessible slider with numeric seconds, five-second
increment/decrement and explicit value setting. Setting a stopped playhead does
not start audio. Media and recording dialogs expose their visible buttons and
native button focus. Dialogs replace the underlying actionable controls while
open. Sidebar results retain identity while visible; scrolling away and back
creates a new result node. Result labels match the visible notebook titles.

The source body remains unavailable through the accessibility text/value and
selection interfaces. File chooser, deletion and overwrite actions are not
fully exposed. Regular keyboard and pointer controls remain available; this
adapter does not yet provide complete screen-reader text editing.
