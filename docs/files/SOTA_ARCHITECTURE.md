# JWM Files SOTA architecture

The target is a Linux file workspace with bounded background work, durable
operation history, a shared provider model, and an authorized interface for
JCompanion. This design starts from master
`1b3907f23603714289df6b2164b20871f97243ab`. The
[gap report](SOTA_GAP_REPORT.md) and [acceptance matrix](SOTA_ACCEPTANCE_MATRIX.json)
track implementation and the evidence for each release requirement.

## Module ownership

| Target module | Current owner and migration |
| --- | --- |
| `jwm-file-core` | Keep native names, metadata, cancellation, directory handles, and the existing local primitives in `crates/jwm_file_core`. |
| `jwm-vfs` | Extend the current `Location` and listing boundary to provider-scoped locations. Keep the native-byte local path adapter for existing callers. |
| `jwm-file-ops` | `crates/jwm_file_ops` provides typed durable intents, no-replace regular-copy execution for normal GTK transfers and read-only restart checks. Extend queue and intent dispatch to other mutations, and build undo policy on the same service. |
| `jwm-file-index` | Extend `crates/jwm_file_index` from its bounded process-local FTS5 name index. Keep the exact-name and stale-generation behavior for existing searches. |
| `jwm-file-preview` | Extract the existing bounded readers, image decoder and GTK scheduling contracts as formats need a shared preview service. Keep GTK texture ownership in the UI. |
| `jwm-file-metadata` | Share typed MIME, EXIF, tags, stat and permission observations. Fonts, widgets, and MIME launching belong to their existing consumers. |
| `jwm-file-provider` | Implement local and GIO adapters for VFS and use provider capability and identity types to drive SSH, SMB, WebDAV, archive, and other network backends. |
| `jwm-file-security` | Consolidate opened-handle and mount checks, permission mutation, and authorization of operations, using the current Linux implementations. |
| `jwm-file-ui` | Continue using `crates/jwm_files` as the GTK client and composition root. Reuse its per-display instance, virtual rows, tabs, progress UI, and file-manager service. |
| `jwm-file-ai` | Integrate scoped evidence and plan APIs with JCompanion. Pass authorized intents to the same operations service the GTK client uses. |

The names describe ownership boundaries. Introduce modules in the current
workspaces and extract a crate when a second consumer or a dependency boundary
requires it. Preserve the installed `jwm-files` and `jwm-files-default`
entry points and existing on-disk formats during migration.

```mermaid
flowchart TD
    GTK[GTK Files and FileManager1] --> API[Typed workspace API]
    Agent[JCompanion and JTerm] --> API
    API --> Ops[Operation service]
    API --> Search[Search and index]
    API --> Preview[Preview scheduling]
    Ops --> Journal[Private SQLite WAL history]
    Ops --> VFS[Provider-scoped VFS]
    Search --> VFS
    Preview --> VFS
    VFS --> Local[Linux local provider]
    VFS --> Remote[GIO and remote providers]
    VFS --> Archive[Archive provider]
    Local --> Security[Opened handles and identity checks]
```

## Operations and recovery

The service admits typed operations with an operation ID, source observations,
destination, conflict policy, cancellation reason, and recovery policy.
Admission resolves provider capabilities and reserves resources before the
worker starts. A retry carries the same operation ID and checks the prior
durable state. The service serializes overlapping application mutations and
validates endpoint and parent observations at filesystem boundaries because
external processes can still modify the namespace.

Use a private, versioned SQLite WAL store for intents and outcomes. Keep
filesystem mutations and their receipts explicit. The transaction state machine
progresses through `Created`, `Prepared`, `Running`, `Committing`, and
`Completed`, with `Failed`, `Cancelled`, and `NeedsRecovery` as distinct
outcomes. A process can die after a filesystem change and before the state
update. Persist enough context for a fresh process to inspect that stage,
including native names, provider and parent identity, and scoped staging
ownership. A recovery worker must acquire the applicable lease before it
changes any state. Treat changed, offline, and ambiguous observations as
review-required. Recovery must preserve the artifacts needed for that review.

For local copy, write private staging, verify the expected source and payload,
sync the file, publish without replacing a competing entry, and sync the
destination directory before acknowledging durable completion. For a
cross-mount move, verify and sync the published destination before any source
retirement. Record stages around source hold, retirement, and final cleanup.
Use no-replace commits and verify held handles when reporting outcomes.
An explicit replace policy needs a separately retained prior object and
tested recovery behavior before the service exposes it. Adopt these semantics
in ordinary copy, cut, drag, Trash, restore, rename, batch and archive command
paths one at a time, migrating the GTK queue from closures to typed intents.

Undo and redo are new linked operations with fresh identity checks and
recorded outcomes. Expose them only where the previous operation has retained
enough state for a reversible step. A stale or reused name requires explicit
resolution. `FileIdentity` currently contains device and inode. It supports
validation while a verified handle is held. Recovery must account for inode
reuse, hard-link aliases, mount changes, metadata changes and provider
reconnects before considering a mutation.

## Listing, providers, previews, and indexing

- **Listing.** Keep scan generation and cancellation at the UI boundary and
  publish provisional rows with their originating generation. Revalidate the
  selected directory on commit. Keep provider I/O on workers, coalesce watch
  events, and give visible rows priority for metadata and thumbnail work.
  Track scan, model attach, first useful paint, scroll frames, and memory as
  separate measurements. Bound background workers, caches and pending work
  across windows.
- **Providers.** Preserve `OsString` for local names. Use structured
  provider and location identifiers for remote URIs and archive members.
  Define capabilities for enumeration, range reads, writes, cancellation,
  notifications, no-replace publication, durability, permissions, and
  reconnect. The service consults those capabilities to permit an operation
  and interpret its receipts. Cross-provider transfer streams through a
  bounded stage. Offline, partially successful, and unsupported operations
  have typed outcomes. The desktop credential service or provider owns remote
  authentication, with no credentials stored in the operation history.
- **Preview.** Route requests by format and capability. Include file version,
  viewport, cancellation and resource limits on each request. Return
  pages, tiles, or bounded content for GTK to render. Reuse the current JPEG
  downscale and image cache. Put complex external decoders in a restricted
  worker process with deadlines, byte and pixel limits, and constrained file
  access. Editing uses a separate save intent that checks the opened version
  again before publication.
- **Search.** Keep name-only search available in unindexed folders. Persistent
  content indexing is opt-in by root, with exclusions, pause, remove, CPU and
  space controls. Update from coalesced watches, invalidate on dropped events,
  and revalidate stale hits. Store FTS5 metadata and document indexes separately
  from the operation journal. A semantic adapter consumes user-approved
  local content under the same exclusion and retention policy.

## Desktop and JCompanion boundaries

The process composition root binds GTK, session launch, `FileManager1`, GIO
and portals to typed workspace commands. Keep the existing directory-default
transaction as the owner of user association changes. Verify upgrade,
recovery and uninstall against associations edited externally after Files was
enabled. Native X11 and Wayland probes, mainstream desktop VM acceptance,
and application-level receipts are separate forms of evidence.

JCompanion starts with read-only, root-scoped discovery. It returns concrete
file evidence and a canonical operation plan containing exact items and before
and after state. Its approval binds to that plan and permission scope and is
checked again at execution. The operation service owns cancellation, receipts,
audit, rollback decisions, and preview of conflicts. The agent accesses typed
tools, and local contents stay local by default.
