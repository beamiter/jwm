# Files operation service

This independent workspace shares the core `DirectoryHandle`, `FileIdentity`,
`Cancellation` and regular-file copy implementation. SQLite persists operation
intent, revision history and typed publication evidence. `OperationService`
provides short mutex-protected access to that store for concurrent file workers.

Obtain the state root through `jwm_file_core::open_files_operation_state_root` with the
existing home/XDG configuration. `OperationStore::open(&state_root)` creates or
opens the private `jwm-files-operations-v1` namespace. Migration to schema v5
retains existing v1 through v4 rows, keys, revisions, native paths and stable IDs.
Unknown versions and conflicting migrations fail without discarding history.

Independent services can open the same database, including on separate displays.
They retain shared namespace protection, use SQLite transactions for writes and
read transactions for coherent snapshots. A separate private initialization
lock serializes the first WAL setup and migration, with a five-second wait bound.
It is released before filesystem work. The per-service mutex is also released
during copy staging and publication. Opening a service provides no evidence that
another operation or executor has stopped.

`OperationStore::open_existing` returns `None` when the namespace or database is
absent. It opens existing history with SQLite read-only access and performs no
schema migration or namespace/database creation. SQLite's Unix WAL reader can
maintain its shared-memory sidecar. This API therefore supplies read-only file
operation semantics and does not promise zero ancillary SQLite metadata writes.
A v1 observer reports missing typed publication evidence conservatively.

The durable states are Created, Prepared, Running, Committing, Completed, Failed,
Cancelled and NeedsRecovery. The copy executor uses `enter_copy_publication` to
persist the exact staged identity and gate revision atomically with Committing,
before the core attempts the destination link. `record_copy_outcome` atomically
records final state and a matching `CopyObservation` when sync is confirmed.
The observation preserves full-width identity, size, timestamps and nanoseconds.

Committing carries `EffectState::Uncertain`. Completed requires the executor's
Confirmed claim. Failed or Cancelled requires an explicit NoChange claim,
including when the executor proves a publication attempt had no effect. User and
system cancellation origins persist separately. Unresolved publication remains
NeedsRecovery. A failed state commit retains the caller's typed filesystem
receipt so that a database failure cannot erase the observation of publication.

`execute_local_copy` and `OperationService::execute_local_copy` invoke the real
core regular-file copy path. `OperationService::execute_mutation` admits
identity-guarded namespace workers through a durable Committing gate. The
worker runs after releasing the journal mutex and returns the observed effect
and its native receipt. A failed final log write preserves both for review.
Known and archived request keys never execute filesystem work.

`execute_mutation_recording` can persist requested parameters at the gate
before the worker runs. When a worker verifies the produced entry, it can
supply a typed `NamespaceOutput`. Its native leaf and exact identity are
committed atomically with the final transition, including names selected by
archive or keep-both operations. Startup review of an interrupted record
continues to use the evidence that was actually committed.

`execute_mutation_checkpointed` supplies a durable callback for filesystem
boundaries. A worker saves the exact native candidate and staged identity
before each no-replace publication. It may choose a different candidate
after a definite collision. The store retains the latest candidate and counts
attempts without reducing the worker's name-collision range.

Cross-volume move workers can record a separately verified and synced
destination before reserving the source hold. The hold checkpoint records
the native private path and original source identity before source rename.
An unsuccessful checkpoint blocks the corresponding write. Restart review
can inspect a checkpointed target and an unresolved source hold in place.
The observations preserve uncertainty and leave the logged state unchanged.

New service workers take a bounded request-key lease before admission and
hold it through execution. The record stores the verified lock inode and
device. A recovery observer opens the existing lease, checks its identity,
and offers actions only after obtaining it. A copied database, a replaced
lock, an active worker, or an older record without lease evidence cannot
authorize a recovery action.

`prepare_recovery` reads the journal and existing lease to return an exact
plan for explicit confirmation. It can close an interrupted operation that
never entered publishing, or restore a bound cross-volume source hold
before source deletion began. The latter
revalidates the held entry and both original directory identities and uses
a no-replace rename. The published copy is preserved. Recovery rechecks the
confirmed plan, its revision and current endpoints under the lease immediately
before applying it.

Schema v6 records a post-sync witness for each verified local rename or
same-mount move eligible for history Undo/Redo. The witness includes the inode,
size, timestamps, mode, owner, group, and link count. `prepare_reversal` reads an
exact plan without accessing the recorded volume. `apply_reversal` checks
the plan under the original request lease, verifies the current source and
both parents, and journals a linked operation before attempting the
no-replace rename. A confirmed child supplies the witness for the next
direction. An uncertain child pauses the lineage for review. A completed
record from an older schema keeps its history and has no reversal witness.

Schema v20 records the completion order of file operations in the same
SQLite transaction as the confirmed result. `prepare_recent_reversal`
selects the latest applied operation for Undo or the latest eligible Undo
for Redo. Each shortcut plan binds the completion sequence and the exact
lineage. Child admission rechecks both inside its write transaction. A
confirmed forward operation clears the redo branch. A selective reversal
from History updates the tracked root and replaces the preceding redo branch.

The shortcut tracks up to 64 recent roots. A pending or unresolved operation,
an unsupported latest action, or an expired proof yields `Unavailable`.
Verified single renames and same-mount moves can use shortcuts. Individual
batch members retain their exact per-record History action. Completed
pre-v20 records remain available in History and mark the boundary of
shortcut completion order.

Schema v21 allows an ordinary single regular-file Copy to save the synced
output observation, its SHA-256, and the identity of a private vault in the
target directory. Undo moves that copied inode into its reserved slot. Redo
moves it back to the exact published name. Both directions recheck the
digest and vault under held descriptors and use a no-replace rename. The
root's copy source stays outside the reversal, including after deletion.
The linked Move uses the existing candidate and synced checkpoints.

History keeps the root and its latest Undo record while the copied inode is
held, even after the global redo branch changes or ages out. The retained
file occupies its original filesystem space. A copy that finishes with no
verified vault and content proof remains successful and unavailable for
reversal.

Schema v22 records a batch rename as one typed root with an immutable plan
of changed native names in dependency order. Root admission persists the
plan and reserves room for its members. Member admission binds its exact
source, destination, and ordinal in the same transaction as the operation
record. The session holds the root lease and records the member publication
candidate before executing the rename. Each verified member contributes its
own post-sync namespace witness.

After restart, `inspect_rename_batch` reads the plan and durable results.
An interrupted root can be closed with fresh confirmation once every
attached member has a conclusive journal result. Closing updates the group
record and leaves unattempted members untouched. A member with an unresolved
result keeps the group available for review. Retention keeps incomplete groups
and expires terminal groups as one unit.

Schema v23 stamps each newly attached rename member with its publication
protocol in the admission transaction. Its worker records the exact
publication candidate before it invokes rename. After directory sync and
verification under the held inode, the worker persists the witness before
the terminal operation record. History can close a stamped interruption
with a clean journal before the publication candidate, or finish the journal
from the exact synced witness. Both actions check the batch lease and the
member lease, consume a fresh confirmed plan, and leave the filesystem as
observed. A candidate without its synced witness remains available for
review. Existing unstamped member records retain their previous recovery
scope.

Schema v24 links explicit batch Undo and Redo attempts to their original
rename batch. The cohort consists of the original members with confirmed
namespace witnesses. Undo uses reverse execution order and Redo uses forward
order. The approval binds the logical root, exact paths, member witnesses,
and the latest attempt. The service holds the original root lease and uses
the v23 publication and sync protocol for each inverse member. The last
confirmed witness for an inode tracks selected hardlink aliases through
subsequent renames.

An interrupted attempt preserves confirmed members through reload and
retention. After its outstanding member records are resolved and its
physical batch is closed, History can prepare the remaining members in the
same direction. A fully confirmed cohort enables the opposite direction.
Legacy scoped Undo claims the same root and records its own eligibility
before mutation. The explicit grouped action is available through History.

Schema v7 additionally requires new reversal children to commit an exact
publication candidate before the rename. The core revalidates the same held
inode and parents after that journal write. The service saves a second checkpoint after
the rename, directory syncs, and verification. When both the original and
child leases prove the workers are absent, recovery can close a child that
never reached the publication checkpoint or finish the journal using its
synced witness. Both actions require confirmation and write only the journal.
Between the checkpoints, the child remains available for read-only review.

Schema v8 lets ordinary regular-file copies save their private staging directory,
payload inode, source observation, and synced byte offset before publication.
Each offset follows the payload sync. An interrupted Running copy can be resumed
after explicit confirmation under its original lease. A durable claim invalidates
older confirmation plans. The same operation and staging inode are used through
prefix verification, continued writes, and the no-replace publication gate.
The destination can still be inspected separately once publication is uncertain.

Schema v9 saves a regular copy's verified output immediately after syncing both
directories and before the final state update. If the final update is interrupted,
explicit recovery can finish the journal from that witness, even with the volumes
unavailable. A gated copy with its complete private payload still present can
also be approved for publication. The worker binds the old gate and exact payload,
compares the full content with the unchanged source, and requires a free name.
An existing target backed only by a publish marker stays in review.

Schema v10 uses the private byte checkpoints for regular moves across mounts.
It binds a verified and synced destination before entering source retirement,
then records a separate receipt after source unlink and directory sync. A
confirmed recovery holds the original request lease and resumes under the
same operation ID. It can continue staging, publish an intact private payload,
or start retirement from a verified destination while the source is still at
its original path. A source-retirement receipt can finish the journal after
restart. The retained-source recovery remains available for eligible holds.

When a regular move has already bound a private source hold, its exact lease
and a new confirmation can continue through that same hold. The worker can
adopt the recorded regular file or take the unchanged original into the
recorded empty directory before deletion starts. It reconfirms the recorded
delete gate, compares complete bytes with the exact synced destination, and
persists retirement only after the unlink and source-directory syncs.

Schema v15 records the exact held file, source and destination directory
identities, and verified SHA-256 before deleting a regular source. If the
worker stops after unlink, continuation can verify the now-empty bound hold
and published file, then sync the source directories and record completion.
Older delete-marker-only records with a missing held file stay in review.

Schema v11 records directory-copy staging through a bounded manifest digest,
the exact wrapper and directory identities, and member receipts. Explicit
recovery keeps the operation lease and verifies the saved source and copied
prefix. A recorded member candidate gives the worker an exact item to check
before continuing. A confirmed root sync can finish the journal, including
when the recorded directories are offline. At an unsynced root gate, an
explicit continuation can publish the exact complete private tree, or verify
the entire bound tree already at the target and sync it for a fresh receipt.
It reuses the original candidate identity and gate. Unknown staged entries
and changed publication evidence stay in review.

Schema v12 records the active regular member's byte checkpoint inside a bound
directory-copy workspace. Its private payload, sync offset and publication
gate belong to that member. Once the work item has been verified and synced,
the journal atomically advances it to the outer member candidate. Resume uses
the original operation lease, tree, workspace and payload identities. A
partially written member can continue from its verified byte prefix, and an
already linked work item can be verified and synced before the handoff.

Schema v13 binds the original folder observation to the staged tree for
cross-mount moves. The copy prefix, member bytes and root publication can
continue under the original lease. A synced destination remains intermediate
until the original tree is checked in its bound hold, removed and synced.
A durable source-retirement receipt can finish the journal. Before deletion
starts, the retained-source recovery remains available for an intact hold.

A bound folder hold can also continue after confirmation. The worker checks
the complete relocated source manifest and the exact synced destination.
Before the delete marker, an exact original can enter the recorded empty
hold. After the marker, continuation can use the complete held tree and
reconfirm the same gate for older records.

Schema v14 saves a sealed tree-retirement manifest before deleting the first
source member. The operation records one pending removal at a time and only
advances after syncing that member's exact parent directory. Recovery verifies
the remaining source tree and all published counterparts, including the hashes
of files whose originals are gone. It can retry the pending removal or verify
its absence and record a fresh directory sync. The root has its own gate and
receipt. An unexpected absence, replacement, or missing manifest leaves the
operation open for review.

The operation database binds each manifest file by identity, size and SHA-256.
The private manifest directory is capped at 80 MiB per file and 1 GiB in total.
A file left behind before its database binding is saved can count toward that
quota. Recovery accepts only a file sealed by the original operation record.

Schema v16 records cross-mount symlink moves with the source observation, raw
link target bytes, private staging directory and exact publication candidate.
Confirmation reuses that candidate at the staged or final name and verifies
the source and destination directories. The journal binds the source hold
and unlink evidence before removing the original link. An interrupted
unlink can be verified and synced from the original empty hold. The target
bytes are read directly from the symlink.

After the saved publication gate, Files can record a fresh sync for a regular
file, symbolic link or complete tree already at the recorded target name,
including when the saved private staging directory is absent. The original
source and published candidate must match the typed record and its content
checks. A replacement staging directory or changed candidate leaves the
operation in review.

Schema v18 supports an explicit restaging action for a lost private stage and
its missing target name. It applies to regular and tree copies, and to regular,
tree and symlink cross-mount moves before any source hold or deletion. The first
durable checkpoint of the replacement stage archives the old binding and
advances the generation under the same operation ID and lease. Both names must
be absent at that checkpoint. The fresh stage uses the saved source witness.
Subsequent recovery uses the replacement stage and its current publication gate.

Schema v19 extends this recovery to regular file, tree and symlink moves whose
intact source is already in a bound hold and whose deletion has yet to start.
The original name may contain a different item. Recovery checks the held file's
saved observation and SHA-256, the original directory manifest, or the symlink's
exact target bytes. The first durable checkpoint archives the old binding and
records the held source for the new attempt. After the new target is verified
and synced, the journal rebinds the same hold and resumes source retirement.
A replaced tree's old retirement manifest is eligible for cleanup after the
new stage is durable. The cleanup record survives history pruning and removes
only the exact sealed manifest.
A regular file held before its digest was recorded can still be restored to a
free original name. Missing both destination names after deletion has started
requires review.

Schema v17 records whether tree staging preserves groups of hard-linked names.
An alias candidate refers to the first copied inode in that group. Copy recovery
verifies the names and link count already present in the staged tree before
continuing. During a move, the source-removal receipt advances both the directory
cursor and the affected link group's observation in one transaction. Recovery
can verify one pending removal against a surviving in-tree alias. Other paths
to the same source inode remain in place. Older staged copies use their saved
format and can finish copying as recorded. A move with mismatched source and
target link groups retains the source for review.

Folder operations can use a private staging directory inside an eligible
sticky shared target. Recovery checks the live target owner and permissions
before writing. For a shared target, the move worker also checks permissions
on the copied tree before removing the source. The journal continues to use
the existing staging and retirement records.

For ordinary displayed locations containing `..` or symlink aliases, capture
`LocalCopyJournalPaths` from the already-held parent descriptors before issuing
a key. The same captured paths are reused on retry and are bound to those parent
identities. Persisted intent uses resolved native paths while the actual core
executor retains its original displayed-path checks. The strict store API keeps
rejecting unresolved parent-traversal paths.

`get`, bounded `list`, `history`, `recovery_candidates` and `read_copy_evidence`
read recorded facts. `copy_review_state` captures status, history and evidence in
one SQLite snapshot. `snapshot_local_copy_review` converts that snapshot to an
immutable review object. Its filesystem `inspect` step runs after the service
mutex is released. It distinguishes absent, replaced, changed and inaccessible
routes. Recorded paths, identities and observations authorize no deletion,
overwrite, retry or repair. Historical v1 gates without typed evidence remain
ambiguous.

`snapshot_namespace_review` uses the stored gate and exact destination parent
to inspect current targets. It checks the recorded output identity when one
was saved. For a same-device move or rename it can also compare the target to
the recorded source. Review leaves the operation state unchanged.

## Explicit retention and replay protection

Normal long-running clients use `issue_request_key` and `create_issued`. Issued
keys combine a database epoch with a durable monotonic counter and can be saved
using `to_bytes`/`from_bytes`. The service rejects keys from another database or
beyond its issued range.
An already issued token cannot return through the legacy raw-key API as a new
request, including after a terminal record has been retired.

The client explicitly calls `retain_terminal(TerminalRetention { keep_recent })`
to retain that many terminal operations with the highest operation IDs. Active,
uncertain and inconsistent records retain their complete status, sources,
history and evidence. A recent or unresolved reversal retains its root. A
retained root keeps its latest successful reversal witness. SQLite commits the
entire retention update atomically.
No source or destination filesystem entry is touched.

When older issued terminal records are removed, a durable expiration watermark
covers their sequences. Unused old keys below that watermark also expire. Every
expired request is rejected with `ExpiredRequest` and performs no file operation.
An existing active or ambiguous record is looked up before that watermark and
continues to return Known. A caller must preserve its retry key and surface an
expired result. It must not silently allocate another key to replay uncertain
work. Later SQLite operation IDs continue increasing after retention.

The compatibility `create([u8;16], intent)` API accepts arbitrary legacy keys.
Retiring these terminal rows preserves a permanent compact tombstone. Reusing
one returns `CreateResult::Archived` and blocks execution for every intent. The
original discarded intent cannot be compared with a newly submitted intent.
Archived is historical information and does not report success for that new
submission. At most 4,096 legacy keys can be accepted over the database lifetime.
Issued-key clients continue after that compatibility budget is exhausted.

There is no automatic retention in the store. Application policy must call the
explicit retention API before the 4,096 retained-operation capacity is reached.
Full capacity returns an error and preserves active or ambiguous records. Each
operation also has limits of 128 sources, 64 events, 2,048 detail bytes and 4,096
path bytes. Read pages contain at most 100 records. SQLite page growth is limited
to 16,384 pages and reused pages support bounded retained history.

## Durability and storage boundary

SQLite uses WAL, synchronous FULL and foreign keys. State/evidence/history writes
use immediate transactions. Namespace creation and post-commit metadata are
fsynced before verified success. `CommitUnverified` and
`NamespaceSyncUnverified` preserve failures beyond the commit boundary. Inspect
the stable request key and revision before deciding what happened. Filesystem
effects and SQLite commits have separate durability boundaries.

All namespace artifacts must be owner-only regular files with one hard link.
Symlinks, foreign artifacts and permissive modes are rejected. SQLite NOFOLLOW
requires a resolved pathname because it rejects `/proc/self/fd` links. All resolved
ancestors are checked with nofollow directory opens and must belong to root or
the current UID, with no group/other writes. Root-owned sticky directories such
as `/tmp` are allowed. The resolved final directory must match the held identity.
This excludes replacement by a lower-privileged UID.

The stock SQLite Unix VFS opens WAL and shared-memory sidecars by pathname.
Same-UID and privileged tampering are outside this storage boundary. The service
requires a local filesystem with reliable SQLite locking, shared memory and
fsync semantics. Actual device failure, power loss and external restoration of
older database backups need separate system-level validation.

## Verification

```sh
cargo +1.92.0 test --locked --manifest-path crates/jwm_file_ops/Cargo.toml
cargo +1.92.0 clippy --locked --manifest-path crates/jwm_file_ops/Cargo.toml \
  --all-targets -- -D warnings
cargo +1.92.0 test --locked --manifest-path crates/jwm_file_ops/Cargo.toml \
  tests::explicit_retention_bounds_long_running_issued_work_and_preserves_active_rows \
  -- --exact --ignored
```

Tests cover native-byte round trips, full-width identities, key and revision
replays, terminal/uncertain transitions, cancellation, paging/capacity, storage
attacks, v1 migration and read-only observation, concurrent first open and
independent connections. SQL faults verify atomic evidence and retention
rollback. Actual core copies test cancellation, existing destinations and state
commit failures. A blocked staging worker demonstrates that another copy,
retention and duplicate requests can access the service concurrently.

Abrupt child processes exit without SQLite/Rust cleanup at each durable state
prefix while a writer transaction is unfinished. Reopen verifies the committed
state and history. The separate opt-in retention stress crosses 4,096 total
operations while retaining live and ambiguous jobs and rejecting expired keys.
These checks cover process interruption on the test filesystem. Storage-device
disconnects and real power loss need a filesystem fault-injection environment.
