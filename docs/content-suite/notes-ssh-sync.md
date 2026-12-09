# Notes: paired SSH sync, staged implementation

Only the transport-independent planner and lock ordering are implemented by
this slice. It does not connect to a host or modify a notebook.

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
- Use a stable private lock inode on each host's local filesystem. Open relative
  to the verified control directory without following symlinks, verify file
  identity and permissions; never unlink/recreate the lock to clear Busy.
  The remote helper owns the kernel lock for its live serving process and the
  local guard owns the local one. Release on explicit cancel, EOF, or bounded
  remote inactivity after operations are stopped; no expiry-based lock stealing.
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

## Required acceptance before enabling writes

On two independent Linux replicas over real OpenSSH: simultaneous opposite
directions and overlapping pairs; second lock busy and immediate retry after
release; helper killed during transfer and after commit before acknowledgement;
disconnected timeout; UTF-8 note names and exact bytes; stale local revision
and dirty drafts; external edits during apply; concurrent offline diverging
edits; first-sync name collision; missing prior path; same-host aliases and
cloned replica IDs. Smoke tests must distinguish kernel/transport behavior from
desktop integration and from a physical two-computer run.
