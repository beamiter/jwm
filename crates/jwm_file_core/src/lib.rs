//! Provider-neutral directory snapshots for the JWM file workspace.
//! Providers may block; front ends must invoke them off the UI thread.

#[cfg(target_os = "linux")]
mod archive;
#[cfg(target_os = "linux")]
mod checksum;
#[cfg(target_os = "linux")]
mod content_verify;
#[cfg(target_os = "linux")]
mod copy;
#[cfg(target_os = "linux")]
mod copy_batch;
#[cfg(target_os = "linux")]
mod copy_journal;
#[cfg(target_os = "linux")]
mod copy_journal_storage;
#[cfg(target_os = "linux")]
mod copy_names;
#[cfg(target_os = "linux")]
mod create_archive;
mod directory_order;
#[cfg(target_os = "linux")]
mod directory_usage;
#[cfg(target_os = "linux")]
mod index_walk;
#[cfg(target_os = "linux")]
mod intact_move_hold;
mod local;
#[cfg(target_os = "linux")]
mod mkdir;
#[cfg(target_os = "linux")]
mod move_file;
#[cfg(target_os = "linux")]
mod move_intent;
mod name_find;
#[cfg(target_os = "linux")]
mod namespace_reversal;
mod native_display;
#[cfg(target_os = "linux")]
mod permissions;
#[cfg(target_os = "linux")]
mod preview;
#[cfg(target_os = "linux")]
mod rename;
#[cfg(target_os = "linux")]
mod rename_batch;
mod scan_worker;
#[cfg(target_os = "linux")]
mod scoped_flock;
#[cfg(target_os = "linux")]
mod session_state_file;
#[cfg(target_os = "linux")]
mod terminal_handoff;
#[cfg(target_os = "linux")]
mod transfer_restaging;
#[cfg(target_os = "linux")]
mod trash_info;
#[cfg(target_os = "linux")]
mod trash_location;
#[cfg(target_os = "linux")]
mod trash_snapshot;
#[cfg(target_os = "linux")]
mod trash_write;
#[cfg(target_os = "linux")]
mod tree_copy;
#[cfg(target_os = "linux")]
mod tree_copy_links;
#[cfg(target_os = "linux")]
mod tree_copy_payload;
#[cfg(target_os = "linux")]
mod tree_copy_plan;
#[cfg(target_os = "linux")]
mod tree_copy_resumable;
mod tree_copy_resume_manifest;
#[cfg(target_os = "linux")]
mod tree_copy_stage;
#[cfg(target_os = "linux")]
mod watch;

#[cfg(target_os = "linux")]
pub use archive::{
    ARCHIVE_PREVIEW_LIMIT, ArchiveEntryKind, ArchiveOutputReceipt, ArchivePreview,
    ArchivePreviewEntry, ArchivePublicationEvidence, archive_output_name, extract_archive,
    extract_archive_checkpointed, extract_archive_durable, read_archive_preview,
};
#[cfg(target_os = "linux")]
pub use checksum::{ChecksumError, FileDigest, file_sha256};
#[cfg(target_os = "linux")]
pub use content_verify::{
    ContentMatch, ContentSelection, ContentVerifyError, compare_regular_content,
};
#[cfg(target_os = "linux")]
pub use copy::{
    CopyDestination, CopyError, CopyEvidence, CopyProgress, CopyReceipt, CopySiblingReceipt,
    CopySource, DurableCopyEvidence, DurableCopyReceipt, REGULAR_COPY_SYNC_BYTES,
    RegularCopyCallbacks, RegularCopyCheckpoint, StagedRegularFile, TrackedCopyError,
    TrackedCopyReceipt,
};
#[cfg(target_os = "linux")]
pub use copy_batch::{COPY_BATCH_LIMIT, CopyBatchInputError, CopyBatchItem};
#[cfg(target_os = "linux")]
pub use copy_journal::{
    COPY_JOURNAL_LIMIT, CopyJournalRecord, CopyJournalState, CopyObservation, CopyReview,
};
#[cfg(target_os = "linux")]
pub use copy_journal_storage::{
    COPY_JOURNAL_SLOTS, CopyJournalReservation, CopyJournalSlot, CopyJournalSlotState,
    CopyJournalSnapshot, ManagedCopyJournalSelection, ManagedJournalRetirement,
    ManagedJournalSnapshot, ManagedRetiredCleanup, ManagedRetiredSelection, ManagedRetiredState,
    cleanup_managed_retired, inspect_copy_journal, inspect_managed_copy_journal,
    inspect_managed_journal, managed_retired_state, prepare_copy_journal,
    prepare_managed_copy_journal, read_copy_journal, retire_managed_copy_journal,
    select_managed_copy_journal, select_managed_retired, select_matching_managed_copy_journal,
};
#[cfg(target_os = "linux")]
pub use create_archive::{
    create_tar_gz, create_tar_gz_checkpointed, create_tar_gz_durable, create_zip,
    create_zip_checkpointed, create_zip_durable,
};
pub use directory_order::{DirectoryOrder, DirectorySortKey};
#[cfg(target_os = "linux")]
pub use directory_usage::{DirectoryUsage, DirectoryUsageError, directory_usage};
#[cfg(target_os = "linux")]
pub use index_walk::{
    IndexEntry, WalkOptions, WalkSummary, check_index_root, validate_indexed_entry,
    validate_indexed_regular, visit_index_children, visit_local_index, visit_watched_local_index,
};
pub use local::LocalProvider;
#[cfg(target_os = "linux")]
pub use local::{IndexedLocation, ListedDirectory, ObservedDirectory, ObservedListedDirectory};
#[cfg(target_os = "linux")]
pub use mkdir::{
    DirectoryHandle, MakeDirectoryError, MakeDirectoryOutcome, PinnedDocument,
    ResolvedSymlinkTarget,
};
#[cfg(target_os = "linux")]
pub use move_file::{
    FolderMoveError, FolderMoveHold, FolderMoveOutcome, FolderMoveResume, FolderMoveSource,
    InterruptedMoveSource, MoveAcrossError, MoveAcrossOutcome, MoveAcrossReceipt, MoveCheckpoint,
    MoveSourceLocation, MoveSourceRestoreOutcome, RegularMoveError, RegularMoveHold,
    RegularMoveOutcome, RegularMoveResume, RegularMoveSource, RegularRetirementEvidence,
    SymlinkCopyOutcome, SymlinkCopyPhase, SymlinkMoveEvidence, SymlinkMoveResume, SymlinkMoveStage,
    SymlinkRetirementEvidence, TreeRetirementCursor, TreeRetirementGate, TreeRetirementJournal,
    TreeRetirementLinkState, TreeRetirementManifest, TreeRetirementMember, TreeRetirementParent,
    TreeRetirementReceipt, copy_symlink_resumable_with_receipt,
    move_folder_across_mounts_no_replace,
    move_folder_across_mounts_no_replace_checkpointed_with_receipt,
    move_folder_across_mounts_no_replace_with_progress,
    move_folder_across_mounts_no_replace_with_receipt,
    move_folder_across_mounts_resumable_with_receipt, move_folder_no_replace,
    move_regular_across_mounts_no_replace,
    move_regular_across_mounts_no_replace_checkpointed_with_receipt,
    move_regular_across_mounts_no_replace_with_progress,
    move_regular_across_mounts_no_replace_with_receipt,
    move_regular_across_mounts_resumable_with_receipt, move_regular_no_replace,
    move_symlink_across_mounts_no_replace,
    move_symlink_across_mounts_no_replace_checkpointed_with_receipt,
    move_symlink_across_mounts_no_replace_with_progress,
    move_symlink_across_mounts_no_replace_with_receipt,
    move_symlink_across_mounts_resumable_with_receipt, move_symlink_no_replace,
    restore_interrupted_move_source, resume_cross_mount_folder_move_with_receipt,
    resume_cross_mount_regular_move_with_receipt, resume_cross_mount_symlink_move_with_receipt,
    validate_interrupted_move_source,
};
#[cfg(target_os = "linux")]
pub use move_intent::{
    MOVE_INTENT_LIMIT, MOVE_INTENT_SLOTS, MoveIntent, MoveIntentSlot, inventory_move_intents,
    prepare_move_intent, read_move_intent, review_move_intent_contents,
};
pub use name_find::NameQuery;
#[cfg(target_os = "linux")]
pub use namespace_reversal::{
    COPY_UNDO_VAULT, CopyUndoProof, NamespaceObservation, NamespaceReversalOutcome,
    NamespaceReversalRequest, reverse_copy_namespace_checkpointed, reverse_namespace,
    reverse_namespace_checkpointed, validate_namespace_reversal,
};
pub use native_display::{display_contains, display_native_name, fold_display_query};
#[cfg(target_os = "linux")]
pub use permissions::{
    PermissionError, PermissionEvidence, PermissionReceipt, PermissionTarget,
    current_effective_uid, set_permissions_at,
};
#[cfg(target_os = "linux")]
pub use preview::{
    IMAGE_PREVIEW_BYTE_LIMIT, ImageDiskCache, ImagePreview, PreviewDecodeTimings, PreviewError,
    PreviewFormat, PreviewSize, PreviewSource, PreviewVersion, SizedImagePreview,
    TEXT_PREVIEW_LIMIT, TextPreview, WAVE_PREVIEW_BYTE_LIMIT, WavePreview, decode_preview_image,
    decode_preview_text, open_indexed_preview,
};
#[cfg(target_os = "linux")]
pub use rename::{RenameError, RenameReceipt};
#[cfg(target_os = "linux")]
pub use rename_batch::{
    RenameBatchEntry, RenameBatchExecutor, RenameBatchInputError, RenameBatchItem,
    RenameBatchNumbering, RenameBatchPlan, RenameBatchPreview, RenameBatchRecordedItem,
    RenameBatchRule, RenameBatchSource, plan_rename_batch,
};
#[cfg(target_os = "linux")]
pub use scan_worker::WatchNotice;
pub use scan_worker::{ScanCommit, ScanId, ScanPreview, ScanReply, ScanWorker};
#[cfg(target_os = "linux")]
pub use session_state_file::{
    FILES_TAB_STATE_CAP, FILES_WORKSPACE_STATE_CAP, FILES_WORKSPACE_WINDOW_CAP,
    FilesViewPreferencePatch, FilesViewPreferences, open_files_operation_state_root,
    open_files_state_root, read_files_tab_state, read_files_view_preferences,
    read_files_workspace_state, update_files_view_preferences, write_files_tab_state,
    write_files_workspace_state,
};
#[cfg(target_os = "linux")]
pub use terminal_handoff::{TerminalChildSetup, TerminalHandoff, TerminalLocator};
#[cfg(target_os = "linux")]
pub use trash_info::{HomeTrashInfo, TRASH_INFO_LIMIT, parse_home_trash_info, parse_trash_info};
#[cfg(target_os = "linux")]
pub use trash_location::TrashLocation;
#[cfg(target_os = "linux")]
pub use trash_snapshot::{
    HOME_TRASH_INSPECT_LIMIT, HomeTrashCursor, HomeTrashEntry, HomeTrashSnapshot, RecoverCopyError,
    list_home_trash, list_trash_at, recover_home_trash_copy, recover_trash_copy_at,
    recover_trash_copy_durable_at,
};
#[cfg(target_os = "linux")]
pub use trash_write::{
    HomeTrashRestoreOutcome, HomeTrashRestorePlan, HomeTrashWriteError, HomeTrashWriteOutcome,
    TrashRestoredItem, TrashUndoReceipt, trash_item_at, trash_item_at_home,
    trash_item_at_with_undo, trash_regular_at_home,
};
#[cfg(target_os = "linux")]
pub use tree_copy::{
    TreeCopyError, TreeCopyReceipt, copy_tree_keep_both_checkpointed_with_progress,
    copy_tree_keep_both_with_progress, copy_tree_no_replace,
    copy_tree_no_replace_checkpointed_with_progress, copy_tree_no_replace_with_progress,
};
#[cfg(target_os = "linux")]
pub use tree_copy_plan::{
    TreeCopyEntry, TreeCopyPlan, TreeCopyPlanError, TreeCopyTargetError, check_tree_copy_target,
    plan_tree_copy,
};
#[cfg(target_os = "linux")]
pub use tree_copy_resumable::{
    DurableTreeCopyReceipt, TreeCopyCallbacks, TreeCopyPublication, TreeCopyRegularStage,
    TreeCopyStageCheckpoint, continue_tree_copy_publication, copy_tree_resumable, resume_tree_copy,
};
#[cfg(target_os = "linux")]
pub use watch::{DirectoryChange, DirectoryWatch, IndexChanges, IndexWatchSet, WatchedDirectory};

use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::SystemTime;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Location {
    Local(PathBuf),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileKind {
    Directory,
    Regular,
    Symlink,
    Other,
}

/// A local observation, not a permanent file ID or authorization token.
/// Inodes can be recycled, and hard links can share the same observation.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct FileIdentity {
    pub device: u64,
    pub inode: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileEntry {
    pub location: Location,
    pub name: OsString,
    pub kind: FileKind,
    pub identity: Option<FileIdentity>,
    pub bytes: Option<u64>,
    pub modified: Option<SystemTime>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ListOptions {
    pub show_hidden: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StorageSpace {
    pub available_bytes: u64,
    pub total_bytes: u64,
}

/// Entries whose metadata disappeared or became inaccessible during a scan are
/// counted separately. A partial result must not be represented as complete.
#[derive(Debug)]
pub struct DirectorySnapshot {
    pub location: Location,
    pub entries: Vec<FileEntry>,
    pub skipped_entries: usize,
    /// Linux local provider only: the exact directory actually enumerated.
    #[cfg(target_os = "linux")]
    pub local_parent: Option<Arc<DirectoryHandle>>,
    /// Optional worker-owned watch installed before enumerating the snapshot.
    #[cfg(target_os = "linux")]
    pub local_watch: Option<DirectoryWatch>,
    /// Available and total bytes on the filesystem containing this directory.
    #[cfg(target_os = "linux")]
    pub storage_space: Option<StorageSpace>,
}

#[derive(Debug)]
pub enum ListError {
    Cancelled,
    ReadDirectory { path: PathBuf, source: io::Error },
}

impl fmt::Display for ListError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("directory scan cancelled"),
            Self::ReadDirectory { path, source } => write!(f, "{path:?}: {source}"),
        }
    }
}

impl std::error::Error for ListError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Cancelled => None,
            Self::ReadDirectory { source, .. } => Some(source),
        }
    }
}

/// Cancellation is cooperative between entries. It cannot interrupt an OS
/// call already blocked on the filesystem.
#[derive(Clone, Default)]
pub struct Cancellation(Arc<AtomicBool>);

impl Cancellation {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub fn check(&self) -> Result<(), ListError> {
        if self.0.load(Ordering::Relaxed) {
            Err(ListError::Cancelled)
        } else {
            Ok(())
        }
    }
}

pub trait FileProvider: Send + Sync {
    fn list(
        &self,
        location: &Location,
        options: ListOptions,
        cancellation: &Cancellation,
    ) -> Result<DirectorySnapshot, ListError>;

    /// Opt-in presentation hint for the primary list. A provider may publish one
    /// fully observed, globally sorted prefix before returning the complete result.
    /// Providers without this capability simply return the usual watched snapshot.
    fn list_with_preview(
        &self,
        location: &Location,
        options: ListOptions,
        cancellation: &Cancellation,
        _publish: &mut dyn FnMut(Vec<FileEntry>),
    ) -> Result<DirectorySnapshot, ListError> {
        self.list_with_watch(location, options, cancellation)
    }

    /// Supply the directory observation that produced a preview, when the
    /// provider can capture it from the same open directory as the entries.
    #[cfg(target_os = "linux")]
    fn list_with_observed_preview(
        &self,
        location: &Location,
        options: ListOptions,
        cancellation: &Cancellation,
        publish: &mut dyn FnMut(Vec<FileEntry>, Option<ObservedDirectory>),
    ) -> Result<DirectorySnapshot, ListError> {
        self.list_with_preview(location, options, cancellation, &mut |entries| {
            publish(entries, None);
        })
    }

    /// Providers that can watch may arm a watch before reading a snapshot.
    fn list_with_watch(
        &self,
        location: &Location,
        options: ListOptions,
        cancellation: &Cancellation,
    ) -> Result<DirectorySnapshot, ListError> {
        self.list(location, options, cancellation)
    }

    /// Enumerate a complete watched snapshot for a consumer that will apply its
    /// own order. Providers may skip their usual name sort on this path.
    fn list_unordered_with_watch(
        &self,
        location: &Location,
        options: ListOptions,
        cancellation: &Cancellation,
    ) -> Result<DirectorySnapshot, ListError> {
        self.list_with_watch(location, options, cancellation)
    }
}

#[cfg(target_os = "linux")]
pub use transfer_restaging::{
    MissingStageRoutes, check_fresh_stage_route, check_missing_stage_routes,
    preflight_regular_restaging, preflight_symlink_restaging, preflight_tree_restaging,
};

#[cfg(target_os = "linux")]
pub use intact_move_hold::{
    IntactMoveHold, open_intact_regular_move_hold, open_intact_symlink_move_hold,
    open_intact_tree_move_hold,
};
