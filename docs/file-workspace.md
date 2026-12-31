# JWM File Workspace

JWM Files is the file manager for JWM. It uses a standalone Rust
provider and operation layer with a GTK4 desktop client. JWM sessions select
Files for local folders at startup. Applications continue to use the system
file chooser.

In a desktop session, ordinary launches from the menu, folder association, and
terminal use the running Files process on the same display. Each launch opens
its requested directory in a new window, up to eight browsing windows.
Relative arguments resolve against the caller's working directory, and native
Unix filename bytes are preserved. These windows share the Files copy and cut
selection and coordinate release of local devices. The JWM session's
FileManager1 service joins that same process on the matching display, so it
can reuse a window opened from the menu or terminal. A launcher on a different
display sharing the same session bus opens a separate instance on that display.

## Command palette

Press **Ctrl+K** to find commands, open tabs, bookmarks and locations.
Knowledge mode also lists documents for quick opening. Enter a Chinese or
English term, or type a displayed shortcut such as `Alt+P` to find its action.
An exact shortcut match comes first.

Use `key:any` or `快捷键：有` for results with displayed shortcuts.
Use `key:none` or `快捷键：无` to browse the rest, including tabs and
bookmarks. Try `key:none bookmark` to narrow the list as bookmarks load.

Use `key:none bookmark "design notes" -draft` to find bookmarks containing
the phrase “design notes” and skip drafts. Use `-"old copies"` to exclude
a whole phrase. Quoted and excluded terms require contiguous text in one
field. Other words still use fuzzy matching. A minus only starts an
exclusion at the beginning of a term, so `ssh://host/a-b` stays intact.
Quote a literal leading minus, as in `"-archive"`. An open quote, empty
phrase or minus without a term leaves no selection.

Start with `key:Ctrl` to see only commands with a displayed Ctrl shortcut.
Try `key:Ctrl+Shift folder` to require both modifiers and a word.
Use `key:Ctrl -"Ctrl+Shift"` to hide actions that also use Shift. A complete
chord such as `key:Ctrl+F` excludes bindings with extra modifiers and skips
documents or tabs named “Ctrl+F”. Use either modifier order, without spaces
inside the chord. `快捷键：Ｃｔｒｌ＋Ｆ` works too. The filter follows the
current view and its configured shortcuts. An unfinished `key:` or
`key:Ctrl+` leaves no selected action.

Use **↑/↓** or **Page Up/Page Down** to select a result and keep typing to
refine the query. The header tracks the selection and result count.
With an empty search, **Home** and **End** jump to the first and last results.
With text in the search field, they move the caret. Click a result or press
**Enter** to run it.

With no matches, **Enter** in the search field leaves the palette open.
Click **清空搜索**, press **Ctrl+U**, or use **Tab** followed by **Enter** on
the clear button. The full list returns with the first row selected and
the search field ready to type. **Shift+Tab** returns from the button
without clearing. **Esc** returns to the browser without running a command.

## Local names and confirmations

When creating a file, folder or symbolic link, enter a single name. The dialog
stays open for an empty name, `.`, `..`, a name containing `/`, or a collision
with an entry in the directory snapshot. A symbolic link also needs a target,
which may be relative or absolute. Renaming starts with the stem selected
and keeps the button disabled until the name changes. The filesystem operation
still checks the destination and refuses to overwrite an existing item.

Right-click a bookmark or press **Menu** or **Shift+F10** when it has focus.
Removing a bookmark leaves the folder intact. Removal and Trash confirmations
start with **Cancel** selected. The same rule applies to Undo, Redo,
operation recovery and copy journal cleanup. Review the source and destination,
then select the action explicitly. **Esc** dismisses the dialog. A disabled
action cannot be triggered by pressing **Enter**.

The remote folder and rename dialogs check each proposed name locally before
enabling submission. Opening a dialog or editing the name issues no remote
write. Files rechecks the destination and the selected item on submission.
Files and Knowledge use the same view controls
for density and color scheme.

## SSH and Docker directories

Choose **连接远程目录…** in the sidebar, or enter an address with **Ctrl+L**.
You can open the same address from a terminal:

```sh
jwm-files 'ssh://alice@dev.example:2222/home/alice'
jwm-files 'docker://workbench/workspace'
jwm-files 'docker://staging@workbench/workspace'
```

`ssh://` and `sftp://` both use the desktop's GIO/GVfs SFTP backend,
which handles authentication and host-key prompts on the user session bus.
Install the GVfs SFTP backend if the desktop lacks it. The connection dialog
can list running containers for a selected Docker context. An address with a
context name uses that context for browsing and file operations. An address
without a context name follows the current Docker CLI settings. The user
needs access to the selected Docker daemon. [Docker contexts](https://docs.docker.com/engine/manage-resources/contexts/)

Linux containers need `sh` for browsing. Previewing, downloading, or copying
out a file uses `stat`, `setsid`, `/proc`, and either GNU `timeout` or BusyBox
`sh` with timed reads. Previews use `head`, and full transfers use `cat`.
Uploads use `mktemp`, `wc`, `tail`, `truncate`, and `ln -T`.
[GIO file operations](https://docs.gtk.org/gio/iface.File.html) · [Docker exec](https://docs.docker.com/reference/cli/docker/container/exec/)

Remote directories open in the tab strip alongside local folders. Back,
Forward, Up, directory history, refresh, hidden items, pinning, reopening
closed tabs, and explicit session save/restore work with remote tabs. GTK bookmarks that
already contain supported remote addresses can open those locations. Within a
remote tab, enter a relative path or an absolute path on the same server or
container. To open a local folder there, use the sidebar or `file:///path`.
Returning to a recently viewed remote directory can show its previous listing,
name filter, selection, and scroll position immediately, both within a tab
and when switching tabs. The address bar shows the directory being checked.
History and file actions update after the server confirms the listing.
If that check fails or is cancelled, Files restores the previous directory and
view. The recent-view cache holds up to six views and 24 MiB per window.

Double-click a regular document, press **Enter**, or choose **打开** to open
it in the desktop's default application. Files verifies the download and
hands the application a private read-only copy with the original filename.
Use **取消打开** in the footer to stop preparing the copy. The session runtime
directory retains up to 128 opened copies, each at most 64 MiB, for the
desktop login. Use **下载选中文件…** to keep a file in a local folder.

Select a regular file and press **Space** or choose **预览** for a quick
preview of UTF‑8 text, static PNG, or JPEG. Text previews show the first
128 KiB and indicate when more content is available. Long lines scroll
horizontally by default; **自动换行** reflows the text already in memory
without changing or rereading the file. Close the preview or change
directories to cancel a read in progress.
The preview also offers a direct download of the selected file.

Right-click a row or press **Shift+F10** to open its actions. Properties
(**Alt+Enter**) shows the selected item's name, remote address, type, and
file size when available. Right-click the empty area to upload files, make a
folder, or refresh the remote directory.

Select one entry and press **F2** or choose **重命名…** to rename it within its
remote directory. The filesystem atomically refuses existing names. After a
confirmed rename, the refreshed list selects the new name if the current view
shows it. Rename needs Python 3 with `ctypes` and a Linux filesystem supporting
`renameat2(RENAME_NOREPLACE)` on the remote host or inside the container.
For SSH/SFTP, the OpenSSH client must also be able to run a command using
noninteractive authentication in the same directory as the SFTP session.

Select regular files with **Ctrl** or **Shift** and choose **下载选中文件…** to
copy them to one local directory. Downloads run across tab changes, with a cancel control in the
window footer. Once the download finishes, **打开所在目录** opens its local
directory in a tab. The download streams to a private stage on the destination
filesystem before publishing the completed file.

Use **上传文件…** to select one or more regular local files for upload to the
current remote directory, or **新建文件夹…** to create a remote directory there.
In Files, press **Ctrl+C** on selected regular files and **Ctrl+V** in the
destination tab or window to copy them between local and remote directories
or between two remote directories, including from SSH/SFTP to Docker and
back. Remote-to-remote copies stream through a bounded memory buffer and
stage data at the destination. You can also paste files copied by another
file manager into a remote tab, or drag local files onto its file pane.
These transfers keep the originals. Use **复制地址** to copy addresses as text.
The footer shows the source, destination, transfer phase and available byte
progress. The progress tooltip shows the current transfer rate. A batch
continues past individual failures. Use **详情** to see the failed stage, the
items stopped during cancellation, the items still unstarted and any writes
that need checking. Cancel stops the remaining transfers and keeps completed
files.

Uploads and downloads protect existing destinations. Uploads stage each file
privately before publication. Docker publishes using a hard link in the same
directory. SFTP uses the server's native no-overwrite move. If the connection
breaks during publication and the result is uncertain, use **打开目标目录**
to check the final name before deciding whether to retry.

Remote directory sorting and hidden-name indexing run off the GTK thread.
The list creates row objects as needed, so opening a large folder avoids
allocating a GTK object for every entry at once. Press **Ctrl+F** to filter the
current remote folder by name without rereading the server or container.
Use **视图 → 排序方式** or turn on **显示大小和修改时间** and select a column
heading to sort by name, size, or modification time. Changing the order reuses
the loaded listing and keeps the current name filter and selected filenames.
Folders stay first and missing values sort after known values in each group.

## Milestones and ship gates

| Stage | Work | Acceptance before claiming completion |
| --- | --- | --- |
| P0 | Local provider, GTK4 navigation, places and breadcrumb, virtual list and grid, keyboard/menu, watched refresh, basic operations | Local daily browsing and basic file operations on X11 and Wayland; rapid navigation ignores stale responses; 100 to 100,000 entry fixtures; no filesystem calls on the UI thread |
| P1 | Tabs, tree, split panes, previews, copy/move queue, Trash, conflict decisions, journal, recovery, DnD | No silent overwrite; interrupted copy never claims success; cross-device move removes the source only after verification; real drop and preview tests |
| P2 | FileManager1 D-Bus, MIME opt-in/rollback, terminal and Vim9 actions, session restore, GIO/GVFS and volumes | Start/reveal from external applications; existing directory handler still works; opt-in can be undone; disconnect/remount cases tested |
| P3 | Local SQLite/FTS5 index, search and filters, incremental updates, preview metadata | Index roots are opt-in; updates after rename, eviction and dropped watcher events; real large-directory and search timings |
| P4 | Scoped LifeAI tools, local semantic search, cross-device workspace | Read-only by default; explicit, auditable file-changing requests; no shell dispatch; symlink/user boundary and permissions verified |

P0 release targets from the design: P95 cold launch to interactive 500 ms,
warm directory display 200 ms, 10,000-entry first display 500 ms. These are
targets, not measurements. Record desktop/backend, filesystem, fixture size,
warm/cold definition and sample count with any reported timings.

For a separate first-paint measurement, run from `crates/jwm_files`
with a private X11 display:

```sh
GDK_BACKEND=x11 GSK_RENDERER=cairo JWM_FILE_FRESH_WINDOW_SAMPLES=20 \
  dbus-run-session -- xvfb-run -a cargo test --locked bench_ui::fresh_window_benchmark -- --exact --ignored --nocapture
```

Each sample starts a fresh GTK test client using the same window code,
waits until the first known row is mapped and allocated, and observes a
completed paint. It reports P50, P95 and maximum for 100 synthetic
entries. It reuses a fixture with warm OS caches and includes test
harness startup. The CI run uses five samples for coverage, not a
release latency gate. This is not a production cold-disk or hardware result.

The original CI pilot ran five fresh clients per backend against the same shape of
10,000-entry directory: one distinctive first file and 9,999 other files.
It verifies the actual GTK backend (X11 under Xvfb, native Wayland under a
private Weston compositor) and waits for the known row to be allocated and
the client frame to paint. This measures time to first useful client paint
with warm OS caches, not all rows being laid out, cold storage I/O, physical
presentation, or an X11-versus-Wayland ranking. Set
`JWM_FILE_FRESH_WINDOW_ENTRIES=10000` to select the larger fixture locally.

For a 100,000-entry startup run, set `JWM_FILE_FRESH_WINDOW_ENTRIES=100000`.
Set `JWM_FILE_LIST_TRACE=1` for the diagnostic arm. It records two
spawn-to-client acknowledgements for each process. The first requires the
known file label inside the primary viewport during GTK after-paint. The
second uses the original committed title, allocated label and requested
after-paint. The same frame can satisfy both. The diagnostic log records
whether the first frame showed a provisional prefix, how many model rows
were available then, and how many label widgets exist at full commit.
It checks the final count and both end names. Diagnostic logs time the
model swap and synchronous `items_changed` notification, the synchronous
list/grid attachment, and the GTK intervals up to the confirmed paint.
GTK may realize rows and lay them out later in the frame. Startup opens the
scan before constructing the window, so worker stage durations overlap
with GTK setup. Interpret each clock within its own sample. Compare the
untraced 10,000-entry committed-paint arms directly with #417.

From `crates/jwm_files`, run either backend on its own private display:

```sh
JWM_FILE_LIST_TRACE=1 JWM_FILE_FRESH_WINDOW_ENTRIES=100000 JWM_FILE_FRESH_WINDOW_SAMPLES=20 \
  bash tests/wayland-smoke.sh --fresh-benchmark
GDK_BACKEND=x11 GSK_RENDERER=cairo GTK_A11Y=none JWM_FILE_LIST_TRACE=1 \
  JWM_FILE_FRESH_WINDOW_ENTRIES=100000 JWM_FILE_FRESH_WINDOW_SAMPLES=20 \
  dbus-run-session -- xvfb-run -a -s '-screen 0 1280x800x24 -nolisten tcp' \
  cargo test --locked bench_ui::fresh_window_benchmark -- --exact --ignored --nocapture
```

The warm X11 navigation benchmark separately checks every sorted native
name at 100,000 entries, submits a burst of four address changes before
the UI consumes scan replies, and verifies the only committed destination
and the Back target. These checks run outside the timing samples.

A separate keyboard measurement in private X11 starts a fresh Files test
window, waits for a confirmed ready listing, then sends one **Ctrl+L** and
**Return** to a fixture directory with spaces and Chinese characters. It
does not retry input. It reports the time from issuing Return to a
confirmed paint of the exact target listing and its distinctive row.
The runner time includes the key injector and test-process IPC overhead; this
is not a full startup-to-input or Finder comparison.

## First slice: isolated local provider

`crates/jwm_file_core` is a standalone Cargo workspace with no GTK or
compositor dependency. It exposes read-only flat directory snapshots,
directory-first stable ordering, byte-preserving names, distinct symlink
entries, optional Unix device/inode observations, and cooperative
cancellation. Non-fatal entry errors are counted; directory errors preserve
their OS cause. A device/inode observation is neither a permanent key nor an
authorization token. Snapshots are not atomic and a blocking OS operation
cannot be interrupted by the cancellation token.

Run from the repository root:

```sh
cargo test --locked --manifest-path crates/jwm_file_core/Cargo.toml
```

The GTK4 shell keeps the selected path as bytes, separates display labels
from path identity, keys results by request generation, and reports partial
snapshots. The JWM session configures its own folder default at startup. Files
also offers a separate user setting for explicit activation.

## GTK4 browser

On a system with GTK4 development libraries, open a directory with:

```sh
cargo run --locked --manifest-path crates/jwm_files/Cargo.toml -- /path/to/directory
```

The sidebar highlights the nearest matching place while you browse, lists
available XDG user folders (Desktop, Documents, Downloads, Pictures, Music, and
Videos), and provides a direct **回收站** shortcut. Use the toolbar's sidebar
button, **视图 → 显示侧栏**, or **F9** to show or hide it. Press **F1** (or
**操作 → 快捷键一览**) to open the keyboard shortcut overview. Search by
action, section or key combination. For example, enter **重命名** to find
rename commands or **key:Ctrl+Shift+C** to match a shortcut. **Ctrl+F**
focuses the search field and **Ctrl+U** clears it. **Esc** clears the query
first and closes the window when the query is empty.

In a local list, icon grid or comparison list, type to jump to a filename.
Prefixes take priority over substrings across the entire visible directory.
The corner indicator shows the position among matches. Press **↑** or **↓**
to cycle, or repeat the same initial letter to move forward. **Backspace**
edits the active query and **Esc** dismisses it. The indicator also clears
after 1.2 seconds of inactivity, when focus leaves the view or when the
listing changes. Large listings are searched in short batches. While a
search is unfinished or has no matches, **Enter** cannot open a previous
selection.

At narrow widths the location bar keeps the current folder visible and groups its
ancestors in a menu. Ctrl+L opens the path entry. Ctrl+F opens the filename
search below the toolbar. In a folder with no visible items, you can create
a folder, create an empty file, or show hidden entries directly in the main pane.
The status bar also displays free disk space for the current local filesystem
and offers a dismissible banner for operation notices. Hidden items, symbolic
links, and items currently staged for cut are visually distinguished in the
list, icon grid, and comparison views. GTK virtualizes
row widgets, and the snapshot-backed model constructs labels on demand. A single scan
worker cancels and replaces obsolete requests, and does not publish stale
results even if the old provider call ignores cancellation. See the document activation section below.


### Installation and application menu launcher

The full source installer `bash scripts/install-jwm.sh` includes Files and
the native Video player. To update Files alone from this checkout, run

```sh
./scripts/install-jwm.sh --files-only
```

Both paths install `jwm-files`, the `jwm-contentd` index service and
`jwm-files-default` into `/usr/local/bin`, plus `org.jwm.Files.desktop`
into `/usr/local/share/applications`. The targeted update supports
`--mode debug`, `--jobs N` and `CARGO_TARGET_DIR`. It leaves the current
Video player, window manager, bar, session services, user overrides and
directory associations in place. Close all Files windows before relaunching
so an existing process cannot handle the request with the previous version.

Building Files needs GTK4, libjpeg and GStreamer 1.20 or newer with the
app and video development libraries. The default-handler helper
uses Python 3 and GIO's `gio` command. See [packaging](../packaging/README.md)
for the supported installation entry points and release lifecycle.

The shared Shell's Files button opens the installed JWM Files with the user's
home directory. A legacy installation without an executable `jwm-files` on
PATH uses its existing system directory handler. The application menu launcher
uses `jwm-files -- %f` for one local directory.

For an independent per-user installation from this checkout, build and install
the same components. The following assumes `$HOME/.local/bin` is on the
desktop session's PATH:

```sh
cargo build --locked --release --manifest-path crates/jwm_files/Cargo.toml \
  --target-dir crates/jwm_files/target
install -Dm755 crates/jwm_files/target/release/jwm-files "$HOME/.local/bin/jwm-files"
install -Dm755 crates/jwm_files/target/release/jwm-contentd "$HOME/.local/bin/jwm-contentd"
install -Dm755 crates/jwm_files/scripts/jwm-files-default "$HOME/.local/bin/jwm-files-default"
install -Dm644 crates/jwm_files/data/org.jwm.Files.desktop \
  "${XDG_DATA_HOME:-$HOME/.local/share}/applications/org.jwm.Files.desktop"
```

The desktop entry declares `inode/directory` support. Use the uninstall
procedure below before removing a per-user launcher, executable or helper.

### Automatic default in a JWM session

After the X11 or Wayland JWM backend starts, the WM runs
`jwm-files-default enable-jwm-session` with the session's environment.
The action checks that JWM is the first entry in `XDG_CURRENT_DESKTOP`
and that the Files launcher, executable and GIO are available. It respects
the saved automatic-association policy and existing user directory defaults
or exclusions. When an initial automatic choice is eligible, it puts Files
first for `inode/directory` in `$XDG_CONFIG_HOME/jwm-mimeapps.list`, keeps the
existing candidates as fallbacks, and verifies the effective handler with GIO.
The WM also starts a held FileManager1 service for requests
such as a browser's Show in Folder. It waits in the session bus queue when
another file manager owns the name, then accepts requests once that owner
exits. The service releases the name when the JWM process exits. The association
helper leaves shared MIME preferences and the account's D-Bus activation files
to the explicit setting; the session service uses the live bus.

The helper keeps separate automatic and explicit transaction journals, with
one shared lock and a persistent session policy. `jwm-files-default disable`
releases both managed settings and **keeps automatic association disabled**
across WM restarts, new logins and upgrades. It also records this choice when
no transaction exists yet. `uninstall` keeps the same disabled policy, so a
later installation does not silently opt the account back in. Retain the
policy at `$XDG_STATE_HOME/jwm-files/session-policy-v1.json` along with any
recovery journals.

Choosing another manager after automatic activation, or removing the managed
directory override, suspends automatic association. A later startup preserves
that choice. A later default written to the generic `mimeapps.list` is detected
even while the JWM-specific override masks it; the helper releases its owned
directory override to expose the user's new choice. This also applies when
JWM is still first but its fallback candidates have changed: retaining those
fallbacks as a scoped default would continue masking the newer generic choice.
Changing unrelated MIME
entries, comments or formatting does not
replace the original backup. A temporary GIO query failure does not authorize
the helper to reassert JWM. An explicit transaction for the same JWM scope
takes precedence; a transaction for another desktop can coexist.

This automatic relinquishment applies to a directory key owned by the automatic
transaction. With an explicit-only transaction, the user's explicit desktop
override retains its scope and can still take precedence over a later generic
MIME choice. Use the dialog's release action or `disable` before relying on that
lower-priority choice. A startup probe does not implicitly revoke an explicit-only
transaction or its FileManager1 service.

To intentionally choose Files again, inspect `status`, finish any `recover`,
then use the explicit `enable` action. An existing modified transaction must
be released with `disable` before starting a new enable cycle. Only a successful
explicit enable clears the saved disabled policy; startup never clears it.
Explicit enable also configures the account's FileManager1 activation described
below. `recover` rolls back interrupted activation or completes release of both
journals; it does not start a new activation.

### Opt-in default file manager

`crates/jwm_files/scripts/jwm-files-default` provides a separate user command
for inspecting, enabling and undoing the `inode/directory` association and
user FileManager1 activation. It requires Python 3; enabling and querying the
effective handler also require GIO's `gio` command. The installed `jwm-files`
executable must be available on the session's PATH, together with the normal
desktop entry above. The explicit enable action records the managed changes.

In the GTK browser, choose **操作 → 默认文件管理器…**. Opening the dialog
queries the current GIO handler and shows the scoped preference file.
Select **设为默认文件管理器** to opt in, **撤销并关闭自动关联** to release
the managed changes and keep automatic association off, or the displayed
recovery action after an interruption. An automatic-only setting offers the
same guarded release action. A saved disabled policy offers **重新启用默认文件管理器**
for an intentional new choice.
The dialog uses the matching `jwm-files-default` executable installed on
the desktop session's PATH (installed with Files). A JWM default previously
selected in another application is shown as externally managed.

The dialog binds enable to the handler shown at review time. If it changes
before submission, refresh and review again. Release and recovery are bound
to a reviewed digest of both journals and the persistent policy. See the [integration design and desktop
acceptance matrix](jwm-files-default-manager-design.md) for the user scope,
FileManager1/portal routing, rollout and Rust migration plan.

Run from the repository root, **as the desktop user**:

```sh
python3 crates/jwm_files/scripts/jwm-files-default status
python3 crates/jwm_files/scripts/jwm-files-default enable
python3 crates/jwm_files/scripts/jwm-files-default disable
```

Use `enable` to switch to JWM Files and `disable` to release the recorded
changes and persistently turn off automatic association. `status` is read-only.
Add `--json` to any action for a structured result. Its top-level `state`
includes automatic-only transactions; `managed_by` distinguishes `session`,
`explicit`, `both`, or no managed transaction. `session_policy` is `automatic`
or `disabled`, independently of which handler GIO currently selects.
The installed `jwm-files-default` command accepts the same actions.

Enabling also records and writes
`$XDG_DATA_HOME/dbus-1/services/org.freedesktop.FileManager1.service`.
It names the selected absolute `jwm-files` executable and starts it with
`--file-manager-service --dbus-activated` when the session bus needs a new
FileManager1 owner. The helper asks the current bus to reload its service
configuration after writing or releasing the file. This activation file applies to the account's sessions,
while the explicit MIME default has the desktop scope described below.
An already-running file manager keeps its bus name. After an upgrade or
when a browser opens an unexpected file manager, run the following in
the affected desktop session.

```sh
jwm-files-default launch-status
jwm-files-default launch-status --json
```

This read-only command reports the shell's `jwm-files` candidate and the
current owners of `org.jwm.Files` and `org.freedesktop.FileManager1`. It
uses `gdbus` and Linux procfs without starting either application or
accessing the default-handler journal. A running owner's
`matches_path_candidate` compares the executable's device and inode with
the file found on PATH. Symlinks to the same file match. A difference
can indicate an older process after an upgrade, a wrapper, another install,
or a different file manager. It does not establish which window will open.

A missing or unstable candidate gives a null comparison. An absent owner
reports `not_running`, a missing session bus address or `gdbus` reports
`unavailable`, and a failed identity check reports `unverified` without
attributing a PID or executable.

The operation affects the current account. When `XDG_CURRENT_DESKTOP` is
set, the default is written to the user configuration file for its first
nonempty desktop name, converted to ASCII lowercase. For example, `JWM:GNOME` uses
`$XDG_CONFIG_HOME/jwm-mimeapps.list`; it does not overwrite the generic
`[Default Applications]` preference or the GNOME-specific default. With no
desktop name, the command uses `$XDG_CONFIG_HOME/mimeapps.list`. Unset XDG
home variables use the standard locations under the user's home directory.
The first enable checks the effective default in a fresh GIO process. If
GIO does not select JWM Files, the command rolls the attempted activation
back and returns an error. Later commands report both the managed state
and the observed GIO default; these are separate facts:

| State | Meaning |
| --- | --- |
| `enabled` | The managed MIME entries and activation file still match, and GIO currently selects JWM Files. |
| `user-modified` | A managed MIME entry or activation file changed, or GIO no longer selects JWM Files. This can also mean the launcher/executable became unavailable. |
| `unverified` | The recorded entries match, but the GIO query failed. The handler is unknown and the managed change can still be released. |
| `interrupted` | A transaction is pending; run `recover` before another change. |
| `disabled` | There is no managed transaction. An independently configured JWM default can still exist. |
| `error` | The command could not safely inspect or change its configuration; read the error and retain the journal. |

Inspect `effective_default` as well as `state`. A failed GIO query is
reported as `query_error` in JSON or `GIO query unavailable` in text;
its effective handler is unknown. `status` can return zero with that
warning, and a zero exit code alone does not prove the effective default.
For clients presenting a confirmation, `enable --expect-default=DESKTOP_ID`
rechecks the displayed handler inside the writer lock. An explicitly empty
value checks for a known absence. Pass the JSON `transaction` field as
`--expect-transaction=DIGEST` to `disable` or `recover` to reject a
superseded journal. The original CLI verbs also work without these options.
Cleanup can still complete without GIO, although the helper cannot then
confirm which application the desktop will use.

The helper establishes the folder association in the generic user
`mimeapps.list`, using `[Added Associations]` and, if necessary, removing
the conflicting JWM entry from `[Removed Associations]`. Desktop-specific
files only receive `[Default Applications]`. Existing default candidates
remain after JWM Files as fallbacks. The launcher advertises directory
support through its `MimeType` field. This follows
the [MIME Apps file precedence](https://specifications.freedesktop.org/mime-apps/latest/file.html)
and [association rules](https://specifications.freedesktop.org/mime-apps/latest/associations.html).
The generic association is account-wide: another desktop with no explicit
folder default may use it as an inferred handler, even though this command
writes an explicit default only for the selected desktop.

#### Backup and later changes

Before changing the associations or activation file, the helper records the
original bytes, mode, planned change, and whether each file existed in
`$XDG_STATE_HOME/jwm-files/default-handler-v1/state.json`. The standard
state location is `$HOME/.local/state`. Automatic activation uses the separate
`jwm-files/jwm-session-default-v1/state.json` journal. Keep these journals while
their settings are managed, and keep the persistent policy after release.
Repeating `enable` does not replace the original backup or
override later preferences; it can return successfully with
`user-modified` still reported. To intentionally choose JWM Files again,
first run `disable`, inspect the result, and then run `enable`. A different
desktop scope likewise requires releasing the previous scope first.
An older MIME-only v1 journal remains readable and recoverable. To add the
activation file to that installation, release the old cycle and enable again.

`disable` first saves the disabled policy and the pending release, then restores
both managed transactions. It restores the original bytes when the managed file is unchanged.
If another application or the user has edited it, the helper restores only
the managed `inode/directory` entries that still match its own change. It
preserves later default choices and unrelated MIME preferences; where a
list has changed, it removes only the JWM candidate that it introduced.
An originally absent default is removed again, allowing the current
inherited preference to take effect. The helper never turns a remembered
system default into a new user override and never restores an entire
backup over later edits. An identical later choice cannot be distinguished
from the setting that JWM wrote.

For the activation file, release restores its previous bytes and mode when
its current snapshot still exactly matches the managed version. A file that
was originally absent is removed. A later external service choice is retained.
After releasing the configuration, the helper uses the private
`org.jwm.Files.DefaultService` control name to ask an activated Files process
to release its FileManager1 ownership. Existing browser windows stay open.
This live release uses `gdbus` when it and the session bus are available.

#### Interrupted changes and uninstall

The helper serializes its own writes, persists the transaction before
editing MIME and activation files, and publishes each file with an atomic replacement.
It compares files again before replacement, but unrelated settings
editors do not share its lock; avoid simultaneous changes in another
preferences tool. Atomic replacement applies to each file, while the
journal handles an interruption between files.
After an interruption, inspect and recover with:

```sh
jwm-files-default status
jwm-files-default recover
```

Recovery uses the saved transactions and pending compound action rather than
guessing the original default. It rolls back an interrupted enable or finishes
an interrupted release, including a stop between the two journals. A pending
disable keeps automatic association off throughout recovery. During automatic
relinquishment, recovery preserves a newly chosen non-JWM scoped default
byte-for-byte, including any JWM fallback retained by the user.
Before discarding the automatic journal, it checks once more for
a generic choice arriving while an old scoped default was being restored.
These checks do not make independent external editors participate in its lock.
The helper remains
usable after the JWM Files executable has
been removed. Do not delete its state to resolve an interruption.
Recovery retains the recorded desktop scope even if the current desktop
name has changed. If the XDG configuration or data home has changed, restore
the original environment before recovery; the command refuses to apply a
saved transaction to different profile roots.

Before uninstalling a per-user launcher or executable, run:

```sh
jwm-files-default uninstall && \
  rm -- "${XDG_DATA_HOME:-$HOME/.local/share}/applications/org.jwm.Files.desktop"
```

The conditional removal above is for the explicitly installed per-user
launcher. Remove a separately installed executable only after the helper
succeeds. The helper releases the managed default and removes its own
`inode/directory` references from `mimeapps.list` and `*-mimeapps.list`
under the current user's XDG configuration home and data `applications`
directory, including orphan references when no transaction journal remains.
The persistent disabled policy remains after cleanup. It also removes an
orphan activation file matching the helper's exact generated format. It does not
delete application binaries, other MIME associations, or system
configuration. On a conflict, corrupt journal or I/O failure it returns
nonzero; retain the helper, launcher and state until recovery succeeds.
Uninstall recovery also scans for references in files added while it was
interrupted. A final scan detects references reintroduced during cleanup
and retains the journal for another recovery instead of allowing removal
to proceed with known stale references.
Before a system release uninstall, each account that enabled Files should
complete the same helper cleanup. The release installer owns the installed
binary, helper and launcher; per-user preferences and journals belong to each
account. Keep a copy of the standalone helper for any account that still needs
recovery when the system files are removed. Manually
deleting the executable bypasses the cleanup command; rerun the standalone
helper to complete association cleanup. If its journal has also been
deleted, `uninstall` can remove stale references but cannot reconstruct
the missing original preferences.

The existing native X11 pilot now invokes the production helper in a
disposable XDG profile. A real GIO folder request opens the exact path,
including spaces, percent signs and Chinese characters, in the native
GTK4 window. Disabling restores dispatch to the previous handler and
checks the original generic/system MIME bytes and the unrelated text
association. The companion Python regression suite exercises ownership,
priority, later edits, uninstall and interrupted transactions using private
profiles. Neither test changes the current desktop configuration.

### FileManager1 folder requests

The JWM session service handles FileManager1 requests while its window
manager is running. Session startup can attach the service to an open Files
process on the same display or start the process in the background. Closing
the session releases the bus name and leaves already-open Files windows.
An existing owner can keep routing requests until it releases the name.
The explicit default-file-manager enable action also offers the user
activation file described above. A request can then start
`jwm-files --file-manager-service --dbus-activated`. That mode holds the
application for service requests and opens a browser window only when a
request supplies a target.

For manual integration testing, `jwm-files --file-manager-service` opens its
ordinary initial browser and offers `ShowFolders`, `ShowItems` and
`ShowItemProperties` on the existing session bus using the
[freedesktop FileManager1 interface](https://wiki.freedesktop.org/Specifications/file-manager-interface/).
Both explicit modes request the name with `DO_NOT_QUEUE`. The JWM session
mode queues for a handover. An ordinary Files launch uses its browser entry point.
The helper's activation file and MIME state share the same reversible journal.

`ShowFolders` opens only local `file://` folders, with up to eight
browser windows per process. An already open and idle window at the
requested directory can be reused at that limit. `ShowItems` accepts up to
128 local items in up to eight parent directories. For each parent it
refreshes one window, selects all requested items, and scrolls the first
requested item into view. Matches in active tabs take priority. Files can
also reuse a matching background tab with a recorded directory identity
or first-open check. It switches tabs after verifying the directory and
all requested items. A changed directory or missing item leaves the
current tab and selection in place. Each existing window serves at most
one parent group per request. An editing dialog, transfer, or pending
navigation makes a window ineligible for reuse. Invalid and remote URIs
are rejected before opening windows. A missing item fails selection in
its parent, while other parents can still finish. The call succeeds once
every parent confirms its exact selection. The service passes the validated
startup ID to the window it presents.
Actual foreground focus and Wayland token behavior need desktop-session
acceptance. FileManager1 accepts local locations. Open remote directories
through the Files address bar, sidebar, or command line.

The native Linux integration test starts the packaged XDG Desktop Portal
on a private X11 session bus and sends a real `OpenDirectory` descriptor
for both a regular and a hidden file in the same directory. It verifies
the same JWM Files window selects each exact item.
This does not configure the system’s default file manager or test a
particular browser build.

The separate sandboxed Open/Save chooser uses the desktop portal's GTK
backend, not FileManager1. See the
[Wayland Flatpak chooser acceptance](files-wayland-flatpak-chooser.md)
for the verified document handoff and its limits.

### Read-only file properties

Select one to eight items in the main pane and choose **属性** or press
**Alt+Enter**. The panel shows each item's available type, human-readable and
exact byte size, modification time, octal and symbolic permissions, and numeric
owner and group, along with a one-click copy-path button. Symbolic links show
their recorded targets. For a regular file, choose **计算 SHA-256** to compute
its digest off the UI thread with identity verification, cancellation, and
one-click copy; closing the panel or detaching the device cancels an active
hash. For owned regular files and directories, the panel also provides a safe
permissions editor (quick **允许作为程序执行** toggle for files plus a 3×3
Owner/Group/Others `rwx` matrix with live octal/symbolic preview) that applies
standard mode bits off the UI thread after verifying file identity without
following symlinks. For a group, Files reads and checks every selected item's
identity before opening one panel. Changing the selection or leaving the
current view cancels the pending group.

For a folder, choose **计算大小** to see recursive file counts, logical size,
and allocated regular-file blocks. The walk includes hidden names, counts
hard-link names individually, and counts their bytes once per inode.
Symbolic links in the folder are counted as links. Nested mounts are counted
as skipped. Read failures, detected directory changes, and traversal limits
mark the totals as partial. You can cancel or run the calculation again.
Closing the panel or detaching its device cancels an active calculation.

The FileManager1 `ShowItemProperties` call opens one panel for up to eight
local file URIs, with a separate section for each distinct item. Files reads
all requested metadata before opening the panel and reports unreadable paths
to the caller. Up to four properties panels can be open per process.

### GTK folder bookmarks

Expand **GTK 书签** to read folder bookmarks from the shared
`gtk-3.0/bookmarks` file under the active XDG configuration directory.
Select a bookmark to open its native path or remote address. **Ctrl+D** adds
the current folder to the shared list. Right-click a bookmark or use
**Shift+F10** to change its label or remove it. Edits preserve unrelated
entries and the target's URI spelling. If the target bookmark
changes while its dialog is open, refresh the panel before retrying. The panel
shows up to 64 distinct local and 64 distinct remote locations in source order.
If multiple bookmarks have the same label, their paths appear below the label
so you can tell them apart without hovering. Each bookmark also exposes its
label and complete target path to accessibility tools.
An unreadable or oversized list is reported without navigating anywhere.
While the section is expanded, changes to the shared bookmark file refresh
it automatically. If part of the configuration path is missing, the worker
watches for the next component to appear. Every two seconds an idle watch
checks the directory identity and the bookmark file’s identity, size and
timestamps. Replacing an ancestor, retargeting a directory symlink or writing
through a hard link in another directory triggers a fresh read. An unchanged
readable file only needs a metadata check. If a file read, watch setup or
watch wait fails with an I/O error, the worker retries after two seconds.
Collapsing the section interrupts the wait and stops the worker.

The optional installed-file-manager pilot gives Nemo and Nautilus separate
Xvfb displays, D-Bus sessions, and temporary profiles. Each application writes
two bookmarks through its own Ctrl+D shortcut. JWM opens the exact folders and
returns, and the pilot checks that the shared bookmark bytes did not change.
This is a local bookmark migration check, not a performance comparison or a
test of remote locations. It does not change any file associations.

### Local devices

Expand **设备** to see local mounted folders and mountable volumes reported
by GIO. Clicking a mounted folder opens it. Choose **挂载并打开** on an
unmounted volume, and **卸载** or **弹出** where the device offers that action.
Before a mounted device is detached, the current Files process releases its
handles to that mount, including directories opened through symbolic links.
Affected windows go to Home, or to the filesystem root when Home is on the
device. Idle previews, comparison panes, searches, and Trash views on the
device close. The Files copy or cut selection for that device is cleared.
Wait for transfers, writes, or open confirmation dialogs to finish before
retrying. GTK displays authentication requests and any operation errors.
Other processes, such as a terminal with its working directory on the device,
can still keep the mount busy.
Collapsing the panel cancels its in-flight operation and keeps late replies
from changing the current folder. Remote URI-only locations and shadowed
mount aliases stay out of the list.

### Copy full path

**Ctrl+Shift+C** or **复制完整路径** copies the selected items' absolute
paths as text, one per line. If a filename is not valid UTF-8 or includes a control
character, the clipboard gets a single-line local file URI that preserves
the original bytes. This does not open the item, change the directory,
or replace the separate file-copy selection. **Ctrl+Alt+C** or **复制名称**
copies the displayed names, also one per line. Both shortcuts work in the
main list, icon view and focused comparison list, and leave text editing alone.

Use **复制为终端参数** or **Ctrl+Alt+Shift+C** to copy up to 128 selected
absolute paths as quoted arguments on one line. Paste them after a command
in **Bash or Zsh**. Spaces, single quotes, dollar signs and wildcard characters
stay part of each path. Non-UTF-8 bytes and control characters, including
newlines, use ANSI-C quoting such as `$'...\x80\x0a...'` instead of file URIs.
This action is available in the main action menu, item context menus and the
command palette. It only copies text and keeps the separate file-copy
selection intact. Its shortcut runs when a file list owns focus, including
the comparison list, and leaves address and search editors alone.

Paste a local file URI into **Ctrl+L** to revisit the exact directory,
including native names that cannot be shown as UTF-8. Explicit local URIs
decode percent escapes; ordinary path text keeps percent signs literally.
Remote file URIs are rejected without changing the current view.

### Find in the current directory

**Ctrl+F** searches the current loaded directory by a literal, case-insensitive
substring of the displayed filename. Invalid UTF-8 bytes appear as
`\xNN`, a literal backslash as `\\`, and a genuine `�` stays visible.
For example, search for `\x80` to match an escaped byte and `\\x80` to
match its literal spelling. File operations use the original names.

For several terms in any order, type `all: budget 2026 -draft` or
`组合：预算 2026 -草稿`. The first word is required. Each additional word
must also occur in the same filename unless it starts with a minus,
which excludes names containing that term. For example, the first query
finds `2026 budget.pdf` and skips `budget-draft-2026.pdf`. Spaces separate
terms only in this mode. To find a literal prefix, use `literal:all:budget`
or `原文：组合：预算`. Both colon widths work and English prefixes ignore case.
The 1,024 UTF-8 byte limit includes the prefix.

Press Enter or **下一个** to select the next match, and **Shift+Enter** or
**上一个** to go back. Choose **全选匹配项** or press **Ctrl+Shift+A** in the
search box to select every match in the current snapshot, including rows
outside the viewport. Files moves focus to the file view so you can run the
next operation. Local matching reads only the displayed directory snapshot.
Choose **子目录搜索…** to run the current name and conditions across the tree.

Each local tab keeps its own search text, filters, selection and scroll offsets
in memory. A new tab starts with no filters. Duplicating a tab or reopening
a recently closed one in the same window restores its search. Saved sessions
omit these search settings and terms.

A result from a previous directory or an older snapshot is never applied.
If a search is still running, Files remembers the latest explicit search
action for that query. Editing the query, changing directories, or closing
search discards it. Selecting all matches uses the full result; each file
operation still applies its own item limit.

#### Combine filters in a local folder

Turn on **仅显示匹配** to hide other names. Choosing a type or a condition
under **更多条件** also starts live filtering. All active conditions must
match. For example, choose **文档**, **最近 7 天** and **重要** to see
recently modified documents marked important. Type filters use the filename
extension. A size condition requires a regular file with a known size.
Time windows use elapsed 24-hour days measured when the search starts.
They exclude unknown or future timestamps.

Collapse **更多条件** to see the active size, time and tag filters. Click
a condition’s × or focus the button and press Space to remove just that
condition. In the search field, press Shift+Esc to keep the name query,
remove type and metadata filters and turn on **仅显示匹配**. If those
filters exclude every matching name, the empty view offers the same action
with the exact number of matches. Esc still closes the search.

The list and icon view share results. Enter, Shift+Enter and **全选匹配项**
work within the displayed matches. Sorting and watched refreshes keep selected
items that still match their original names and identities. **清除筛选**
resets all conditions and keeps the remaining selection. The same button is
available on the empty results screen. An explicit request to reveal a file
clears active filters so the requested row can be selected and scrolled into
view.

Use the inspector or the **颜色标签** context menu to change tags. On a
mixed selection, choosing a color adds it to all items. Choosing it again
removes it from all of them. Files saves one change per batch and updates
active tag filters in other windows of the same process. Tags are associated
with local paths in `$XDG_CONFIG_HOME/jwm-files/tags.json` (normally
`~/.config/jwm-files/tags.json`). UTF-8 paths keep their existing keys.
Version 2 stores paths containing invalid UTF-8 as separate byte arrays.
Older tags saved under a replacement character cannot be mapped back to
their original bytes automatically.

The [10,000-entry live filter benchmark](../benchmarks/baselines/2026-12-12/live-filter/README.md)
measures both callback return time and model readiness on a private X11 display.

### Select and operate on multiple items

In the main list or icon view, Ctrl-click adds individual items, Shift-click
selects a range, and **Ctrl+A** selects the displayed rows. **Ctrl+I** inverts
the selection among those rows. **Ctrl+Shift+A** clears the selection.
After Select All, Invert, Clear or Select Same Kind in the main file view,
press **Ctrl+Alt+Z** or choose **操作 → 选择 → 恢复上次批量选区** to restore
the previous selection. Press it again to switch back. The command also
appears in the command palette. Switching between list and icons keeps this
one-step checkpoint. A different selection, listing refresh, filter or tab
change discards it. It stays in memory for the current listing only and is
independent of file-operation Undo and Redo. Text editors keep their keys.
The focused comparison list supports the same **Ctrl+Alt+Z** and a
**恢复上次批量选区** context-menu action. It keeps its own checkpoint for
Select All, Invert, Clear and Select Same Kind. Restoring there leaves the
main selection untouched. Comparison navigation, filtering, refresh and manual
selection changes discard that checkpoint. Holding the key restores once.
These commands are also under **操作 → 选择**. **Ctrl+C** and
**Ctrl+X** capture up to 128 selected local items, including files, folders
and symbolic links. Open the destination and press **Ctrl+V**. Each item is
processed separately. A same-name destination is skipped and its source is
kept. **Ctrl+Shift+V** chooses a new sibling name for one regular file.

Press **Ctrl+Shift+M** or choose **选择同类型/扩展名** to replace the
selection with displayed items matching the first selected item's type.
Regular files match their extension with ASCII letters compared without case.
Non-UTF-8 extensions match their original bytes and stay separate from files
without an extension or names displayed with a replacement character.
Directories form one group, and symbolic links form another. The main list,
icon view and comparison pane use the same matching rules.

Press **Ctrl+M** to select displayed names by wildcard. Use `*` for any
sequence and `?` for one character. Separate alternatives with commas or
semicolons, for example `*.rs, *.py`. Matching ignores case unless **区分大小写**
is checked. The dialog previews a count without changing the selection.
Choose **替换当前选区**, **追加到选区** or **从选区移除** and press Enter.
If matching is still in progress, an edit to the pattern, case, operation
or selection cancels the pending action. A changed listing invalidates the
dialog. Open it again to act on the current rows.

The [10,000-entry wildcard benchmark](../benchmarks/baselines/2026-12-12/pattern-selection/README.md)
checks preview counts, exact selected names and the time to apply a selection.

The status bar counts every selected entry and sums the listed logical
sizes of selected regular files. An unknown regular-file size is shown as
an incomplete total. Large selections show their count while the size is
being calculated from the displayed listing. The **Alt+P** inspector breaks
down a selection by kind and counts regular file bytes in batches. It marks
unknown sizes and leaves folders and symbolic links out of the byte total.

Right-click empty space in the main list or icon view for **粘贴**,
**新建文件夹**, **新建文件…**, **在此处打开终端**, and **刷新**. The menu targets the directory visible when
it opened and leaves the current selection in place.
In icon view, the gaps around the compact file tiles also open this folder
menu, including the empty part of a cell beside a selected file. Right-click
the tile itself for that file's actions.
With the file view focused, press **Shift+F10** or the **Menu** key to open
the item menu for the current selection. With no selection, the same
keys open the folder menu.

Open **操作 → 传输与记录 → 查看批量操作结果** in the destination window to see which items
completed, conflicted, failed, were cancelled, or need inspection. Cancellation
preserves completed items. The report stays in the window. The separate
**选择多个文件复制** picker is also available for batches of regular files.

The destination window shows transfer progress and **取消** while work is
active, including after you open another folder. Copies show logical bytes
staged and the current item in a batch. Cross-volume moves also show the
verification and source-cleanup phases. The final status reports publication
or the reason the operation stopped.

Copy, paste, and drop requests can wait in the destination window's transfer
queue. Each window runs one mutation at a time and holds up to eight waiting
transfers in request order. Each admitted task retains its source observation
and destination directory. Changing the clipboard or browsing another folder
does not redirect it. If an item or directory has been replaced by the time
the task runs, the operation reports the conflict. Waiting cuts hold the
verified source inodes. In a queued batch cut, a source that fails verification
gets its own result and the remaining verified items can still move. Incoming
clipboard or drag items are checked in the background before their tasks start.

Open the transfer button in the toolbar to see the active task, remove waiting
items, or inspect the eight most recent records for this window. For a completed
batch, use **查看明细** on its record to see its own destination and per-item
results even after another batch finishes. For transfers from multiple folders,
the report shows each item's full source path so identical names can be told
apart. **打开目标文件夹** opens the recorded directory in the current tab after
checking its device and inode, plus creation time when the filesystem provides
it. For a copy batch, **定位副本** also selects the verified outputs of that
batch and scrolls the first into view. For a move batch, **定位已移动项目**
selects the destinations of confirmed completed moves. When a batch contains
multiple verified results, **定位单项** lets you choose just one. A failed
location request leaves the current view and the report open, with an
explanation in the report.
Removing a waiting item leaves the source and destination untouched.
**取消** requests cancellation of the active transfer. Closing the window
clears its pending queue.

### Persistent file operation history

The durable operation service records local copies, keep-both and duplicate
copies, cut and paste, single and batch renames, prepared Trash writes and
restores, creation of files, folders and links, archive writes and extraction,
and the Properties permission editor. A batch records each attempt in execution
order, including the rename and Trash undo attempts.

Before a file change, Files saves an operation ID and a publication gate.
Ordinary regular copies also record the staged file identity. Archive
publication and keep-both operations can save the actual chosen name and
staged identity before a no-replace attempt, then save the verified output
with their final state. Files confirms completion after
checking the filesystem result, completing the required syncs, and saving
the final state. If confirmation is incomplete, the status and operation
history identify the item to inspect.

Open **操作 → 传输与记录 → 查看文件操作记录** to see the actions across
windows and restarts. Use **仅显示待处理** for unfinished or uncertain
operations and **核对当前目标** to check an exact target. Review opens the saved physical parent,
checks its identity, and inspects the exact leaf without following a symlink.
The panel can review a saved candidate even when the final receipt is absent.
Cross-volume movement records a verified, synced destination before source
retirement. Before moving the source into a private hold, it records the
reserved path and original identity. The panel can check an unresolved hold
and the current destination. Review leaves the logged state and file
contents untouched.

The history can offer **结束未发布操作** when its lease confirms the worker
has stopped and the log shows that publishing never began. This closes the
record without changing files. For an interrupted cross-volume move with a
bound source hold and no recorded start of source deletion, **恢复保留的源**
shows the old and new locations for confirmation. Files rechecks both
directories and the exact held item, refuses an occupied original name, and
keeps the destination copy. Older logs and uncertain leases still support
read-only inspection.

The original history row for a verified rename or same-mount move offers
**撤销此操作**. Confirm the displayed source and destination to move the item back.
After success, the same row offers **重做此操作**. Both actions are available after
reopening Files while their history is retained. Each action checks the saved
item and directory identities and refuses occupied names. Once these checks
pass, Files adds a linked history row before attempting the change. A result
awaiting review pauses further Undo and Redo on that row.

After an interruption, **结束未发布操作** can close a reversal that never
reached its publication checkpoint. **补记已同步的反向操作** confirms the
journal result when Files already verified and synced the rename. Both
actions write only to the journal. A reversal interrupted
between those checkpoints remains available for **核对当前目标**.

After an interrupted ordinary file copy, **续传复制** shows the saved source,
destination and synced byte count when Files has a private staging receipt.
Confirm to compare the saved prefix with the source and continue. The progress
bar includes **取消**. Files publishes the result at the original destination
only when that name is available.

If a regular file copy stops at publication, **继续发布复制** checks the original
source and complete private stage before publishing to a free original target.
When the exact recorded candidate already exists at the target name, Files can
verify the complete contents and sync the destination again.
When the output was already verified and synced, **补记已同步的复制** writes
the completed state to the journal. The target can also be inspected through
**核对当前目标**.

For an interrupted regular file move across mounts, **继续移动普通文件** shows
the source, destination and synced byte count. Files verifies the saved stage
or destination before retiring the original. **补记已退役源的移动** records
completion once both the destination and source removal have been synced.
Use **恢复保留的源** when the history offers to return an intact held original.
For a regular move with a bound hold, **继续移动保留的源** verifies
the recorded locations and exact destination, then finishes removing the
original. The history offers both choices before deletion starts. When the
delete record includes the saved file digest, Files can also verify that the
bound hold is empty, recheck the target bytes and sync the source directories
before recording completion. Older marker-only records with no held file stay
in review.

For a cross-mount symbolic link move, **继续移动符号链接** verifies the
original link and the recorded staged or published link. It preserves the
link's exact target bytes, including relative paths and dangling targets.
**继续移动保留的符号链接** checks the original hold and deletion record. A
synced source removal can be recorded with **补记已同步的符号链接移动**.

For an interrupted folder copy, **继续复制文件夹** shows the saved source,
destination, and number of synced members. Confirm to verify that prefix and
continue from the private staged directory. When the final folder was already
published and synced, **补记已同步的文件夹复制** records the completed state.
If the folder has reached its publication gate, **继续发布文件夹** checks the
saved source and complete tree. It publishes to the original free name or
verifies and syncs an already visible copy with matching identities and contents.
The same published-target check works when the private staging directory has
gone.

If both the recorded target and private staging directory are absent, use
**重新暂存** for an interrupted regular file or folder copy, or an eligible
cross-mount move. Files verifies the original and existing directory identities
after confirmation. The first saved checkpoint of the new stage keeps the same
operation ID and archives the previous attempt. A new attempt uses the original
target name and no-replace publication.

If the intact source of a cross-mount move is already in a private hold and
deletion has yet to start, use **从保留位置重新暂存**. The confirmation shows
the original, held and destination paths. Files leaves any item now at the
original name in place and retires the held source only after verifying and
syncing the new target. An interrupted replacement can resume with
**继续从保留位置移动**. A held regular file needs the SHA-256 saved before
deletion. A file held before that checkpoint can still be restored to a free
original name.

While an ordinary file inside the folder is being copied, the confirmation
also shows its synced byte count. Continuation verifies the saved file prefix
and keeps the earlier completed members in the same staged tree.

New folder copies preserve hard links between selected members. The first
name supplies the copied file or link, and additional names refer to that
same inode in the destination. During a move, any hard-linked names outside
the selected folder remain in place.

Folder copies and cross-mount folder moves can stage inside a sticky shared
directory owned by you or the system administrator. Files checks the sticky
bit again when recovering a saved operation. For a move to a shared directory,
copied files and directories must be protected from writes by other users
before Files removes the original.

For an interrupted folder move across mounts, **继续移动文件夹** resumes the
saved tree while the original is still in place. Files verifies the complete
destination and original contents before retiring the source. **补记已同步的文件夹移动**
records completion after the source removal receipt is saved. **恢复保留的源**
can return an intact original before deletion starts.
**继续移动保留的文件夹** can complete a move through its bound source hold
after verifying the remaining original tree, the complete destination and any
pending removal. Before deletion starts, both the restore and continuation
choices are available. An unexplained missing member or a changed destination
keeps the operation available for review.

The journal lives under the private Files state directory and is created
on the first recorded operation. When the record limit is reached, Files keeps
the latest 1,024 terminal records and preserves active and uncertain
records. A retired request key cannot replay its operation. The explicit
**粘贴并保留复制记录** action and its older inspection panel are still
available for their established record format.

### Extract and create archives

Right-click one ZIP or TAR archive in the list or grid and choose **解压到当前文件夹**.
Files creates a folder beside the archive. For example, extracting
`photos.tar.gz` creates `photos/`. If that name exists, Files tries
`photos (2)/`. Extraction uses Python 3.8 or later and also reads gzip, bzip2
and xz-compressed TAR archives. Password-protected ZIP archives require an
external application.

Select files or folders and choose **压缩为 .tar.gz** or **压缩为 .zip** to
create an archive in the current directory. A single selection supplies the
archive name. Multiple selections produce `归档.tar.gz` or `归档.zip`. Hidden
files and empty directories are included. Both operations support regular files
and folders, verify source identities, publish atomically without overwriting
existing names, automatically reveal the created archive, and report an error
for links or special files. Use **取消** in the transfer queue to stop an
active archive operation before publication.

### Copy a folder

Folder copy plans include exact native names, regular files, directories,
and symbolic links, including hidden entries and empty directories. Links
are copied as links. The scan refuses special files, nested mounts, incomplete
trees and exceeded directory-walk limits.

The local Linux provider validates the planned source and selected destination,
stages the whole tree privately, and publishes it with one no-replace rename.
Files can stage inside an owner-writable private destination or a sticky
directory owned by you or the system administrator. For a group-writable
destination you own, Files can stage under a protected ancestor on the same
mount. This path records publication in History. If interrupted during staging,
start a fresh copy after checking the reported operation. Files refuses an
existing same-name entry or a destination inside the source. Files and
directories keep modes and timestamps where the destination filesystem supports
them. A destination without symlink support refuses a tree containing links.

Use **Ctrl+C** and **Ctrl+V** to copy a selected directory. In list and icon
views, right-click any item and choose **粘贴到当前目录** to paste into the open
directory. Opening the menu preserves the current selection. For items cut in
Files, the menu shows **移动到当前目录**. Item actions like Rename use the clicked
item, or the current group when the clicked item is part of the selection.

Use **操作 → 传输与记录 → 取消正在进行的文件传输** to cancel before
publication. A process interruption can leave staging for inspection. A
completed copy with a destination staging directory still counts as successful
in a batch, with the staging path in its details.

### Move files and folders

Select items in the main pane, press **Ctrl+X**, navigate to the destination and
press **Ctrl+V** with the primary list or grid focused. The cut advertises
the selected local URIs on the system clipboard. Files in the same process
retain the observed source identities for validation. A dispatched local cut
is consumed once. Use **Ctrl+Shift+V** to keep the original and copy a single
cut regular file under a new sibling name.

The provider uses a no-replace rename on the same mount. The source parent
must be owned by the effective user and writable only by its owner. The
destination parent must be owned by the effective user and can allow group
writes. Across mounts the provider checks destination protection, publishes
the destination, verifies its identity and contents, and syncs it before
retiring the source.

Across mounts, Files also syncs the private source hold and original parent
before deleting the held item, then syncs both directories again before
confirming source retirement. A sync failure before deletion retains the
source for review. A sync failure after deletion reports that the destination
was published and source removal could not be confirmed durable. Check both
locations before continuing. These checks cover filesystem sync results.
Power-loss and device-disconnect behavior require separate acceptance.
A conflict leaves the source and existing destination intact. If publication
succeeds and verification or cleanup is interrupted, the status reports that
the destination copy was published. The status and batch details identify
the original source path or the source-side private recovery path to inspect.
Paths use the same native-byte escapes as the file list. A recovery folder may
contain a partial tree. Copy, verification, and retirement are separate
filesystem steps. If the destination-side staging directory could not be
removed, the status or batch details show its path. A completed move counts
as successful and the batch can continue. Undo requires a verified same-mount
move into a destination parent writable only by its owner.

The local provider's read-only content check can compare exact regular-file selections
without changing either name. It rejects changed selections and file
observations during the check; a byte match is not permission to retire the
source or proof that it cannot be modified afterwards. A separate source-local
move-intent record can be prepared and read by the provider for future
recovery. It is not a copy receipt, does not move either file, and cannot
establish that a future source hold is durable. The provider can inventory
the 32 source-local slots without creating or cleaning state. A private
reservation without a final record may still have a writer; ambiguous
or unreadable names remain occupied. A private record whose source parent
no longer matches is listed as occupied and unverified, not reusable.
The inventory does not open the destination, so an offline target does not
hide its source record. Neither case permits automatic rebinding. A readable
historical record is not proof of durability, and a free observation does
not reserve a slot.
A read-only review can also compare both recorded files' current bytes.
It rejects replaced endpoints or a changed record and cannot authorize
moving or removing either file. Intent publication takes a nonblocking
guard on the source-local root, so another JWM writer returns busy rather
than reserving a different slot concurrently. This does not lock the
source file against external writers. A process-kill test exercises the
window after record publication but before the first directory sync: the
contending writer is blocked until exit, then a fresh handle can read the
original record and publish to a different slot. This is a live-filesystem
process test, not a remount or power-loss guarantee.
A separate hosted fixture uses two dedicated loop-backed ext4 images and
fresh processes to check source-side history with the target unmounted,
then read-only comparison after both images are remounted. This uses clean
unmounts and preserves both endpoints; it cannot attest to sudden device
loss, power loss, cross-volume cut/paste, or automatic recovery.
**操作 → 传输与记录 → 查看本目录移动记录**
opens a read-only view anchored to the current local directory. It shows
occupied slots and the names from verified historical records, but hides
endpoint names for records with an unverified parent. Refresh reads only
that source directory. A verified historical row includes its escaped saved
destination directory even when offline, so identical basenames can be
distinguished. This label is read from the record without probing the target.
On a verified historical row, explicitly choose
**比较此记录的文件内容** to check the recorded regular files on a worker.
The result reports whether their bytes matched during that check, or
whether they could not be safely read. An offline or replaced endpoint
does not disappear from the source inventory and is not rebound. Closing
the panel requests cancellation. If the old comparison is still waiting
for storage, reopening and refreshing the source records remain available.
A new comparison is disabled until the prior worker exits. There is no
recovery, cleanup, or cross-mount move action.

### Clipboard and drag-and-drop between apps

**Ctrl+C** and **Ctrl+X** publish native file URIs, including the GNOME and KDE
cut formats. The main pane can paste local URIs from compatible applications.
File shortcuts leave editable widgets' normal text shortcuts to the widget.

Drag a regular file or folder by its icon, name, or list row. You can also
select one item and drag the **拖拽复制所选项目** handle. The pointer shows
the single item being copied. A quick second press can start a drag.
Release without dragging to finish a double-click.

In Files, drop on a highlighted folder in the same window or another window,
or on the blank area of another window's file view to copy into that directory.
The **拖到这里复制到当前目录** target also accepts drops into the current
directory. Other applications receive a local file URI. Files dropped from
another application onto the main list or grid land in the current directory.
Drops preserve the original and never replace an existing entry. The status
reports the result after the worker finishes.
The X11 tests use separate processes for the clipboard and physical drag.
A local nested Sway run also used keyboard events to copy between two
native Wayland Files processes and verified the URI and resulting bytes.

### Move an ordinary directory

On the same mount, the provider moves an observed directory with one
no-replace rename. The same parent rules apply as for files, and the moved
directory must be owned by the effective user and writable only by its owner.
A bounded metadata walk rejects nested mounts, special entries, incomplete
trees and a target inside the source. Across mounts, contents are copied,
verified and synced before guarded source retirement begins.

For a linked Git worktree, use Git's own
[`git worktree move`](https://git-scm.com/docs/git-worktree) when supported,
so the repository's path bookkeeping is updated. A general file-manager
move does not update it. If a linked worktree has already been moved, see
the manual's `repair` command.

### Read-only copy interruption records

The local provider has a bounded record for one copy intent or an observed
publication. The record retains native path bytes. Review reopens the
destination directory without following symlinks and checks metadata only.
A file present with an intent but no publication record is indeterminate.
Matching metadata is a point-in-time observation, not proof of identity or
permission to delete, overwrite, or roll back a file. The application does not
yet record ordinary copies or offer automatic recovery in the UI.

The provider has a separate owner-only local state store for at most 64
copy intents. Reading never initializes the store. Each slot has an immutable
intent and may later have one separately synced observation; a partial scratch
file is not an observation. The provider's separately invoked tracked
regular-file copy persists its intent before publication. It only records
publication evidence after checking the actual held output file against the
destination name. An evidence failure does not turn a completed link into a
retryable copy error. The default copy worker and UI do not yet use this
mode, and slots are not reused. A missing destination means currently absent, not that
the copy never published; syncing the record is not proof of power-loss
durability for the copied directory entry. Neither record permits any
automatic retry, deletion, overwrite, or rollback. Provider inspection is
read-only and reports occupied slots even when no usable records remain,
for example after interruption during intent creation. It does not inspect
copy destinations or clear slots. **操作 → 传输与记录 → 查看复制记录** opens this bounded
journal-only view without creating state. It shows used capacity, exact stored
record labels and incomplete/unreadable slots in slot order, not chronological
order. The panel never checks destinations automatically. Choose **检查当前目标**
on a readable row for a read-only, point-in-time metadata check. A slow check
does not block refreshing the list; replies for replaced rows or closed
windows are ignored. A metadata match is neither re-verification of file
contents nor permission to change the file. The panel does not start copies
or clear records. Ordinary copies still do not create these records.

The provider also offers a separate managed local journal for callers that
participate in nonblocking shared/exclusive locking. It leaves prototype
records in their original namespace. A confirmed, unchanged managed slot
can be retired atomically to one reserved name without touching any copy
destination. A failed post-rename check is not retried automatically. The
provider reports cleanup pending independently of numbered capacity. It can
discard only preflighted journal artifacts in the exact retired directory
selected for cleanup. Unsupported mounts, aliases, and changed selections
are refused without changing numbered records or copy destinations. The
application only creates managed records when the user chooses **粘贴并保留复制记录**
after selecting one regular local file with **Ctrl+C** and opening a
different destination directory. The action does not overwrite existing
files. Ctrl+V, drag and drop, cut, folders, and batch copies do not use
this mode. If the managed journal is full or unsafe, the action does not
publish or fall back to a normal copy. The journal stores the destination
name/path and basic identity evidence in private local state, not source or
file contents. For new managed copies, Files syncs the destination directory
after linking and rechecks the exact output before saving publication evidence.
If the directory sync fails, the copy may already exist: Files warns not to
paste again and keeps the intent for review. A saved start record does not
guarantee that a copy completed. Older records do not gain a durability
guarantee, and no record authorizes changing the source.
The panel shows managed and prototype records in separate groups. **移出记录** is available only for
a readable managed row when no earlier retired log awaits cleanup. It
confirms the displayed record and destination, defaults to Cancel, and
only moves that exact log. It neither checks nor opens the destination and
does not undo a file copy. When a record has been moved out of the list,
**清理已移出的日志** can remove only that retired metadata after confirmation.
The default response cancels; no copy destination or active record can be
removed by that action. Pending cleanup and numbered capacity stay separate. Both managed observations use the same shared lock so
retirement and cleanup cannot intervene between them. Active shared writers
can still update numbered entries. This is not a network-filesystem locking
or a global transaction guarantee.

### Find filenames in subdirectories

**操作 → 查找与位置 → 查找子目录文件名** (**Ctrl+Shift+F**) searches literal substrings of
displayed basenames below the loaded local directory. It accepts the same
[combined terms and literal prefixes](#find-in-the-current-directory) and
raw-byte escapes as **Ctrl+F**, including `\x80`, `\\x80` and a genuine
`�`. The query limit is 1,024 UTF-8 bytes. **Ctrl+F** stays in the current
folder. Recursive search uses a process-local SQLite index and reads
directory entries and metadata only. Choose **包含隐藏项** to include hidden
files and directories in this search panel. Switching the option clears the
old selection and runs the query from page one in the matching index.
The option starts off when the panel opens. Traversal
stays on the selected mount and does not follow symlinks. The traversal budget
is 160,000 observed names (including directory and hidden names), 8,192
directories, and depth 48. A failed or over-budget scan is reported explicitly.

Press Enter in the query field or click **查找** to start at the first page.
From the query field, **Alt+↓** focuses the selected result, or the first
displayed result if none is selected. It does not open a file or rerun the
query, and it leaves focus in the entry during input-method composition
or when there are no current results. **Ctrl+F** returns to the query.
A new panel carries over the active **Ctrl+F** query, type and extra
conditions. A retained panel keeps its existing search and page. With an
empty name, choose a type or open **更多条件** to search by size, modification
time or color tag alone. The extension categories and ranges match **Ctrl+F**.
**清除条件** keeps the filename, sort order and hidden-item setting. Select a
row to see its size, modification time and tags when available. Hover over the
details to read the exact byte count.

Path order compares the original relative path bytes. Relevance puts exact names
first, followed by prefixes and other substrings, with depth and raw path
as tie breakers. For combined queries the longest required term determines
relevance, with the first term winning ties. All conditions apply to the
basename before pagination. Parent directory names never count as matches.
**上一页** and **下一页** navigate 50-row pages. Changing
the query or order starts a new search.
Each search fixes the time reference and tag snapshot across all pages.
Changing a condition or editing tags in the same process while filtering by
tag resets the results to page one and clears the old selection.
Escape can cancel a running query. The most recent root retains separate
indexes for the two hidden-item settings briefly after use.

When the search index updates, old pages become inactive. Press Enter or
**查找** to run the same query on the updated index. If the change happens
while turning a page, Files returns to page one. Search text, order, type
and hidden-item settings carry over. A selection on the new first page is
restored only if its original name, type and identity still match. Use
**刷新此目录** to refresh the search folder explicitly.

Size and modification time come from the same directory walk as file identity.
The local watcher rechecks changed names after in-place writes. Updates reach
other indexed hard links to the same file. Changes without a watch event,
such as writes through a hard link outside the watched tree, may require a
manual refresh. The panel reports when monitoring is limited.

The index observes mounts at or below the search root and mounts enclosing
it. Mounting an unrelated volume leaves the active search usable. In a
local test with repeated unrelated tmpfs mounts, the previous implementation
passed 8 of 16 runs and the root-scoped implementation passed all 16.

With a regular result focused, press **Enter** or click **打开文件** to open
it in the default application. Press **Space** to preview it in the search panel.
With the preview open and a result row focused, **↑/↓** follow the next
or previous result on the current page, without wrapping. Selecting a
folder closes the text preview. **Tab** moves into the preview body,
where arrow keys navigate text instead. **Shift+Tab** returns to the
selected row without closing or rereading the preview. **Esc** closes
the preview and returns to the selected result. Returning from an external application
keeps the query, page, selection and scroll position.

Select **复制完整路径** to copy the path as text, or as a lossless local
file URI for names unsuitable for single-line UTF-8. For a regular file or
folder, **在所在目录中显示** or **Ctrl+Enter** opens its containing folder
in a new Files tab and selects the original entry. Use **Ctrl+Shift+F** to
return to the retained search panel. A reveal from the keyboard keeps the
selected row ready for navigation. If the query field had focus when the
folder opened, it retains the selected text and caret position as well.
Files checks the root, parent, entry type
and identity against the selected search generation before opening or revealing
the result. If the item was removed or replaced, refresh the search and select
the current result.

The [filename-search benchmark](file-workspace-search-benchmark.md) includes
both the 10,000-file duplicate-name task and a 100,000-file worker and GTK pilot.

### Knowledge workspace

Choose **知识库** on the toolbar or **视图 → 知识库** to open the active
tab's knowledge workspace. **文件** returns to the directory view and
selection. **Alt+K** toggles between the two views.
Opening Knowledge from a local or SFTP directory attaches the current
location or focuses it within an existing source. You can start typing
a search or a filename filter while the directory opens. The text,
selection and cursor stay in place when the source becomes available.
If a local directory was recreated at the same path, opening it in
Knowledge again registers the current directory and requests a fresh index.
The **知识库** action in the desktop launcher opens the workspace directly.
From a terminal, use `jwm-files --knowledge [directory]`. Without a directory,
it uses your home folder as the starting location.
In a narrow window, the toolbar switches between reading and the source list.
The selected source, text selection, and scroll positions stay available when
you return. Widen the window to see all three panes.

With a source attached, the workspace opens on **来源文件** and previews the
first file. Use **文件类型** to choose a category or filter by filename or path.
Screen readers can track whether a local scan, filter or indexed search is
still running. Closing the window or changing tabs cancels the active search.
For large local trees, Files reads metadata breadth first, covering shallow
project folders before deeper subtrees. It checks the file and its parent
again before opening a preview. The inventory retains up to 120,000 files.
If **部分目录未列出** appears, the counts and filters cover the files found
so far. Use **选择本地目录…** to attach a smaller folder separately.
Page navigation and the previous/next preview buttons reuse the current
filtered list. Refresh with **F5** to include new files. For inventories
of 2,000 files or more, Files waits for an 80 ms pause in filename input,
then checks the list in small batches. While the new results are pending,
page selection, comparison and export of the current list are unavailable.
Typing again cancels the previous filter. Changing a sort order, layout or
another filter starts a new pass without waiting for a typing pause. Sorting
or regrouping keeps the selected file in view, preserves batch selections and
leaves the current preview open at the same position.
**最近加入** sorts by filesystem creation time, falling back to modification
time when creation time is unavailable. You can also sort by modification
time, filename, size or collection priority. Select a row to preview it and
choose **收藏并阅读** to add a supported source to the space. **已收藏** opens
the collected documents.

The source browser groups files by project and can narrow the list to a folder.
**仅当前目录** excludes nested folders. The project and folder menus include
a search field when they have more than 80 choices. If two projects share a
name, the menu shows their parent paths. If focus starts on a menu row, use
**Shift+Tab** to reach the search field. Type a name, press **Down** to reach
the first match, then **Enter** to select it.

Enter a local directory path in the folder field and press **Enter**. The
field suggests up to 64 matching folders from the scan. Keep typing to narrow
them down, or enter any complete path from the inventory. Use an absolute
path when several sources have the same relative folder. Names with invalid
UTF-8 or control characters appear as local file URIs that can be pasted
back into the path field.

The filename filter also accepts
`dir:reports` and the displayed spellings of native names. For example,
`\x80` matches a raw byte and `\\x80` matches its literal spelling.
The time filter uses the files' modification dates. Use the layout
control to switch between the list, compact rows, project groups, and
the gallery. The gallery fetches thumbnails for visible cards. Pause the pointer
over a local video to play a muted preview. Moving away stops playback. **大图**
shows larger cards on the same page. Closing a file preview also clears its
highlight in both the list and gallery. Select the file again to reopen it.

The local source list separates files tracked by Git from other eligible
assets, including generated files that Git ignores. Use **查看 Git 跟踪文件** to
browse or filter the tracked files by filename or path. If Git metadata cannot
be read, Files marks the classification as partial and keeps those files
available.

Use the star, follow-up status, and note controls on a file or project folder
to track reviews. The source filters can show starred or marked files, and
**资料智能视图…** saves the active source and filter settings for reuse. These
records belong to the current Knowledge space. **查找项目** opens on the page
containing the current project and searches names, notes and statuses. When
browsing multiple sources, each result also shows its source path. Include a
source name in the query to distinguish projects with the same name. Project
names use the same display escapes as file names. Press **Enter** in the search
field to open the selected match. If a search is still running, Files waits
for its results. Editing the query or leaving the field
cancels that pending action. **仅重点项目** includes marked projects and
projects with marked files. The smart view dialog includes presets for the
last 24 hours, important files and Canvas/TSX.

**批量管理** adds checkboxes to the active layout. You can select the current
page and keep up to 2,000 individual checks across pages, layout changes and
filters. Apply stars or review statuses to the selection, open two selected
files in comparison, or choose **导出摘要** to include just the checked files.
With **收藏与最新优先** selected, changing stars in a batch refreshes the order.
If the current file still matches, its preview stays open and its marks update
in place. Exiting batch management clears the checks.

For a Markdown summary of all matching local files, open **资料操作** and
choose **导出当前资料清单…**. This includes every page and preserves the list,
stars and notes as they were when you opened the save dialog. Cancelling
the dialog leaves the destination untouched. Once you confirm, Files lets
the export finish even if you close the last window.

**最近打开…** lists up to eight files explicitly opened in the current space,
including files from saved SFTP sources. SSH entries reopen in their source
directory within the Knowledge window. Returning to **全部位置** keeps the
combined query and filters. The dialog also lets you clear the list for that
space.

Use **资料位置** to switch between the local browser, a saved SSH directory,
and **全部位置**. The combined list opens with a recent inventory. Search
filenames and paths or select **支持的正文** to match supported text. Filter
by file type, location, project, folder, modification time, review mark, or Git
tracking. **仅当前目录** limits results to direct files. Choose **画廊** to see
thumbnails for visible local and SSH images, or **紧凑** to show more filenames
at once. **按项目分组** keeps each project's results together under its
location. Hover over a video card to start its muted preview.
In body search, a natural-language question ranks files that contain more of
its meaningful terms first. The reader opens on the best matching line.
Each space supports up to 20 saved locations. Combined discovery covers eight
levels of subdirectories and shares up to 20,000 results across locations.
Use **批量添加本地目录…** to attach several local sources at once. Enter one
absolute directory path per line, then choose **核对并全部加入**.
**来源覆盖与状态** shows which locations were scanned, along with any scan
limits or connection errors. On short screens, scroll the filters and batch
controls independently of the results. The query and **停止** stay above
these controls. Up to four locations load at once. You can open results
from a completed location while the others are still loading.
Refreshing the same query keeps an unchanged selection and rereads a changed
source. If Files can no longer verify the saved locations, it clears the old
results, preview and batch selection. If an SSH location disconnects,
filename queries can use the last
successful inventory from this Files window, marked **离线索引**. Selecting a
result opens its preview beside the list. Clearing the active row or gallery
card closes that preview and keeps the files checked for batch actions.
**资料智能视图…** saves the combined query, filters and layout, or the active
folder of a selected SSH location. Applying a saved view checks that its source
is still attached.
Selecting a body search result highlights the matched source text and shows
its line number. This also works for SSH files and passages beyond the initial
128 KiB preview. **阅读预览** switches back to the regular document view.
If the file changed after the search, run the query again to refresh the match.

The preview toolbar moves through the filtered results, copies a Markdown
reference, locates a file in its source, opens a separate preview, or enters
full-screen reading. **用系统应用打开** hands a verified file to its default
application. Escape exits full-screen reading or closes the active
preview. Use **导出列表摘要…** to save a Markdown review summary of the
filtered results, including review status and notes.

In **全部位置**, **批量管理** lets you keep explicit local and SSH selections
across pages. Apply stars or follow-up status to the selected records together,
or copy their locations. Select two files and choose **对比所选** to read them
side by side. Mixed local and SSH comparisons can link document scrolling,
show changed lines, compare raster images, and play or seek both media streams
together. The shared player also supports time lock, frame-interval stepping,
and saving a screenshot when video frames are available.
**导出所选摘要…** limits the Markdown report to the selection. Each
update checks that the selected entries still belong to their authorized
sources.

Open **全库历史…** to look for files beyond the recent inventory. Search by
filename or path in all saved locations or one location. Choose **最早修改** or
**最近修改** and move through pages of 24 results. The search reads up to eight
levels of subdirectories and opens the selected file beside the results.
When a location cannot be scanned completely, the coverage details show why.
If source access changes, the history window clears the expired page and keeps
the query ready to run again.

Markdown and HTML reports open in a native reading view with in-preview find
and source copy. TSX and Canvas files initially open as source. **交互预览**
opens HTML, TSX or Canvas in a separate WebKitGTK 6 frame, and the same control
returns to text. Reports can load supported sibling resources under the
authorized source. The frame has an opaque origin and cannot use external
network connections, browser storage shared with other pages, or native Files
actions. Canvas components compile in the browser from the selected source and
use the bundled Canvas runtime. On Debian and Ubuntu this view requires
`libwebkitgtk-6.0-4`.

Choose **Markdown 复盘笔记** or **Canvas 交互报告** in the new-file template
control. A new Canvas opens directly in its split editor and interactive
preview.

In **交互预览**, use **分屏编辑** to change the source alongside a live preview.
Press **Ctrl+Enter** in the editor to refresh the preview from the current draft.
HTML reports offer full width, 1440, 1024 and 768 pixel viewports and a reload
action. With the interactive HTML preview focused, press **Ctrl+F** to find
text in the report. **Escape** closes the search bar.
Switching sources retains drafts in the open window. **保存** and `Ctrl+S`
write a local draft after checking the source revision. If the source changed
elsewhere, review the conflict before using **重新读取文件**. Remote drafts can
be previewed and exported locally. **导出 HTML** saves a single document with
the verified relative assets needed for offline viewing.

**对比** opens two filtered files side by side. It offers linked document
scrolling, a shared media timeline and screenshot export. **差异** can show
only changed lines and jump between them. For images it supports adjustable
pixel difference, wipe and transparency. The preview toolbar also opens
fullscreen reading, steps through the filtered list, and copies Markdown file
links. **资料操作** opens the original with its system application, previews it
in a separate window, or exports the current list and notes as a Markdown summary.

Use the preview toolbar's comparison basket control to pin two files while
changing filters. **开始对比** opens the pinned pair. **编辑 Markdown** opens the
source alongside the rendered text and uses the same verified save and revision
checks as the HTML and TSX editor.

The PNG and JPEG preview provides fit-to-window and pixel zoom, 90-degree
rotation, panning, optional pixel grid, and three backgrounds. Copy places the
verified original raster on the clipboard. The display settings are local to
the preview.

For audio and video, select a file and use **播放** in the preview pane. The
player provides pause, seeking, volume, and 0.5×, 1×, 1.5× and 2× playback.
Loop the entire file or set A and B on the timeline to review a section.
Files remembers the whole-file loop choice for subsequent previews.
Use **复制当前帧 PNG** to copy the decoded video frame or
**保存当前帧 PNG…** to write it to a new file. When the decoder
reports a frame rate, the frame-interval controls pause playback and jump by
one or five nominal frame intervals.
When the media decoder reports an error, Files can prepare a compatible
playback copy using FFmpeg and open it in the same preview.
The comparison window can set the same speed on both streams. Selecting a
different file or leaving Knowledge stops the preview. Inline playback uses
the installed GStreamer codecs.

**远程资料…** opens an SSH/SFTP source using the Files connection backend.
Enter an `ssh://` or `sftp://` directory to browse its folders, filter the
current listing, and preview supported documents and images. **远程全库检索…**
can search filenames and text across the current or all saved SFTP sources.
The search window shows scan limits and partial results. Activate a result to
reopen its directory and select the exact file. Connect a source successfully
to keep it in the current space's remote locations. The connection backend
handles credentials.

Use **取消读取** next to the status message to stop reading a directory or
document. It stays available when an embedded result hides the directory
controls. A new selection clears the previous document. In either a remote
folder or its search results, **Ctrl+click** the selected row to clear it,
stop its pending preview and disable its open action. Loading notices,
size limits and error messages cannot be copied as source text or used
for comparisons.

Choose **SSH 命令…** to add a remote directory using an OpenSSH command.
Enter a command such as `ssh -p 2222 -i ~/.ssh/research -J gateway user@host`
and the remote directory, then choose **保存并扫描**. Existing OpenSSH host
aliases are supported. On a first connection, compare the displayed host key
fingerprint with the server's fingerprint before choosing **确认信任**.
Enter a password or key passphrase for the current Files session when needed.
Reopen **SSH 命令…** for a saved location to enter its password again.

Saved SSH directories also appear under **资料位置**. The remote browser
supports stars, follow-up status, and notes on both files and folders. The
current space stores these marks locally. Enter a folder relative to the SSH
root to navigate directly. Type, date, and sort controls apply to the current
directory. If the connection drops, the directory can display its last
successful listing with an offline indicator.

The SFTP browser separates Git-tracked files using index metadata. **查看 Git
跟踪文件** shows them in the current directory. **仅 Git 跟踪文件** limits the
remote search to tracked files. Git-ignored generated files stay in the regular
views. The browser reports partial coverage for unsupported metadata.
An SSH source inside a Git working tree uses the containing repository's
index to classify files under the attached directory.

Remote audio and video use the right-hand **播放** controls. Playback reads
requested ranges over the verified SFTP connection, so it can start and seek
before all bytes arrive. A remote PDF of up to 64 MiB loads into a temporary
read-only snapshot for page navigation and text copy. HTML and Canvas can also
use **交互预览** from the remote reader.

1. In a new workspace, enter a name and choose **新建空间**. To use the
   directory already open in the file tab, choose **选择当前目录作为来源…**
   and check the displayed path. Choose **加入空间并建立索引** to make its
   contents searchable, or **加入空间** to attach it and index it later. Files
   selects the newly attached source. You can also choose **加入知识空间…**
   in a local directory's context menu.
2. Select a Markdown or plain-text file under an attached directory in Files.
   Choose **加入集合…**, select the destination space, and choose **收藏文件**.
   Select or create a collection before confirming to include the file there.
   The workspace records a reference to the original file.
   New references begin in **收件箱**. Open **阅读状态和标签** to keep a source in
   the inbox, mark it as being read, or mark it organized.
3. Select a document to read it. Highlight text, enter an optional comment and
   choose **保存选区摘录**. Activate an excerpt to highlight its saved location
   or the unique match in a verified newer version. The original quotation and
   comment stay in the excerpt when the source is missing, replaced, or ambiguous.

The reader handles complete UTF-8 Markdown and plain-text files up to 8 MiB.
Use **目录** to jump to a Markdown heading. Code blocks use a fixed-width font.
Use **查找原文** to select a matching passage in the displayed Markdown or text.
Enter advances to the next match, and the arrow buttons navigate in both
directions. The matched text can be saved as an excerpt.

Files also opens PDFs and static PNG and JPEG files collected from an attached
source. Drag across an image to select a rectangular region, or choose
**选择整图**. Use the zoom controls to enlarge the image, scroll to a detail,
or return to the fitted view. Add an optional comment and choose **保存选区摘录**.
A region's coordinates refer to the full, orientation-corrected image at any
zoom. Files highlights the saved area when it can verify the
captured revision. The saved citation and comment remain available if the
image changed or is offline.

Spaces, source references, collections, and excerpts are stored in
`$XDG_DATA_HOME/jwm/knowledge/knowledge.sqlite`, or in
`~/.local/share/jwm/knowledge/knowledge.sqlite` when the data directory is unset.

Choose **更新所选来源索引** for an individual source, or select **全部来源**
and choose **更新全部来源索引**. Enter a query and choose **搜索** to search
the indexed sources within the active space. The results show which sources are
unindexed or unavailable. The index covers up to 2 MiB per Markdown, plain-text,
source-code or log file. Rebuild a source index to make newly covered text
searchable. PDF results report how many pages were checked and whether their
text was available. Each PDF is scanned up to 128 pages or 2 MiB of text,
subject to an extraction time limit. A PDF appears once even when several
pages match. Enter a natural-language question to rank documents by their
content terms. Questions containing Chinese characters use overlapping pairs
of characters and also search for Latin words such as equipment identifiers.
Ranking uses term statistics across the active indexed sources. Enclose a phrase
in quotation marks to match it literally.
Opening a PDF from a question takes you to its best matching indexed page and
highlights the passage in the reader.

Before building a first full-text index, Files checks whether the source
fits within 160,000 names, 16,384 directories and 24 directory levels.
The index covers up to 120,000 documents and 768 MiB of derived text and
metadata. Above these limits you can still browse and preview source files.
For full-text search, add a smaller subdirectory as a separate source or
reduce the source size and choose **更新所选来源索引**. The background
worker pauses retries for the oversized batch until the requests change or
the worker restarts. A refresh reuses unchanged entries and publishes its
results only after the scan finishes and source authorization is rechecked.

Each explicit refresh is saved as a request for the attached source. Requests
for the same source in the space are coalesced. Retry scans reuse previously
published file versions when they still match. The last published index stays
searchable while a request runs.

When a knowledge space has a published index or a pending refresh, Files starts
the installed `jwm-contentd` service for the current XDG data profile. The
service watches opted-in local sources and publishes updates after Files exits.
Run `jwm-contentd` to start the same service from a terminal or a login session.
Startup reconciles changes made while the service was stopped and resumes
pending requests. An open Files window handles its active space if the service
executable is unavailable.

Changes to individual files enter a durable work queue. A newer event for the
same file supersedes earlier work. Extraction checkpoints are tied to the
verified file version and can be published after a restart. Changes to directory
structure, mount changes, and gaps in the event stream request a full
reconciliation. Newly submitted searches skip files with pending work until
they are verified and published.

Each page displays up to 120 document hits. Use **上一页** and **下一页** to
browse. If the index or source authorization changes, the current page stays
visible and **刷新结果** starts a fresh search. Use **收藏并阅读** to verify and
collect a hit in the selected space and optional collection. Text hits that
match the body open at the highlighted text. A PDF hit opens
on the first verified page that contains the complete search, or on page one
if the index has no single matching page.
Choose **查看匹配页** beside a selected PDF hit to see context from each indexed
page containing the search terms. Choose a page to verify the source and open
that physical page directly.

For Markdown or plain text, **在 Notes 中编辑** opens the member in a scoped
notebook on the current display. **在 Vim 中编辑** uses the configured terminal
and a local Vim installation. Both launches check that the displayed revision
is still current. Use **重新读取原文** after external edits. Vim handles subsequent
saves using its normal editor behavior.

Select an attached source directory, enter a filename, and choose **新建笔记**
to create a Markdown note inside that directory. The note starts with a stable
Notes document ID and opens in the reader, where the Notes and Vim actions are
available. If creation is interrupted, retry the same name in the same scope
to resume the request. Files checks birth time to verify the created file and
preserves any other file at the chosen name.

Select a text or PDF excerpt and choose **复制文本** for the captured text.
For any saved excerpt, **复制带来源的摘录** copies Markdown with the captured
filename, location, optional comment, and a stable excerpt reference. Text
and PDF citations also include the original quotation. Saved content can be
copied while the source is offline. Double-click an excerpt in Files to resolve
its location against the current source.

In Notes, put the caret on a pasted excerpt link and use **打开链接** or
`Ctrl+Enter`. From Vim, pass the link destination to `jwm-files --open-anchor`
as one argument. Files opens the excerpt's owning space on the current display
and verifies the original source. It highlights the saved text, PDF page, or
image region, or opens the saved time in the media player.

Files updates a collected regular file's location after a verified single-file
rename or same-mount cut and paste. The old and new locations must belong to
authorized sources in every space that shares the document. The document ID,
captured path, and captured version stay with the citation. Opening it still
checks the version required by that format. PDF pages and image regions can
reopen at the exact location after a move when the original bytes still match.
Text citations can also follow an external same-folder rename when Files
verifies a single matching file identity.

#### Code line references

Collect UTF-8 source code with **加入集合…** and open it in the read-only reader.
Select text and choose **保存代码行** to save the complete lines it touches. The
citation retains the one-based inclusive line range, original text, and exact
source revision. Use the same **查找原文** controls to navigate the file.

Files records a full Git commit and repository-relative path when it can verify
that the displayed source equals the committed blob. That citation can reopen
the original code after HEAD or the working file changes. Uncommitted files
use the verified working-copy revision. The **重新读取工作区代码** control
returns from a historical citation to the current file.

After pasting a citation into a Markdown note, save the note in an attached
source directory and update that directory's index. Select the cited document
and choose **查看反向引用** to see where its saved excerpts or Notes document ID
are referenced. Selecting a result verifies the citing note and highlights
the reference in context with its source line number. The list shows up to
120 occurrences from indexed Markdown in the active space. Refresh the source
index after editing citing notes, then reopen the list to see the changes.

Run `jwm-files --export-knowledge DEST` to back up the current user's Knowledge
profile into a new directory. The backup works with Files closed and includes
the SQLite database and a `records.jsonl` manifest of spaces, collections,
memberships, saved queries, reading states, source versions, and saved excerpts.
The manifest uses hexadecimal strings for raw path bytes, so it preserves
Linux filenames that contain non-UTF-8 bytes.

The export copies verified collected Markdown and plain-text files under
`sources/`. Add `--include-originals` to copy other verified collected sources.
Each copy has a SHA-256 entry in the manifest. An unavailable original is listed
in the manifest, and its saved citations and comments stay in the backup.
The command requires the destination's parent to exist and publishes the backup
as a new directory. It excludes the derived search index.

Run `jwm-files --export-notebook SOURCE DEST` to copy a whole managed Notes
notebook into a new directory. The copy preserves relative note paths, adjacent
legacy backups, managed attachments, and stored version history. Open the copy
with `jwm-notes --notebook DEST` to use the original relative links and history.
The export uses a private destination and checks that the original files stayed
stable while it copied them.

#### Search source types and saved reading records

The source index includes common source-code files and UTF-8 build logs
(`.log`, `.out`, `.err`, `stdout`, and `stderr`) under attached roots.
Opening a match verifies the indexed source revision. Source code opens
read-only and supports exact line citations. Logs open read-only and support
selection excerpts with their original line endings.
Text result rows report whether the index includes the full body or a
2 MiB prefix. PDF rows report physical-page text coverage.

Combine ordinary words or quoted phrases with these filters in Knowledge search.

| Filter | Example | Matches |
| --- | --- | --- |
| Source type | `type:code "playlist-pos"` | Indexed `note`, `pdf`, `code`, or `log` sources |
| Tag | `tag:retarget type:pdf` | Exact tags in this space or authored in Markdown. Repeat `tag:` to require several tags |
| Collection | `collection:"接触约束"` | Sources already collected under this exact name in the current space |
| Reading state | `status:unread` | Tracked sources in `unread` (inbox), `reading`, or `organized` state |
| Saved annotation | `has:annotation` | Sources with any saved excerpt in the current space |

A query can consist entirely of filters. With semantic search enabled, add query
text to search for meaning within the files matching those filters. Saved changes
to collection membership, reading state or annotations apply to the next search
without rebuilding the semantic index. If saved records change during a search or
between pages, run the query again against the current records.

Use **保存当前查询…** to name a search in the active space. Choose it under
**智能集合** and use **打开智能集合** to run it against the current index.
**删除智能集合** removes the saved query.

An exact source title ranks first, followed by an exact filename or filename
stem. A single term can also match a full authored or saved tag. Those tag
matches appear after the exact names. For a multi-word query, matches containing
the complete phrase come before matches with scattered terms. For a single
keyword of at least three letters or digits, remaining matches rank by how
often the keyword appears relative to the source length. Ties and other literal
matches follow raw path order. Search rows identify the fields that matched.
Refresh a source if its summary reports pending ranking data from an older index.

Natural-language questions use BM25 relevance ranking across the attached
sources. English questions use Porter word stems, so `study` can match the
original word `studies`. Han text uses overlapping two-character terms.
Type, tag, collection, reading-state and annotation filters apply to the ranked
results. Eligible exact source names take precedence. Use double quotes for
a literal phrase. Bare keyword lists require all terms.
In a question such as `Which models/frameworks are supported?`, Files searches
for the two alternatives as words.
In a prose question, every quoted span is required literally in each result,
including its punctuation. The remaining question terms contribute to ranking.
A query consisting entirely of quoted phrases uses literal matching.

Opening a stemmed match locates the original word form in the verified source.
PDF matches use the physical page containing the strongest matching evidence.
The first open after an upgrade builds the English word postings from the
published text already in the local catalog.
If the catalog has reached its storage limit, searches use its existing literal
index. A full source refresh retries the English postings after space is freed.

Search also matches saved quotations and comments from the current space.
Matching excerpts appear after exact source names and tags, before ordinary
source matches. They remain searchable when the original is offline. Opening a
result shows the saved excerpt and verifies its original when available.

Open **阅读状态和标签** beside a collected source to change its reading state
and edit tags for PDF, code, logs, or other non-Markdown sources. The same dialog
can remove a source from its selected collection or from the current space.
Removing it from the space clears that space's memberships, state, and tags.
Its excerpts and original file remain. Re-collecting the same verified source
restores its excerpt links. **删除摘录…** permanently deletes the selected excerpt
and its comment. Notes links to that excerpt then stop opening.

Notes owns the tags in each Markdown file. When the search summary reports
that a root's tags need indexing, update that source index.

#### Optional local semantic search

Enter a query for ordinary lexical search. To combine lexical matches with
meaning-based matches, select **本地语义搜索** and choose **构建语义索引** for the
current space. The build uses the space's previously indexed, authorized text
and PDF content. Files indexes up to 64 opening passages per file first. It
then uses spare index capacity for up to 64 additional distinct passages per
file, sampling through up to 2 MiB of indexed text. The result summary reports
the model and whether any source or passage coverage is partial. Opening a
semantic result rechecks the source revision and takes you to the matching
passage or physical PDF page.

Use a loopback Ollama server in local-only mode and install
`qwen3-embedding:0.6b` with the `ac6da0dfba84` model digest. Files uses port 11434
unless `JWM_KNOWLEDGE_OLLAMA_PORT` is set in the Files process. It displays
lexical results when the model or the current semantic index is unavailable.
[Ollama local-only configuration](https://docs.ollama.com/faq#how-do-i-disable-ollamas-cloud-features),
[Qwen3 embedding model](https://ollama.com/library/qwen3-embedding%3A0.6b).

After the source index updates, Files can keep using semantic passages whose
source versions still match. It checks PDF passage text against the text used
to build its vector. Rebuild an existing semantic index once to enable this
check for previously indexed PDF passages. Use **构建语义索引** again to include
new and edited files in semantic search. Their current lexical matches are
available immediately. To browse additional lexical pages, clear **本地语义搜索**.

#### Answers and draft metadata from sources

Enter a question and run a search, then choose **从资料回答**. Files checks
passages from the highest-ranked documents before sending them to an
explicitly configured local model. It can include multiple passages from the
same file. To answer from a single file, select its search result and choose
**仅从所选资料回答** from the answer menu. For ordinary English questions about PDFs, Files
uses nearby query terms and section headings to find complementary passages.
For a question about how a specific method or system was evaluated, Files gives
more weight to passages that name the evaluation measures.
A matching numbered heading can bring the following paragraph into the evidence
so its methods, criteria or list items stay together.
Files can also recover a cut-off list from the same PDF page. After an initial
refusal, it can verify an explicitly counted list when the prepared evidence
binds the named topic to that document and supports every listed item.
For English **How many** questions, it also looks for quantities next to the
entity being counted. A supported answer includes a quantity or a list of items
to count in its quoted text.
If the local model finds insufficient evidence, a definition from the same PDF
can clarify a named topic such as `this communication game`. Files checks the
count against the original passages and verifies the quotation before showing it.
Words split at a printed line ending can match the question. A PDF citation
records the physical page and the byte range within its text view.
An extracted answer quotes a verified source. Choose **核对引用** to reread
the surrounding passage at the recorded text range or physical PDF page.
Expand **查看本次核对的资料** to inspect the passages considered for the answer.
When a multi-source answer needs more support, **选择资料后继续回答** offers the
checked documents from the current search. Choose one to retry the same
question using only that document.
Choose **打开原文位置** to open a read-only window at the exact quotation in
the text or on the physical PDF page.
When two prose columns are clearly separated and their lines are interleaved
in the extracted text, Files can read one column in order. Its citation
identifies the physical page and column. The original page and the
selected column quotation can be inspected together.
For captioned tables with visibly aligned numeric columns, Files can supply a
row-ordered passage and its caption alongside the ordinary PDF text.
**打开表格原页** renders the
physical page and selects the verified table text. The ordinary page text
and existing PDF excerpt positions keep their original reading order.
Ask for a specific row and column, or request the row labels, to look up
values directly in a table with verified alignment. These lookups also work
without a configured local generator. Results identify the source labels and
link to the exact cells. Ask for the difference between two labelled values or
use `A minus B` to specify their order. For two numbered tables in the same PDF,
name the shared measurement, row and column. Files displays the calculation and
links to both original values. When both cells carry a percent sign, the result
is in percentage points. If the requested table, metric or scope is ambiguous,
Files leaves the verified passages available for inspection.
Ask for the highest or lowest value in a named table column to compare its
rows, or name the candidates to compare a subset. You can specify a PDF filename
to resolve repeated table numbers across files. Files shows the comparison scope
and links to each winning cell, including ties. Whole-column comparisons require
a complete row extent and comparable values throughout the column.
When a PDF explicitly numbers the parts of a continued table and confirms the
total row count, Files can compare the full column across those pages. The
result identifies the page span and opens winning cells on their physical pages.
When sources report different counts for the same named study or the model
reports a possible disagreement, Files presents the cited passages together.
For requests such as `Report Iris and Hazel median latencies`, Files can flag an
explicitly missing observation or competing values for the same measurement.
The checked source passages remain available for review.

Files asks the configured model to check each proposed quotation and its
surrounding clause for direct instructions aimed at the answering model.
When the check flags a quotation, the answer window shows the verified
evidence for manual review.
For supported typography and spacing differences, Files can recover a unique
original quotation from the cited passages. It checks that the recovered text
directly answers the question before verifying the original bytes again.
In PDF prose, Files can match a spelling split across a printed line break
when the unbroken spelling also occurs in the same passage.
When a copied quotation has no exact source match, Files can ask the local model
to select numbered excerpts. It reconstructs the excerpts from the original
text and checks whether they supply the requested information. It then checks
the scope against the surrounding sources and verifies the citations.
For some PDF questions, Files uses the remaining evidence budget to show
one additional passage for inspection in the source list.
If a PDF passage cuts through a word, Files can extend it to the nearby
sentence ending within the same paragraph and evidence budget.
When a prepared PDF page explicitly points to the next step and the following
page identifies the same procedure, Files can check the steps together
against the question, including a requested version. Each original quotation
opens on its own physical page.
For evaluation-method questions, a passage that states the criterion and its
reference comparison can supply a verified quotation for that method.
For questions about how a sequence is represented, Files can use a short
PDF passage that explicitly states the processing order. It links the
operation to the requested subject in the same source and checks the
quotation before including it alongside other relevant evidence.
For some comparisons in PDF prose, Files can pair the names the document
assigns to the alternatives with the original results by dataset, metric,
or mode, including stated exceptions. If the question asks for a single
winner and the original text supplies only different winners by condition
or across labeled versions, the answer window can show the sources for
review.
Files can also compare two exact measurements in separate source files
when both give the requested metric, the same unit, and matching
experimental conditions. The comparison works without a generation model,
preserves decimal ties, and links both original measurements for review.
For a reported maximum, best-model score, or measured improvement, Files
can cite prose that gives the numeric value with its metric and applicable
model, dataset, or experimental condition.
In a PDF results table with visible numbered groups, specify the batch or
other group to look up a repeated row label. Maximum and minimum requests can
compare one named group or the full verified column. The answer shows the
winning row's group and links to the printed value, header, and group label.
For questions about component training, Files can check the reported
training inputs and objectives together with the source's description of
joint training or frozen parameters. If several sources describe different
models and the question names no model, select the intended source before
requesting the answer again.
For questions that name a component, Files can check a short original
passage for the reported training method, tokenizer, or classification
algorithm. If the question also asks for the input representation or the
definition of training pairs, the quotation can include those details when
the passage ties them to the same component.
For questions that name a feature category, experimental scenario, or
evaluation task, Files can check a short quotation tied to that scope.
The quotation keeps qualifications such as examples, the applicable run,
and the document's original dataset names.
When a PDF table separates features into named categories, Files can list
the entries in one category after checking the visible columns and row
boundaries. It can show types and descriptions when requested. This
lookup works without a generation model and links back to the original page.
For a continued category table, Files checks the original continuation
markers, matching columns, and the final declared row count against the
original pages. The inventory links to each physical part.
Files can display the requested count from a simple list of quantities or trim
the reporting phrase from some dataset and model answers. The display retains
the exact wording of the selected excerpt and its citation opens the complete
original quotation in context.

Select a search result and choose **建议标签与摘要** for a draft based on its
matched passage. The draft stays in the answer window. Tag suggestions include
the source passage that supports them.

Set `JWM_ANSWER_OLLAMA_MODEL` and `JWM_ANSWER_OLLAMA_DIGEST` to the installed
local generation model's tag and full digest. Set `JWM_ANSWER_OLLAMA_PORT` when
it uses a loopback port other than 11434. The same Ollama local-only setting
applies. With no configured generation model, the answer window displays
verified source passages. [Ollama structured outputs](https://docs.ollama.com/capabilities/structured-outputs).

For ordinary PDF questions, Files can use the local evidence reranker to
select more relevant passages from one document. Use the pinned
`onnx/model_quantized.onnx` and `tokenizer.json` files and a Python
environment with `onnxruntime`, `tokenizers`, and `numpy`.
[Pinned model files](https://huggingface.co/Xenova/ms-marco-MiniLM-L-6-v2/tree/e746e4abf0750f080e1e996a20dfcb32482661f2)

```sh
python3 scripts/jwm-evidence-reranker.py --model /path/to/model_quantized.onnx \
  --tokenizer /path/to/tokenizer.json --port 11465
```

Set `JWM_ANSWER_RERANK_PORT=11465` in the Files process. Files checks the
loopback service's model identity before sending a question or passage.
For a search spanning several PDFs, the first document in the search and
the document chosen by the reranker must agree, with a clear score lead
over the next document. Files uses native passage preparation when the
service is unavailable or that agreement is missing.

#### Large-catalog search measurement

The opt-in tests each build an isolated catalog of Markdown and plain-text
documents. After eight warmups each records 48 submissions, from pressing
Enter in the search field to GTK painting the expected visible result. They
exercise a literal phrase, technical tokens, a short Chinese term, and a unique
match near the end of the catalog. The optimized tests check a 200 ms P95 target
for 10,000 documents and a 500 ms target for 100,000 documents.

Run the X11 measurement from the repository root with a private display and
temporary data and state directories. Allow about 1.5 GiB of temporary disk
space for the 100,000-document fixture and index.

```sh
knowledge_bench_dir=$(mktemp -d)
env XDG_DATA_HOME="$knowledge_bench_dir/data" XDG_STATE_HOME="$knowledge_bench_dir/state" \
  XDG_CONFIG_HOME="$knowledge_bench_dir/config" XDG_CACHE_HOME="$knowledge_bench_dir/cache" \
  GDK_BACKEND=x11 GSK_RENDERER=cairo GTK_A11Y=none \
  dbus-run-session -- xvfb-run -a -s '-screen 0 1280x900x24' \
  cargo test --release --locked --manifest-path crates/jwm_files/Cargo.toml \
  knowledge_ui::search::paint_acceptance::native_knowledge_research_100k_warm_first_paint \
  -- --exact --ignored --nocapture
```

Run the independently timed indexing and query check with
`cargo test --release --locked --manifest-path crates/jwm_content_index/Cargo.toml --test research indexes_one_hundred_thousand_research_documents -- --exact --ignored --nocapture`.
It also checks complete path-ordered pagination and reconciliation after edits,
renames, and deletion.

For the smaller GTK fixture, use the test name
`knowledge_ui::search::paint_acceptance::native_knowledge_research_10k_warm_first_paint`.

Use the same private display command with
`knowledge_ui::search::paint_acceptance::native_knowledge_warm_space_switch_and_excerpt_first_paint`
to measure the first paint after switching to an indexed space and restoring the
active query, or activating a saved excerpt whose source is warm. The release
test checks P95 budgets of 200 ms for the space switch and 300 ms for the excerpt
hop.

Measure idle save-to-search latency separately with the actual background
service. This test starts the daemon without a display and measures 32 new,
in-place, and atomic-replacement saves until the updated file appears in search.

```sh
cargo test --release --locked --manifest-path crates/jwm_files/Cargo.toml \
  --test content_service saved_lightweight_files_become_searchable_within_two_seconds_when_idle \
  -- --exact --ignored --nocapture
```

#### Web links

Choose **网页链接…** in a Knowledge space, enter an HTTP or HTTPS address and
an optional description, then choose **保存链接**. The dialog lists links in
the current space. Saving the same address in that space updates its
description.

Select a saved link and choose **在浏览器中打开** to hand it to the system
browser. An exported knowledge bundle includes the saved address and
description.

#### PDF pages

Use the same **加入集合…** action to collect a local PDF in the active knowledge
space. The reader shows the rendered page and its extractable text. Use
**上一页** and **下一页** to navigate. On a page with selectable text,
press **Ctrl+F** and enter a phrase. **Enter** or **查找下一处** advances to
the next match. The up arrow button goes back one match. The search crosses
page boundaries in either direction and wraps around the document. If only
the current page has matches, the search returns to that page. While Files
checks other pages, press **Esc**, choose **取消查找**, or edit the phrase to
stop the search. Files checks that the PDF revision is still the one you
opened before showing a match on another page.

Select text and choose **保存选区摘录** to save a quotation
with its physical page number, embedded page label when available, source
revision, and page position. The label also appears in copied citations.
Activating an excerpt opens and highlights its verified location. If there are
multiple matches or only part of the revised PDF can be checked, the reader
reports that it could not confirm a unique location.

PDF reading uses the Poppler tools supplied by `poppler-utils` on Debian and
Ubuntu and supports inputs up to 256 MiB. The reader shows scanned pages as
images and indicates when a page has no selectable text. Navigation and
reopening use physical page numbers. Install the optional `qpdf` package to
show embedded PDF page labels alongside them. Password-protected PDFs require
an unlocked copy.

#### Media time references

Collect a local audio or video file with **加入集合…**. Files checks its
duration and embedded tracks with the installed JWM player. Enter the start
in seconds, including decimal fractions if needed. Leave the end blank for
a point, or enter an end to capture a range. Choose an embedded audio or
subtitle track if the citation needs to preserve that choice.

Use **在播放器中打开** to preview the file or the selected time. Choose
**保存选区摘录** to save the time and an optional comment. Opening the saved
citation starts a player at the saved point or range after verifying the file
version and the media timeline. The saved citation stays available if the
source changed or is offline.
The graphical mpv player requires a build that supports `--drag-and-drop=no`.
Citations that restore a specific audio or subtitle track use the native
`jwm-video` executable from the content suite.

### Save and restore tabs (opt-in)

Use **操作 → 标签页 → 保存此窗口标签页** (**Ctrl+Alt+S**) to save the current
window's directory tabs, pins, and active tab. In a later Files window, use
**操作 → 标签页 → 恢复已保存标签页** (**Ctrl+Alt+R**) to open them in a separate
window. A normal launch and exit neither read nor update the saved state.
This does not save selection, closed tabs, clipboard, navigation history,
or other windows. If a saved directory is unavailable, its tab remains
listed with the usual directory error and you can navigate to another.

Files stores one private, atomically replaced record under
`$XDG_STATE_HOME/jwm-files`, or `$HOME/.local/state/jwm-files`. A
configured absolute state root must already exist and be privately owned
and must not pass through a symlink. No default applications are changed.

### Open the current directory in a terminal

Choose **在此处打开终端** or press **Ctrl+Shift+Enter**. On Linux this
requests the configured `xdg-terminal-exec` (or Debian's
`x-terminal-emulator` when the former is missing). Files passes a held
local directory to the terminal's shell helper, not a path to reinterpret
or a shell command. If the identity or the launch acknowledgement is
unavailable, it does not report success. No desktop defaults are changed.

CI exercises the shortcut in private X11 with xterm and, separately, in
JWM's nested native Wayland compositor with foot. Both tests require a
real terminal PTY and verify the held directory after a synthetic rename
and replacement. These fixtures do not cover every configured terminal
or physical Linux desktop.

### New Folder, New Empty File, and Symbolic Links

**Ctrl+Shift+N** (toolbar, blank context menu, empty-folder view, or
**操作 → 文件操作**) creates one named folder, **Ctrl+Alt+N** creates one
empty regular file (`O_CREAT | O_EXCL | O_NOFOLLOW`), and **新建符号链接…**
(or **创建符号链接…** on a selected row) creates a symbolic link (`symlinkat`,
never replacing existing entries) in the currently opened Linux directory.
Right-clicking a symbolic link also offers **定位链接目标**, which resolves the
target off the UI thread and opens its containing folder with the target
selected. All creation dialogs show live inline validation hints for invalid
characters or existing sibling names. A worker uses the same directory handle as
the scan, rejects a path that no longer points to that directory, rejects
multiple path components, and never replaces an existing item. After creation,
the worker syncs the held parent directory, not the displayed path. If that
sync cannot be confirmed, the new entry is not removed and the UI asks you to
check the target instead of retrying. When the same directory is still current,
the UI refreshes and automatically selects and scrolls the newly created item
into view (enabling hidden items automatically when creating a dotfile). This
does not sync ancestors or provide power-loss recovery.

### Directory history

The Back and Forward toolbar controls and Alt+Left/Alt+Right revisit
successfully loaded directories. Failed or cancelled loads leave the current
directory and history intact, and refresh preserves the forward branch.
Open **目录历史** in the toolbar or press **Alt+Down** with the file view focused
to jump directly to a visit in the current tab. The menu marks the current
visit and shows earlier and later visits in order. Type parts of a folder
name or path to filter the list. Repeated visits to the same directory are
numbered within the retained history. Use **↑/↓** to choose a visit or
**Page Up/Page Down** to move one screen at a time through matches. Paging
stops at either end. **Alt+Home** selects the earliest match and **Alt+End**
the latest. All four keys skip the current visit and keep the filter focused.
Press **Enter** to open the selected visit or **Esc** to dismiss. A jump
restores the recorded selection and scroll position when the directory
and entries still match.
The **上一级** button and **Alt+Up** open the parent directory and bring the
folder you just left into view when its original identity still matches a
visible folder entry. The current list or icon layout and hidden-item setting
stay in use. **F5** reloads the current directory.
History is in memory and bounded to 128 entries.

### Open a local document

Double-click or press Enter on a selected row. Directory links are resolved
asynchronously and open in the current browser. An ordinary document goes
to the existing system MIME handler, using a URI constructed from its exact
native path rather than the visible label. Broken links report an error;
special files and desktop launchers are not run. The app does not change MIME
associations. Moving to another directory cancels an unresolved activation.

For a one-time choice, right-click a document in the list or icon view and
choose **打开方式…**, or press **Ctrl+Alt+O**. Files lists installed apps for
the document's type, then rechecks the selected file before handing its native
path to the chosen app. The choice leaves the MIME preference in place.
Right-clicking an already selected item keeps the whole selection for copy,
cut, and Trash.

### Rename

F2 renames the selected item in place on Linux. For regular files, the dialog
pre-selects the filename stem before the extension (preserving compound archive
suffixes such as `.tar.gz`, `.tar.bz2`, `.tar.xz`, and `.tar.zst`, while
selecting full names for folders and dotfiles) and displays live inline hints
for invalid characters or existing conflicts. The worker validates the
directory and the selected item's observed identity and uses atomic
no-replace rename. An existing destination is never overwritten. Selection
and filesystem changes are not one atomic action across processes, so the
source check rejects changes it observes rather than promising exclusive
access to a directory.

With multiple items selected, **F2**, the right-click menu, or **操作 → 文件操作 → 批量重命名**
opens the batch preview. You can combine a prefix, a suffix, and literal
case-sensitive replacement. Replacement runs first. A suffix precedes the
last extension of a file or link and goes at the end of a folder name.
Enable **添加序号** to number the selection in current list order, using a
starting value and a minimum digit count. For example, start at 7 with
three digits to produce `007-report.txt`. A text prefix goes before the
number. Dependencies can change the execution order while the previewed
numbers stay with their items.
The preview preserves native filename bytes. If a selected item will vacate
a target name, Files runs that rename first. Duplicate names, invalid names,
cycles, and targets that will stay occupied are flagged in the preview.
A name occupied after confirmation is skipped without overwriting it.
Items waiting on a skipped rename are also skipped, and independent items
can finish. Cancellation leaves completed renames in place.
**查看批量操作结果** shows each outcome. Use **撤销本窗口重命名** for
the verified renames in the latest batch, in reverse execution order.

The operation history keeps a batch row with the planned native names,
dependencies, and recorded results. After an interruption, use
**结束批量重命名记录** when the attempted members all have a conclusive
result. Confirming closes the existing journal record and preserves the
unattempted names. Rows with an unresolved result remain available for review.

New batch members also track their publication checkpoint and synced result.
When History offers **结束未发布成员** or **补记已同步改名成员**, confirm the
displayed member and paths to update its journal entry. The names and file
contents stay in place. You can close the batch record separately once all
attempted members have a conclusive result.

For a verified batch, use **撤销此批量重命名** or **重做此批量重命名** in
History, including after restart. Confirm the displayed names and execution
order. If a member stops the operation, use the member and batch recovery
actions in History, then confirm the remaining steps in the same direction.
This History action uses the members with verified results in the original
batch. The per-window Undo entry continues to use its original scoped flow.

### Undo and redo file operations

From the file view, use **Ctrl+Z** to undo and **Ctrl+Shift+Z** to redo.
The file operation menu offers **撤销文件操作** and **重做文件操作**. Files
uses the shared operation journal across windows and after restart, then
asks for confirmation with the recorded source and destination. Verified
single renames, same-mount moves and ordinary single-file copies can use
these actions. Undo for a copy holds the exact copied file in a private
directory alongside its destination. Redo restores the held file to its
published name, even if the original copy source was removed. The held file
continues to occupy storage. If the latest operation requires review or
lacks a supported inverse, Files reports it and preserves the journal order.
Use the history panel to inspect individual records. Text entry fields keep
their usual keyboard shortcuts.

**撤销本窗口重命名** operates on the last rename started in this window.
For a single rename, return to its original directory. A batch uses its
recorded directory after navigation. Occupied original names are skipped,
and other eligible items can still be restored. After resolving a conflict,
use the same action for the remaining items.
Batch rename and batch undo reports offer **定位重命名结果** for their
verified results. It selects the items under the names written by that
operation.
The batch receipt is kept in memory for the window and released before its
device is detached.

### Tabs

Open a tab at the current directory with **Ctrl+T** or the operation
menu. Select one or more folders and use **Ctrl+Enter** in the file list or
**在新标签页打开** in the context menu. Files checks the selection and remaining
tab capacity before inserting adjacent tabs in listing order. The first
folder becomes active and the source tab keeps its view. Each background
tab checks the original folder again on its first load.
Drag a tab onto the left or right half of another tab to move it before or
after that tab in the same window. Middle-click a tab to close it, or press
**Ctrl+W** to close the active tab. The last tab stays open. Switch with the
tab strip or **Ctrl+Page Up/Down**. Each tab keeps
its own back/forward history. Switching and returning through history reload
the directory and restore the saved scroll position under the same ordering.
When the tab strip overflows, scroll over it to browse the tabs. Switching
scrolls it just enough to reveal the active tab.
For saved selections of up to 128 items, Files reselects entries whose native
name, kind, identity, size and modification time still match. List/grid and
hidden-item settings are shared across the window. Up to 16 tabs can be open
at once.

Use the tab-list button or **Ctrl+Shift+L** to find another tab in the
current window. Type parts of its folder name or full path. The list shows
the full path and marks the current and pinned tabs. Use **↑/↓** to choose
a tab or **Page Up/Page Down** to move one screen at a time. Paging stops
at the first or last match. Use **Alt+Home** or **Alt+End** to jump directly
to either end. **Home** and **End** still move the text cursor in the filter,
with or without **Ctrl**. Press **Enter** to switch or **Esc** to dismiss
the list.

Combine folder names or paths with `is:pinned`, `is:unpinned`, `is:current`,
`is:local` or `is:remote`. For example, `is:pinned is:remote report`
finds pinned SFTP or Docker tabs whose name or path contains “report”.
Chinese forms include `状态：固定`, `状态：未固定`, `状态：当前`,
`状态：本地` and `状态：远程`. To search for a folder whose name
contains the literal text `is:pinned`, type `-- is:pinned`.

Right-click a tab or press **Menu** or **Shift+F10** while it is focused to
close that tab, the other tabs, or the tabs to its right. Use the reopen
command repeatedly to restore a closed group from left to right.

Choose **固定标签页** from a tab's menu or **操作 → 标签页 → 固定当前标签页** to
keep the tab at the start of the strip. Pinned tabs stay open during
individual and group close commands. Choose **取消固定** to move one back
to the ordinary group. You can reorder tabs within either group.

Choose **复制标签页** from a tab's menu or **操作 → 标签页 → 复制当前标签页**. The copy
opens in the ordinary group with its own history and restores the recorded
selection and scroll position when the view still matches.

Choose **移到新窗口** from a tab's menu to move it to a separate window. Its
history, remembered selection and scroll position follow it. Files removes
the source tab after the new window reads the directory successfully. For
previously visited tabs, Files checks that the path still identifies the
recorded directory before and after the new window's scan. The original
window keeps at least one tab, and moved tabs stay out of closed-tab history.

**Ctrl+Shift+T** or **恢复关闭的标签页** reopens the most recently closed
tab in that window. To choose a specific tab, open **操作 → 标签页 → 最近关闭的标签页**.
Both commands restore the tab's history and remembered view. The window
keeps up to 16 closed tabs in memory. Reopening loads the directory afresh.

### Directory comparison and explicit copy

**F3** or **操作 → 目录对照栏** opens a side-by-side view at the current
folder. Use the right pane's directory rows and Back, Forward, Up, Refresh,
**同步主栏**, or **隐藏项** controls to compare another directory without
changing the left pane. The right pane has its own worker, watcher, file icons,
and independent hidden-item toggle (off by default). **F6** switches keyboard
focus between panes.

In the comparison pane, **Ctrl+L** edits that pane's address. Relative
paths start in the right pane's current directory. **Tab** and **Shift+Tab**
cycle through local directory completions. **Enter** visits the directory
and **Esc** cancels the edit. The editor supports `~/` and local file URIs
and preserves native names, including literal backslashes and trailing spaces.

**Ctrl+F** filters comparison filenames by a literal substring, including
any `all:` prefix. **Enter** waits for the current matches before moving
focus to a matching row. Switching back to the main pane keeps focus there.
**Esc** exits the filter. **Ctrl+A**,
**Ctrl+I**, and **Ctrl+Shift+A** select all, invert or clear the visible
selection. Filtering and same-folder refresh retain visible selections when
their native names, identities, types, sizes and modification times still
match. Clearing a filter leaves previously hidden rows unselected.

To copy one regular file, select it in the main pane, press
**Ctrl+C**, and click **粘贴副本到此** in the right pane. The button uses
the confirmed folder, is disabled during navigation, and never replaces
a same-name file. The two directional copy buttons and drag-and-drop also
support groups of files. Middle-click a folder in the comparison list to
open it in a new tab. Rename and delete stay unavailable in this pane.
Press **F3** again or use the close button to close the pane.

For a read-only content check, select one regular file in each pane and
click **比较文件内容**. The result names both paths and distinguishes a
byte match, differing contents, and inability to verify. Changing either
selection or directory invalidates the pending result; no copy, move, or
deletion is performed.

### Separate windows

**Ctrl+N** or **操作 → 新建窗口** opens a second browser at the last
successfully displayed directory. Its tabs, history, selection and scanning
are independent. Use the window close control to close it; **Ctrl+W** still
closes a tab. Up to eight browser windows per process are allowed. This is
not the in-window split-pane view.

### Live directory refresh

Linux watches the displayed local directory without descending into its
children. The scan worker checks native events about every 120 ms while idle.
This includes modification notices for open files and timestamp changes
made through read-only handles. For a burst of modification notices alone,
the worker requests a refresh on its first poll after 100 ms of quiet or
750 ms from the first notice, whichever comes first. Closing a writer,
changing permissions or adding, moving or deleting an entry bypasses this
extra delay. An overflow requests a full rescan. The main view combines
refresh requests with a 150 ms timer. GTK does no directory I/O.

A same-directory refresh restores the selected item when its path and identity
still match. Background refreshes in the main view and comparison pane check
that the displayed path still leads to the open directory. If that check fails,
Files keeps the previous listing visible, clears the selection and prompts for
an explicit refresh or reopening. Manual refresh is also available when a
filesystem cannot supply notifications.

If Linux runs out of inotify instances or watch slots, the scan worker
checks the displayed directory's identity and metadata at most once every
300 ms. It keeps the existing directory handle and rescans only after a
change. This covers common additions, removals and renames. In-place writes
to a child and changes sharing a filesystem timestamp can still require
manual refresh. Indexing and Trash pagination keep their own watch rules.

### Folder tree

On Linux, the sidebar's folder tree starts at the launch directory, with
**以当前目录为树根** to make the already-open folder its root. Expand an
arrow to load just that branch; double-click a folder or activate it with
the keyboard to open it in the main list. With focus in the tree,
**Ctrl+Enter** opens the selected folder in a new tab. The separate bounded
worker allows other branches and the main list to remain independent. Only real
directories appear, and symlink children and repeated directory identities
are not expanded. Collapsing and reopening refreshes a branch. The hidden
items toggle rebuilds the tree from its selected root. File lists and their
watchers remain independent; expanded tree branches are not live-watched.

### Breadcrumb and desktop places

The confirmed directory is shown as clickable path segments. Middle-clicking a
breadcrumb segment or sidebar place opens that directory in a new tab, and
right-clicking a breadcrumb offers **在新标签页打开** and **复制路径**. With the
breadcrumb focused, Menu or Shift+F10 opens the same actions. The ellipsis
opens older ancestors when the path is deep. Labels may be shortened, but
clicks use the underlying native path. **Ctrl+L** opens the address editor.
With the cursor at the end of the path, **Tab** completes a matching local
directory. Press it again to cycle through up to 32 matches. Once multiple
matches are available, **Shift+Tab** cycles backward through the same matches.
Neither key opens the directory. Relative paths, `~/`, and local file URIs
are supported. Type a leading dot in
the last component to include hidden directories. Native names that
require escaping are filled in as lossless file URIs. **Enter** opens the
completed directory and **Esc** closes the editor. A failed address load
leaves the breadcrumb and existing file list intact. Desktop, Documents,
Downloads, Pictures, Music, and Videos use the desktop's XDG user directories
rather than assumed English names; missing or duplicate configuration entries
are omitted.

### Display-backend acceptance

The File Workspace CI includes private X11 and native Wayland checks. The
Wayland test uses a headless Weston compositor with software rendering and
no XWayland fall-back. It checks surface configure/buffer-attach protocol
events, GTK mapping and a frame tick, and navigation in the same window.
This is not a hardware performance or JWM compositor acceptance test.

The [AT-SPI checks](../.github/workflows/files-atspi.yml) use a separate
process to read focus and text on X11 and Wayland. They first check a stock
GTK text view, then verify the selected result, an empty preview during
loading, the exact first line after loading and focus after **Escape**.

To exercise large-directory updates, filtering, address completion, Quick
Preview, PDF search, Knowledge marks and exports from the repository root,
run each native test in a separate process. These X11 checks need Xvfb,
xdotool, GTK's built-in file chooser, the Poppler command-line tools and a
private session bus. The citation checks use local text and PDF fixtures
without a generation model. The mixed-source check maps two fixed test URIs to
temporary files through GIO's local backend. It exercises the interface and
offline recovery without connecting to an SSH server.

```bash
(
  set -euo pipefail
  unset WAYLAND_DISPLAY WAYLAND_SOCKET DISPLAY DBUS_SESSION_BUS_ADDRESS XAUTHORITY
  unset GTK_IM_MODULE GTK_MODULES XMODIFIERS AT_SPI_BUS_ADDRESS GTK_USE_PORTAL
  unset JWM_KNOWLEDGE_BENCH_ROOT JWM_FILES_PROJECT_KEYS_PRIVATE_DISPLAY
  unset JWM_KNOWLEDGE_PROJECT_TEST_COUNT JWM_FILE_BENCH_ENTRIES
  unset JWM_ANSWER_OLLAMA_MODEL JWM_ANSWER_OLLAMA_DIGEST JWM_ANSWER_OLLAMA_PORT JWM_ANSWER_RERANK_PORT
  runtime=$(mktemp -d)
  trap 'rm -rf -- "$runtime"' EXIT
  export XDG_RUNTIME_DIR="$runtime" TMPDIR="$runtime"
  export DBUS_SYSTEM_BUS_ADDRESS="unix:path=$runtime/no-system-bus"
  export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
  export GDK_BACKEND=x11 GSK_RENDERER=cairo GSETTINGS_BACKEND=memory
  export GIO_USE_VFS=local GIO_USE_VOLUME_MONITOR=unix GTK_A11Y=test G_DEBUG=fatal-criticals
  for test_name in \
    bench_ui::reorder::native_large_reorder_keeps_rows_virtual_and_selection_exact \
    row_context::tests::native_watched_splice_retires_a_retained_list_menu \
    thumbnail_acceptance::native_watched_splice_revalidates_retained_thumbnails \
    selection::tests::saved_selection_restores_native_witnesses_and_rejects_changes_without_truncation \
    selection::tests::reveal_selects_all_exact_native_names_with_first_requested_anchor \
    selection_summary_acceptance::native_primary_selection_summary_tracks_exact_observed_regular_bytes \
    sortable_headings_acceptance::native_sort_headings_toggle_order_and_preserve_the_exact_selection \
    find_selection_acceptance::native_live_filter_keeps_exact_selection_and_rejects_stale_results \
    find_selection_acceptance::comparison::native_comparison_filter_defers_enter_and_rejects_stale_projections \
    path_completion_acceptance::native_location_tab_completion_preserves_native_paths_and_rejects_stale_edits \
    preview_ui::find_acceptance::native_preview_search_steps_the_current_input_and_preserves_manual_selection \
    preview_ui::find_acceptance::native_preview_shortcuts_leave_input_and_button_keys_to_gtk \
    preview_ui::find_acceptance::native_preview_line_numbers_follow_source_and_keep_find_offsets \
    preview_ui::find_acceptance::native_preview_parent_teardown_cancels_a_retained_window \
    preview_ui::tests::native_preview_cannot_publish_old_tab_after_switch \
    preview_ui::tests::native_preview_held_completions_cannot_paint_after_replace_or_reopen \
    knowledge_ui::source_browser::preview::reports::tests::native_document_preview_renders_and_finds_verified_source \
    knowledge_ui::source_browser::preview::native_verified_reports_preserve_source_and_clear_busy \
    knowledge_ui::remote_sources::tests::native_remote_preview_retires_stale_content_before_reading \
    knowledge_ui::remote_sources::search::tests::native_empty_remote_search_and_oversized_preview_release_actions \
    remote_preview_ui::tests::native_remote_generated_line_respects_manual_wrap \
    knowledge_ui::tests::native_source_saved_view_restores_filter_and_opens_comparison \
    knowledge_ui::tests::native_pdf_knowledge_reads_pages_and_reopens_a_saved_excerpt \
    knowledge_ui::source_browser::performance::native_large_source_interactions \
    knowledge_ui::source_browser::performance::native_source_export_cancellation_and_snapshot \
    knowledge_ui::source_browser::performance::native_confirmed_export_finishes_after_last_window_closes \
    knowledge_ui::source_browser::preview::web::export::browser_tests::native_transient_export_finishes_after_last_window_closes \
    knowledge_ui::source_browser::tests::native_project_folder_scope_preserves_filters_and_preview \
    knowledge_ui::unified_sources::tests::native_unified_deselection_retires_preview_across_layouts \
    knowledge_ui::unified_sources::tests::native_failed_refresh_retires_removed_source_and_batch_actions \
    knowledge_ui::unified_sources::tests::native_unified_locations_with_local_gio \
    knowledge_ui::tests::native_knowledge_search_indexes_scoped_text_and_rejects_stale_hits \
    knowledge_ui::search::answers_tests::native_answer_from_selected_source_keeps_other_matches_out \
    knowledge_ui::search::answers_tests::native_multipart_table_extrema_reverifies_both_physical_parts \
    knowledge_ui::tests::native_project_picker_matches_notes_and_opens_builtin_view \
    knowledge_ui::tests::native_project_picker_disambiguates_roots_and_native_names \
    knowledge_ui::source_browser::navigation::tests::native_folder_completion_limits_gtk_rows_for_100k_directories \
    knowledge_ui::asset_marks::tests::native_source_marks_save_without_collection_and_survive_selection \
    knowledge_ui::source_browser::batch::tests::native_marks_follow_writes_without_switching_the_preview \
    knowledge_ui::source_browser::batch::tests::native_batch_selection_survives_filters_gallery_and_marks_exact_sources
  do
    profile=$(mktemp -d "$runtime/profile.XXXXXXXX")
    export HOME="$profile/home"
    export XDG_CONFIG_HOME="$profile/config" XDG_CACHE_HOME="$profile/cache"
    export XDG_DATA_HOME="$profile/data" XDG_STATE_HOME="$profile/state"
    mkdir "$HOME" "$XDG_CONFIG_HOME" "$XDG_CACHE_HOME" "$XDG_DATA_HOME" "$XDG_STATE_HOME"
    dbus-run-session --config-file=crates/jwm_files/tests/fixtures/private-search-bus.conf -- \
      xvfb-run -a -s '-screen 0 1280x800x24 -nolisten tcp -noreset' \
      sh -c 'export JWM_FILES_ROW_MENU_PRIVATE_DISPLAY="$DISPLAY"; exec "$@"' sh \
      scripts/test.sh --manifest-path crates/jwm_files/Cargo.toml \
        --bin jwm-files "$test_name" -- --exact --ignored --nocapture | tee "$profile/result"
    grep -q '^test result: ok. 1 passed;' "$profile/result"
  done
)
```

The 100,000-directory case prints `knowledge-100k-folders` timings. The
`projects` and `children` samples cover the initial menu updates. The
`descend` and `up` samples time navigation controls on the GTK thread,
excluding the directory scan and drawing. The test selects the last project,
returns to the source root and verifies the same path after a refresh moves
it to the second position.

To exercise real Pinyin composition in Quick Preview, use the compositor
and Files **test executable** built by the
[native Pinyin workflow](../.github/workflows/files-native-pinyin.yml).
Set `JWM` and `FILES_TEST` to their absolute paths. The driver needs
Fcitx 5 with Pinyin, Python 3.11 or Python 3.10 with `tomli`, a free
Xvfb display `:203` and the X11 tools listed in the workflow. It starts
its own Xvfb. The GTK client runs on native Wayland.

```bash
evidence=$(mktemp -d)
env -i PATH=/usr/bin:/bin HOME="$evidence" LANG=C.UTF-8 LC_ALL=C.UTF-8 \
  JWM_FCITX_ISOLATED=1 GSETTINGS_BACKEND=memory \
  dbus-run-session --config-file=crates/jwm_files/tests/fixtures/private-search-bus.conf -- \
  /usr/bin/python3 -I crates/jwm_files/tests/nested-pinyin.py --preview \
    --jwm "$JWM" --files "$FILES_TEST" --out "$evidence/preview"
```

The test cancels a composition, commits **你好** once with Space,
selects both matching passages in a long document, then checks the two
Escape presses that close find and the preview. See `result.json` and
the per-process logs in `$evidence/preview`.

### Large-directory row model

The primary Linux browser can first display a read-only sorted prefix. When a
large directory needs a full replacement, Files retires the old rows before
publishing the new snapshot. This keeps GTK from looking for old row objects
throughout the new directory. GTK can still request an object for every
selected item during Select All. Each object defers the name label, icon
lookup and path copy until a consumer reads the row. The model keeps weak
references to live rows. It gets ordering, metadata and action paths from
the provider snapshot without reading the filesystem on the UI thread.

Sorting by name, size or modification time keeps selected items by their
native names, paths and file identities. Replacing a file at the same name
does not transfer its selection to the new file.

When a large, unfiltered directory changes, Files can report one small
changed range to GTK. This also works when changing the sort order moves
only a few adjacent entries. Unaffected rows keep their
objects and scroll anchors when their paths, names, file identities, kinds,
sizes and modification times still match. GTK can move selected rows with
their items when the result matches the verified file identities. This
keeps new files out of an existing selection, including after Select All.
Menus from the previous listing close and the thumbnail loader rechecks
visible images. A larger change uses the full replacement path and restores
the scroll offsets if the listing and selection are still current.

The [large directory design and regression matrix](benchmarks/files-listing-2026-11-30/README.md)
describe the generation checks and paint endpoints. The native reorder
test above checks ascending and descending name and size orders, a switch
to the icon grid and back, watched updates, same-name replacements and a
hard link. It reports the number of new GTK objects and the longest
main-loop dispatch while waiting for the new order. The test also selects
all items, inverts the selection, restores it and clears it. After selecting
everything again, it checks an insertion, a sort that moves four entries,
a replacement, a deletion, a modification time change and a full reversal.
For each bulk selection action,
`rows` counts new GTK objects and `displayed` counts rows whose presentation
was first read. To run it with 100,000 files, set
`export JWM_FILE_BENCH_ENTRIES=100000` after the unset commands. These timings
include the test client and are sensitive to the backend and filesystem.

### List and icon views

Use the **视图** menu or Ctrl+1 (list) and Ctrl+2 (icons). Ctrl+H toggles hidden files.
Use **Ctrl+=**, **Ctrl+-**, **Ctrl+0**, or the **视图** popover's zoom controls
to switch icon grid density between 75%, 100%, 150% and 200%. Both
views share the selection and exact action paths. **视图 → 显示大小和修改时间**
adds details columns to the list. File size is shown for regular files.

In icon view, press the left mouse button in the space between tiles or
below the last row and drag in either direction. Release to select the
tiles the rectangle touches. A plain click in the gap clears the selection.
Hold **Shift** before pressing to add the touched tiles to the original
selection, or **Ctrl** to toggle them. **Ctrl+Shift** also toggles.
A modified click or drag that touches no tile keeps the original selection.
The mode comes from the initial press, even if the modifier is released
before the mouse button. Edge scrolling keeps files selected outside the
visited area. Ctrl-click and Shift-click on a file retain their usual
toggle and range selection behavior.
To drag the selected files instead, start on a selected icon or filename.

The icon view loads thumbnails for visible regular PNG and JPEG files on
a background worker. Each result is checked against the current row before
painting. A replaced file or invalid image returns to its file-type icon.
**视图 → 显示图片缩略图** controls the current window. Each window keeps up to
128 pending requests and a 16 MiB in-memory cache. Thumbnail loading pauses
when the icon view is hidden, and thumbnails are kept in memory only.

**视图 → 排序方式** changes the current window's order by name, size or
modification time. In the detailed list, select a column heading to sort by
that column, then select it again to reverse the direction. The active
heading displays the direction. Folders stay first. Rows with missing
metadata go after known values, and equal values are ordered by native filename bytes. The
background scan keeps the selected paths and identities across reordering
and watched refreshes. Default name order retains the staged first paint.

New windows open with the last layout and sorting choices made through the
view controls. Switching back from icons restores the last compact or
detailed list layout. These preferences also load when Files starts again.
They are stored in `$XDG_STATE_HOME/jwm-files/view-preferences-v1` (the default
state root is `~/.local/state`). A file reveal opens its target in the list.

### Staged regular-file copy primitive

The Linux core copies from a pinned source directory into a pinned destination
without replacing an existing name. It uses an anonymous staging inode when
available and a uniquely named hidden staging file followed by a no-replace
rename otherwise. This supports filesystems such as VFAT and exFAT when the
mounted driver supports no-replace rename. Before publication it checks
cancellation and revalidates the source and destination. Sparse files preserve
their extents when reported by the source filesystem. Files keep executable
bits and timestamps where supported. Filesystems without Unix permission
storage use their mount permissions.

For one regular file, **Ctrl+Shift+V** chooses a sibling name such as
`report (copy).txt` or `report (copy 2).txt`. Each candidate uses
no-replace publication. At most one filesystem mutation runs per window.
The operation status remains visible while you browse elsewhere.
Select up to 128 regular files, folders, or symbolic links and choose
**创建副本** in the context menu or press **Ctrl+Shift+D** to create siblings
in the same directory. Files selects available names and shows the actual
paths and per-item results under **操作 → 传输与记录 → 查看批量操作结果** for a batch.
Symbolic link copies retain their recorded link targets.
A folder such as `project.2026` becomes `project.2026 (copy)`, with the
whole tree staged before publication. You can continue using the clipboard's
current contents for your next paste.

### Measuring local provider latency

Run this separately from CI acceptance, using a disposable filesystem with
room for 100,000 empty files (override `TMPDIR` to choose the filesystem):

```sh
cargo run --locked --release --manifest-path crates/jwm_file_core/Cargo.toml \
  --example directory_latency -- 20
```

The benchmark constructs 100, 1,000, 10,000, and 100,000-entry directories;
it validates complete reads and reports nearest-rank P50/P95 and maximum.
It fully scans once before recording samples to exercise the warm metadata
case. Fixture creation, cleanup, GTK layout, and cold filesystem cache are
not part of these numbers. Record the CPU, filesystem, OS, and build
profile before comparing results across environments.

For the GUI slice, run the opt-in release benchmark on a private X11
display (or set `GDK_BACKEND=wayland` under an appropriate Wayland fixture):

```sh
GDK_BACKEND=x11 GSK_RENDERER=cairo JWM_FILE_BENCH_SAMPLES=20 \
  xvfb-run -a -s '-screen 0 1280x800x24 -nolisten tcp' \
  cargo test --locked --release --manifest-path crates/jwm_files/Cargo.toml \
    native_listing_benchmark -- --ignored --nocapture
```

It switches a warm window between an empty directory and the test
directory. It requires a real mapped row and a client paint afterward.
The timer includes navigation, directory scan, layout, and the confirmed
paint. It is an upper bound on first client paint because it requests a
new paint for confirmation; it does not measure scanout or cold process
startup. Explicitly record the renderer and whether the display was
physical or virtual. No timings are asserted by these benchmarks.

### Text and Markdown Quick Preview

Choose **快速预览** from the operation menu, or press Space with the
main list or icon view focused, to preview the first 128 KiB of a
selected regular file. **Esc** closes an open find bar or clears an archive
filter first. Press it again to close the preview. **Space** closes the
preview when focus is outside its buttons and search fields.
The dialog shows the full source path and compact file metadata (size and
modification time), along with a quick **打开** button. When it is already open, another
explicit preview request switches it to the newly selected file. An older
read finishing later cannot overwrite the new view. With Quick Preview
focused, **上一个文件** and **下一个文件** select and preview the previous
or next regular file. Click the buttons, use **Left/Right** (outside a
search field and when not zoomed at 100% on an image), or use Tab to focus a button and
Space to activate it. **Ctrl+Page Up** and **Ctrl+Page Down** still work.
All methods stay in the current directory, skip directories
and symbolic links, stop at the ends, and scroll the active list or icon
view to the selected file without taking focus from Quick Preview.
Switching tabs closes the previous tab's Quick Preview, even when a read is
still in flight. If the previewed item was replaced or the browser left its
directory, open a new preview to start stepping again.

Assistive technology can read the preview content's busy state while a
file is loading. The controls remain available during the read.

Reading happens off the UI thread through the selected directory and
file identities, without opening links or special files. Text previews show
line count in the header and offer one-click text copy, a **自动换行** toggle,
and case-insensitive search. Press **Ctrl+F** and type a phrase. **Enter**
or **Ctrl+G** moves forward, and **Shift+Enter** or **Ctrl+Shift+G** moves
backward. If you press a key before the results appear, the search starts
at the first or last match for what you just typed. **Esc** closes the find
bar and returns focus to its button.

Quick Preview and the Knowledge source browser format complete JSON by
changing only whitespace outside strings. Key order, repeated keys, numeric
precision and escapes stay intact. If normal indentation would produce
more than 1 MiB, the preview limits indentation to six spaces per line.
Their CSV and TSV tables show up to 200 non-empty
rows and 24 columns, shorten cells longer than 32 characters and indicate
omitted rows or columns. For quoted values that span multiple lines, they
show the original text to keep each record intact. **查看源码** switches
from a formatted table or JSON view to the source.

In Quick Preview, **行号** numbers the lines of plain text, source text or
formatted JSON. For rendered Markdown and tables, switch to **查看源码**
to use line numbers. Quick Preview remembers the setting while switching
views. Turning off **自动换行** keeps long lines intact in either view.

UTF-8 files
ending in `.md` or `.markdown` use the same inert Markdown formatting
as JWM Notes, and **查看源码** switches to the exact source prefix.
With that button focused, Space switches between source and rendering.
HTML is escaped; links and images never load external resources. Other
UTF-8 files, including TSX, remain plain text. Supported ZIP and TAR archives
(`.zip`, `.tar`, `.tar.gz`/`.tgz`, `.tar.bz2`/`.tbz2`, `.tar.xz`/`.txz`) open a
read-only bounded member listing (up to 500 entries) inside Quick Preview with
live path filtering and a direct **解压到当前文件夹** button, without extracting
files to disk. Image previews also support non-destructive 90° in-memory
rotation.
The preview does not
execute any file and reports when only a truncated prefix is shown.
Image, WAV, and archive previews use separate format-specific paths. Video preview
and audio playback are not yet supported.

### WAV Quick Preview

Space can show a duration, sample rate, channel count, bit depth, and peak
envelope for local mono or stereo 16-bit or packed 24-bit PCM WAV files up to
8 MiB (8–192 kHz), including classic PCM and WAVE_FORMAT_EXTENSIBLE with the
PCM subtype and a valid-bit count equal to the container bit depth. The peak
display uses the same normalized scale for both depths. Unsupported or
malformed WAV files show an explicit error. The worker reads the verified
local regular file without playing sound or launching another application.

### PNG and JPEG Quick Preview

Select a regular `.png`, `.jpg` or `.jpeg` file and use the same Quick
Preview action. The default Fit view shrinks large images to the preview
without enlarging small ones. **原始尺寸（100%）** shows the same image at
its decoded size in GTK logical pixels, with scrolling in both directions
as needed. It does not promise one physical screen pixel per image pixel.
Switching files resets Fit and both scroll positions.

Fit requests use the allocated image area and the display scale. The size
label always reports the oriented source dimensions. With libjpeg-turbo
development files available at build time, eligible baseline JPEGs can be
decoded at a reduced IDCT resolution before resampling. Progressive JPEGs
and builds without the native decoder use the bounded Rust decoder. Selecting
100% requests original detail and keeps the current Fit visible during loading.

Within an open preview, a 32 MiB Fit cache can serve return visits after
reopening and verifying the selected file. One neighboring image in the
direction of travel may have its compressed bytes read ahead. Closing the
preview cancels pending work and releases the session's cache.
Set `JWM_FILE_PREVIEW_PREFETCH=0` to measure browsing without read-ahead.

Decoding runs off the UI thread and accepts up to 8 MiB of input,
8,388,608 pixels, and 8,192 pixels per axis. It rejects animated or invalid
PNG data, never uses an external viewer and does not process embedded text
or ICC profiles.
JPEG uses the primary EXIF orientation tag when valid, without reading
thumbnail directories or loading external resources. Progressive JPEGs
are limited to 36 scans. Quick Preview and icon-grid thumbnails share the
PNG and JPEG decoding limits.

### Home and volume Trash

**操作 → 回收站 → 主目录回收站** displays the home Trash in your XDG data
directory. Open **操作 → 回收站 → 当前卷回收站** while browsing another mounted volume
to see its Trash. If both supported storage directories are available, use
the storage selector to switch between them. Entries include their original
path and deletion time when metadata is available, plus the unique storage
name so repeated deletes
at the same path and second remain distinguishable. Missing metadata is
shown explicitly. Non-UTF-8 bytes are displayed as distinct `\xNN`
escapes, also in the recovery confirmation. **下一批** continues the same directory scan without
retaining previous lists in memory. Each batch has up to 4,096 entries
and is sorted on its own. **刷新** starts again at the first batch, and
is required if the directory changes during a scan. Select an ordinary
file with an intact original path and choose **恢复副本** to preview the destination and confirm.
The action creates a no-overwrite copy at the original path, leaving
the Trash entry and metadata in place. A missing or symlinked original
parent makes recovery unavailable.

**恢复原件** moves a selected regular file, directory or symbolic link back to
its recorded original path after confirmation. The original parent must
exist on the same mount and be user-controlled. An existing name is kept.
If the status reports unverified completion, inspect both paths before
retrying.

Select items in the main pane, press **Delete** or choose **操作 → 回收站 → 移到回收站**,
then review the exact paths. Cancel is the default. Files on the Home
Trash mount go to Home Trash. Other local mounts use the user's directory
under a valid sticky `.Trash`, or their private `.Trash-$uid` on the same
volume. The sidecar for volume Trash records a relative original path.
Files, folders and symbolic links are supported where the filesystem
supports them. A missing safe Trash directory or an unmounted device
produces an error and leaves the source in place. [Trash Specification](https://specifications.freedesktop.org/trash/latest/)

For both moving to Trash and restoring the original, Files accepts a
group-writable folder you own inside a private tree, such as a `0775`
folder under `~/.config` with `0700` permissions. Files checks the path
up to an ancestor that only you can enter. Each directory in that part
of the path must be yours, on the same mount and closed to writes by
others outside the group. Trash storage itself must still disallow group
and other writes.

**操作 → 回收站 → 撤销上次移到回收站** restores the latest verified Trash items from this
window, including after you navigate to another folder. Files uses their
recorded original paths and reports each result in **查看批量操作结果**. If an
original name is occupied, the other eligible items can still be restored.
**定位已恢复项目** opens the recorded original directory and selects the
verified restorations from that report.
After resolving the conflict, invoke Undo again for the remaining items.
The history is kept in memory for the window.

The provider reserves the sidecar before a no-replace rename. Refresh an
open Trash window to see new entries. Changes to the payload or metadata
directory invalidate unfinished page scans. The reader and restore action
recheck the mount and the selected Trash directory before using a saved row.
