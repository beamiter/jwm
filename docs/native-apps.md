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
file permissions. Titles come from the first nonempty line. Changes save after
700 ms of inactivity, and before switching notes or closing. Search matches the
full text. Delete moves a note to the system trash after confirmation.

Externally opened files use explicit save and prompt before closing unsaved
changes. Saving checks the file's etag to detect external modifications;
conflicts keep the editor open so the user can save a separate copy. UTF-8 BOM
and Windows CRLF line endings are preserved. Editing does not silently
normalize unrelated lines in mixed LF/CRLF files. Enter follows the current
line's terminator, or inherits the preceding line's terminator on an unterminated
last line. Without an existing line break it defaults to LF. Invalid UTF-8,
directories and files over 8 MiB are rejected. Automatic note saves use atomic replacement and
retain a previous version as a `~` backup beside the file.

| Shortcut | Action |
| --- | --- |
| Ctrl+N | New note |
| Ctrl+O | Open text file in another window |
| Ctrl+S | Save |
| Ctrl+Shift+S | Export note / save text file as |
| Ctrl+F | Search the notebook, or find text in an external document |
| F5 | Refresh the notebook list, or reload a clean external file from disk |
| Enter / Shift+Enter in find, F3 / Shift+F3 | Next / previous document match (wraps) |
| Escape | Close document find and return to the selected source match |
| Ctrl+Shift+P | Toggle Markdown split preview |
| F6 | Switch focus between the source and visible Markdown preview |
| Ctrl+Backspace / Ctrl+Delete | Delete the previous / next word (or the selection) |
| Ctrl+Z / Ctrl+Shift+Z | Undo / redo |
| Ctrl+W | Close, checking unsaved changes |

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

This is Markdown rendering, **not TSX execution**. The editor does not run
project scripts, install npm dependencies or execute embedded JavaScript.

### TSX preview in an external browser

A separate [TSX preview launcher](tsx-preview.md) is available for existing,
trusted React/Vite projects. It is **not embedded in Notes and not a sandbox**.
The Markdown button and Ctrl+Shift+P do not start it; Notes has no browser-preview
button yet. Install it separately with `bash scripts/install-tsx-preview.sh` from
the repository root (the native-apps installer does not install this launcher).

For a saved default-export component that can render without props:

1. Save the file in Notes with Ctrl+S. Resolve any save error or external-change
   conflict first; the browser reads disk, never the unsaved editor buffer.
2. In your terminal, check the explicitly chosen project and component without
   executing project code:

   ```sh
   ~/.local/bin/jwm-tsx-preview --project /path/to/project --component src/App.tsx --check
   ```

3. Only if you trust that project and its installed dependencies, explicitly start:

   ```sh
   ~/.local/bin/jwm-tsx-preview --project /path/to/project --component src/App.tsx --trust-project --open
   ```

Local dependencies execute with your user permissions; previewed browser code
can access the network. A successful check is **not** a security audit or trust
grant. The launcher installs nothing. It requires Node and project-local
Vite/React dependencies already installed by you. Omit `--component` in both
commands to preview the project's `index.html` instead.

Keep the terminal open while previewing, save subsequent edits in Notes, and
press Ctrl+C in that terminal to stop the server and remove its temporary cache.
Closing Notes or the browser tab does not stop this separately launched server.
See [TSX preview](tsx-preview.md) for compatibility and security boundaries.

## Image viewer

Run `jwm-image-viewer -- FILE…`, use Ctrl+O, or drop files onto its window.
Opening one file also lists supported images in its directory; opening several
files browses only those files. Directory scanning and image decoding happen on
a worker thread. Rapid navigation keeps one active decoder and coalesces pending
requests. The viewer applies EXIF orientation and limits images to 64 million pixels with a 256 MiB decoder allocation budget.
PNG, JPEG, WebP, GIF, BMP, TIFF, ICO and PNM/PPM/PGM/PBM/PAM are supported.
Animated formats display their first frame. Rotation changes only the view.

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

## Verification

Run the data-model/editor tests and isolated native-window regressions:

```bash
cargo test --locked --manifest-path crates/jwm_apps/Cargo.toml --target-dir target/native-apps
python3 scripts/test-native-apps.py
python3 scripts/test-native-apps-wayland.py --scale 1
python3 scripts/test-native-apps-wayland.py --scale 2
```

The X11 test needs Xvfb, xdotool, ImageMagick and Pillow; the Wayland test needs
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
