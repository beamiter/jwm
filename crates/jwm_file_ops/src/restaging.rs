//! Explicit restart of a lost transfer, under its original operation lease.
mod held;
use crate::{
    EffectState, Error, HeldRestagingEvidence, MutationCheckpoint, NamespaceOutput, OperationKind,
    OperationRecord, OperationService, OperationState, RecoveryApplied, Result, Transition,
    local_copy::open_bound_parent, record_move_checkpoint, stage_replace::RestagingStage,
};
pub(crate) use held::held_restage_request;
use jwm_file_core::{
    Cancellation, CopyDestination, CopyProgress, CopySource, DirectoryHandle, FileIdentity,
    FolderMoveSource, MissingStageRoutes, MoveAcrossOutcome, MoveCheckpoint, RegularMoveResume,
    RegularMoveSource, TreeCopyCallbacks, TreeCopyPublication, check_fresh_stage_route,
    copy_tree_resumable, move_folder_across_mounts_resumable_with_receipt,
    move_symlink_across_mounts_resumable_with_receipt, preflight_regular_restaging,
    preflight_symlink_restaging, preflight_tree_restaging,
    resume_cross_mount_regular_move_with_receipt,
};
use std::{cell::RefCell, ffi::OsStr, io, path::Path};

pub(crate) struct RestagingPaths<'a> {
    source_parent: DirectoryHandle,
    pub(crate) target: DirectoryHandle,
    source_path: &'a Path,
    source_name: &'a OsStr,
    target_path: &'a Path,
    target_name: &'a OsStr,
    source_parent_id: FileIdentity,
    source_id: FileIdentity,
    target_parent_id: FileIdentity,
    wrapper_name: &'a OsStr,
    wrapper_id: FileIdentity,
}

impl<'a> RestagingPaths<'a> {
    pub(crate) fn open(record: &'a OperationRecord) -> Result<Self> {
        let [source] = record.intent.sources.as_slice() else {
            return Err(Error::InvalidIntent);
        };
        let destination = record
            .intent
            .destination
            .as_ref()
            .ok_or(Error::InvalidIntent)?;
        let source_path = source.path.parent().ok_or(Error::InvalidIntent)?;
        let source_name = source.path.file_name().ok_or(Error::InvalidIntent)?;
        let target_name = destination.name.as_deref().ok_or(Error::InvalidIntent)?;
        let (source_parent_id, wrapper_name, wrapper_id) = if let Some(stage) = &record.copy_staging
        {
            (
                stage.source_parent,
                stage.stage.staging_name.as_os_str(),
                stage.stage.staging_identity,
            )
        } else if let Some(tree) = &record.tree_copy {
            (
                tree.stage.source_parent,
                tree.stage.wrapper_name.as_os_str(),
                tree.stage.wrapper_identity,
            )
        } else if let Some(link) = &record.move_symlink {
            (
                link.stage.evidence.source_parent,
                link.stage.wrapper_name.as_os_str(),
                link.stage.wrapper_identity,
            )
        } else {
            return Err(Error::InvalidIntent);
        };
        let target_path = &destination.directory.path;
        let target_parent_id = destination.directory.identity;
        Ok(Self {
            source_parent: open_bound_parent(source_path, source_parent_id)?,
            target: open_bound_parent(target_path, target_parent_id)?,
            source_path,
            source_name,
            target_path,
            target_name,
            source_parent_id,
            source_id: source.identity,
            target_parent_id,
            wrapper_name,
            wrapper_id,
        })
    }

    pub(crate) fn routes(&self) -> MissingStageRoutes<'_> {
        MissingStageRoutes {
            source_parent: &self.source_parent,
            source_parent_path: self.source_path,
            expected_source_parent: self.source_parent_id,
            destination_parent: &self.target,
            destination_parent_path: self.target_path,
            expected_destination_parent: self.target_parent_id,
            wrapper_name: self.wrapper_name,
            wrapper_identity: self.wrapper_id,
            final_name: self.target_name,
        }
    }

    pub(crate) fn source(&self) -> CopySource<'_> {
        CopySource {
            parent: &self.source_parent,
            displayed_parent: self.source_path,
            name: self.source_name,
            expected_file: self.source_id,
        }
    }

    pub(crate) fn destination(&self) -> CopyDestination<'_> {
        CopyDestination {
            displayed_parent: self.target_path,
            name: self.target_name,
        }
    }

    fn move_source(&self) -> RegularMoveSource<'_> {
        RegularMoveSource {
            parent: &self.source_parent,
            displayed_parent: self.source_path,
            name: self.source_name,
            identity: self.source_id,
        }
    }
}

struct RestagingWorker<'a> {
    service: &'a OperationService,
    approved: &'a OperationRecord,
    paths: &'a RestagingPaths<'a>,
    active: RefCell<Option<OperationRecord>>,
    retirement: RefCell<crate::move_tree_retirement::Session>,
    progress: &'a dyn Fn(CopyProgress),
}

impl RestagingWorker<'_> {
    fn install(&self, stage: RestagingStage) -> io::Result<()> {
        self.install_replacement(stage, None)
    }

    fn install_replacement(
        &self,
        stage: RestagingStage,
        held: Option<HeldRestagingEvidence>,
    ) -> io::Result<()> {
        if self.active.borrow().is_some() {
            return Err(io::Error::other("a fresh stage is already bound"));
        }
        let (name, identity) = match &stage {
            RestagingStage::Regular { stage, .. } => {
                (stage.staging_name.clone(), stage.staging_identity)
            }
            RestagingStage::Tree { stage, .. } => {
                (stage.wrapper_name.clone(), stage.wrapper_identity)
            }
            RestagingStage::Symlink(stage) => (stage.wrapper_name.clone(), stage.wrapper_identity),
        };
        check_fresh_stage_route(&self.paths.routes(), &name, identity)?;
        let newest = self
            .service
            .lock()
            .and_then(|mut store| match held {
                Some(held) => store.replace_missing_held_stage(self.approved, stage, held),
                None => store.replace_missing_stage(self.approved, stage),
            })
            .map_err(io::Error::other)?;
        *self.active.borrow_mut() = Some(newest);
        if self.approved.tree_retirement.is_some() {
            // Changed old metadata must not stop the new attempt.
            let _ = self
                .service
                .cleanup_superseded_retirements(Some(self.approved.id));
        }
        (self.progress)(CopyProgress::Staging {
            completed: 0,
            total: 0,
        });
        Ok(())
    }

    fn checkpoint(&self, checkpoint: MutationCheckpoint) -> io::Result<()> {
        let active = self.active.borrow();
        let record = active
            .as_ref()
            .ok_or_else(|| io::Error::other("fresh stage is not durably bound"))?;
        let generation = crate::stage_replace::generation(record).map_err(io::Error::other)?;
        self.retirement
            .borrow_mut()
            .persist(
                self.service,
                record.id,
                record.revision,
                Some(generation),
                checkpoint,
            )
            .map_err(io::Error::other)
    }

    fn move_checkpoint(&self, event: MoveCheckpoint) -> io::Result<()> {
        if self.active.borrow().is_none() {
            return self.install(match event {
                MoveCheckpoint::RegularStaging {
                    original_parent,
                    stage,
                } => RestagingStage::Regular {
                    source_parent: original_parent,
                    stage,
                },
                MoveCheckpoint::TreeStaging { source, stage } => RestagingStage::Tree {
                    source: Some(source),
                    stage: *stage,
                },
                MoveCheckpoint::SymlinkStaging(stage) => RestagingStage::Symlink(*stage),
                _ => {
                    return Err(io::Error::other(
                        "restaging requires a durable private stage before publication",
                    ));
                }
            });
        }
        record_move_checkpoint(event, &|checkpoint| self.checkpoint(checkpoint), |_| {
            Err(io::Error::other(
                "same-mount rename cannot replace a lost transfer stage",
            ))
        })
    }

    fn completed(&self, identity: FileIdentity) -> Result<RecoveryApplied> {
        let active = self.active.borrow();
        let record = active.as_ref().ok_or(Error::InvalidTransition)?;
        let output = NamespaceOutput {
            name: self.paths.target_name.to_owned(),
            identity,
        };
        let result = self.service.lock().and_then(|mut store| {
            store.record_namespace_outcome(
                record.id,
                record.revision,
                Transition {
                    state: OperationState::Completed,
                    effect: EffectState::Confirmed,
                    cancellation: None,
                    detail: "重新暂存后已核对并同步。".into(),
                },
                Some(&output),
                None,
            )
        });
        Ok(match result {
            Ok(_) => {
                if record.move_tree.is_some() {
                    let _ = self.service.cleanup_tree_retirement(record.id);
                }
                RecoveryApplied::RestagedTransferCompleted
            }
            Err(error) => RecoveryApplied::RestagingNeedsReview(error.to_string()),
        })
    }
}

impl OperationService {
    pub(crate) fn restart_missing_namespace_transfer(
        &self,
        approved: &OperationRecord,
        cancel: &Cancellation,
        progress: &dyn Fn(CopyProgress),
    ) -> Result<RecoveryApplied> {
        let paths = match RestagingPaths::open(approved) {
            Ok(paths) => paths,
            Err(Error::Io(error)) => {
                return Ok(RecoveryApplied::RestagingStopped(error.to_string()));
            }
            Err(error) => return Err(error),
        };
        let worker = RestagingWorker {
            service: self,
            approved,
            paths: &paths,
            active: RefCell::new(None),
            retirement: RefCell::new(crate::move_tree_retirement::Session::default()),
            progress,
        };
        let routes = paths.routes();
        let is_move = approved.intent.kind == OperationKind::Move;
        let move_checkpoint = |event| worker.move_checkpoint(event);
        let result = if let Some(tree) = &approved.tree_copy {
            let plan =
                match preflight_tree_restaging(&routes, paths.source_name, &tree.stage, cancel) {
                    Ok(plan) => plan,
                    Err(error) => return Ok(RecoveryApplied::RestagingStopped(error.to_string())),
                };
            if is_move {
                move_folder_across_mounts_resumable_with_receipt(
                    FolderMoveSource {
                        parent: &paths.source_parent,
                        displayed_parent: paths.source_path,
                        name: paths.source_name,
                        identity: paths.source_id,
                    },
                    &paths.target,
                    paths.target_path,
                    cancel,
                    progress,
                    &move_checkpoint,
                )
            } else {
                let receipt = copy_tree_resumable(
                    &plan,
                    &paths.target,
                    paths.target_path,
                    paths.target_name,
                    cancel,
                    TreeCopyCallbacks {
                        progress,
                        checkpoint: &|stage| {
                            if worker.active.borrow().is_none() {
                                worker.install(RestagingStage::Tree {
                                    source: None,
                                    stage: stage.clone(),
                                })
                            } else {
                                worker
                                    .checkpoint(MutationCheckpoint::TreeCopyStaging(stage.clone()))
                            }
                        },
                        before_publish: &|identity| {
                            worker.checkpoint(MutationCheckpoint::PublicationCandidate(
                                NamespaceOutput {
                                    name: paths.target_name.to_owned(),
                                    identity,
                                },
                            ))
                        },
                        after_sync: Some(&|identity| {
                            worker.checkpoint(MutationCheckpoint::TreeCopySynced(identity))
                        }),
                    },
                );
                return match receipt {
                    Ok(receipt) if matches!(receipt.publication, TreeCopyPublication::Synced) => {
                        worker.completed(receipt.receipt.identity)
                    }
                    Ok(receipt) => Ok(RecoveryApplied::RestagingNeedsReview(format!(
                        "{:?}",
                        receipt.publication
                    ))),
                    Err(error) => Ok(RecoveryApplied::RestagingStopped(format!("{error:?}"))),
                };
            }
        } else if let Some(link) = &approved.move_symlink {
            if let Err(error) =
                preflight_symlink_restaging(&routes, paths.source_name, &link.stage, cancel)
            {
                return Ok(RecoveryApplied::RestagingStopped(error.to_string()));
            }
            move_symlink_across_mounts_resumable_with_receipt(
                paths.move_source(),
                &paths.target,
                paths.target_path,
                cancel,
                progress,
                &move_checkpoint,
            )
        } else if let Some(copy) = &approved.copy_staging {
            if !is_move {
                return Err(Error::InvalidIntent);
            }
            if let Err(error) =
                preflight_regular_restaging(&routes, paths.source(), &copy.stage, cancel)
            {
                return Ok(RecoveryApplied::RestagingStopped(error.to_string()));
            }
            resume_cross_mount_regular_move_with_receipt(
                paths.move_source(),
                &paths.target,
                paths.target_path,
                RegularMoveResume::Restage {
                    source: copy.stage.source,
                },
                cancel,
                progress,
                &move_checkpoint,
            )
        } else {
            return Err(Error::InvalidIntent);
        };
        match result {
            Ok(receipt)
                if matches!(
                    receipt.outcome,
                    MoveAcrossOutcome::Moved | MoveAcrossOutcome::MovedWithStaging { .. }
                ) =>
            {
                worker.completed(receipt.identity.ok_or(Error::InvalidTransition)?)
            }
            Ok(receipt) => Ok(RecoveryApplied::RestagingNeedsReview(format!(
                "{:?}",
                receipt.outcome
            ))),
            Err(error) => Ok(RecoveryApplied::RestagingStopped(format!("{error:?}"))),
        }
    }
}
