//! The per-application journal client. All storage and copy work runs on workers.
use crate::{copy_ui::copy_error_message, transfer_progress::Progress, trash_ui::display_path};
use jwm_file_core::{
    Cancellation, CopyDestination, CopyError, CopyProgress, CopyReceipt, CopySource,
    DirectoryHandle, DurableCopyEvidence, open_files_operation_state_root,
};
use jwm_file_ops::{
    CancellationOrigin, EffectState, JournaledMutation, LocalCopyError, LocalCopyFilesystemOutcome,
    LocalCopyJournalPaths, LocalCopyOutcome, LocalCopyRequest, LocalCopyReview,
    MutationAdmissionError, MutationCheckpoint, MutationExecution, NamespaceOutput,
    NamespaceReview, OperationId, OperationIntent, OperationKind, OperationRecord,
    OperationService, OperationState, OperationStore, PreparedRecovery, PreparedReversal,
    RecentReversal, RecoveryApplied, ReversalApplied, ReversalDirection, ReversibleMutationResult,
    TerminalRetention,
};
use jwm_knowledge::store::{SourceMove, Store, StoreError};
use std::{
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

pub(super) struct Client {
    home: PathBuf,
    state_home: Option<PathBuf>,
    writer: Mutex<Option<Arc<OperationService>>>,
}

pub(super) enum CopyFailure {
    NoPublication(CopyError),
    Unavailable(String),
    NeedsReview(String),
}

pub(super) struct Transfer<'a> {
    pub cancel: &'a Cancellation,
    pub progress: &'a Progress,
    pub report: &'a dyn Fn(CopyProgress),
}

#[derive(Clone, Copy)]
pub(super) enum ReversalScope {
    Single,
    BatchMember,
}

impl CopyFailure {
    pub(super) fn message(self) -> String {
        match self {
            Self::NoPublication(error) => copy_error_message(error),
            Self::Unavailable(message) | Self::NeedsReview(message) => message,
        }
    }
}

fn apply_knowledge_receipt(
    store: &mut Store,
    record: &OperationRecord,
) -> Result<bool, StoreError> {
    if record.state != OperationState::Completed
        || record.effect != EffectState::Confirmed
        || !matches!(
            record.intent.kind,
            OperationKind::Move | OperationKind::Rename
        )
    {
        return Ok(false);
    }
    let ([source], Some(destination), Some(output), Some(proof)) = (
        record.intent.sources.as_slice(),
        &record.intent.destination,
        &record.namespace_output,
        record.reversal_evidence,
    ) else {
        return Ok(false);
    };
    if source.identity != output.identity || proof.output.metadata.file != output.identity {
        return Ok(false);
    }
    store.retarget_moved_source(SourceMove {
        previous: &source.path,
        current: &destination.directory.path.join(&output.name),
        previous_parent: proof.original_parent,
        current_parent: destination.directory.identity,
        output: proof.output,
    })
}

impl Client {
    pub(super) fn new(home: &Path) -> Self {
        Self::for_profile(home, std::env::var_os("XDG_STATE_HOME").map(PathBuf::from))
    }

    pub(super) fn for_profile(home: &Path, state_home: Option<PathBuf>) -> Self {
        Self {
            home: home.to_path_buf(),
            state_home,
            writer: Mutex::new(None),
        }
    }

    fn open_state(&self, create: bool) -> io::Result<DirectoryHandle> {
        open_files_operation_state_root(Some(&self.home), self.state_home.as_deref(), create)
    }

    fn writer(&self) -> Result<Arc<OperationService>, CopyFailure> {
        let mut writer = self
            .writer
            .lock()
            .map_err(|_| unavailable("操作记录服务状态不可用"))?;
        if let Some(open) = writer.as_ref() {
            return Ok(open.clone());
        }
        let root = self.open_state(true).map_err(|error| {
            let path = self
                .state_home
                .as_deref()
                .filter(|path| path.is_absolute())
                .map(Path::to_path_buf)
                .unwrap_or_else(|| self.home.join(".local/state"));
            CopyFailure::Unavailable(format!(
                "准备阶段无法初始化操作记录目录 {}，尚未开始写入目标。请检查该目录后重试。{error}",
                display_path(path.as_os_str()),
            ))
        })?;
        let store = OperationStore::open(&root).map_err(|error| {
            CopyFailure::Unavailable(format!(
                "准备阶段无法打开操作记录，尚未开始写入目标。{error}"
            ))
        })?;
        let open = Arc::new(OperationService::new(store));
        *writer = Some(open.clone());
        Ok(open)
    }

    fn reader(&self) -> Result<Option<Arc<OperationService>>, String> {
        let current = self
            .writer
            .lock()
            .map_err(|_| "操作记录服务状态不可用".to_owned())?
            .clone();
        if current.is_some() {
            return Ok(current);
        }
        let root = match self.open_state(false) {
            Ok(root) => root,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.to_string()),
        };
        OperationStore::open_existing(&root)
            .map(|store| store.map(|store| Arc::new(OperationService::new(store))))
            .map_err(|error| error.to_string())
    }

    pub(super) fn records(
        &self,
        after: OperationId,
        limit: usize,
        pending: bool,
    ) -> Result<Vec<OperationRecord>, String> {
        let Some(service) = self.reader()? else {
            return Ok(Vec::new());
        };
        let result = if pending {
            service.recovery_candidates(after, limit)
        } else {
            service.list(after, limit)
        };
        result.map_err(|error| error.to_string())
    }

    /// Knowledge follows exact confirmed renames without changing Files' result.
    pub(super) fn retarget_knowledge(&self, id: OperationId) {
        let Ok(Some(mut store)) = Store::existing_from_environment() else {
            return;
        };
        let Ok(Some(reader)) = self.reader() else {
            return;
        };
        let Ok(Some(record)) = reader.get(id) else {
            return;
        };
        let _ = apply_knowledge_receipt(&mut store, &record);
    }

    pub(super) fn review(&self, id: OperationId) -> Result<LocalCopyReview, String> {
        self.reader()?
            .ok_or_else(|| "操作记录不可用".to_owned())?
            .snapshot_copy_review(id)
            .map(|snapshot| snapshot.inspect())
            .map_err(|error| error.to_string())
    }

    pub(super) fn review_namespace(&self, id: OperationId) -> Result<NamespaceReview, String> {
        self.reader()?
            .ok_or_else(|| "操作记录不可用".to_owned())?
            .snapshot_namespace_review(id)
            .map(|snapshot| snapshot.inspect_with_source_hold())
            .map_err(|error| error.to_string())
    }

    pub(super) fn prepare_recovery(
        &self,
        id: OperationId,
    ) -> Result<Option<PreparedRecovery>, String> {
        let Some(reader) = self.reader()? else {
            return Ok(None);
        };
        reader
            .prepare_recovery(id)
            .map_err(|error| error.to_string())
    }

    pub(super) fn prepare_held_move_recovery(
        &self,
        id: OperationId,
    ) -> Result<Option<PreparedRecovery>, String> {
        let Some(reader) = self.reader()? else {
            return Ok(None);
        };
        reader
            .prepare_held_move_recovery(id)
            .map_err(|error| error.to_string())
    }

    pub(super) fn prepare_missing_transfer_restart(
        &self,
        id: OperationId,
    ) -> Result<Option<PreparedRecovery>, String> {
        let Some(reader) = self.reader()? else {
            return Ok(None);
        };
        reader
            .prepare_missing_transfer_restart(id)
            .map_err(|error| error.to_string())
    }

    pub(super) fn prepare_missing_held_transfer_restart(
        &self,
        id: OperationId,
    ) -> Result<Option<PreparedRecovery>, String> {
        let Some(reader) = self.reader()? else {
            return Ok(None);
        };
        reader
            .prepare_missing_held_transfer_restart(id)
            .map_err(|error| error.to_string())
    }

    pub(super) fn apply_recovery(
        &self,
        plan: PreparedRecovery,
        transfer: Option<&(Cancellation, Progress)>,
    ) -> Result<RecoveryApplied, String> {
        let service = self.writer().map_err(CopyFailure::message)?;
        let outcome = match transfer {
            Some((cancel, progress)) => {
                service.apply_recovery_with_progress(plan, cancel, &|phase| progress.update(phase))
            }
            None => service.apply_recovery(plan),
        };
        outcome.map_err(|error| error.to_string())
    }

    pub(super) fn prepare_reversal(
        &self,
        id: OperationId,
    ) -> Result<Option<PreparedReversal>, String> {
        let Some(reader) = self.reader()? else {
            return Ok(None);
        };
        reader
            .prepare_reversal(id)
            .map_err(|error| error.to_string())
    }

    pub(super) fn begin_rename_batch(
        &self,
        parent: &DirectoryHandle,
        plan: &jwm_file_core::RenameBatchPlan,
    ) -> Result<jwm_file_ops::RenameBatchSession, String> {
        self.writer()
            .map_err(CopyFailure::message)?
            .begin_rename_batch(parent, plan)
            .map_err(|error| error.to_string())
    }

    pub(super) fn inspect_rename_batch(
        &self,
        id: OperationId,
    ) -> Result<Option<jwm_file_ops::RenameBatchReview>, String> {
        let Some(reader) = self.reader()? else {
            return Ok(None);
        };
        reader
            .inspect_rename_batch(id)
            .map_err(|error| error.to_string())
    }

    pub(super) fn prepare_rename_batch_finish(
        &self,
        id: OperationId,
    ) -> Result<Option<jwm_file_ops::PreparedRenameBatchFinish>, String> {
        let Some(reader) = self.reader()? else {
            return Ok(None);
        };
        reader
            .prepare_rename_batch_finish(id)
            .map_err(|error| error.to_string())
    }

    pub(super) fn apply_rename_batch_finish(
        &self,
        plan: jwm_file_ops::PreparedRenameBatchFinish,
    ) -> Result<jwm_file_ops::RenameBatchReview, String> {
        self.writer()
            .map_err(CopyFailure::message)?
            .apply_rename_batch_finish(plan)
            .map_err(|error| error.to_string())
    }

    pub(super) fn prepare_batch_reversal(
        &self,
        id: OperationId,
    ) -> Result<Option<jwm_file_ops::PreparedBatchReversal>, String> {
        let Some(reader) = self.reader()? else {
            return Ok(None);
        };
        reader
            .prepare_batch_reversal(id)
            .map_err(|error| error.to_string())
    }

    pub(super) fn apply_batch_reversal(
        &self,
        plan: jwm_file_ops::PreparedBatchReversal,
    ) -> Result<jwm_file_ops::BatchReversalApplied, String> {
        self.writer()
            .map_err(CopyFailure::message)?
            .apply_batch_reversal(plan)
            .map_err(|error| error.to_string())
    }

    pub(super) fn claim_batch_legacy_undo(
        &self,
        root: OperationId,
    ) -> Result<jwm_file_ops::LegacyBatchUndoLease, String> {
        self.writer()
            .map_err(CopyFailure::message)?
            .claim_batch_legacy_undo(root)
            .map_err(|error| format!("批量操作已被其他撤销或重做占用，未执行本窗口撤销：{error}"))
    }

    pub(super) fn prepare_recent_reversal(
        &self,
        direction: ReversalDirection,
    ) -> Result<RecentReversal, String> {
        let Some(reader) = self.reader()? else {
            return Ok(RecentReversal::Empty);
        };
        reader
            .prepare_recent_reversal(direction)
            .map_err(|error| error.to_string())
    }

    pub(super) fn apply_reversal(&self, plan: PreparedReversal) -> Result<ReversalApplied, String> {
        let direction = plan.direction();
        self.writer()
            .map_err(CopyFailure::message)?
            .apply_reversal(plan)
            .map_err(|error| match error {
                jwm_file_ops::Error::Io(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    match direction {
                        ReversalDirection::Undo => "原名称已被占用，未覆盖任何文件。".to_owned(),
                        ReversalDirection::Redo => "目标名称已被占用，未覆盖任何文件。".to_owned(),
                    }
                }
                jwm_file_ops::Error::StaleRevision => {
                    "可执行的操作已变化，请重新打开预览。".to_owned()
                }
                error => error.to_string(),
            })
    }

    pub(super) fn run_mutation<T>(
        &self,
        intent: OperationIntent,
        run: impl FnOnce() -> MutationExecution<T>,
    ) -> Result<JournaledMutation<T>, String> {
        self.run_mutation_with_output(intent, || (run(), None))
    }

    pub(super) fn run_mutation_with_output<T>(
        &self,
        intent: OperationIntent,
        run: impl FnOnce() -> (MutationExecution<T>, Option<NamespaceOutput>),
    ) -> Result<JournaledMutation<T>, String> {
        self.run_mutation_recording(intent, "", run)
    }

    pub(super) fn run_mutation_recording<T>(
        &self,
        intent: OperationIntent,
        gate_detail: &str,
        run: impl FnOnce() -> (MutationExecution<T>, Option<NamespaceOutput>),
    ) -> Result<JournaledMutation<T>, String> {
        self.run_mutation_checkpointed(intent, gate_detail, |_| run())
    }

    pub(super) fn run_mutation_checkpointed<T>(
        &self,
        intent: OperationIntent,
        gate_detail: &str,
        run: impl FnOnce(
            &dyn Fn(MutationCheckpoint) -> io::Result<()>,
        ) -> (MutationExecution<T>, Option<NamespaceOutput>),
    ) -> Result<JournaledMutation<T>, String> {
        self.run_mutation_reversible(intent, gate_detail, ReversalScope::Single, |checkpoint| {
            let (execution, output) = run(checkpoint);
            (execution, output, None)
        })
    }

    pub(super) fn run_mutation_reversible<T>(
        &self,
        intent: OperationIntent,
        gate_detail: &str,
        scope: ReversalScope,
        run: impl FnOnce(&dyn Fn(MutationCheckpoint) -> io::Result<()>) -> ReversibleMutationResult<T>,
    ) -> Result<JournaledMutation<T>, String> {
        let service = self.writer().map_err(CopyFailure::message)?;
        let key = service.issue_request_key().map_err(mutation_unavailable)?;
        let mut run = Some(run);
        let mut execute = || {
            let invoke = |checkpoint: &dyn Fn(MutationCheckpoint) -> io::Result<()>| {
                run.take().expect("a mutation executor runs only once")(checkpoint)
            };
            match scope {
                ReversalScope::Single => {
                    service.execute_mutation_reversible(key, intent.clone(), gate_detail, invoke)
                }
                ReversalScope::BatchMember => service.execute_mutation_reversible_group_member(
                    key,
                    intent.clone(),
                    gate_detail,
                    invoke,
                ),
            }
        };
        let mut result = execute();
        if matches!(
            &result,
            Err(MutationAdmissionError::Store(jwm_file_ops::Error::Capacity))
        ) {
            service
                .retain_terminal(TerminalRetention { keep_recent: 1024 })
                .map_err(mutation_unavailable)?;
            result = execute();
        }
        result.map_err(|error| match error {
            MutationAdmissionError::Store(error) => mutation_unavailable(error),
            MutationAdmissionError::Known(id) | MutationAdmissionError::Archived(id) => {
                format!("操作 #{} 已有记录，本次未重新执行。", id.0)
            }
        })
    }

    pub(super) fn copy_regular(
        &self,
        target: &DirectoryHandle,
        source: CopySource<'_>,
        destination: CopyDestination<'_>,
        transfer: &Transfer<'_>,
        scope: ReversalScope,
    ) -> Result<CopyReceipt, CopyFailure> {
        let target_path = destination.displayed_parent.join(destination.name);
        let journal_paths =
            LocalCopyJournalPaths::capture(source.parent, target).map_err(|error| {
                CopyFailure::Unavailable(format!("无法核对复制目录，目标未写入：{error}"))
            })?;
        let service = self.writer()?;
        let request_key = service.issue_request_key().map_err(unavailable)?;
        let run = || {
            let execute = match scope {
                ReversalScope::Single => {
                    OperationService::execute_resumable_local_copy_reversible_with_origin
                }
                ReversalScope::BatchMember => {
                    OperationService::execute_resumable_local_copy_with_origin
                }
            };
            execute(
                &service,
                LocalCopyRequest {
                    request_key,
                    source,
                    destination,
                    target,
                    cancellation_origin: CancellationOrigin::System,
                    journal_paths: Some(&journal_paths),
                },
                transfer.cancel,
                transfer.report,
                &|| transfer.progress.cancellation_origin(),
            )
        };
        let mut result = run();
        if matches!(
            &result,
            Err(LocalCopyError::Store(jwm_file_ops::Error::Capacity))
        ) {
            service
                .retain_terminal(TerminalRetention { keep_recent: 1024 })
                .map_err(unavailable)?;
            // Capacity was detected before work started. The same key still
            // protects this admission if another instance changed the journal.
            result = run();
        }
        match result {
            Ok(LocalCopyOutcome::Completed { receipt, .. }) => Ok(CopyReceipt {
                bytes: receipt.bytes,
                identity: receipt.identity,
            }),
            Ok(LocalCopyOutcome::Stopped { record, error })
                if record.state == OperationState::Running && record.copy_staging.is_some() =>
            {
                Err(CopyFailure::NeedsReview(format!(
                    "复制 #{} 已暂停，可从文件操作记录续传。{}",
                    record.id.0,
                    copy_error_message(error),
                )))
            }
            Ok(LocalCopyOutcome::Stopped { error, .. }) => Err(CopyFailure::NoPublication(error)),
            Ok(LocalCopyOutcome::NeedsRecovery { record, receipt }) => {
                Err(needs_review(record.id, &target_path, &receipt.evidence))
            }
            Ok(LocalCopyOutcome::Known(record)) => Err(CopyFailure::NeedsReview(format!(
                "操作 #{} 已有记录。请查看文件操作记录并核对目标 {}。",
                record.id.0,
                display_path(target_path.as_os_str()),
            ))),
            Ok(LocalCopyOutcome::Archived(..)) => Err(CopyFailure::Unavailable(
                "此复制请求已归档，本次没有重新执行。".into(),
            )),
            Err(LocalCopyError::Store(error)) => Err(unavailable(error)),
            Err(LocalCopyError::StateUnavailable(failure)) => match failure.filesystem {
                LocalCopyFilesystemOutcome::NotStarted => Err(unavailable(failure.error)),
                LocalCopyFilesystemOutcome::NoChange(error) => {
                    Err(CopyFailure::NoPublication(error))
                }
                LocalCopyFilesystemOutcome::Publication(receipt) => Err(needs_review(
                    failure.last_record.id,
                    &target_path,
                    &receipt.evidence,
                )),
            },
        }
    }
}

fn mutation_unavailable(error: impl std::fmt::Display) -> String {
    format!("无法保存可靠的文件操作记录，本次文件操作未执行：{error}")
}

fn unavailable(error: impl std::fmt::Display) -> CopyFailure {
    CopyFailure::Unavailable(format!("无法保存可靠的文件操作记录，目标未写入：{error}"))
}

fn needs_review(
    id: OperationId,
    destination: &Path,
    evidence: &DurableCopyEvidence,
) -> CopyFailure {
    let outcome = match evidence {
        DurableCopyEvidence::Synced(_) => "目标已同步，操作记录的最终状态未确认",
        DurableCopyEvidence::PublishedUnconfirmed(_) => "目标已发布，持久化未确认",
        DurableCopyEvidence::PublicationUnconfirmed(_) => "目标是否已发布尚未确认",
    };
    CopyFailure::NeedsReview(format!(
        "操作 #{} {outcome}。请在文件操作记录中核对目标 {}，避免重复粘贴。",
        id.0,
        display_path(destination.as_os_str()),
    ))
}
