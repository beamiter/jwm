//! Recovery actions offered only for a reviewed, interrupted operation.
use crate::{
    CancellationOrigin, EffectState, Error, FileIdentity, HistoryEntry, LocalCopyError,
    LocalCopyFilesystemOutcome, LocalCopyOutcome, MutationProgress, NamespaceReversalEvidence,
    OperationId, OperationKind, OperationRecord, OperationService, OperationState, OperationStore,
    PreparedReversal, RecoveryResolution, Result, Transition, TransitionResult,
    lease::MutationLease,
};
use jwm_file_core::{
    Cancellation, CopyProgress, InterruptedMoveSource, MoveSourceRestoreOutcome,
    restore_interrupted_move_source, validate_interrupted_move_source,
};
use rusqlite::Connection;
use std::{io, path::PathBuf};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RecoveryAction {
    CloseUnpublished,
    CloseUnpublishedRenameBatchMember {
        batch: OperationId,
        from: PathBuf,
        to: PathBuf,
    },
    FinishSyncedRenameBatchMember {
        batch: OperationId,
        from: PathBuf,
        to: PathBuf,
    },
    RestageMissingTransfer {
        from: PathBuf,
        to: PathBuf,
    },
    RestageHeldTransfer {
        from: PathBuf,
        to: PathBuf,
        hold: PathBuf,
    },
    ResumeHeldRestaging {
        from: PathBuf,
        to: PathBuf,
        hold: PathBuf,
    },
    RestoreMoveSource {
        hold: PathBuf,
        original: PathBuf,
    },
    FinishSyncedReversal {
        from: PathBuf,
        to: PathBuf,
    },
    ResumeHeldFolderMove {
        from: PathBuf,
        to: PathBuf,
        hold: PathBuf,
    },
    ResumeFolderMove {
        from: PathBuf,
        to: PathBuf,
        completed: u32,
        entries: u32,
        member_progress: Option<(u64, u64)>,
    },
    FinishRetiredFolderMove {
        from: PathBuf,
        to: PathBuf,
    },
    ResumeTreeCopy {
        from: PathBuf,
        to: PathBuf,
        completed: u32,
        entries: u32,
        member_progress: Option<(u64, u64)>,
    },
    ContinueTreeCopyPublication {
        from: PathBuf,
        to: PathBuf,
    },
    FinishSyncedTreeCopy {
        from: PathBuf,
        to: PathBuf,
    },
    ResumeSymlinkMove {
        from: PathBuf,
        to: PathBuf,
    },
    ResumeHeldSymlinkMove {
        from: PathBuf,
        to: PathBuf,
        hold: PathBuf,
    },
    FinishRetiredSymlinkMove {
        from: PathBuf,
        to: PathBuf,
    },
    ResumeHeldRegularMove {
        from: PathBuf,
        to: PathBuf,
        hold: PathBuf,
    },
    ResumeRegularMove {
        from: PathBuf,
        to: PathBuf,
        synced_bytes: u64,
        total_bytes: u64,
    },
    FinishRetiredMove {
        from: PathBuf,
        to: PathBuf,
    },
    FinishSyncedCopy {
        from: PathBuf,
        to: PathBuf,
    },
    ContinueCopyPublication {
        from: PathBuf,
        to: PathBuf,
    },
    ResumeCopy {
        from: PathBuf,
        to: PathBuf,
        synced_bytes: u64,
        total_bytes: u64,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct MoveBinding {
    original_parent: FileIdentity,
    hold_parent: FileIdentity,
    identity: FileIdentity,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum RecoveryBinding {
    Unpublished,
    Move(MoveBinding),
    ResumableCopy(Box<OperationRecord>),
    CopyPublication(Box<OperationRecord>),
    Restage(Box<OperationRecord>),
    HeldRestage(Box<OperationRecord>),
    RegularMove(Box<OperationRecord>),
    SymlinkMove(Box<OperationRecord>),
    TreeCopy(Box<OperationRecord>),
    FolderMove(Box<OperationRecord>),
    RenameBatchMember(Box<crate::rename_batch_member::Context>),
    UnpublishedReversal(Box<PreparedReversal>),
    SyncedReversal {
        plan: Box<PreparedReversal>,
        proof: NamespaceReversalEvidence,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PreparedRecovery {
    id: OperationId,
    key: [u8; 16],
    revision: u32,
    lease_identity: FileIdentity,
    action: RecoveryAction,
    binding: RecoveryBinding,
}

impl PreparedRecovery {
    /// The bounded raw literal target sealed in this approved operation.
    pub fn symlink_target(&self) -> Option<&std::ffi::OsStr> {
        let record = match &self.binding {
            RecoveryBinding::SymlinkMove(record)
            | RecoveryBinding::Restage(record)
            | RecoveryBinding::HeldRestage(record) => record,
            _ => return None,
        };
        Some(
            record
                .move_symlink
                .as_ref()?
                .stage
                .evidence
                .target
                .as_os_str(),
        )
    }

    pub fn has_pending_regular_retirement(&self) -> bool {
        matches!(&self.binding, RecoveryBinding::RegularMove(record)
            if record.regular_retirement.is_some()
                && record.mutation_progress.move_hold_binding.is_some_and(|hold| hold.deletion_started))
    }

    pub fn folder_retirement_progress(&self) -> Option<(u32, u32, bool)> {
        let RecoveryBinding::FolderMove(record) = &self.binding else {
            return None;
        };
        let retirement = record.tree_retirement.as_ref()?;
        Some((
            retirement.completed.min(retirement.members),
            retirement.members,
            retirement.pending.is_some(),
        ))
    }

    pub fn id(&self) -> OperationId {
        self.id
    }

    pub fn action(&self) -> &RecoveryAction {
        &self.action
    }

    fn move_request(&self) -> Option<InterruptedMoveSource> {
        let RecoveryAction::RestoreMoveSource { hold, original } = &self.action else {
            return None;
        };
        let RecoveryBinding::Move(binding) = &self.binding else {
            return None;
        };
        Some(InterruptedMoveSource {
            original: original.clone(),
            original_parent: binding.original_parent,
            hold: hold.clone(),
            hold_parent: binding.hold_parent,
            identity: binding.identity,
        })
    }
}

#[derive(Debug)]
pub enum RecoveryApplied {
    ClosedUnpublished,
    FinishedSyncedRenameBatchMember,
    RestagedTransferCompleted,
    RestagingStopped(String),
    RestagingNeedsReview(String),
    SourceRestored,
    SourceRestoreNeedsReview(String),
    FinishedSyncedReversal,
    CopyResumed,
    FolderMoveResumed,
    FolderMoveStopped(String),
    FolderMoveNeedsReview(String),
    RetiredFolderMoveFinished,
    TreeCopyResumed,
    TreeCopyResumeStopped(String),
    TreeCopyResumeNeedsReview(String),
    TreeCopyPublicationFinished,
    TreeCopyPublicationContinued,
    SymlinkMoveResumed,
    SymlinkMoveStopped(String),
    SymlinkMoveNeedsReview(String),
    RetiredSymlinkMoveFinished,
    RegularMoveResumed,
    RegularMoveStopped(String),
    RegularMoveNeedsReview(String),
    RetiredMoveFinished,
    CopyPublicationFinished,
    CopyPublicationContinued,
    CopyResumeStopped(String),
    CopyResumeNeedsReview(String),
}

fn valid_history(record: &OperationRecord, history: &[HistoryEntry]) -> bool {
    if history.len() != record.revision as usize + 1
        || history
            .iter()
            .enumerate()
            .any(|(index, entry)| entry.revision as usize != index)
        || history.first().is_none_or(|entry| {
            entry.state != OperationState::Created
                || entry.effect != EffectState::NoChange
                || entry.cancellation.is_some()
        })
        || history.last().is_none_or(|entry| {
            entry.state != record.state
                || entry.effect != record.effect
                || entry.cancellation != record.cancellation
                || entry.detail != record.detail
        })
    {
        return false;
    }
    let mut previous = record.clone();
    previous.state = OperationState::Created;
    previous.effect = EffectState::NoChange;
    previous.cancellation = None;
    previous.revision = 0;
    for entry in history.iter().skip(1) {
        let change = Transition {
            state: entry.state,
            effect: entry.effect,
            cancellation: entry.cancellation,
            detail: entry.detail.clone(),
        };
        if crate::validate_transition(&previous, &change).is_err() {
            return false;
        }
        previous.state = entry.state;
        previous.effect = entry.effect;
        previous.cancellation = entry.cancellation;
        previous.revision = entry.revision;
    }
    true
}

fn unpublished_record(record: &OperationRecord, history: &[HistoryEntry]) -> bool {
    if record.namespace_output.is_some()
        || record.copy_staging.is_some()
        || record.tree_copy.is_some()
        || record.reversal_evidence.is_some()
        || record.reversal_synced.is_some()
        || record.mutation_progress != MutationProgress::default()
    {
        return false;
    }
    match record.state {
        OperationState::Created | OperationState::Prepared | OperationState::Running => {
            record.effect == EffectState::NoChange
                && history.iter().all(|entry| {
                    matches!(
                        entry.state,
                        OperationState::Created
                            | OperationState::Prepared
                            | OperationState::Running
                    )
                })
        }
        OperationState::Committing | OperationState::NeedsRecovery => {
            record.effect == EffectState::Uncertain
                && history.iter().any(|entry| {
                    entry.state == OperationState::Committing
                        && entry.effect == EffectState::Uncertain
                })
        }
        _ => false,
    }
}

fn unpublished_reversal_evidence(
    record: &OperationRecord,
    history: &[HistoryEntry],
    no_copy_evidence: bool,
) -> bool {
    record.reversal_checkpoint_required
        && record.reversal_link.is_some()
        && record.lease_identity.is_some()
        && record.recovery_resolution.is_none()
        && no_copy_evidence
        && unpublished_record(record, history)
}

pub(super) fn unpublished_batch_member_context(
    db: &Connection,
    version: i64,
    record: &OperationRecord,
) -> Result<Option<crate::rename_batch_member::Context>> {
    let Some(context) = crate::rename_batch_member::context(db, version, record)? else {
        return Ok(None);
    };
    let history = crate::read_history(db, record.id)?;
    Ok((context.synced.is_none()
        && record.recovery_resolution.is_none()
        && crate::read_copy_evidence(db, record.id)?.is_none()
        && valid_history(record, &history)
        && unpublished_record(record, &history))
    .then_some(context))
}

/// Reused by the final transition transaction. An absent marker is evidence
/// only for children whose immutable admission required that marker.
pub(super) fn unpublished_reversal_context(
    db: &Connection,
    version: i64,
    record: &OperationRecord,
) -> Result<Option<PreparedReversal>> {
    if version < 7 {
        return Ok(None);
    }
    let history = crate::read_history(db, record.id)?;
    let no_copy_evidence = crate::read_copy_evidence(db, record.id)?.is_none();
    if !valid_history(record, &history)
        || !unpublished_reversal_evidence(record, &history, no_copy_evidence)
    {
        return Ok(None);
    }
    crate::reversal::interrupted_reversal_plan(db, version, record)
}

fn candidate(
    store: &OperationStore,
    id: OperationId,
    held_continuation: bool,
) -> Result<Option<PreparedRecovery>> {
    candidate_selected(
        store,
        id,
        if held_continuation {
            RecoverySelection::HeldContinuation
        } else {
            RecoverySelection::Default
        },
    )
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum RecoverySelection {
    Default,
    HeldContinuation,
    RepublishHeld,
}

fn candidate_selected(
    store: &OperationStore,
    id: OperationId,
    selection: RecoverySelection,
) -> Result<Option<PreparedRecovery>> {
    let snapshot = store.connection.unchecked_transaction()?;
    let result = candidate_snapshot(&snapshot, store.schema_version, id, selection)?;
    snapshot.commit()?;
    Ok(result)
}

fn restaging_candidate(
    store: &OperationStore,
    id: OperationId,
) -> Result<Option<PreparedRecovery>> {
    let Some(mut plan) = candidate(store, id, false)? else {
        return Ok(None);
    };
    let (from, to) = match &plan.action {
        RecoveryAction::ResumeCopy { from, to, .. }
        | RecoveryAction::ResumeTreeCopy { from, to, .. }
        | RecoveryAction::ContinueCopyPublication { from, to }
        | RecoveryAction::ContinueTreeCopyPublication { from, to }
        | RecoveryAction::FinishSyncedCopy { from, to }
        | RecoveryAction::FinishSyncedTreeCopy { from, to }
        | RecoveryAction::ResumeRegularMove { from, to, .. }
        | RecoveryAction::ResumeFolderMove { from, to, .. }
        | RecoveryAction::ResumeSymlinkMove { from, to } => (from.clone(), to.clone()),
        _ => return Ok(None),
    };
    let record = match plan.binding {
        RecoveryBinding::ResumableCopy(record)
        | RecoveryBinding::CopyPublication(record)
        | RecoveryBinding::TreeCopy(record)
        | RecoveryBinding::RegularMove(record)
        | RecoveryBinding::FolderMove(record)
        | RecoveryBinding::SymlinkMove(record) => record,
        _ => return Ok(None),
    };
    if record.held_restaging.is_some()
        || record.mutation_progress.move_retirement.is_some()
        || record.mutation_progress.move_hold_binding.is_some()
        || record.regular_retirement.is_some()
        || record.tree_retirement.is_some()
        || record
            .move_symlink
            .as_ref()
            .is_some_and(|link| link.retirement.is_some())
    {
        return Ok(None);
    }
    plan.action = RecoveryAction::RestageMissingTransfer { from, to };
    plan.binding = RecoveryBinding::Restage(record);
    Ok(Some(plan))
}

fn candidate_snapshot(
    db: &Connection,
    version: i64,
    id: OperationId,
    selection: RecoverySelection,
) -> Result<Option<PreparedRecovery>> {
    let Some(record) = crate::read_record(db, id, version)? else {
        return Ok(None);
    };
    if record.intent.kind == OperationKind::BatchRename {
        return Ok(None);
    }
    let history = crate::read_history(db, id)?;
    let copy_evidence = if version >= 2 {
        crate::read_copy_evidence(db, id)?
    } else {
        None
    };
    let Some(lease_identity) = record.lease_identity else {
        return Ok(None);
    };
    if record.state.is_terminal()
        || record.recovery_resolution.is_some()
        || !valid_history(&record, &history)
    {
        return Ok(None);
    }
    if let Some(context) = crate::rename_batch_member::context(db, version, &record)? {
        if selection != RecoverySelection::Default || copy_evidence.is_some() {
            return Ok(None);
        }
        let batch = context.root.id;
        let from = record.intent.sources[0].path.clone();
        let to = record
            .intent
            .destination
            .as_ref()
            .ok_or(Error::InvalidIntent)?
            .directory
            .path
            .join(&context.output.name);
        let action = if context.synced.is_none() && unpublished_record(&record, &history) {
            RecoveryAction::CloseUnpublishedRenameBatchMember { batch, from, to }
        } else if context.synced.is_some()
            && matches!(
                record.state,
                OperationState::Committing | OperationState::NeedsRecovery
            )
            && record.effect == EffectState::Uncertain
            && record.namespace_output.is_none()
            && record.reversal_evidence.is_none()
            && record.mutation_progress.gate_revision.is_some_and(|gate| {
                history.iter().any(|entry| {
                    entry.revision == gate
                        && entry.state == OperationState::Committing
                        && entry.effect == EffectState::Uncertain
                })
            })
        {
            RecoveryAction::FinishSyncedRenameBatchMember { batch, from, to }
        } else {
            return Ok(None);
        };
        return Ok(Some(PreparedRecovery {
            id,
            key: record.request_key,
            revision: record.revision,
            lease_identity,
            action,
            binding: RecoveryBinding::RenameBatchMember(Box::new(context)),
        }));
    }
    let held_continuation = selection == RecoverySelection::HeldContinuation;
    let republish = selection == RecoverySelection::RepublishHeld;
    if republish
        || record
            .held_restaging
            .as_ref()
            .is_some_and(|held| !held.bound)
    {
        if held_continuation || copy_evidence.is_some() {
            return Ok(None);
        }
        let Some(request) = crate::restaging::held_restage_request(&record) else {
            return Ok(None);
        };
        let Some(target) = &record.intent.destination else {
            return Ok(None);
        };
        let Some(name) = &target.name else {
            return Ok(None);
        };
        let gate = record
            .move_regular
            .map(|proof| proof.gate_revision)
            .or_else(|| record.tree_copy.as_ref().map(|proof| proof.gate_revision))
            .or_else(|| {
                record
                    .move_symlink
                    .as_ref()
                    .map(|proof| proof.gate_revision)
            });
        let mut observed = history
            .iter()
            .filter(|entry| entry.state == OperationState::Committing);
        if observed.next().map(|entry| entry.revision) != gate
            || gate.is_none()
            || observed.next().is_some()
        {
            return Ok(None);
        }
        let from = request.original;
        let to = target.directory.path.join(name);
        let hold = request.hold;
        let action = if republish {
            RecoveryAction::RestageHeldTransfer { from, to, hold }
        } else {
            RecoveryAction::ResumeHeldRestaging { from, to, hold }
        };
        return Ok(Some(PreparedRecovery {
            id,
            key: record.request_key,
            revision: record.revision,
            lease_identity,
            action,
            binding: RecoveryBinding::HeldRestage(Box::new(record)),
        }));
    }
    // Retained moves keep the original Move gate and retirement protocol.
    // Older moves never inherit a typed continuation action.
    let retained_regular_move =
        record.move_regular.is_some() && record.mutation_progress.move_retirement.is_some();
    let retained_folder_move = record.move_tree.is_some()
        && record.tree_copy.is_some()
        && record.mutation_progress.move_retirement.is_some();
    let retained_symlink_move =
        record.move_symlink.is_some() && record.mutation_progress.move_retirement.is_some();
    if held_continuation
        && !retained_regular_move
        && !retained_folder_move
        && !retained_symlink_move
    {
        return Ok(None);
    }
    if let Some(link) = &record.move_symlink {
        let [source] = record.intent.sources.as_slice() else {
            return Ok(None);
        };
        let Some(destination) = &record.intent.destination else {
            return Ok(None);
        };
        let Some(name) = &destination.name else {
            return Ok(None);
        };
        let progress = &record.mutation_progress;
        let gates: Vec<_> = history
            .iter()
            .filter(|entry| entry.state == OperationState::Committing)
            .collect();
        if record.effect != EffectState::Uncertain
            || !matches!(
                record.state,
                OperationState::Committing | OperationState::NeedsRecovery
            )
            || gates.len() != 1
            || gates[0].revision != link.gate_revision
            || record.namespace_output.is_some()
            || copy_evidence.is_some()
            || record.copy_staging.is_some()
            || record.tree_copy.is_some()
            || record.reversal_link.is_some()
        {
            return Ok(None);
        }
        let from = source.path.clone();
        let to = destination.directory.path.join(name);
        let action = if link.source_retired {
            if held_continuation {
                return Ok(None);
            }
            Some(RecoveryAction::FinishRetiredSymlinkMove { from, to })
        } else if let Some(hold) = &progress.move_retirement {
            let Some(binding) = progress.move_hold_binding else {
                return Ok(None);
            };
            if link.destination.is_none() || hold.identity != source.identity {
                return Ok(None);
            }
            if held_continuation || binding.deletion_started {
                Some(RecoveryAction::ResumeHeldSymlinkMove {
                    from,
                    to,
                    hold: hold.path.clone(),
                })
            } else {
                None
            }
        } else {
            Some(RecoveryAction::ResumeSymlinkMove { from, to })
        };
        if let Some(action) = action {
            return Ok(Some(PreparedRecovery {
                id,
                key: record.request_key,
                revision: record.revision,
                lease_identity,
                action,
                binding: RecoveryBinding::SymlinkMove(Box::new(record)),
            }));
        }
        // A complete retained link before deletion keeps the legacy Restore action.
    }
    if let Some(tree) = &record.tree_copy {
        let [source] = record.intent.sources.as_slice() else {
            return Ok(None);
        };
        let Some(target) = &record.intent.destination else {
            return Ok(None);
        };
        let Some(name) = &target.name else {
            return Ok(None);
        };
        let progress = &record.mutation_progress;
        let gates: Vec<_> = history
            .iter()
            .filter(|entry| entry.state == OperationState::Committing)
            .collect();
        let folder_move = record.move_tree.is_some();
        if record.intent.kind
            != if folder_move {
                OperationKind::Move
            } else {
                OperationKind::CopyTree
            }
            || record.effect != EffectState::Uncertain
            || !matches!(
                record.state,
                OperationState::Committing | OperationState::NeedsRecovery
            )
            || record.copy_staging.is_some()
            || record.copy_sync.is_some()
            || record.move_regular.is_some()
            || copy_evidence.is_some()
            || record.namespace_output.is_some()
            || record.reversal_link.is_some()
            || record.reversal_evidence.is_some()
            || record.reversal_synced.is_some()
            || record.reversal_checkpoint_required
            || (!folder_move
                && (progress.move_destination_synced.is_some()
                    || progress.move_retirement.is_some()
                    || progress.move_hold_binding.is_some()))
            || gates.len() != 1
            || tree.gate_revision != gates[0].revision
            || progress
                .gate_revision
                .is_some_and(|gate| gate != gates[0].revision)
            || tree.stage.completed > tree.stage.entries
            || !crate::valid_leaf(name)
            || history.iter().any(|entry| {
                if entry.revision < gates[0].revision {
                    !matches!(
                        entry.state,
                        OperationState::Created
                            | OperationState::Prepared
                            | OperationState::Running
                    )
                } else {
                    !matches!(
                        entry.state,
                        OperationState::Committing | OperationState::NeedsRecovery
                    ) || entry.effect != EffectState::Uncertain
                }
            })
        {
            return Ok(None);
        }
        let member_progress = if let Some(member) = &tree.stage.member_regular {
            let stage = &member.stage;
            let total = stage.source.metadata.size;
            if tree.synced
                || progress.publication_candidate.is_some()
                || progress.publication_attempts != 0
                || tree.stage.candidate.is_some()
                || tree.stage.completed >= tree.stage.entries
                || rustix::fs::FileType::from_raw_mode(stage.source.mode)
                    != rustix::fs::FileType::RegularFile
                || stage.source.links == 0
                || stage.synced_bytes > total
                || (member.gate && stage.synced_bytes != total)
                || member.synced.is_some_and(|observation| {
                    !member.gate
                        || observation.metadata.file != stage.payload_identity
                        || observation.metadata.size != total
                        || observation.links != 1
                        || rustix::fs::FileType::from_raw_mode(observation.mode)
                            != rustix::fs::FileType::RegularFile
                        || observation.metadata.mtime_nanos >= 1_000_000_000
                        || observation.metadata.ctime_nanos >= 1_000_000_000
                })
            {
                return Ok(None);
            }
            Some((stage.synced_bytes, total))
        } else {
            None
        };
        let from = source.path.clone();
        let to = target.directory.path.join(name);
        let root_ready = tree.stage.completed == tree.stage.entries
            && tree.stage.candidate.is_none()
            && tree.stage.member_regular.is_none()
            && progress.publication_attempts == 1
            && progress.gate_revision == Some(gates[0].revision)
            && progress
                .publication_candidate
                .as_ref()
                .is_some_and(|output| {
                    output.name == *name && output.identity == tree.stage.tree_identity
                });
        if ((tree.synced || progress.publication_candidate.is_some()) && !root_ready)
            || (progress.publication_candidate.is_none() && progress.publication_attempts != 0)
        {
            return Ok(None);
        }
        let action = if let Some(folder) = &record.move_tree {
            if folder.source.metadata.file != source.identity
                || tree.stage.source_parent.device != source.identity.device
                || rustix::fs::FileType::from_raw_mode(folder.source.mode)
                    != rustix::fs::FileType::Directory
                || folder.source.links == 0
                || progress
                    .move_hold_binding
                    .is_some_and(|binding| binding.original_parent != tree.stage.source_parent)
                || (tree.synced
                    && progress.move_destination_synced != progress.publication_candidate)
                || (!tree.synced
                    && (progress.move_destination_synced.is_some()
                        || progress.move_retirement.is_some()
                        || progress.move_hold_binding.is_some()))
            {
                return Ok(None);
            }
            if folder.source_retired {
                if held_continuation {
                    return Ok(None);
                }
                if !tree.synced
                    || !root_ready
                    || progress.move_retirement.is_none()
                    || progress
                        .move_hold_binding
                        .is_none_or(|binding| !binding.deletion_started)
                {
                    return Ok(None);
                }
                Some(RecoveryAction::FinishRetiredFolderMove { from, to })
            } else if let Some(hold) = &progress.move_retirement {
                let Some(binding) = progress.move_hold_binding else {
                    return Ok(None);
                };
                if !tree.synced || hold.identity != source.identity {
                    return Ok(None);
                }
                if held_continuation || binding.deletion_started {
                    Some(RecoveryAction::ResumeHeldFolderMove {
                        from,
                        to,
                        hold: hold.path.clone(),
                    })
                } else {
                    // Before deletion the default remains restoring the held tree.
                    None
                }
            } else {
                if progress.move_hold_binding.is_some() {
                    return Ok(None);
                }
                Some(RecoveryAction::ResumeFolderMove {
                    from,
                    to,
                    completed: tree.stage.completed,
                    entries: tree.stage.entries,
                    member_progress,
                })
            }
        } else if tree.synced {
            Some(RecoveryAction::FinishSyncedTreeCopy { from, to })
        } else if progress.publication_candidate.is_some() {
            Some(RecoveryAction::ContinueTreeCopyPublication { from, to })
        } else {
            Some(RecoveryAction::ResumeTreeCopy {
                from,
                to,
                completed: tree.stage.completed,
                entries: tree.stage.entries,
                member_progress,
            })
        };
        if let Some(action) = action {
            let key = record.request_key;
            let revision = record.revision;
            let binding = if folder_move {
                RecoveryBinding::FolderMove(Box::new(record))
            } else {
                RecoveryBinding::TreeCopy(Box::new(record))
            };
            return Ok(Some(PreparedRecovery {
                id,
                key,
                revision,
                lease_identity,
                action,
                binding,
            }));
        }
    } else if record.move_tree.is_some() {
        return Ok(None);
    }
    if let Some(regular) = &record.move_regular {
        let [source] = record.intent.sources.as_slice() else {
            return Ok(None);
        };
        let Some(target) = &record.intent.destination else {
            return Ok(None);
        };
        let Some(name) = &target.name else {
            return Ok(None);
        };
        let progress = &record.mutation_progress;
        let gates: Vec<_> = history
            .iter()
            .filter(|entry| entry.state == OperationState::Committing)
            .collect();
        if record.intent.kind != OperationKind::Move
            || !matches!(
                record.state,
                OperationState::Committing | OperationState::NeedsRecovery
            )
            || record.effect != EffectState::Uncertain
            || copy_evidence.is_some()
            || record.copy_sync.is_some()
            || record.namespace_output.is_some()
            || record.reversal_link.is_some()
            || record.reversal_evidence.is_some()
            || record.reversal_synced.is_some()
            || record.reversal_checkpoint_required
            || gates.len() != 1
            || regular.gate_revision != gates[0].revision
            || progress
                .gate_revision
                .is_some_and(|gate| gate != regular.gate_revision)
            || ((progress.publication_candidate.is_some()
                || progress.move_destination_synced.is_some()
                || progress.move_retirement.is_some())
                && progress.gate_revision != Some(regular.gate_revision))
            || history.iter().any(|entry| {
                if entry.revision < gates[0].revision {
                    !matches!(
                        entry.state,
                        OperationState::Created
                            | OperationState::Prepared
                            | OperationState::Running
                    )
                } else {
                    !matches!(
                        entry.state,
                        OperationState::Committing | OperationState::NeedsRecovery
                    ) || entry.effect != EffectState::Uncertain
                }
            })
        {
            return Ok(None);
        }
        let Some(staging) = &record.copy_staging else {
            return Ok(None);
        };
        let total_bytes = staging.stage.source.metadata.size;
        if staging.stage.source.metadata.file != source.identity
            || staging.stage.synced_bytes > total_bytes
            || progress.publication_attempts > 1
            || progress
                .publication_candidate
                .as_ref()
                .is_some_and(|output| {
                    output.name != *name
                        || output.identity != staging.stage.payload_identity
                        || staging.stage.synced_bytes != total_bytes
                })
            || (progress.publication_candidate.is_some() != (progress.publication_attempts == 1))
            || regular.destination.is_some_and(|observation| {
                observation.metadata.file != staging.stage.payload_identity
                    || observation.metadata.size != total_bytes
                    || progress
                        .move_destination_synced
                        .as_ref()
                        .is_none_or(|output| {
                            output.name != *name || output.identity != observation.metadata.file
                        })
                    || progress.publication_candidate != progress.move_destination_synced
            })
            || (regular.destination.is_none() && progress.move_destination_synced.is_some())
        {
            return Ok(None);
        }
        let from = source.path.clone();
        let to = target.directory.path.join(name);
        if regular.source_retired {
            if held_continuation {
                return Ok(None);
            }
            if regular.destination.is_none()
                || progress.move_retirement.is_none()
                || progress
                    .move_hold_binding
                    .is_none_or(|binding| !binding.deletion_started)
            {
                return Ok(None);
            }
            return Ok(Some(PreparedRecovery {
                id,
                key: record.request_key,
                revision: record.revision,
                lease_identity,
                action: RecoveryAction::FinishRetiredMove { from, to },
                binding: RecoveryBinding::RegularMove(Box::new(record)),
            }));
        }
        if !retained_regular_move {
            if progress.move_hold_binding.is_some() {
                return Ok(None);
            }
            return Ok(Some(PreparedRecovery {
                id,
                key: record.request_key,
                revision: record.revision,
                lease_identity,
                action: RecoveryAction::ResumeRegularMove {
                    from,
                    to,
                    synced_bytes: staging.stage.synced_bytes,
                    total_bytes,
                },
                binding: RecoveryBinding::RegularMove(Box::new(record)),
            }));
        }
        let Some(hold) = &progress.move_retirement else {
            return Ok(None);
        };
        let Some(binding) = progress.move_hold_binding else {
            return Ok(None);
        };
        if regular.destination.is_none() || hold.identity != source.identity {
            return Ok(None);
        }
        if held_continuation || binding.deletion_started {
            return Ok(Some(PreparedRecovery {
                id,
                key: record.request_key,
                revision: record.revision,
                lease_identity,
                action: RecoveryAction::ResumeHeldRegularMove {
                    from,
                    to,
                    hold: hold.path.clone(),
                },
                binding: RecoveryBinding::RegularMove(Box::new(record)),
            }));
        }
        // Before deletion the default action remains restoring the retained source.
    }
    // A bound stage is offered only as an explicit continuation. Ineligible
    // evidence must never fall through to the older CloseUnpublished action.
    if let Some(staging) = &record.copy_staging
        && !retained_regular_move
    {
        let restaged_prefix = record.restaging.is_some()
            && copy_evidence.is_none()
            && record.copy_sync.is_none()
            && record.effect == EffectState::Uncertain
            && matches!(
                record.state,
                OperationState::Committing | OperationState::NeedsRecovery
            )
            && history
                .iter()
                .filter(|entry| entry.state == OperationState::Committing)
                .count()
                == 1;
        if matches!(
            record.state,
            OperationState::Committing | OperationState::NeedsRecovery
        ) && !restaged_prefix
        {
            let Some(evidence) = copy_evidence else {
                return Ok(None);
            };
            let [source] = record.intent.sources.as_slice() else {
                return Ok(None);
            };
            let Some(target) = &record.intent.destination else {
                return Ok(None);
            };
            let Some(name) = &target.name else {
                return Ok(None);
            };
            let gates: Vec<_> = history
                .iter()
                .filter(|entry| entry.state == OperationState::Committing)
                .collect();
            if record.intent.kind != OperationKind::Copy
                || record.effect != EffectState::Uncertain
                || record.namespace_output.is_some()
                || record.reversal_link.is_some()
                || record.reversal_evidence.is_some()
                || record.reversal_synced.is_some()
                || record.reversal_checkpoint_required
                || record.mutation_progress != MutationProgress::default()
                || source.identity != staging.stage.source.metadata.file
                || staging.stage.synced_bytes != staging.stage.source.metadata.size
                || evidence.staged_identity != staging.stage.payload_identity
                || evidence.observation.is_some()
                || gates.len() != 1
                || gates[0].revision != evidence.gate_revision
                || gates[0].effect != EffectState::Uncertain
                || history.iter().any(|entry| {
                    if entry.revision < evidence.gate_revision {
                        !matches!(
                            entry.state,
                            OperationState::Created
                                | OperationState::Prepared
                                | OperationState::Running
                        )
                    } else {
                        !matches!(
                            entry.state,
                            OperationState::Committing | OperationState::NeedsRecovery
                        ) || entry.effect != EffectState::Uncertain
                    }
                })
            {
                return Ok(None);
            }
            let synced = if let Some(receipt) = &record.copy_sync {
                if receipt.gate_revision != evidence.gate_revision
                    || receipt.generation != staging.generation
                    || receipt.observation.is_some_and(|observation| {
                        observation.metadata.file != evidence.staged_identity
                            || observation.metadata.size != staging.stage.source.metadata.size
                    })
                {
                    return Ok(None);
                }
                receipt.observation.is_some()
            } else {
                false
            };
            let from = source.path.clone();
            let to = target.directory.path.join(name);
            let action = if synced {
                RecoveryAction::FinishSyncedCopy { from, to }
            } else {
                RecoveryAction::ContinueCopyPublication { from, to }
            };
            return Ok(Some(PreparedRecovery {
                id,
                key: record.request_key,
                revision: record.revision,
                lease_identity,
                action,
                binding: RecoveryBinding::CopyPublication(Box::new(record)),
            }));
        }
        if record.intent.kind != OperationKind::Copy
            || (!restaged_prefix
                && (record.state != OperationState::Running
                    || record.effect != EffectState::NoChange))
            || copy_evidence.is_some()
            || record.namespace_output.is_some()
            || record.reversal_link.is_some()
            || record.reversal_evidence.is_some()
            || record.reversal_synced.is_some()
            || record.reversal_checkpoint_required
            || record.mutation_progress != MutationProgress::default()
            || (!restaged_prefix
                && !history.iter().all(|entry| {
                    matches!(
                        entry.state,
                        OperationState::Created
                            | OperationState::Prepared
                            | OperationState::Running
                    )
                }))
        {
            return Ok(None);
        }
        let [source] = record.intent.sources.as_slice() else {
            return Ok(None);
        };
        let Some(target) = &record.intent.destination else {
            return Ok(None);
        };
        let Some(name) = &target.name else {
            return Ok(None);
        };
        let synced_bytes = staging.stage.synced_bytes;
        let total_bytes = staging.stage.source.metadata.size;
        if source.identity != staging.stage.source.metadata.file || synced_bytes > total_bytes {
            return Ok(None);
        }
        let action = RecoveryAction::ResumeCopy {
            from: source.path.clone(),
            to: target.directory.path.join(name),
            synced_bytes,
            total_bytes,
        };
        return Ok(Some(PreparedRecovery {
            id,
            key: record.request_key,
            revision: record.revision,
            lease_identity,
            action,
            binding: RecoveryBinding::ResumableCopy(Box::new(record)),
        }));
    }
    if record.reversal_checkpoint_required && record.reversal_link.is_some() {
        if version >= 7
            && unpublished_reversal_evidence(&record, &history, copy_evidence.is_none())
            && let Some(context) = crate::reversal::interrupted_reversal_plan(db, version, &record)?
        {
            return Ok(Some(PreparedRecovery {
                id,
                key: record.request_key,
                revision: record.revision,
                lease_identity,
                action: RecoveryAction::CloseUnpublished,
                binding: RecoveryBinding::UnpublishedReversal(Box::new(context)),
            }));
        }
        if copy_evidence.is_some()
            || record.namespace_output.is_some()
            || record.reversal_evidence.is_some()
            || !matches!(
                record.state,
                OperationState::Committing | OperationState::NeedsRecovery
            )
            || record.effect != EffectState::Uncertain
            || record.mutation_progress.move_destination_synced.is_some()
            || record.mutation_progress.move_retirement.is_some()
            || record.mutation_progress.move_hold_binding.is_some()
            || record.mutation_progress.publication_attempts != 1
        {
            return Ok(None);
        }
        let Some(context) = crate::reversal::interrupted_reversal_plan(db, version, &record)?
        else {
            return Ok(None);
        };
        let Some(synced) = record.reversal_synced else {
            return Ok(None);
        };
        if record.mutation_progress.publication_candidate.as_ref()
            != Some(&context.publication_output())
            || !context.matches_synced(synced)
            || record.mutation_progress.gate_revision.is_none_or(|gate| {
                !history.iter().any(|entry| {
                    entry.revision == gate
                        && entry.state == OperationState::Committing
                        && entry.effect == EffectState::Uncertain
                })
            })
        {
            return Ok(None);
        }
        return Ok(Some(PreparedRecovery {
            id,
            key: record.request_key,
            revision: record.revision,
            lease_identity,
            action: RecoveryAction::FinishSyncedReversal {
                from: context.from().to_owned(),
                to: context.to().to_owned(),
            },
            binding: RecoveryBinding::SyncedReversal {
                plan: Box::new(context),
                proof: synced,
            },
        }));
    }
    let (action, binding) = if record.effect == EffectState::NoChange
        && matches!(
            record.state,
            OperationState::Created | OperationState::Prepared | OperationState::Running
        )
        && copy_evidence.is_none()
        && record.mutation_progress.gate_revision.is_none()
        && history.iter().all(|entry| {
            matches!(
                entry.state,
                OperationState::Created | OperationState::Prepared | OperationState::Running
            )
        }) {
        (RecoveryAction::CloseUnpublished, None)
    } else if record.intent.kind == OperationKind::Move
        && record.effect == EffectState::Uncertain
        && matches!(
            record.state,
            OperationState::Committing | OperationState::NeedsRecovery
        )
        && record.mutation_progress.move_destination_synced.is_some()
        && let [original] = record.intent.sources.as_slice()
        && let Some(hold) = &record.mutation_progress.move_retirement
        && let Some(binding) = record.mutation_progress.move_hold_binding
        && !binding.deletion_started
        && original.identity == hold.identity
        && record.mutation_progress.gate_revision.is_some_and(|gate| {
            history
                .iter()
                .any(|entry| entry.revision == gate && entry.state == OperationState::Committing)
        })
    {
        (
            RecoveryAction::RestoreMoveSource {
                hold: hold.path.clone(),
                original: original.path.clone(),
            },
            Some(MoveBinding {
                original_parent: binding.original_parent,
                hold_parent: binding.hold_parent,
                identity: hold.identity,
            }),
        )
    } else {
        return Ok(None);
    };
    Ok(Some(PreparedRecovery {
        id,
        key: record.request_key,
        revision: record.revision,
        lease_identity,
        action,
        binding: binding.map_or(RecoveryBinding::Unpublished, RecoveryBinding::Move),
    }))
}

fn copy_resume_result(
    id: OperationId,
    result: std::result::Result<LocalCopyOutcome, LocalCopyError>,
) -> RecoveryApplied {
    match result {
        Ok(LocalCopyOutcome::Completed { .. }) => RecoveryApplied::CopyResumed,
        Ok(LocalCopyOutcome::Stopped { error, .. }) => {
            RecoveryApplied::CopyResumeStopped(error.to_string())
        }
        Ok(LocalCopyOutcome::NeedsRecovery { receipt, .. }) => {
            RecoveryApplied::CopyResumeNeedsReview(format!(
                "操作 #{} 的复制发布结果待核对。{:?}",
                id.0, receipt.evidence
            ))
        }
        Ok(LocalCopyOutcome::Known(_) | LocalCopyOutcome::Archived(_)) => {
            RecoveryApplied::CopyResumeNeedsReview(format!(
                "操作 #{} 已有历史状态，本次未重新执行复制。",
                id.0
            ))
        }
        Err(LocalCopyError::Store(error)) => {
            RecoveryApplied::CopyResumeStopped(format!("未能开始继续复制，操作记录未确认。{error}"))
        }
        Err(LocalCopyError::StateUnavailable(failure)) => {
            let detail = format!("操作 #{} 的记录状态未确认。{}", id.0, failure.error);
            match failure.filesystem {
                LocalCopyFilesystemOutcome::NotStarted => {
                    RecoveryApplied::CopyResumeStopped(detail)
                }
                LocalCopyFilesystemOutcome::NoChange(error) => {
                    RecoveryApplied::CopyResumeStopped(format!("复制未发布。{error} {detail}"))
                }
                LocalCopyFilesystemOutcome::Publication(receipt) => {
                    RecoveryApplied::CopyResumeNeedsReview(format!(
                        "复制已进入发布边界。{:?} {detail}",
                        receipt.evidence
                    ))
                }
            }
        }
    }
}

// Drop the child before its root, reversing the executor's acquisition order.
struct RecoveryLeases {
    _child: MutationLease,
    _root: Option<MutationLease>,
}

fn acquire_leases(
    store: &OperationStore,
    plan: &PreparedRecovery,
) -> Result<Option<RecoveryLeases>> {
    let root = match &plan.binding {
        RecoveryBinding::UnpublishedReversal(plan)
        | RecoveryBinding::SyncedReversal { plan, .. } => Some(plan.root_lease()),
        RecoveryBinding::RenameBatchMember(context) => Some((
            context.root.request_key,
            context.root.lease_identity.ok_or(Error::InvalidIntent)?,
        )),
        _ => None,
    };
    let root = if let Some((key, identity)) = root {
        if crate::lease::same_stripe(key, plan.key) {
            return Ok(None);
        }
        let lease = store.acquire_mutation_lease(key, false)?;
        if lease.identity() != identity {
            return Ok(None);
        }
        Some(lease)
    } else {
        None
    };
    let child = store.acquire_mutation_lease(plan.key, false)?;
    if child.identity() != plan.lease_identity {
        return Ok(None);
    }
    Ok(Some(RecoveryLeases {
        _child: child,
        _root: root,
    }))
}

impl OperationService {
    /// Prepare the conditional restart without opening the transfer paths.
    pub fn prepare_missing_transfer_restart(
        &self,
        id: OperationId,
    ) -> Result<Option<PreparedRecovery>> {
        let store = self.lock()?;
        let Some(plan) = restaging_candidate(&store, id)? else {
            return Ok(None);
        };
        let _lease = match acquire_leases(&store, &plan) {
            Ok(Some(lease)) => lease,
            Ok(None) => return Ok(None),
            Err(Error::Io(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::NotFound
                ) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        if restaging_candidate(&store, id)?.as_ref() != Some(&plan) {
            return Ok(None);
        }
        Ok(Some(plan))
    }

    /// Seal a conditional re-publication from the existing intact source hold.
    pub fn prepare_missing_held_transfer_restart(
        &self,
        id: OperationId,
    ) -> Result<Option<PreparedRecovery>> {
        let store = self.lock()?;
        let select = || candidate_selected(&store, id, RecoverySelection::RepublishHeld);
        let Some(plan) = select()? else {
            return Ok(None);
        };
        let _lease = match acquire_leases(&store, &plan) {
            Ok(Some(lease)) => lease,
            Ok(None) => return Ok(None),
            Err(Error::Io(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::NotFound
                ) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        if select()?.as_ref() != Some(&plan) {
            return Ok(None);
        }
        Ok(Some(plan))
    }

    /// Offer only actions with verifiable interruption and bound evidence.
    /// A read-only observer never initializes lease state.
    pub fn prepare_recovery(&self, id: OperationId) -> Result<Option<PreparedRecovery>> {
        self.prepare_recovery_selected(id, false)
    }

    /// Offer an additional explicit continuation of an exactly bound held move.
    /// Preview never opens the source hold or the potentially offline destination.
    pub fn prepare_held_move_recovery(&self, id: OperationId) -> Result<Option<PreparedRecovery>> {
        self.prepare_recovery_selected(id, true)
    }

    fn prepare_recovery_selected(
        &self,
        id: OperationId,
        held_continuation: bool,
    ) -> Result<Option<PreparedRecovery>> {
        let (plan, _lease) = {
            let store = self.lock()?;
            let Some(plan) = candidate(&store, id, held_continuation)? else {
                return Ok(None);
            };
            let leases = match acquire_leases(&store, &plan) {
                Ok(Some(leases)) => leases,
                Ok(None) => return Ok(None),
                Err(Error::Io(error))
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::NotFound
                    ) =>
                {
                    return Ok(None);
                }
                Err(error) => return Err(error),
            };
            // Re-read after acquiring the lease in case the worker just ended.
            if candidate(&store, id, held_continuation)?.as_ref() != Some(&plan) {
                return Ok(None);
            }
            (plan, leases)
        };
        // Preview reads the journal and existing lease only. In particular,
        // loading history does not open potentially offline file volumes.
        // The approved action checks current endpoints before it writes.
        Ok(Some(plan))
    }

    /// The caller supplies the exact plan the user confirmed. Never reuse the
    /// original request key to rerun its filesystem worker.
    pub fn apply_recovery(&self, approved: PreparedRecovery) -> Result<RecoveryApplied> {
        self.apply_recovery_with_progress(approved, &Cancellation::default(), &|_| {})
    }

    /// Continue only the exact approved stage under its original mutation lease.
    /// Filesystem validation and copying occur after consent and off the mutex.
    pub fn apply_recovery_with_progress(
        &self,
        approved: PreparedRecovery,
        cancel: &Cancellation,
        progress: &dyn Fn(CopyProgress),
    ) -> Result<RecoveryApplied> {
        let _lease = {
            let store = self.lock()?;
            store.writable()?;
            let leases = acquire_leases(&store, &approved)?.ok_or(Error::StaleRevision)?;
            let held_continuation = matches!(
                &approved.action,
                RecoveryAction::ResumeHeldRegularMove { .. }
                    | RecoveryAction::ResumeHeldFolderMove { .. }
                    | RecoveryAction::ResumeHeldSymlinkMove { .. }
            );
            let current = match &approved.action {
                RecoveryAction::RestageMissingTransfer { .. } => {
                    restaging_candidate(&store, approved.id)?
                }
                RecoveryAction::RestageHeldTransfer { .. } => {
                    candidate_selected(&store, approved.id, RecoverySelection::RepublishHeld)?
                }
                _ => candidate(&store, approved.id, held_continuation)?,
            };
            if current.as_ref() != Some(&approved) {
                return Err(Error::StaleRevision);
            }
            leases
        };
        if let RecoveryBinding::RenameBatchMember(context) = &approved.binding {
            let mut store = self.lock()?;
            return match approved.action {
                RecoveryAction::CloseUnpublishedRenameBatchMember { .. } => {
                    store.finish_recovery(
                        approved.id,
                        approved.revision,
                        Transition {
                            state: OperationState::Cancelled,
                            effect: EffectState::NoChange,
                            cancellation: Some(CancellationOrigin::System),
                            detail: "用户结束了中断且未获准发布的批量改名成员。".into(),
                        },
                        RecoveryResolution::ClosedUnpublished,
                    )?;
                    Ok(RecoveryApplied::ClosedUnpublished)
                }
                RecoveryAction::FinishSyncedRenameBatchMember { .. } => {
                    let witness = context.synced.ok_or(Error::InvalidIntent)?;
                    store.record_namespace_outcome(
                        approved.id,
                        approved.revision,
                        Transition {
                            state: OperationState::Completed,
                            effect: EffectState::Confirmed,
                            cancellation: None,
                            detail: "用户确认补记已验证并同步的批量改名成员。".into(),
                        },
                        Some(&context.output),
                        Some(witness),
                    )?;
                    Ok(RecoveryApplied::FinishedSyncedRenameBatchMember)
                }
                _ => Err(Error::InvalidIntent),
            };
        }
        if let RecoveryBinding::HeldRestage(record) = &approved.binding {
            return self.republish_held_transfer(
                record,
                matches!(approved.action, RecoveryAction::RestageHeldTransfer { .. }),
                cancel,
                progress,
            );
        }
        if let RecoveryBinding::Restage(record) = &approved.binding {
            if record.intent.kind == OperationKind::Copy && record.copy_staging.is_some() {
                let result = self.restart_missing_regular_copy(record, cancel, progress);
                return Ok(match copy_resume_result(record.id, result) {
                    RecoveryApplied::CopyResumed => RecoveryApplied::RestagedTransferCompleted,
                    RecoveryApplied::CopyResumeStopped(detail) => {
                        RecoveryApplied::RestagingStopped(detail)
                    }
                    RecoveryApplied::CopyResumeNeedsReview(detail) => {
                        RecoveryApplied::RestagingNeedsReview(detail)
                    }
                    other => other,
                });
            }
            return self.restart_missing_namespace_transfer(record, cancel, progress);
        }
        if matches!(
            &approved.action,
            RecoveryAction::ResumeSymlinkMove { .. }
                | RecoveryAction::ResumeHeldSymlinkMove { .. }
                | RecoveryAction::FinishRetiredSymlinkMove { .. }
        ) {
            let RecoveryBinding::SymlinkMove(record) = &approved.binding else {
                return Err(Error::InvalidIntent);
            };
            if matches!(
                &approved.action,
                RecoveryAction::FinishRetiredSymlinkMove { .. }
            ) {
                self.finish_retired_symlink_move(record)?;
                return Ok(RecoveryApplied::RetiredSymlinkMoveFinished);
            }
            return self.resume_symlink_move(record, cancel, progress);
        }
        if matches!(
            &approved.action,
            RecoveryAction::ResumeFolderMove { .. }
                | RecoveryAction::ResumeHeldFolderMove { .. }
                | RecoveryAction::FinishRetiredFolderMove { .. }
        ) {
            let RecoveryBinding::FolderMove(record) = &approved.binding else {
                return Err(Error::InvalidIntent);
            };
            if matches!(
                &approved.action,
                RecoveryAction::FinishRetiredFolderMove { .. }
            ) {
                self.finish_retired_folder_move(record)?;
                return Ok(RecoveryApplied::RetiredFolderMoveFinished);
            }
            return self.resume_folder_move(record, cancel, progress);
        }
        if matches!(
            &approved.action,
            RecoveryAction::ResumeTreeCopy { .. }
                | RecoveryAction::ContinueTreeCopyPublication { .. }
                | RecoveryAction::FinishSyncedTreeCopy { .. }
        ) {
            let RecoveryBinding::TreeCopy(record) = &approved.binding else {
                return Err(Error::InvalidIntent);
            };
            if matches!(
                &approved.action,
                RecoveryAction::FinishSyncedTreeCopy { .. }
            ) {
                self.finish_synced_tree_copy(record)?;
                return Ok(RecoveryApplied::TreeCopyPublicationFinished);
            }
            if matches!(
                &approved.action,
                RecoveryAction::ContinueTreeCopyPublication { .. }
            ) {
                return self.continue_tree_copy_publication(record, cancel, progress);
            }
            return self.resume_tree_copy(record, cancel, progress);
        }
        if matches!(
            &approved.action,
            RecoveryAction::ResumeRegularMove { .. }
                | RecoveryAction::ResumeHeldRegularMove { .. }
                | RecoveryAction::FinishRetiredMove { .. }
        ) {
            let RecoveryBinding::RegularMove(record) = &approved.binding else {
                return Err(Error::InvalidIntent);
            };
            if matches!(&approved.action, RecoveryAction::FinishRetiredMove { .. }) {
                self.finish_retired_move(record)?;
                return Ok(RecoveryApplied::RetiredMoveFinished);
            }
            return self.resume_regular_move(record, cancel, progress);
        }
        if matches!(
            &approved.action,
            RecoveryAction::FinishSyncedCopy { .. }
                | RecoveryAction::ContinueCopyPublication { .. }
        ) {
            let RecoveryBinding::CopyPublication(record) = &approved.binding else {
                return Err(Error::InvalidIntent);
            };
            if matches!(&approved.action, RecoveryAction::FinishSyncedCopy { .. }) {
                self.finish_synced_copy(record)?;
                return Ok(RecoveryApplied::CopyPublicationFinished);
            }
            let result = self.continue_copy_publication(record, cancel, progress);
            return Ok(match result {
                Ok(LocalCopyOutcome::Completed { .. }) => RecoveryApplied::CopyPublicationContinued,
                result => copy_resume_result(approved.id, result),
            });
        }
        if matches!(&approved.action, RecoveryAction::ResumeCopy { .. }) {
            let RecoveryBinding::ResumableCopy(record) = &approved.binding else {
                return Err(Error::InvalidIntent);
            };
            return Ok(copy_resume_result(
                approved.id,
                self.resume_local_copy(record, cancel, progress),
            ));
        }
        if let RecoveryAction::FinishSyncedReversal { .. } = approved.action {
            let RecoveryBinding::SyncedReversal { plan, proof } = &approved.binding else {
                return Err(Error::InvalidIntent);
            };
            let output = plan.publication_output();
            self.lock()?.record_namespace_outcome(
                approved.id,
                approved.revision,
                Transition {
                    state: OperationState::Completed,
                    effect: EffectState::Confirmed,
                    cancellation: None,
                    detail: "用户确认补记已验证并同步的反向操作。文件变更未重新执行。".into(),
                },
                Some(&output),
                Some(*proof),
            )?;
            return Ok(RecoveryApplied::FinishedSyncedReversal);
        }
        if approved.action == RecoveryAction::CloseUnpublished {
            let detail = if matches!(&approved.binding, RecoveryBinding::UnpublishedReversal(_)) {
                "用户结束了中断且未获准发布的反向操作。文件变更未重放。"
            } else {
                "用户结束了中断且未进入发布阶段的操作。"
            };
            self.lock()?.finish_recovery(
                approved.id,
                approved.revision,
                Transition {
                    state: OperationState::Cancelled,
                    effect: EffectState::NoChange,
                    cancellation: Some(CancellationOrigin::System),
                    detail: detail.into(),
                },
                RecoveryResolution::ClosedUnpublished,
            )?;
            return Ok(RecoveryApplied::ClosedUnpublished);
        }
        let request = approved.move_request().ok_or(Error::InvalidIntent)?;
        validate_interrupted_move_source(&request)?;
        let revision = match self.lock()?.transition(
            approved.id,
            approved.revision,
            Transition {
                state: OperationState::NeedsRecovery,
                effect: EffectState::Uncertain,
                cancellation: None,
                detail: "用户已授权将保留的源移回原位置，目标副本保留。".into(),
            },
        )? {
            TransitionResult::Applied(record) | TransitionResult::Known(record) => record.revision,
        };
        match restore_interrupted_move_source(&request) {
            Ok(MoveSourceRestoreOutcome::Restored) => {
                let result = self.lock().and_then(|mut store| {
                    store.finish_recovery(
                        approved.id,
                        revision,
                        Transition {
                            state: OperationState::Completed,
                            effect: EffectState::Confirmed,
                            cancellation: None,
                            detail: "源已移回原位置，目标副本保留。".into(),
                        },
                        RecoveryResolution::SourceRestored,
                    )
                });
                match result {
                    Ok(_) => {
                        let _ = self.cleanup_tree_retirement(approved.id);
                        Ok(RecoveryApplied::SourceRestored)
                    }
                    Err(error) => Ok(RecoveryApplied::SourceRestoreNeedsReview(format!(
                        "源已移回，最终操作记录未确认：{error}"
                    ))),
                }
            }
            Ok(MoveSourceRestoreOutcome::RestoredUnverified(error)) => Ok(self
                .note_uncertain_restore(
                    approved.id,
                    revision,
                    format!("源已移回，目录同步或验证未确认：{error}"),
                )),
            Ok(MoveSourceRestoreOutcome::RenameUnconfirmed(error)) => Ok(self
                .note_uncertain_restore(
                    approved.id,
                    revision,
                    format!("源恢复结果未确认：{error}"),
                )),
            Err(error) => Err(error.into()),
        }
    }

    fn note_uncertain_restore(
        &self,
        id: OperationId,
        revision: u32,
        mut note: String,
    ) -> RecoveryApplied {
        let stored = self.lock().and_then(|mut store| {
            store.transition(
                id,
                revision,
                Transition {
                    state: OperationState::NeedsRecovery,
                    effect: EffectState::Uncertain,
                    cancellation: None,
                    detail: note.clone(),
                },
            )
        });
        if let Err(error) = stored {
            note.push_str(&format!(" 最终操作记录未确认：{error}"));
        }
        RecoveryApplied::SourceRestoreNeedsReview(note)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Destination, FileReference, MutationExecution, ReversalDirection, ReversalLink,
        tests::{Fixture, record_reversible_move},
    };
    use std::{
        fs,
        panic::{AssertUnwindSafe, catch_unwind},
    };

    #[test]
    fn copy_publication_preview_is_metadata_only_and_bound_to_original_lease() {
        use crate::LocalCopyRequest;
        use jwm_file_core::{CopyDestination, CopySource, DirectoryHandle};
        use std::{ffi::OsStr, os::unix::fs::MetadataExt};

        let fixture = Fixture::new();
        let source_path = fixture.0.join("copy-source");
        let target_path = fixture.0.join("copy-target");
        fs::create_dir(&source_path).unwrap();
        fs::create_dir(&target_path).unwrap();
        fs::write(source_path.join("input"), b"saved complete private payload").unwrap();
        let source = DirectoryHandle::open(&source_path).unwrap();
        let target = DirectoryHandle::open(&target_path).unwrap();
        let metadata = fs::metadata(source_path.join("input")).unwrap();
        let service = OperationService::new(fixture.open());
        let key = service.issue_request_key().unwrap();
        let failure = catch_unwind(AssertUnwindSafe(|| {
            service.execute_resumable_local_copy(
                LocalCopyRequest {
                    request_key: key,
                    source: CopySource {
                        parent: &source,
                        displayed_parent: &source_path,
                        name: OsStr::new("input"),
                        expected_file: FileIdentity {
                            device: metadata.dev(),
                            inode: metadata.ino(),
                        },
                    },
                    destination: CopyDestination {
                        displayed_parent: &target_path,
                        name: OsStr::new("output"),
                    },
                    target: &target,
                    journal_paths: None,
                    cancellation_origin: CancellationOrigin::User,
                },
                &Cancellation::default(),
                &|progress| {
                    if progress == CopyProgress::Finalizing {
                        panic!("interrupt after final saved prefix before publication gate");
                    }
                },
            )
        }));
        assert!(failure.is_err());
        let record = service.list(OperationId(0), 10).unwrap().remove(0);
        let staging = record.copy_staging.as_ref().unwrap();
        assert_eq!(staging.stage.synced_bytes, metadata.len());
        let record = match service
            .lock()
            .unwrap()
            .enter_copy_publication(record.id, record.revision, staging.stage.payload_identity)
            .unwrap()
        {
            TransitionResult::Applied(record) | TransitionResult::Known(record) => record,
        };
        // Simulate an old marker-only record. Preparing must inspect only the
        // journal and original lease even when both physical parents disappear.
        fs::rename(&source_path, fixture.0.join("offline-source")).unwrap();
        fs::rename(&target_path, fixture.0.join("offline-target")).unwrap();
        let approved = service.prepare_recovery(record.id).unwrap().unwrap();
        assert!(
            matches!(approved.action(), RecoveryAction::ContinueCopyPublication { from, to }
            if from == &source_path.join("input") && to == &target_path.join("output"))
        );
        let blocker = service
            .lock()
            .unwrap()
            .acquire_mutation_lease(record.request_key, false)
            .unwrap();
        assert!(service.prepare_recovery(record.id).unwrap().is_none());
        assert!(service.apply_recovery(approved.clone()).is_err());
        drop(blocker);
        service
            .lock()
            .unwrap()
            .transition(
                record.id,
                record.revision,
                Transition {
                    state: OperationState::NeedsRecovery,
                    effect: EffectState::Uncertain,
                    cancellation: None,
                    detail: "publication status requires explicit review".into(),
                },
            )
            .unwrap();
        assert!(matches!(
            service.apply_recovery(approved),
            Err(Error::StaleRevision)
        ));
        assert!(matches!(
            service
                .prepare_recovery(record.id)
                .unwrap()
                .unwrap()
                .action(),
            RecoveryAction::ContinueCopyPublication { .. }
        ));
        assert!(!fixture.0.join("offline-target/output").exists());
    }

    #[test]
    fn v7_unpublished_child_requires_both_original_leases_and_fresh_approval() {
        let fixture = Fixture::new();
        let original = fixture.0.join("original");
        let published = fixture.0.join("published");
        fs::write(&original, b"namespace must remain unchanged").unwrap();
        let service = OperationService::new(fixture.open());
        let root = record_reversible_move(&service, &original, &published, OperationKind::Rename);
        let root_record = service.get(root).unwrap().unwrap();
        let root_key = root_record.request_key;
        let parent = jwm_file_core::DirectoryHandle::open(&fixture.0).unwrap();
        let key = loop {
            let key = service.issue_request_key().unwrap();
            if !crate::lease::same_stripe(root_key, key.to_bytes()) {
                break key;
            }
        };
        let root_lease = service
            .lock()
            .unwrap()
            .acquire_mutation_lease(root_key, false)
            .unwrap();
        let failure = catch_unwind(AssertUnwindSafe(|| {
            service.execute_mutation_linked::<()>(
                key,
                crate::OperationIntent {
                    kind: OperationKind::Rename,
                    sources: vec![FileReference {
                        path: published.clone(),
                        identity: root_record.intent.sources[0].identity,
                    }],
                    destination: Some(Destination {
                        directory: FileReference {
                            path: fixture.0.clone(),
                            identity: parent.identity(),
                        },
                        name: Some("original".into()),
                    }),
                },
                "interrupted before the required publication checkpoint",
                Some(ReversalLink {
                    root,
                    previous: root,
                    direction: ReversalDirection::Undo,
                }),
                |_| -> (MutationExecution<()>, _, _) {
                    panic!("intentional interruption before any publication checkpoint")
                },
            )
        }));
        assert!(failure.is_err());
        drop(root_lease);
        let child = service.list(root, 10).unwrap().remove(0);
        assert!(child.reversal_checkpoint_required);
        assert_eq!(child.state, OperationState::Committing);
        assert_eq!(child.mutation_progress, MutationProgress::default());

        // Independently acquiring either original slot must deny preview.
        let blocker = service
            .lock()
            .unwrap()
            .acquire_mutation_lease(root_key, false)
            .unwrap();
        assert_eq!(Some(blocker.identity()), root_record.lease_identity);
        assert!(service.prepare_recovery(child.id).unwrap().is_none());
        drop(blocker);
        let blocker = service
            .lock()
            .unwrap()
            .acquire_mutation_lease(child.request_key, false)
            .unwrap();
        assert_eq!(Some(blocker.identity()), child.lease_identity);
        assert!(service.prepare_recovery(child.id).unwrap().is_none());
        drop(blocker);

        let approved = service.prepare_recovery(child.id).unwrap().unwrap();
        assert_eq!(approved.action(), &RecoveryAction::CloseUnpublished);
        let blocker = service
            .lock()
            .unwrap()
            .acquire_mutation_lease(root_key, false)
            .unwrap();
        assert!(service.apply_recovery(approved.clone()).is_err());
        drop(blocker);
        let blocker = service
            .lock()
            .unwrap()
            .acquire_mutation_lease(child.request_key, false)
            .unwrap();
        assert!(service.apply_recovery(approved.clone()).is_err());
        drop(blocker);
        service
            .lock()
            .unwrap()
            .transition(
                child.id,
                child.revision,
                Transition {
                    state: OperationState::NeedsRecovery,
                    effect: EffectState::Uncertain,
                    cancellation: None,
                    detail: "subsequent review changed the revision".into(),
                },
            )
            .unwrap();
        assert!(matches!(
            service.apply_recovery(approved),
            Err(Error::StaleRevision)
        ));
        let approved = service.prepare_recovery(child.id).unwrap().unwrap();
        assert!(matches!(
            service.apply_recovery(approved.clone()).unwrap(),
            RecoveryApplied::ClosedUnpublished
        ));
        assert!(matches!(
            service.apply_recovery(approved),
            Err(Error::StaleRevision)
        ));
        let closed = service.get(child.id).unwrap().unwrap();
        assert_eq!(closed.state, OperationState::Cancelled);
        assert_eq!(closed.effect, EffectState::NoChange);
        assert_eq!(
            closed.recovery_resolution,
            Some(RecoveryResolution::ClosedUnpublished)
        );
        assert_eq!(
            service.prepare_reversal(root).unwrap().unwrap().direction(),
            ReversalDirection::Undo
        );
        assert!(!original.exists());
        assert_eq!(
            fs::read(&published).unwrap(),
            b"namespace must remain unchanged"
        );
        assert_eq!(service.get(root).unwrap(), Some(root_record));
    }
}
