# JWM File Workspace

JWM Files is the local file manager for JWM. It uses a standalone Rust
provider and operation layer with a GTK4 desktop client. JWM sessions select
Files for local folders at startup. Applications continue to use the system
file chooser.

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

The sidebar and path entry navigate local directories. Ctrl+L focuses the
address field; the refresh and hidden-items controls rescan. GTK virtualizes
row widgets, and the snapshot-backed model constructs labels on demand. A single scan
worker cancels and replaces obsolete requests, and does not publish stale
results even if the old provider call ignores cancellation. See the document activation section below.


### Installation and application menu launcher

The full source installer `bash scripts/install-jwm.sh` builds the independent
Files crate and installs `jwm-files`, `jwm-files-default`, and
`org.jwm.Files.desktop`. The release bundle also includes all three files and
manages their upgrade, rollback and removal with its other payloads. Building
Files needs GTK4 and libjpeg development libraries. The default-handler helper
uses Python 3 and GIO's `gio` command. See [packaging](../packaging/README.md)
for the supported installation entry points and release lifecycle.

The shared Shell's Files button opens the installed JWM Files with the user's
home directory. A legacy installation without an executable `jwm-files` on
PATH uses its existing system directory handler. The application menu launcher
uses `jwm-files -- %f` for one local directory.

For an independent per-user installation from this checkout, build and install
all three components. The following assumes `$HOME/.local/bin` is on the
desktop session's PATH:

```sh
cargo build --locked --release --manifest-path crates/jwm_files/Cargo.toml \
  --target-dir crates/jwm_files/target
install -Dm755 crates/jwm_files/target/release/jwm-files "$HOME/.local/bin/jwm-files"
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
Shared MIME preferences and the account's D-Bus activation settings are
outside this startup action.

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
An already-running file manager keeps its bus name. Observe its owner
separately when checking browser reveal or portal behavior.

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

### Opt-in FileManager1 folder requests

The explicit default-file-manager enable action installs the user activation
file described above. A request can then start
`jwm-files --file-manager-service --dbus-activated`. That mode holds the
application for service requests and opens a browser window only when a
request supplies a target.

For manual integration testing, `jwm-files --file-manager-service` opens its
ordinary initial browser and offers `ShowFolders`, `ShowItems` and
`ShowItemProperties` on the existing session bus using the
[freedesktop FileManager1 interface](https://wiki.freedesktop.org/Specifications/file-manager-interface/).
Both service modes request the name with `DO_NOT_QUEUE`, so an existing
owner keeps it. An ordinary Files launch uses its browser entry point.
The helper's activation file and MIME state share the same reversible journal.

`ShowFolders` opens only local `file://` folders, with up to eight
browser windows per process. `ShowItems` accepts one distinct local item
and reveals it in its parent without activating the item. It returns
success only after the exact selected row is visible in the list; a
missing item returns an error. A request is rejected in full if any URI
is invalid or remote. The service validates the startup ID and passes it to
newly created request windows with `set_startup_id`, then presents them.
Actual foreground focus and Wayland token behavior need desktop-session
acceptance. Requests currently accept local locations; remote GVFS URI support
remains a separate provider capability.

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

### Select and operate on multiple items

In the main list or icon view, Ctrl-click adds individual items, Shift-click
selects a range, and **Ctrl+A** selects the displayed rows. **Ctrl+C** and
**Ctrl+X** capture up to 128 selected local items, including files, folders
and symbolic links. Open the destination and press **Ctrl+V**. Each item is
processed separately. A same-name destination is skipped and its source is
kept. **Ctrl+Shift+V** chooses a new sibling name for one regular file.

Open **操作 → 查看批量操作结果** in the destination window to see which items
completed, conflicted, failed, were cancelled, or need inspection. Cancellation
preserves completed items. The report stays in the window. The separate
**选择多个文件复制** picker is also available for batches of regular files.

### Copy a folder

Folder copy plans include exact native names, regular files, directories,
and symbolic links, including hidden entries and empty directories. Links
are copied as links. The scan refuses special files, nested mounts, incomplete
trees and exceeded directory-walk limits.

The local Linux provider validates the planned source and selected destination,
stages the whole tree privately, and publishes it with one no-replace rename.
The destination directory must be owned by the effective user and unwritable
by other users or groups. It refuses an existing same-name entry or a
destination inside the source. Files and directories keep modes and timestamps
where the destination filesystem supports them. A destination without symlink
support refuses a tree containing links.

Use **Ctrl+C** and **Ctrl+V** on a selected directory. Use **操作 → 取消正在进行的复制或移动**
to cancel before publication. A process interruption can leave staging for
inspection.

### Move files and folders

Select items in the main pane, press **Ctrl+X**, navigate to the destination and
press **Ctrl+V** with the primary list or grid focused. The cut advertises
the selected local URIs on the system clipboard. Files in the same process
retain the observed source identities for validation. A dispatched local cut
is consumed once. Use **Ctrl+Shift+V** to keep the original and copy a single
cut regular file under a new sibling name.

The provider uses a no-replace rename on the same mount. Across mounts it
publishes the destination, verifies it against the source and syncs the
destination before retiring the source. The source and destination parents
must be owned by the effective user and unwritable by other users or groups.
A conflict leaves the source and existing destination intact. If publication
succeeds and verification or cleanup is interrupted, the status reports that
the source or its private recovery path needs inspection. Copy, verification,
and retirement are separate filesystem steps. Move undo is unavailable.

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

### Clipboard and drag-and-drop between apps

**Ctrl+C** and **Ctrl+X** publish native file URIs, including the GNOME and KDE
cut formats. The main pane can paste local URIs from compatible applications.
File shortcuts leave editable widgets' normal text shortcuts to the widget.

Drag a regular file or folder from its list row, or from the
**拖拽复制所选项目** handle after selecting it. Use **拖到这里复制到当前目录** to
accept a local file URI drop in the current directory. Files dropped from
another application onto the main list or grid also land in the current
directory. Folder rows and icons
also accept an exact single-item drop inside this Files process. Drops are
copy-only, and each destination name is published without replacing an
existing entry. The status reports the result after the worker finishes.
An outbound drag advertises its local URI to other applications.
The X11 tests use separate processes for the clipboard and physical drag.
A local nested Sway run also used keyboard events to copy between two
native Wayland Files processes and verified the URI and resulting bytes.

### Move an ordinary directory

On the same mount, the provider moves an observed directory with one
no-replace rename. Both parents and the moved directory must be owned by
the effective user and unwritable by other users or groups. A bounded
metadata walk rejects nested mounts, special entries, incomplete trees and a
target inside the source. Across mounts, contents are copied, verified and
synced before guarded source retirement begins.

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

**恢复原件** moves a selected regular file, directory or symbolic link back to
its recorded original path after confirmation. The original parent must
exist on the same mount and be user-controlled. An existing name is kept.
If the status reports unverified completion, inspect both paths before
retrying.

To move items into Home Trash, select them in the main pane, press **Delete**
or choose **操作 → 移到主目录回收站**, then review the exact paths. Cancel is
the default. Files, folders and symbolic links are supported, including
mixed selections. **恢复副本** is available for regular files. The source and
Home Trash must share a mount, and the operation checks their ownership and
permissions. The provider reserves the original-path metadata before the
no-replace rename. Refresh an open Trash window to see new entries. Changes
to the payload or metadata directory invalidate unfinished page scans.
