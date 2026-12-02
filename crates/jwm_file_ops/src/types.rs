use jwm_file_core::{
    CopyObservation, FileIdentity, NamespaceObservation, RegularCopyCheckpoint,
    TreeCopyStageCheckpoint,
};
use std::{ffi::OsString, path::PathBuf};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OperationId(pub i64);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(i64)]
pub enum OperationKind {
    Copy,
    Move,
    Delete,
    Trash,
    Restore,
    Rename,
    CreateDirectory,
    SetPermissions,
    CreateFile,
    CreateSymlink,
    CompressArchive,
    ExtractArchive,
    CopyTree,
    CopySymlink,
    Duplicate,
    CopyWithRecord,
    BatchRename,
}

impl OperationKind {
    pub(crate) const ALL: [Self; 17] = [
        Self::Copy,
        Self::Move,
        Self::Delete,
        Self::Trash,
        Self::Restore,
        Self::Rename,
        Self::CreateDirectory,
        Self::SetPermissions,
        Self::CreateFile,
        Self::CreateSymlink,
        Self::CompressArchive,
        Self::ExtractArchive,
        Self::CopyTree,
        Self::CopySymlink,
        Self::Duplicate,
        Self::CopyWithRecord,
        Self::BatchRename,
    ];

    pub(crate) fn stored(self) -> (i64, Option<i64>) {
        use OperationKind::*;
        let base = match self {
            CreateFile | CreateSymlink | CompressArchive | ExtractArchive => CreateDirectory,
            CopyTree | CopySymlink | Duplicate | CopyWithRecord => Copy,
            other => other,
        };
        // v22 roots are discriminated by their atomically stored plan table.
        if self == BatchRename {
            return (Rename as i64, None);
        }
        (base as i64, (base != self).then_some(self as i64))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(i64)]
pub enum OperationState {
    Created,
    Prepared,
    Running,
    Committing,
    Completed,
    Failed,
    Cancelled,
    NeedsRecovery,
}

impl OperationState {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    pub(crate) fn permits(self, next: Self) -> bool {
        use OperationState::*;
        matches!(
            (self, next),
            (Created, Prepared | Failed | Cancelled | NeedsRecovery)
                | (Prepared, Running | Failed | Cancelled | NeedsRecovery)
                | (Running, Committing | Failed | Cancelled | NeedsRecovery)
                | (Committing, Completed | Failed | Cancelled | NeedsRecovery)
                | (
                    NeedsRecovery,
                    Prepared | Completed | Failed | Cancelled | NeedsRecovery
                )
        )
    }
}

/// A claim by the filesystem executor, never filesystem evidence on its own.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(i64)]
pub enum EffectState {
    NoChange,
    Uncertain,
    Confirmed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(i64)]
pub enum CancellationOrigin {
    User,
    System,
}

/// Historical identity observation. Revalidate held filesystem handles before use.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileReference {
    pub path: PathBuf,
    pub identity: FileIdentity,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Destination {
    pub directory: FileReference,
    pub name: Option<OsString>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OperationIntent {
    pub kind: OperationKind,
    pub sources: Vec<FileReference>,
    pub destination: Option<Destination>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OperationRecord {
    pub id: OperationId,
    pub request_key: [u8; 16],
    pub intent: OperationIntent,
    pub state: OperationState,
    pub revision: u32,
    pub effect: EffectState,
    pub cancellation: Option<CancellationOrigin>,
    pub detail: String,
    pub namespace_output: Option<NamespaceOutput>,
    pub mutation_progress: MutationProgress,
    pub copy_staging: Option<CopyStagingEvidence>,
    pub copy_sync: Option<CopySyncReceipt>,
    pub move_regular: Option<MoveRegularEvidence>,
    pub move_symlink: Option<MoveSymlinkEvidence>,
    pub regular_retirement: Option<jwm_file_core::RegularRetirementEvidence>,
    pub move_tree: Option<MoveTreeEvidence>,
    pub tree_retirement: Option<TreeRetirementEvidence>,
    pub restaging: Option<RestagingEvidence>,
    pub held_restaging: Option<HeldRestagingEvidence>,
    pub tree_copy: Option<TreeCopyRecoveryEvidence>,
    pub lease_identity: Option<FileIdentity>,
    pub recovery_resolution: Option<RecoveryResolution>,
    pub reversal_evidence: Option<NamespaceReversalEvidence>,
    pub reversal_link: Option<ReversalLink>,
    /// This child must persist a publication candidate before reaching rename.
    pub reversal_checkpoint_required: bool,
    /// The child has verified and synced its destination under the source pin.
    pub reversal_synced: Option<NamespaceReversalEvidence>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Synced regular-file staging recorded before a publication attempt.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CopyStagingEvidence {
    pub source_parent: FileIdentity,
    pub stage: RegularCopyCheckpoint,
    /// A durable claim for each confirmed continuation of this operation.
    pub generation: u32,
}

/// Bound publication gate and optional output observed after both directory syncs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CopySyncReceipt {
    pub gate_revision: u32,
    pub generation: u32,
    pub observation: Option<NamespaceObservation>,
}

/// Durable destination and source-retirement receipts for a regular mount-crossing move.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MoveRegularEvidence {
    pub gate_revision: u32,
    pub destination: Option<NamespaceObservation>,
    pub source_retired: bool,
}

/// Original folder witness and proof that source retirement was synced.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MoveTreeEvidence {
    pub source: NamespaceObservation,
    pub source_retired: bool,
}

/// Whole-tree staging, member progress and the final directory sync receipt.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TreeCopyRecoveryEvidence {
    pub stage: TreeCopyStageCheckpoint,
    pub gate_revision: u32,
    pub generation: u32,
    pub synced: bool,
}

/// A post-sync observation from the continuously held rename or move output.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NamespaceReversalEvidence {
    pub original_parent: FileIdentity,
    pub output: NamespaceObservation,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(i64)]
pub enum ReversalDirection {
    Undo,
    Redo,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReversalLink {
    pub root: OperationId,
    pub previous: OperationId,
    pub direction: ReversalDirection,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(i64)]
pub enum RecoveryResolution {
    ClosedUnpublished,
    SourceRestored,
}

/// Output identity verified within the operation's held destination parent.
/// A name chosen at execution is recorded here without rewriting the intent.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NamespaceOutput {
    pub name: OsString,
    pub identity: FileIdentity,
}

/// Typed recovery evidence recorded before the next filesystem step.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MutationCheckpoint {
    /// A staged inode and the exact name the worker will try to publish.
    PublicationCandidate(NamespaceOutput),
    /// A linked reversal has synced both parent directories and verified its output.
    ReversalDestinationSynced(NamespaceReversalEvidence),
    RenameBatchMemberSynced(NamespaceReversalEvidence),
    MoveRegularStaging {
        original_parent: FileIdentity,
        stage: RegularCopyCheckpoint,
    },
    MoveRegularDestinationSynced {
        name: OsString,
        output: NamespaceObservation,
    },
    MoveRegularSourceRetired,
    SymlinkStaging(Box<jwm_file_core::SymlinkMoveStage>),
    SymlinkDestinationSynced {
        name: OsString,
        output: NamespaceObservation,
    },
    SymlinkRetirementPrepared(jwm_file_core::SymlinkRetirementEvidence),
    SymlinkSourceRetired,
    RegularRetirementPrepared(jwm_file_core::RegularRetirementEvidence),
    MoveTreeStaging {
        source: NamespaceObservation,
        stage: Box<TreeCopyStageCheckpoint>,
    },
    MoveTreeDestinationSynced {
        name: OsString,
        identity: FileIdentity,
    },
    MoveTreeSourceRetired,
    TreeCopyStaging(TreeCopyStageCheckpoint),
    TreeRetirementPrepared(Box<jwm_file_core::TreeRetirementManifest>),
    TreeRetirementGate(jwm_file_core::TreeRetirementGate),
    TreeRetirementAck(jwm_file_core::TreeRetirementReceipt),
    TreeCopySynced(FileIdentity),
    /// The published destination was verified and synced before moving the source.
    MoveDestinationSynced(NamespaceOutput),
    /// A reserved source hold, before the original name is renamed into it.
    MoveRetirementReady(FileReference),
    /// The exact source hold and both bound directory identities, before rename.
    MoveRetirementBound {
        source: FileReference,
        original_parent: FileIdentity,
        hold_parent: FileIdentity,
    },
    /// The worker is allowed to start deleting the held source contents.
    MoveSourceDeleteStarted,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MutationProgress {
    pub gate_revision: Option<u32>,
    pub publication_candidate: Option<NamespaceOutput>,
    pub publication_attempts: u32,
    pub move_destination_synced: Option<NamespaceOutput>,
    pub move_retirement: Option<FileReference>,
    pub move_hold_binding: Option<MoveHoldBinding>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MoveHoldBinding {
    pub original_parent: FileIdentity,
    pub hold_parent: FileIdentity,
    pub deletion_started: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CreateResult {
    Created(OperationRecord),
    Known(OperationRecord),
    /// The intent was discarded under an explicit retention policy. This key
    /// blocks every future execution, including a different requested intent.
    Archived(ArchivedOperation),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Transition {
    pub state: OperationState,
    pub effect: EffectState,
    pub cancellation: Option<CancellationOrigin>,
    pub detail: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HistoryEntry {
    pub revision: u32,
    pub state: OperationState,
    pub effect: EffectState,
    pub cancellation: Option<CancellationOrigin>,
    pub detail: String,
    pub recorded_at: i64,
}

/// Store-issued retry identity. Retention may expire unused or archived keys,
/// which are always rejected instead of being executed again.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IssuedRequestKey {
    pub(crate) epoch: [u8; 8],
    pub(crate) sequence: i64,
}

impl IssuedRequestKey {
    pub fn to_bytes(self) -> [u8; 16] {
        let mut bytes = [0; 16];
        bytes[..8].copy_from_slice(&self.epoch);
        bytes[8..].copy_from_slice(&self.sequence.to_le_bytes());
        bytes
    }

    pub fn from_bytes(bytes: [u8; 16]) -> Option<Self> {
        let sequence = i64::from_le_bytes(bytes[8..].try_into().ok()?);
        (sequence > 0).then(|| Self {
            epoch: bytes[..8].try_into().unwrap(),
            sequence,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArchivedOperation {
    pub id: OperationId,
    pub request_key: [u8; 16],
    pub kind: OperationKind,
    pub state: OperationState,
    pub finished_at: i64,
}

/// Explicit policy. Active and ambiguous rows are excluded from retirement.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TerminalRetention {
    pub keep_recent: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RetentionReport {
    pub archived_legacy: usize,
    pub expired_issued: usize,
    pub remaining_records: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CopyPublicationEvidence {
    pub staged_identity: FileIdentity,
    pub observation: Option<CopyObservation>,
    pub gate_revision: u32,
}

/// Compact journal binding; large immutable provenance is read only on recovery.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TreeRetirementEvidence {
    pub name: OsString,
    pub identity: FileIdentity,
    pub digest: [u8; 32],
    pub bytes: u64,
    pub members: u32,
    pub completed: u32,
    pub pending: Option<jwm_file_core::TreeRetirementGate>,
    pub cursor_revision: u32,
    pub parent_count: u32,
    pub link_count: u32,
}

/// Immutable literal-link staging and source-retirement receipts.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MoveSymlinkEvidence {
    pub stage: Box<jwm_file_core::SymlinkMoveStage>,
    pub gate_revision: u32,
    pub generation: u32,
    pub destination: Option<NamespaceObservation>,
    pub retirement: Option<jwm_file_core::SymlinkRetirementEvidence>,
    pub source_retired: bool,
}

/// Same-operation stage replacements. Old evidence remains in immutable history.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RestagingEvidence {
    pub attempts: u32,
    pub last_generation: u32,
}

/// Physical source authority retained while a fresh logical Move is staged.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HeldRestagingEvidence {
    pub hold: FileReference,
    pub original_parent: FileIdentity,
    pub hold_parent: FileIdentity,
    pub held: NamespaceObservation,
    pub tree_manifest: Option<[u8; 32]>,
    pub content_sha256: Option<[u8; 32]>,
    pub bound: bool,
}
