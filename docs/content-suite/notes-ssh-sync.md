# Notes: paired SSH sync, staged implementation

The transport-independent planner, lock ordering, and Linux-local directory
lock are implemented. A Linux helper accepts a versioned framed stdin
session: v1 is lock-only and v2 adds a bounded read-only inventory. The
transport-independent decoder validates exact v2 frames. No SSH
transport client, notebook identity provisioning, note-body transfer or
synchronized writes are implemented yet.

## First usable version

Pair one selected local notebook with one selected remote notebook. Reuse a
user-specified OpenSSH host alias with normal host-key checks; the remote side
runs a matching JWM sync helper. Default to explicit “Sync now” with a preview
of transfers and conflicts, not continuous background writes. Copy Markdown
bytes, not absolute paths, SSH settings, cache databases, editor drafts, or
credentials. Keep Notes references intact as text; references to data outside
the paired notebook need separate synchronization. An old or missing helper
fails closed rather than falling back to destructive file mirroring.

Use a persisted notebook replica ID; a cloned config with the same replica ID
cannot be paired until explicitly provisioned as a new replica. Symlink aliases
and repeated mappings to the same local notebook must not create independent
lock domains. Pair state must bind both replica IDs and the provisioned notebook
identities. Initial v1 matches normalized relative file paths, not timestamps or
rename guesses. If a previously agreed file is missing, report it and keep any
survivor. No automatic delete or rename propagation in v1.

## Exclusion, edits and interruptions

- Acquire one exclusive nonblocking lock per notebook, **not one lock per
  connection or per pair**. Sort the two persistent replica IDs and acquire in
  that order from either direction. A→B, B→A and A→C share the lock on A.
  A second operation reports Busy; failed partial acquisition releases its
  first guard. Local saves that participate in applying imported revisions use
  the same underlying lock; ordinary editing can continue in memory.
- The Linux-local lock uses the verified notebook root directory inode.
  It independently opens that directory before taking a nonblocking kernel
  flock, so aliases cannot create a second lock and closing an unrelated
  editor descriptor cannot unlock it. Do not support network-mounted roots
  until their lock semantics are explicitly verified. Reauthorize the named
  route and compare it with the held inode before publication. The remote
  helper must hold its local guard for the entire serving session; on cancel,
  EOF, or timeout stop work before releasing it. No expiry-based lock stealing.
  Staged data cannot commit from a different connection with stale authority.
- Compare exact SHA-256 of both notes with their last *commonly confirmed*
  digest; timestamps are for display only. Both edited differently or
  disagreeing on the last receipt means preserve both. A read/listing failure
  is unknown, not missing. Uncommitted editor drafts block publication to
  that note until saved or explicitly resolved; unchanged buffers may reload
  the published version without losing caret state.
- Use bounded, versioned frames over SSH stdin/stdout; paths are framed data,
  not shell commands. The helper is scoped to the provisioned root and rejects
  parent traversal, symlinks, non-regular files and replaced notebook roots.
  Stage bytes, verify their digest, recheck source and destination witnesses
  while holding both locks, then publish. Create new note files without
  overwrite. Use an inbox for changed files until publication can prove it
  will not lose the previous version; a separate hash read followed by rename
  is not CAS against Vim or any external program that ignores the Notes lock.
  Do not promise cross-host filesystem atomicity.
- Make transfer operation IDs replayable. Durably journal file acceptance
  before advancing the common base. After interrupted transfer or lost
  acknowledgement, compare receipts and actual contents before resuming;
  never overwrite on a disputed base. A crash after one note commits may leave
  a partially completed *batch*, but no partial note becomes visible.

## Read-only inventory (development checkpoint)

The local inventory runs under the notebook lock. It hashes exact bytes of
visible Markdown/text notes with UTF-8 names, including those in nested
directories, without retaining file contents. Hidden paths and unrelated
extensions are outside this sync version. An unrecognized name, visible
symbolic link, hard-linked note, changed file, interrupted scan, or exceeded
limit fails the whole inventory rather than turning unverified entries into
apparent deletions. Current limits are 16 levels, 16,384 entries, 8 MiB per
note, and 64 MiB of note content per scan. Each entry is an observation,
not a durable snapshot or a permission to overwrite; reopen and revalidate
the offered note immediately before any future transfer. The v2 helper
can return this inventory while it holds the lock; the result is not a
receipt or proof that an external editor will honor the lock.

## Versioned helper (development checkpoint)

Build `jwm-notes-sync-lock` with feature `local`. Its sole argument is an
absolute notebook directory configured by the host operator. It rejects
symlink components; nothing received over stdin changes the root. This
helper isn't wired into Notes or installed as an SSH subsystem by JWM.

On a non-PTY stdin/stdout channel, send six bytes `JWMNS\x01` to receive
`R`; at this point the notebook isn't locked. Send `L` to acquire it:
`L` confirms held, and `B` reports contention and ends the process. `Q`
or input EOF ends the session and releases any held lock. Invalid input
fails closed. The session has a single 30-second absolute deadline, not
extended by partial input. Version 1 does not expose notebook names or read notes.

For version 2, send `JWMNS\x02` and acquire the same lock with `L`.
Only while held, send `M` once. The helper verifies that the configured
root still names the locked inode before and after inventory, then returns:

- `M`, followed by a four-byte big-endian payload length (at most 4 MiB);
- a four-byte big-endian note count;
- each entry: two-byte big-endian UTF-8 relative-path length (1–4096),
  exact path bytes, eight-byte big-endian file size, and 32 SHA-256 digest bytes.

No absolute paths or note bodies are transmitted. Invalid entries reject
the inventory before sending a frame. A truncated frame, disconnect, timeout
or extra request is failure; discard incomplete data and do not infer
deletions. The same 30-second deadline governs scanning and nonblocking
response writes, and `Q` or EOF releases the lock. The frame is an inventory
observation, not a committed receipt; no synchronization or write operation
is provided. The decoder returns a complete inventory only after checking the
entire frame, path scope, duplicate/ancestor entries and per-note/aggregate
limits. An incomplete, invalid or over-limit frame has no inventory value.
The 64 MiB aggregate cap is intentional in this phase; a larger notebook
is unknown, never an empty listing. The v2 frame does not authenticate a
persistent replica ID or notebook root: pair those identities independently
before a desktop preview can compare absence or acquire both guards. Use a
non-PTY OpenSSH channel with normal host-key verification.

## Explicit identity handshake (v3 development checkpoint)

Version 3 keeps the v2 manifest frame, limits, read-only operations and
absolute deadline. Before starting the helper, the operator provisions
`.jwm-notes-replica` in the selected local root: exactly 32 binary bytes,
two independently generated nonzero 128-bit tokens (replica then root).
The helper never creates or repairs this file. Symlinked, hard-linked,
malformed or absent identity files fail closed; the identity file is not
part of the note inventory.

Send `JWMNS\x03`; the response is `R` followed by exactly 32 identity
bytes, before locking. A prospective client must compare both observed
identities against independently provisioned trusted pairing records on
authenticated non-PTY SSH channels; no trust-on-first-listing or fallback
to v2 for a paired inventory. Refuse equal replica IDs or equal root
tokens even when the host aliases differ. Only then acquire locks in
replica-ID order. The helper rechecks the configured root inode and
identity before the lock acknowledgement and both before and after
manifest traversal; a mismatch ends the session with no manifest.
A fresh clone requires new tokens and deliberate pairing; these tokens
are not secrets, proof of hardware identity, or authentication. Two
different machines claiming an identical expected pair cannot be
distinguished by static tokens alone; ordinary SSH host-key verification
and operator provisioning remain mandatory. The client pairing validator
is transport independent, not a desktop transport client. No body transfer,
write, or sync UI is enabled.

## First-pair comparison (read-only development checkpoint)

The first-pair preview compares two complete, independently identity-checked
inventories with no presumed common base. In exact sorted path order it labels
identical notes, local-only and peer-only observations, differing bytes, and
visible file/directory ancestor conflicts across the two replicas. Differing
notes are not automatically resolved. An absent note in a manifest is not
proof that a destination path is free (empty directories and unrelated file
types are not listed). This preview never authorizes file publication or
deletion, and is not a durable common receipt. It must be invoked only on
observations obtained with both authenticated sessions locked; the desktop
transport client and write operation remain unimplemented.

## Owned channel preview (development checkpoint)

The Linux client coordinator consumes two already-started helper processes
with piped stdin/stdout and bounded or separately drained stderr. The
caller must establish each authenticated, non-PTY channel and supply the
trusted identity pair and absolute deadline before starting the processes.
The coordinator verifies both identities before locking either helper,
acquires in replica order, sends both inventory requests, and drains the
bounded frames concurrently. It will return no preview on a partial frame,
busy lock, mismatched identity, extra output, timeout, or failed child exit.
It sends Q to both and observes EOF plus successful exits before returning
an advisory comparison. Termination on error closes and reaps the owned
local processes; for SSH, remote cleanup depends on channel EOF/disconnect
or the existing helper deadline. No progress or common receipt is saved.
The desktop still needs trusted connection setup and UI integration; no
publication or deletion command is available.

## Explicit SSH preview command

Build both binaries with the same source revision and feature:

```sh
cargo build --locked --manifest-path crates/jwm_knowledge/Cargo.toml \
  --features local --bins
```

For a current-user installation, run the explicit installer from the
checkout on each participating Linux machine:

```sh
python3 scripts/install-notes-sync.py
```

It builds both executables together, verifies the staged pair, and switches
`~/.local/lib/jwm/notes-sync/current` to the new matched release in one
atomic operation. Previous releases are retained so an already-running
preview can still find its original sibling helper. A failed build or
incomplete stage cannot activate half of a pair. The installer does not
contact a peer, edit SSH settings, change PATH, or provision a notebook.
Use the absolute paths it prints for initiating previews and choosing the
peer helper. Alternatively, place `jwm-notes-sync-lock` beside
`jwm-notes-sync-preview` on the initiating machine, and independently
install the lock helper at the specified absolute remote path. Provision the two notebook identities
and a trusted SSH host key out of band. The client does not create
identities, discover or accept new host keys, or edit SSH configuration.
Use an explicit key usable without an interactive passphrase prompt, and
a dedicated known-hosts file containing the independently verified host
key for the intended host and port. The remote command requires a
POSIX-compatible login shell.

The pair configuration is a local JSON file of at most 16 KiB; replace
every example value with independently verified values. The identity
strings are the exact 32-byte provisioned tokens encoded as 64 hex digits
(the two values below are placeholders, not production identities):

```json
{
  "local_root": "/home/alice/Notes",
  "local_identity": "0101010101010101010101010101010102020202020202020202020202020202",
  "peer_identity": "0303030303030303030303030303030304040404040404040404040404040404",
  "peer_host": "notes.example.org",
  "peer_user": "alice",
  "peer_port": 22,
  "peer_root": "/home/alice/Notes",
  "peer_helper": "/usr/local/bin/jwm-notes-sync-lock",
  "known_hosts": "/home/alice/.ssh/notes_known_hosts",
  "identity_file": "/home/alice/.ssh/notes_key"
}
```

Run `~/.local/lib/jwm/notes-sync/current/jwm-notes-sync-preview /absolute/path/to/pair.json` (or the explicitly installed equivalent). It uses
noninteractive OpenSSH with strict host-key checking, no agent,
multiplexing, forwarding, user SSH configuration or PTY; local credential
file paths must be absolute literal paths without spaces or expansion
tokens. The same 30-second ceiling covers startup, both identity checks,
both locks, both inventories and normal closure. A failed session emits
no comparison on stdout. On success stdout contains one JSON object:
`{"preview_only":true,"entries":[{"path":"example.md","kind":"different"}]}`.
The other kinds are `identical`, `local-only`, `peer-only`, and
`path-conflict`. The paths are advisory observations, not write authority.
For a caller already holding a local notebook, add
`--expect-local-root <absolute-root> <device> <inode>` after the pair JSON
path. The values must be observations from the caller's opened directory.
The pair path must match, and the local helper independently checks the
same directory identity on the descriptor it opens and reauthorizes.
A copied replica token in a replacement directory cannot satisfy the old
witness. This is a local scope check, not a substitute for SSH authentication,
replica identity verification, or authorization to write.
With the scoped invocation only, append `--summary-json` for a compact
desktop-oriented result, e.g.
`{"schema":1,"preview_only":true,"counts":{"identical":1,"local_only":2,"peer_only":3,"different":4,"path_conflict":0}}`.
This is a single newline-terminated JSON object of at most 512 bytes; it
contains counts rather than note paths or contents. Both inventories
must still be complete and both lock sessions must close successfully.
The Linux `run_desktop_preview` worker boundary requires EOF, successful
child exit, strict schema validation, and the same opened notebook before
and after the child. It invokes only the fixed installed helper path,
bounds the output and observes a 30-second deadline and cancellation. It
owns a separate local process group and signals it before reaping the
leader, so a failed preview does not leave its ordinary local helper or
SSH client running. This does not bound uninterruptible filesystem calls,
prove a remote host has exited, or protect against an untrusted executable
escaping the group. The Notes command palette exposes `SSH 笔记同步预览` for an explicitly
scoped notebook opened from Files or with `jwm-notes --notebook /absolute/root`.
Choose the trusted pair JSON yourself; the app starts the read-only preview
on a background thread only after the selection. The modal shows the five
counts, distinguishes errors from an empty result, and can be cancelled or
closed without modifying the editor. Closing/replacing the modal cancels
its worker; results from a different notebook or session are discarded.
An ordinary unscoped Notes window does not offer this action. Counts classify
observed note paths, not writes or deletes; an empty successful result is
distinct from a failure or partial result. The original path-level output
remains available unchanged.
There is no automatic pairing, note body transfer, write, delete,
or durable common receipt yet.

## Non-overwriting local import primitive (development checkpoint)

The Linux knowledge library now has an isolated local destination primitive
for one explicitly selected **top-level** visible Markdown/text note (up to
the existing 8 MiB bound). It is used by the selected-pull library coordinator below, but not enabled by the CLI or Notes UI.
The future coordinator must retain both authenticated ordered locks, a trusted
root witness and identity, and recheck the offered source version/digest and
draft eligibility at the final callback. The primitive verifies the exact
offered bytes, uses anonymous private same-directory staging, fsyncs and rereads
the stage, then reauthorizes the destination before a kernel no-replace link.
It syncs the file and directory and rechecks the named file and root before
reporting a new publication. Unsupported anonymous staging or link support
fails closed; there is no overwriting fallback.

A late external create (even after staging), directory, symlink, hard-linked
target, differing existing bytes, wrong root, or cancellation cannot authorize
replacement. Existing matching bytes are re-observed, not overwritten or
duplicated. This is useful after a lost acknowledgement, but does not prove
the operation created those bytes and does not advance a common base. A link
followed by a failed durability or identity check is explicitly uncertain;
never delete the potentially published file to manufacture rollback. A process
killed before linking leaves no named partial note; after a durable publication
but before acknowledgement, exact reread can reconcile one existing note.
External writers can still edit or rename a root after any observation; no
claim of cross-host atomicity, durable journal, nested-path write support,
same-UID/root attacker isolation, or physical-device acceptance is made. The product preview remains read-only.

## Explicit read-only body offer (development checkpoint)

The lock helper supports an opt-in v4 protocol only when an operator starts
it with an absolute provisioned root, `--expect-root DEVICE INODE` and
`--allow-body-read`. Existing inventory-only v1–v3 launchers do not enable it; the explicit
selectable preview described below uses the v4 inventory only. Do not expose this mode to a peer who is only trusted for
inventory. SSH authentication and a trusted operator-configured root remain
required; the protocol identity is not an authentication credential.

v4 retains v3's identity hello and lock exchange. After one complete `M`
inventory, one `N` request may select a top-level visible Markdown/text
leaf from that exact offer: marker, big-endian u16 UTF-8 path length, path,
u64 offered byte count and 32-byte offered SHA-256. The successful reply
is `N`, big-endian u32 length, exact raw bytes (at most 8 MiB). It is
validated as one whole frame; incomplete, trailing or different bytes are
not success. The helper pins the single-link regular source with no-follow
resolution, checks the file version and name again after reading, and
reauthorizes root and provisioned identity before sending. Same-session
requests outside the manifest or repeated body requests fail closed.
The existing absolute 30-second session deadline also applies to the
body write; a blocked reader cannot extend the lock indefinitely.

After the complete body, a client may send one parameterless `V` to verify
the source immediately before an explicitly selected local publication.
The helper retains the exact readable descriptor, file version and locked
root witness from the body read. It rereads at most the offered size plus
one byte, checks the digest, name, single-link file version and root/replica
binding before responding with one `V` byte. A different inode with the same
bytes, changed metadata/content, disconnect, expired session, premature or
repeated `V` is not a successful witness. It emits no additional note content,
path or inode information. No other v4 endpoint is introduced.

This is a one-note read boundary, not a write, acknowledgement or common
base. The selected-pull coordinator verifies both identities/locks and
uses this fresh source witness plus draft eligibility in the final callback.
This is only a point-in-time observation: an external editor may still
change the source after the response; it cannot provide cross-host atomicity. A readable
notebook does not imply support for safe anonymous publication on the
destination filesystem. No fallback may overwrite or expose partial writes.

## Selected pull coordinator (development checkpoint)

The Linux library's `pull_selected_note` consumes a caller-owned, authenticated
v4 helper channel and an immutable local root witness, trusted pair identities,
and one explicitly selected path/size/digest. It acquires the local directory
and remote helper locks in replica-ID order, compares the selected offer to
a fresh complete remote manifest, and validates the bounded body before
anonymous staging. Before publication it checks eligibility, requests the
one-time source witness, and checks eligibility and the deadline again.
The original local root/identity is reauthorized by the import primitive.
A normal local lock release explicitly unlocks the owned description even
if a concurrent fork temporarily inherited it.

The private real-OpenSSH worker test also terminates only its own remote
helper command at three eligibility checkpoints in both replica-ID orders:
after the locked manifest and before requesting the body, after staging and
before the final source witness, and after the final source witness but
before local publication. The first two must refuse publication. In the
last case the already-witnessed immutable snapshot may be published locally
with failed release confirmation; the remote lock is no longer held and no
cross-host atomicity is implied. All original files and replica identities
remain unchanged and both locks must be reusable. This is controlled
helper-command loss over a private loopback SSH connection, not physical
network interruption or an independent-host test.

The operation's observation (`Published` or `AlreadyMatching`) and the
remote release acknowledgement are distinct. An EOF/exit failure after
publication must not erase the observed publication. Publication uncertainty
from the local primitive is also not a cancellation and must not trigger
automatic retry or common-base advancement. The caller must own the original
notebook's operation/result independently of its dialog and enforce draft
eligibility; this library API alone is not a desktop action or trusted
SSH configuration mechanism. Existing inventory-only routes and desktop
preview remain read-only.

## Explicit selectable preview (development checkpoint)

A body-enabled pairing can additionally declare `"peer_body_read":
{"device": 123, "inode": 456}`, with the trusted peer root device and
inode provisioned independently of the remote manifest. The ordinary v3
preview and desktop summary remain unchanged even with this field present.
An explicit scoped CLI invocation with `--offers-json` instead of
`--summary-json` requires that field and negotiates v4 on the peer helper
using the configured fixed root witness. It requests only the inventory,
never a note body or write.

The result includes counts and at most 128 sorted peer-only, top-level
visible Markdown/text offers, each with exact path, byte size and SHA-256.
It reports the total and number omitted; unlisted entries are never
interpreted as absent. Different contents, ancestor conflicts and nested
notes are excluded from selection. Observed peer-only does not prove a
vacant local filename (e.g. empty directories are not inventoried).
Output requires complete authenticated inventories, both lock releases,
successful child exits, and the original local root and identity still
matching. The worker-side `run_desktop_offers` boundary now accepts only a
complete bounded receipt after natural EOF, exit zero, and local root
revalidation. It rejects duplicate or unsorted paths, unsupported leaves,
invalid digests, contradictory counts, excessive bytes, and partial output.
In the desktop Notes command palette, **SSH 笔记同步预览** remains the
existing v3 summary; **SSH 远程笔记导入预览** opens an explicit v4-enabled
pair JSON choice. The second mode requires a new installed helper that
supports `--offers-json --expect-pair-sha256 DIGEST`: the desktop snapshots
the bounded regular config's exact SHA-256 and file version, the helper
checks the digest on the bytes it parses before starting either child,
and the original config and notebook are revalidated before returning the
result. Same-byte replacement during the observation is also refused.
The modal shows counts, four offers per page, the total and omitted count
and a short digest label. It is read-only; no note body is transferred.
A nested-only peer difference is expressly not an empty or identical
notebook. The display abbreviates long names, but the receipt retains
exact paths and full digests. Later confirmation must bind the selected
offer and the original trusted pairing, not refresh or replace either
automatically. The selected-pull coordinator reacquires
locks and rejects stale offers. Display returned versus total offers when
truncated, never select an omitted row, and require explicit re-selection
if the pairing configuration changes. Distinguish an occupied destination
(including a directory) from a changed remote offer; preserve any draft.

## Bound desktop selection worker (development checkpoint)

The desktop receipt now retains its original opened-notebook witness and
pair configuration privately. Its read-only accessors preserve the existing
preview UI. Only a returned row index can construct a `SelectedDesktopOffer`;
the resulting object owns the exact path, size, digest, local root witness
and pair configuration witness even after the preview is dismissed.
Selecting an omitted row is impossible through this API.

A separately confirmed selection can be passed to
`run_desktop_selected_pull` on a worker thread. It parses exactly the bounded
regular-file bytes matching the selected pair version and SHA-256; the shared
configuration parser and OpenSSH construction are also used by the preview CLI.
It checks local root and replica identity before opening the SSH channel;
there is no fallback to inherited SSH config, agent, PTY or v3 body access.
The supplied draft/scope eligibility callback and original pair witness are
checked before starting SSH and at the coordinator's read/publication gates.
The original 30-second deadline is not extended. The caller must retain
the result independently of the modal, not kill the worker on dismissal
or interpret a late cancellation as proof that publication did not occur.
A successful publication and failed remote release remain a distinct
result; an uncertain publication is not a safe retry.

The offers modal now supports explicit row selection by pointer, keyboard
or accessibility action. The detail pages retain the immutable returned
offer (not a path reconstructed from a shortened label), expose the full
filename, Unicode code points, byte count, full content SHA-256, original
notebook and pair paths and pair SHA-256. Returning to the same page creates
a new action revision; an earlier row or page action cannot select again.
A changed scope or pair is rejected at selection/navigation. The detail
view is still read-only: Enter on an unselected dialog cannot import, and
returning to the list or dismissal does not change the draft or files.

The default UI still only previews. This worker is not a background sync service,
automatic selection, remote write, or completed two-way synchronization.
An explicit confirmation action, draft/scope guard, independent operation
ownership, and native desktop acceptance remain necessary before exposing it.

## Desktop operation owner (development checkpoint)

`DesktopPullJob::start_confirmed` owns the exact selected offer and starts the
existing selected-pull worker off the GUI thread. Each eligibility checkpoint
issues a distinct one-use request. The owner must check the original live
notebook, draft and operation scope on each poll; a non-serviced or expired
request fails closed within one second and never authorizes a subsequent
checkpoint. Cancellation is a request, not a publication receipt. The owner
retains the terminal outcome independently of the dialog, including a
successful publication with failed release, uncertain publication, and worker
loss. In particular the window must not close or start another operation while
this one is pending, and the UI must not mutate the original scope behind an
in-flight permit. The worker still enforces the original 30-second transport
budget and ordered replica locks. There is no automatic retry.

The opt-in real loopback integration is
`cargo test --manifest-path crates/jwm_knowledge/Cargo.toml --features local --test notes_sync_desktop_job_ssh -- --ignored --nocapture`
on a non-root Linux test environment with OpenSSH server installed. This
generates private keys and roots, exercises both lock orders, denies all six
checkpoints independently, tests cancellation, missed polling, changed pair,
and a failed post-publication release, and verifies original bytes and both
locks. It is not a physical two-computer or desktop-input test.

The separately built `experimental-notes-import` feature connects the
owner to the Notes modal. Ordinary builds remain read-only. Only the final
page of an explicitly selected detail offers “导入新笔记”; stale action IDs,
unfocused Enter and repeated Enter cannot confirm. The caller requires a
settled saved draft (no automatic save), and freezes this window's editor,
save, drop, async dialog and close routes until the independent owner reports
a terminal result. Close during import requests cancellation instead of
closing the window. Successful/uncertain publication refreshes only the
original matching notebook without opening or altering the draft. The
result remains visible until explicitly dismissed.

For isolated App + real SSH acceptance build the matching knowledge helpers
and run the opt-in offscreen App test:

```sh
cargo build --locked --manifest-path crates/jwm_knowledge/Cargo.toml --features local --bin jwm-notes-sync-lock --bin jwm-notes-sync-preview
state=$(mktemp -d)
trap 'rm -rf -- "$state"' EXIT
mkdir -m 700 "$state"/{state,data,config,cache,runtime}
JWM_SYNC_TEST_STATE="$state" XDG_STATE_HOME="$state/state" XDG_DATA_HOME="$state/data" XDG_CONFIG_HOME="$state/config" XDG_CACHE_HOME="$state/cache" XDG_RUNTIME_DIR="$state/runtime" JWM_SYNC_TEST_HELPERS="$PWD/crates/jwm_knowledge/target/debug" cargo test --locked --manifest-path crates/jwm_apps/Cargo.toml --lib --features accessibility,experimental-notes-import sync_import_real_ssh_pointer_path -- --ignored --nocapture
```

The private X11 gate `Notes experimental SSH import (private X11)`
uses a separately built experimental binary, independent GTK AT-SPI
positive receipt, actual keyboard/pointer navigation and the real pair
chooser. It compares every displayed identity field against the exact
selected fixture, then tests unfocused Return without publication, final confirmation,
both lock orders, and a controlled late WM_DELETE_WINDOW after publication
but before remote release acknowledgement. After dismissing the terminal
receipt it checks the imported row and explicitly edits/saves the original
synthetic draft in the same window. The helper-only preflight verifies the
exact offer without writing; it is not a substitute for this native gate.
All keys, notes, runtime directories and the session bus are isolated;
only synthetic screenshots and receipts are retained. The controlled
remote nonzero exit is not a physical network disconnection.

This is an experimental, explicitly compiled control and not a default
release feature. Do not enable it by default before the native desktop and
independent-replica acceptance below.

## Required acceptance before enabling writes

On two independent Linux replicas over real OpenSSH: simultaneous opposite
directions and overlapping pairs; second lock busy and immediate retry after
release; helper killed during transfer and after commit before acknowledgement;
disconnected timeout; UTF-8 note names and exact bytes; stale local revision
and dirty drafts; external edits during apply; concurrent offline diverging
edits; first-sync name collision; missing prior path; same-host aliases and
cloned replica IDs. Smoke tests must distinguish kernel/transport behavior from
desktop integration and from a physical two-computer run.
