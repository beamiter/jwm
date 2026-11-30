# JWM File Workspace

The goal is a native daily file manager for JWM, with a standalone Rust
provider and operation layer and a GTK4 desktop client. Replace neither
the current directory handler nor the system file chooser by default.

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
snapshots. Default-handler changes require the explicit opt-in command below;
installing or launching JWM Files does not enable them.

## GTK4 browser

On a system with GTK4 development libraries, open a directory with:

```sh
cargo run --locked --manifest-path crates/jwm_files/Cargo.toml -- /path/to/directory
```

The sidebar and path entry navigate local directories. Ctrl+L focuses the
address field; the refresh and hidden-items controls rescan. GTK virtualizes
row widgets, and the snapshot-backed model constructs labels on demand. A single scan
worker cancels and replaces obsolete requests, and does not publish stale
results even if the old provider call ignores cancellation. See the document activation section below.


### Optional application menu launcher

The repository ships `crates/jwm_files/data/org.jwm.Files.desktop`. If
`jwm-files` is already installed on the desktop session's PATH, you can
add the launcher for your account explicitly:

```sh
install -Dm644 crates/jwm_files/data/org.jwm.Files.desktop \
  "${XDG_DATA_HOME:-$HOME/.local/share}/applications/org.jwm.Files.desktop"
```

This adds a menu launcher only. It does not advertise a folder MIME
association or change an existing or inferred default handler.
If you have never enabled the folder default, removing that desktop entry
removes the launcher. After opting in, follow the uninstall procedure below
before removing the launcher. The launcher does not start the optional
FileManager1 D-Bus service.

### Opt-in default file manager

`crates/jwm_files/scripts/jwm-files-default` provides a separate user command
for inspecting, enabling and undoing the `inode/directory` association.
It requires Python 3; enabling and querying the effective handler also
require GIO's `gio` command. To enable it, `jwm-files` must already be
executable on the session's PATH and the normal desktop entry above must
be installed. Neither installation nor ordinary application startup
changes the current default.

In the GTK browser, choose **操作 → 默认文件管理器…**. Opening the dialog
queries the current GIO handler and shows the scoped preference file.
Select **设为默认文件管理器** to opt in, **撤销本次设置** to release the
managed change, or the displayed recovery action after an interruption.
The dialog uses the matching `jwm-files-default` executable installed on
the desktop session's PATH (installation below). A JWM default previously
selected in another application is shown as externally managed.

The dialog binds enable to the handler shown at review time. If it changes
before submission, refresh and review again. Release and recovery are bound
to the reviewed journal revision. See the [integration design and desktop
acceptance matrix](jwm-files-default-manager-design.md) for the user scope,
FileManager1/portal routing, rollout and Rust migration plan.

Run from the repository root, **as the desktop user**:

```sh
python3 crates/jwm_files/scripts/jwm-files-default status
python3 crates/jwm_files/scripts/jwm-files-default enable
python3 crates/jwm_files/scripts/jwm-files-default disable
```

These are separate actions: use `enable` when you want to switch to JWM
Files and `disable` when you want to undo that choice. `status` is read-only.
Add `--json` to any action for a structured result. To make the command
available independently of this checkout, install the script explicitly:

```sh
install -Dm755 crates/jwm_files/scripts/jwm-files-default \
  "$HOME/.local/bin/jwm-files-default"
```

Ensure `$HOME/.local/bin` is on PATH, or use the full installed path in
the commands below.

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
| `enabled` | The recorded MIME entries still match and GIO currently selects JWM Files. |
| `user-modified` | A recorded entry changed, or GIO no longer selects JWM Files. This can also mean the launcher/executable became unavailable. |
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
remain after JWM Files as fallbacks. The packaged desktop entry stays
MIME-neutral; the helper does not change its `MimeType` field. This follows
the [MIME Apps file precedence](https://specifications.freedesktop.org/mime-apps/latest/file.html)
and [association rules](https://specifications.freedesktop.org/mime-apps/latest/associations.html).
The generic association is account-wide: another desktop with no explicit
folder default may use it as an inferred handler, even though this command
writes an explicit default only for the selected desktop.

#### Backup and later changes

Before changing any association, the helper records the original bytes,
the planned change, and whether each file existed in
`$XDG_STATE_HOME/jwm-files/default-handler-v1/state.json`. The standard
state location is `$HOME/.local/state`. Keep this state while the setting
is enabled. Repeating `enable` does not replace the original backup or
override later preferences; it can return successfully with
`user-modified` still reported. To intentionally choose JWM Files again,
first run `disable`, inspect the result, and then run `enable`. A different
desktop scope likewise requires releasing the previous scope first.

`disable` restores the original bytes when the managed file is unchanged.
If another application or the user has edited it, the helper restores only
the managed `inode/directory` entries that still match its own change. It
preserves later default choices and unrelated MIME preferences; where a
list has changed, it removes only the JWM candidate that it introduced.
An originally absent default is removed again, allowing the current
inherited preference to take effect. The helper never turns a remembered
system default into a new user override and never restores an entire
backup over later edits. An identical later choice cannot be distinguished
from the setting that JWM wrote.

#### Interrupted changes and uninstall

The helper serializes its own writes, persists the transaction before
editing MIME files, and publishes each file with an atomic replacement.
It compares files again before replacement, but unrelated settings
editors do not share its lock; avoid simultaneous changes in another
preferences tool. Atomic replacement applies to each file, while the
journal handles an interruption between files.
After an interruption, inspect and recover with:

```sh
jwm-files-default status
jwm-files-default recover
```

Recovery uses the saved transaction rather than guessing the original
default. It rolls back an interrupted enable or finishes an interrupted
release. The helper remains usable after the JWM Files executable has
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
directory, including orphan references when no state remains. It does not
delete application binaries, other MIME associations, or system
configuration. On a conflict, corrupt journal or I/O failure it returns
nonzero; retain the helper, launcher and state until recovery succeeds.
Uninstall recovery also scans for references in files added while it was
interrupted. A final scan detects references reintroduced during cleanup
and retains the journal for another recovery instead of allowing removal
to proceed with known stale references.
If a packaging system installs JWM Files,
its per-user removal flow should invoke the same command before deleting
the launcher. This change does not install a package-removal hook or a
background process that observes deleted executables. A root package
script must not infer or modify every user's home directory. Manually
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

### Opt-in FileManager1 folder requests

For manual integration testing, run `jwm-files --file-manager-service`.
This process tries to offer `ShowFolders`, `ShowItems` and `ShowItemProperties` on the existing session bus
using the [freedesktop FileManager1 interface](https://wiki.freedesktop.org/Specifications/file-manager-interface/).
It never replaces an existing owner, queues for the name, changes desktop
settings, or installs a bus-activation service. Ordinary JWM Files launches
do not register this name.

`ShowFolders` opens only local `file://` folders, with up to eight
browser windows per process. `ShowItems` accepts one distinct local item
and reveals it in its parent without activating the item. It returns
success only after the exact selected row is visible in the list; a
missing item returns an error. A request is rejected in full if any URI
is invalid or remote. The startup ID is not used for focus negotiation
yet. Remote GVFS locations and automatic activation remain outside this
service slice; MIME default selection is handled separately above.

The native Linux integration test starts the packaged XDG Desktop Portal
on a private X11 session bus and sends a real `OpenDirectory` descriptor
for both a regular and a hidden file. It verifies that JWM Files selects
the exact item rather than falling back to opening only its folder.
This does not configure the system’s default file manager or test a
particular browser build.

### Read-only file properties

Select a main-pane item and choose **属性** or **Alt+Enter**. The native
panel queries the exact item's available type, size, modification time,
permissions, and numeric owner and group off the UI thread. Symbolic
links show their recorded target without following it. A replaced
selection is rejected. This does not calculate recursive directory size,
change permissions, or execute/open the item.

The optional FileManager1 `ShowItemProperties` call also opens this
panel for one distinct native item. Up to four properties panels can be
open per process.

### GTK folder bookmarks

Expand **GTK 书签** to read local folder bookmarks from the shared
`gtk-3.0/bookmarks` file under the active XDG configuration directory.
Select a bookmark to open its exact native path. It does not edit or create
bookmark files, fall back to legacy files, mount anything, or show remote
URI schemes. The panel shows up to 64 distinct local paths in source order.
If multiple bookmarks have the same label, their paths appear below the label
so you can tell them apart without hovering. Each bookmark also exposes its
label and complete target path to accessibility tools.
An unreadable or oversized list is reported without navigating anywhere.
While the section is expanded, changes to the shared bookmark file refresh
it automatically. If part of the configuration path is missing, the worker
watches for the next component to appear. While idle it checks the watched
directory’s identity every two seconds, so replacing an ancestor or retargeting
a directory symlink also refreshes the list. This check does not reread the
bookmark file when the directory is unchanged. Collapsing the section stops
the worker. If watch setup fails, expand the section again to reload.

The optional installed-file-manager pilot gives Nemo and Nautilus separate
Xvfb displays, D-Bus sessions, and temporary profiles. Each application writes
two bookmarks through its own Ctrl+D shortcut. JWM opens the exact folders and
returns, and the pilot checks that the shared bookmark bytes did not change.
This is a local bookmark migration check, not a performance comparison or a
test of remote locations. It does not change any file associations.

### Already-mounted locations

Expand **已挂载设备** to see mounted locations that GIO exposes as native
paths. A click opens the exact local mount folder. The list updates when
mounts are added, changed, or removed while expanded. It excludes hidden
shadowed mount aliases and remote URI-only locations. It does not mount,
unmount, eject, or request credentials.

### Copy full path

**Ctrl+Shift+C** or **复制完整路径** copies the selected item’s absolute
path as text. If the filename is not valid UTF-8 or includes a control
character, the clipboard gets a single-line local file URI that preserves
the original bytes. This does not open the item, change the directory,
or replace the separate file-copy selection. The shortcut does not
intercept text editing or act on the read-only comparison pane.

Paste a local file URI into **Ctrl+L** to revisit the exact directory,
including native names that cannot be shown as UTF-8. Explicit local URIs
decode percent escapes; ordinary path text keeps percent signs literally.
Remote file URIs are rejected without changing the current view.

### Find in the current directory

**Ctrl+F** searches the current loaded directory by a literal, case-insensitive
filename substring. Press Enter or **下一个** to select the next match, and
**上一个** to go back. The search never opens a file or walks other folders.
It does no filesystem I/O or indexing and stores no search history on disk.

A result from a previous directory or an older snapshot is never applied.
If a search hasn't finished when you press Enter, Files remembers one
explicit step for that query. Editing the query, changing directories, or
closing search discards that request.

### Copy multiple regular files

Choose **操作 → 选择多个文件复制** and use Ctrl or Shift in the picker to
select up to 128 regular files from the current local directory. Confirm
with **选定复制**, then navigate to a different directory and use **Ctrl+V**.
The same action works with the comparison pane's paste button. It does not
change the system clipboard. Same-name destinations are skipped without
overwriting and sources are never removed. The batch does not copy whole
folders or symlinks, and **Ctrl+Shift+V** is still for a single file.

Use **操作 → 查看批量复制结果** in the destination window for completed,
skipped, failed, cancelled-before-publication and unstarted results. Cancelling
does not roll back already copied files. This is a window-local report, not
persistent operation history or proof of crash durability.

### Copy a folder

The local provider can build a bounded metadata-only plan for an explicitly
selected real directory. It records exact native names, regular files and
directories, including hidden entries and empty subdirectories. It rejects
symlinks, special files, nested mounts, incomplete scans and exceeded limits
rather than returning a plan for only part of the requested tree.

This plan reads no file contents and writes nothing. It is an observation,
not a filesystem snapshot or authority to copy.

The separate Linux provider operation revalidates the plan and selected
destination, then copies at most 1 GiB of logical data into private staging.
The destination must be owned by the effective user and not group- or
world-writable. If observations still match, one no-replace rename publishes
the completed folder. An existing destination is never replaced, and the
source is never removed. A pre-publication cancellation does not publish
the final name. It does not promise metadata fidelity, a frozen source,
or power-loss durability. Unexpected or interrupted staging may remain;
it is not automatically replayed.

To use it, select a real folder and press **Ctrl+C**, navigate to the
destination, then press **Ctrl+V**. It uses the application-local clipboard,
leaves the source untouched and rejects the same folder, its descendants or
an existing same-name item. Use **操作 → 取消正在进行的复制或移动** before
publication to cancel. A folder cannot use the single-file **Ctrl+Shift+V**
automatic sibling name. Unsupported links or mounts fail the entire folder
rather than silently omitting content.

### Move one regular file

The Linux provider can move one observed regular file to an explicitly held
directory on the same mount, keeping its exact native name. Both parents must
be owned by the effective user and not writable by the group or others.
The provider rechecks the parents and source before one no-replace rename.
An existing item, including a symlink, is left intact. Cross-mount requests
are refused; there is no copy-then-delete fallback.

Cancellation is honored before the rename. If the rename succeeds but the
destination can no longer be verified, the provider reports that distinction
and does not retry or roll back. The source inode check and the rename are not
one indivisible check, and this operation does not promise power-loss
durability.

Select a regular file in the main file list, press **Ctrl+X**, open
the destination in the main file list, then press **Ctrl+V**. Cutting
does not change the system text clipboard or move the file until paste.
The Cut shortcut and a paste that would move a cut file only act when
the primary file list or grid has keyboard focus.
Use **操作 → 取消正在进行的复制或移动** to request cancellation before
publication. A move attempt consumes the selection, so if it conflicts or
is cancelled before the rename, you must cut again to retry. For a single
cut regular file, **Ctrl+Shift+V** (**粘贴为副本**) copies instead of moving,
even across mounts. It keeps the original and any existing destination
name. Once the copy starts, the pending cut is consumed so a later
**Ctrl+V** cannot move the original. Normal **Ctrl+V** never falls back
to copy across mounts, and comparison-pane paste still does not use cuts.
Multi-item and cross-mount moves and move undo are not supported. The local
provider's read-only content check can compare exact regular-file selections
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
**操作 → 查看本目录移动记录**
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

### Drag-copy one local file or folder between Files windows

On X11 or Wayland, drag a regular file or a supported local folder
directly from its row in the main file list. You can also select it and
drag the **拖拽复制所选项目** handle, including in icon view.
Drop onto a folder row or icon in the other window to copy inside that
folder without opening it. To copy into the directory the other
window is already showing, use **拖到这里复制到当前目录** instead. Both
windows must belong to the same Files instance. Nothing is written on
hover, and an accepted gesture does not mean the copy has finished.
Check the destination window's status for the actual result.

An existing name is never replaced. The source and clipboard remain
unchanged. If the source refreshes or the target folder's row or icon
changes or moves after it accepts the hover, start a new drag. A symbolic
link is not a folder drop target. A folder uses the bounded folder-copy path: no merging or
copying into itself. Dragging here is always single-item copy, not move,
link, or a drop from an external app.
Keyboard and menu copy remain available.

### Move an ordinary directory on one mount

The provider can move an observed directory by one no-replace rename.
Source and destination parents and the moved directory must be owned by
the effective user and not writable by group or others; retained directory
handles, current paths, exact inode and mount identity must agree. A bounded
metadata walk rejects nested mounts, links, special entries, incomplete trees
and a target inside the source. It does not read file contents.

If the rename occurs but the new name cannot be verified, the provider
reports that separately and does not automatically retry, delete or roll
back. This is not a snapshot of concurrent changes or a crash-durability
guarantee.

Select one folder in the main list or grid, cut it with **Ctrl+X**, open
the destination, then press **Ctrl+V** with focus in the main file area.
The explicit **操作** menu offers the same selection and paste. Cut does
not modify the text clipboard or touch the filesystem; paste moves to the
captured directory. Cancellation before the rename leaves the source put,
and a dispatched attempt consumes the cut. This does not enable folder
drag, group moves, cross-mount moves, or undo.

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
copy destinations or clear slots. **操作 → 查看复制记录** opens this bounded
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

**操作 → 查找子目录文件名** (**Ctrl+Shift+F**) searches literal substrings of
filenames below the loaded local directory. **Ctrl+F** stays in the current
folder. Recursive search uses a process-local SQLite index and reads
directory entries and metadata only. Hidden names are excluded. Traversal
stays on the selected mount and does not follow symlinks. The traversal budget
is 160,000 observed names (including directory and hidden names), 8,192
directories, and depth 48. A failed or over-budget scan is reported explicitly.

Press Enter or **查找** to start at the first page. Path order compares the
original relative path bytes. The optional relevance order puts exact names
first, followed by prefixes and other substrings, with depth and raw path
as tie breakers. **上一页** and **下一页** navigate 50-row pages. Changing
the query or order starts a new search. Escape can cancel a running query.
The most recent root is retained briefly after closing the panel. Changes to
watched directories are reconciled into complete index generations. A new
generation invalidates previous cursors. Use **刷新此目录** to refresh the
results while retaining the query. A change to the directory topology can
require a new full walk.

Select **复制完整路径** to copy the path as text, or as a lossless local
file URI for names unsuitable for single-line UTF-8. For a regular file,
**在所在目录中显示** checks the root, parent and item against the selected
generation, enumerates the verified containing directory, and selects the
matching native name in the Files list. Selection does not open the file.
If the item was replaced, refresh and select the new result explicitly.

The [filename-search benchmark](file-workspace-search-benchmark.md) includes
both the 10,000-file duplicate-name task and a 100,000-file worker and GTK pilot.

### Save and restore tabs (opt-in)

Use **操作 → 保存此窗口标签页** (**Ctrl+Alt+S**) to save the current
window's open directory tabs and active tab. In a later Files window, use
**操作 → 恢复已保存标签页** (**Ctrl+Alt+R**) to open them in a separate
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

### New Folder

The toolbar action or Ctrl+Shift+N creates one named folder in the currently
opened Linux directory. A worker uses the same directory handle as the scan,
and rejects a path that no longer points to that directory. It also rejects
multiple path components and never replaces an existing item. After creation,
the worker syncs the held parent directory, not the displayed path. If that
sync cannot be confirmed, the folder is not removed and the UI asks you to
check the target instead of retrying. The UI refreshes after creation when
the same directory is still current. This does not sync ancestors or provide
power-loss recovery.

### Directory history

The Back and Forward toolbar controls and Alt+Left/Alt+Right revisit
successfully loaded directories. Failed or cancelled loads leave the current
directory and history intact, and refresh preserves the forward branch.
History is in memory and bounded to 128 entries.

### Open a local document

Double-click or press Enter on a selected row. Directory links are resolved
asynchronously and open in the current browser. An ordinary document goes
to the existing system MIME handler, using a URI constructed from its exact
native path rather than the visible label. Broken links report an error;
special files and desktop launchers are not run. The app does not change MIME
associations. Moving to another directory cancels an unresolved activation.

### Rename

F2 renames the selected item in place on Linux. The worker validates the
directory and the selected item's observed identity and uses atomic
no-replace rename. An existing destination is never overwritten. Selection
and filesystem changes are not one atomic action across processes, so the
source check rejects changes it observes rather than promising exclusive
access to a directory.

### Undo the last rename

**Ctrl+Z** from the file view, or **撤销重命名** in the operation menu,
reverses the most recent successful F2 rename in this window. Return to
the original directory first. If the original name is occupied or the
renamed item no longer matches, nothing is overwritten. The undo is
in-memory only; it is not a journal, does not add redo, and does not
change text-entry undo.

### Tabs

Open a tab at the current directory with **Ctrl+T** or the operation
menu. Switch with the tab strip or **Ctrl+Page Up/Down**, and close the
current tab with **Ctrl+W** without closing the last tab. Each tab keeps
its own back/forward history. Switching rescans the target and clears old
selection before allowing file actions. List/grid and hidden-item settings
are shared across the window. Up to 16 tabs can be open at once.

**Ctrl+Shift+T** or **恢复关闭的标签页** reopens the most recently closed
tab in that window, keeping both Back and Forward history. The last 16
closed tabs are retained in memory only; another window or application
restart does not inherit them. Reopening reloads the directory rather than
restoring stale rows or open file handles.

### Directory comparison and explicit copy

**F3** or **操作 → 目录对照栏** opens a side-by-side view at the current
folder. Use the right pane's directory rows and Back, Forward, Up, or
Refresh buttons to compare another directory without changing the
left pane. The right pane has its own worker and watcher; hidden files
stay hidden. To copy one regular file, select it in the main pane, press
**Ctrl+C**, and click **粘贴副本到此** in the right pane. The button uses
the confirmed folder, is disabled during navigation, and never replaces
a same-name file. The right pane does not redirect the main pane's file
shortcuts, rename, delete, or support drag-and-drop. F3 closes it.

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

Linux watches only the displayed local directory, non-recursively. The scan
worker coalesces notifications and rescans after a short delay; GTK does no
directory I/O. The main browser waits for a bounded wake from its workers
instead of polling at 16 ms, and uses a one-shot timer to debounce refresh.
The separate watcher and tree workers keep their existing behavior. A
same-directory refresh restores the selected item only if its path and
physical identity still match; deletion and replacement leave selection empty. Moving or unmounting the current directory invalidates old
actions until the directory is reopened. Manual refresh is still available
when a filesystem cannot supply notifications.

### Folder tree

On Linux, the sidebar's folder tree starts at the launch directory, with
**以当前目录为树根** to make the already-open folder its root. Expand an
arrow to load just that branch; double-click a folder or activate it with
the keyboard to open it in the main list. The separate bounded worker
allows other branches and the main list to remain independent. Only real
directories appear, and symlink children and repeated directory identities
are not expanded. Collapsing and reopening refreshes a branch. The hidden
items toggle rebuilds the tree from its selected root. File lists and their
watchers remain independent; expanded tree branches are not live-watched.

### Breadcrumb and desktop places

The confirmed directory is shown as clickable path segments. The ellipsis
opens older ancestors when the path is deep. Labels may be shortened, but
clicks use the underlying native path. Ctrl+L opens the address editor and
Escape leaves it without navigating. A failed address load leaves the
breadcrumb and the existing file list intact. Documents and Downloads use
the desktop's XDG user directories rather than assumed English names;
missing or duplicate configuration entries are omitted.

### Display-backend acceptance

The File Workspace CI includes private X11 and native Wayland checks. The
Wayland test uses a headless Weston compositor with software rendering and
no XWayland fall-back. It checks surface configure/buffer-attach protocol
events, GTK mapping and a frame tick, and navigation in the same window.
This is not a hardware performance or JWM compositor acceptance test.

### Large-directory row model

The primary Linux browser can first display a read-only sorted prefix. The
completed directory snapshot publishes its full row count in one GTK model
change. Label objects are created when the view requests them, rather than
prebuilding one object per item. The model retains only weak references to
live row objects and does not obtain any filesystem metadata on the UI
thread. Ordering and action paths still come from the provider snapshot.
The [large directory design, paired provider results and regression matrix](benchmarks/files-listing-2026-11-30/README.md)
describe generation checks and the two paint endpoints. The large-fixture model
test covers 100,000 rows and the last item. It does not
measure filesystem latency or the time to present a frame.

### List and icon views

Switch with the toolbar button or Ctrl+1 (list) and Ctrl+2 (icons). Both
views share the same selected item and exact action paths. Folders,
documents, symbolic links and other file kinds have distinct generic
icons. Icon mode does not request thumbnails; previews are a later
milestone.

### Staged regular-file copy primitive

The Linux core can copy one observed regular file from a pinned source
directory into a pinned destination without replacing any existing name.
It stages bytes in an anonymous inode. When the source filesystem reports
sparse extents, it writes only the reported data ranges and keeps the
logical length, including any trailing hole. Filesystems without extent
support use an ordinary byte copy. It checks cancellation and revalidates
the observed source before publication. The destination needs Linux
anonymous staging (`O_TMPFILE`). Some removable-volume filesystem drivers
do not provide it, including [VFAT](https://github.com/torvalds/linux/blob/v6.18/fs/fat/namei_vfat.c#L1105-L1115)
and [exFAT](https://github.com/torvalds/linux/blob/v6.18/fs/exfat/namei.c#L1233-L1242)
in Linux 6.18. The copy reports an unsupported destination instead of
falling back to a visible partial file. This primitive
does not delete the source, preserve file metadata, copy directories, or
provide a crash-durable completion receipt.

The **操作** menu also exposes this primitive in the file browser.
Select a regular file and press Ctrl+C, then browse to a different
directory and press Ctrl+V. The same source is available to sibling
windows in this JWM Files process, not to other applications or processes.
To keep both copies explicitly, choose **粘贴为副本** or use
**Ctrl+Shift+V** in the main pane. It works in the same or another folder
and picks a sibling name such as `report (copy).txt` or
`report (copy 2).txt`. Existing files and links are never replaced. Data
is staged only once and each of the up to 32 candidate names is published
without replacement. The status shows the selected name. Ordinary
**Ctrl+V** still refuses a conflict.

The browser does not modify the system clipboard or intercept normal
text-field copy/paste. At most one filesystem mutation runs per
window. Use the menu to request cancellation before publication.
The operation status remains visible while you browse elsewhere.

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
selected regular file. Escape closes the preview, and Space closes
it when focus is not on a preview button.
The dialog shows the full source path. When it is already open, another
explicit preview request switches it to the newly selected file. An older
read finishing later cannot overwrite the new view. With Quick Preview
focused, **上一个文件** and **下一个文件** select and preview the previous
or next regular file. Click the buttons, or use Tab to focus a button and
Space to activate it. **Ctrl+Page Up** and **Ctrl+Page Down** still work.
All methods stay in the current directory, skip directories
and symbolic links, stop at the ends, and scroll the active list or icon
view to the selected file without taking focus from Quick Preview.
If the previewed item was
replaced or the browser left its tab or directory, open a new preview
to start stepping again.

Reading happens off the UI thread through the selected directory and
file identities, without opening links or special files. UTF-8 files
ending in `.md` or `.markdown` use the same inert Markdown formatting
as JWM Notes, and **查看源码** switches to the exact source prefix.
With that button focused, Space switches between source and rendering.
HTML is escaped; links and images never load external resources. Other
UTF-8 files, including TSX, remain plain text. The preview does not
execute any file and reports when only a truncated prefix is shown.
Image and WAV previews use separate format-specific paths. Video preview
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
are limited to 36 scans. Other image formats and icon-grid thumbnails
are not included.

### Home Trash

**操作 → 主目录回收站** displays the home Trash in your XDG data
directory. Entries include their original path and deletion time when
metadata is available, plus the unique storage name so repeated deletes
at the same path and second remain distinguishable. Missing metadata is
shown explicitly. Non-UTF-8 bytes are displayed as distinct `\xNN`
escapes, also in the recovery confirmation. **下一批** continues the same directory scan without
retaining previous lists in memory. Each batch has up to 4,096 entries
and is sorted on its own. **刷新** starts again at the first batch, and
is required if the directory changes during a scan. Select an ordinary
file with an intact original path and choose **恢复副本** to preview the destination and confirm.
The action creates a no-overwrite copy at the original path, leaving
the Trash entry and metadata in place. It refuses a missing or
symlinked parent. The application does not enumerate other mounts or
offer Trash undo.

**恢复原件** is a separate action in the same window. It moves the selected
ordinary file out of Home Trash to its recorded original location after
explicit confirmation. Cancel is the default. It requires an existing,
user-controlled original directory on the same mount, refuses ambiguous
metadata, and does not replace existing files, create parents or use a
copy-delete fallback. After a confirmed move, **刷新** lists the remaining
items. If the receipt says the file or metadata could not be verified,
check both locations and do not replay the action. The copy action stays
available for records that do not qualify for moving the original, if
their recorded parent already exists.

To move one ordinary file, select it in the primary pane and choose
**操作 → 移到主目录回收站**. Review the exact path shown and confirm the
move. Cancel is the default; this action has no global Delete shortcut.
A successful move preserves the file in Home Trash. Use **恢复副本** to
copy it back without replacing an existing file or deleting the Trash
entry. If the Trash window was already open, use **刷新** to list the
new entry. This action does not support directories, symlinks or batches.

The Linux provider implements the explicit move for one observed
regular file into Home Trash. It initializes private Trash children
under an existing, user-controlled XDG data directory only on that explicit
operation. Opening the listing remains read-only. The selected parent and
Trash directories must be on the same mount; the operation refuses unsafe
ownership or permissions, changed paths and symlinks. It reserves the
original-path sidecar before a no-replace move, preserves the native file
name in that metadata, and never falls back to permanently deleting the
file. A failed sidecar cleanup or a completed move whose result cannot be
verified is reported separately; neither is permission to replay or undo.
This does not promise power-loss durability.
