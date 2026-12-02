//! One latest rename action, with explicit remainder after partial batch undo.
use crate::{
    MutationOutcome, MutationWork, Shared, SignalOnDrop,
    batch_copy_result::{BatchCopyReport, BatchStatus},
    copy_operations, copy_ui, device_release,
    navigation::PublishedEntry,
    transfer_progress::{Progress, Transfer},
    trash_ui,
};
use gtk4::{self as gtk, prelude::*};
use jwm_file_core::{
    COPY_BATCH_LIMIT, Cancellation, CopyProgress, DirectoryHandle, FileIdentity, RenameError,
    RenameReceipt,
};
use std::{
    ffi::{OsStr, OsString},
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    thread,
};

pub(super) const OPERATION: &str = "撤销批量重命名";

#[derive(Clone)]
pub(super) enum RenameUndo {
    Single {
        path: PathBuf,
        directory: FileIdentity,
        operation: jwm_file_ops::OperationId,
    },
    Batch(UndoBatch),
}

impl RenameUndo {
    pub(super) fn path(&self) -> &Path {
        match self {
            Self::Single { path, .. } => path,
            Self::Batch(batch) => &batch.path,
        }
    }
}

#[derive(Clone)]
pub(super) struct UndoBatch {
    root: Option<jwm_file_ops::OperationId>,
    path: PathBuf,
    directory_identity: FileIdentity,
    receipts: Vec<(OsString, Arc<RenameReceipt>)>,
}

impl UndoBatch {
    pub(super) fn with_root(mut self, root: jwm_file_ops::OperationId) -> Self {
        self.root = Some(root);
        self
    }

    pub(super) fn new(
        path: &Path,
        directory_identity: FileIdentity,
        receipts: Vec<(OsString, RenameReceipt)>,
    ) -> Option<Self> {
        if !path.is_absolute()
            || receipts.is_empty()
            || receipts.len() > COPY_BATCH_LIMIT
            || receipts.iter().any(|(name, receipt)| {
                Path::new(name).file_name() != Some(name.as_os_str())
                    || receipt.directory_identity() != directory_identity
            })
        {
            return None;
        }
        Some(Self {
            root: None,
            path: path.to_path_buf(),
            directory_identity,
            receipts: receipts
                .into_iter()
                .map(|(name, receipt)| (name, Arc::new(receipt)))
                .collect(),
        })
    }
}

pub(super) struct RenameExecution<T> {
    pub id: jwm_file_ops::OperationId,
    pub result: Result<T, RenameError>,
    pub notice: Option<String>,
}

pub(super) fn journal_intent(
    canonical_parent: &Path,
    parent: FileIdentity,
    source: &OsStr,
    item: FileIdentity,
    target: &OsStr,
) -> jwm_file_ops::OperationIntent {
    jwm_file_ops::OperationIntent {
        kind: jwm_file_ops::OperationKind::Rename,
        sources: vec![jwm_file_ops::FileReference {
            path: canonical_parent.join(source),
            identity: item,
        }],
        destination: Some(jwm_file_ops::Destination {
            directory: jwm_file_ops::FileReference {
                path: canonical_parent.to_path_buf(),
                identity: parent,
            },
            name: Some(target.to_os_string()),
        }),
    }
}

pub(super) fn intent_for(
    parent: &DirectoryHandle,
    source: &OsStr,
    item: FileIdentity,
    target: &OsStr,
) -> Result<jwm_file_ops::OperationIntent, String> {
    let path = jwm_file_ops::canonical_journal_parent(parent)
        .map_err(|error| format!("无法核对重命名目录，未执行：{error}"))?;
    Ok(journal_intent(
        &path,
        parent.identity(),
        source,
        item,
        target,
    ))
}

fn unchanged_error(error: &RenameError) -> bool {
    match error {
        RenameError::InvalidName | RenameError::ParentChanged | RenameError::SourceChanged => true,
        RenameError::Io(error) => matches!(
            error.kind(),
            ErrorKind::AlreadyExists
                | ErrorKind::PermissionDenied
                | ErrorKind::NotFound
                | ErrorKind::InvalidInput
                | ErrorKind::NotADirectory
                | ErrorKind::DirectoryNotEmpty
                | ErrorKind::ReadOnlyFilesystem
        ),
    }
}

pub(super) fn journal<T>(
    operations: &copy_operations::Client,
    parent: &DirectoryHandle,
    intent: jwm_file_ops::OperationIntent,
    run: impl FnOnce() -> Result<T, RenameError>,
    classify: impl FnOnce(&T) -> jwm_file_ops::MutationEffect,
) -> Result<RenameExecution<T>, String> {
    journal_with_sync(operations, intent, run, classify, || parent.sync_entries())
}

fn journal_with_sync<T>(
    operations: &copy_operations::Client,
    intent: jwm_file_ops::OperationIntent,
    run: impl FnOnce() -> Result<T, RenameError>,
    classify: impl FnOnce(&T) -> jwm_file_ops::MutationEffect,
    sync: impl FnOnce() -> std::io::Result<()>,
) -> Result<RenameExecution<T>, String> {
    let journaled = operations.run_mutation(intent, || execute_rename(run, classify, sync))?;
    Ok(finish_journal(journaled))
}

/// Attach the post-sync observation for a forward rename. Batch members keep
/// the observation for explicit History review.
pub(super) fn journal_forward<T>(
    operations: &copy_operations::Client,
    parent: &DirectoryHandle,
    intent: jwm_file_ops::OperationIntent,
    scope: copy_operations::ReversalScope,
    run: impl FnOnce() -> Result<T, RenameError>,
    classify: impl FnOnce(&T) -> jwm_file_ops::MutationEffect,
    observe: impl FnOnce(
        &T,
    ) -> Option<(
        jwm_file_ops::NamespaceOutput,
        jwm_file_core::NamespaceObservation,
    )>,
) -> Result<RenameExecution<T>, String> {
    let journaled = operations.run_mutation_reversible(
        intent,
        "forward rename observed through retained inode",
        scope,
        |_| forward_execution(parent, run, classify, observe),
    )?;
    Ok(finish_journal(journaled))
}

pub(super) fn journal_forward_in_batch<T>(
    session: &jwm_file_ops::RenameBatchSession,
    parent: &DirectoryHandle,
    intent: jwm_file_ops::OperationIntent,
    run: impl FnOnce() -> Result<T, RenameError>,
    classify: impl FnOnce(&T) -> jwm_file_ops::MutationEffect,
    observe: impl FnOnce(
        &T,
    ) -> Option<(
        jwm_file_ops::NamespaceOutput,
        jwm_file_core::NamespaceObservation,
    )>,
) -> Result<RenameExecution<T>, String> {
    let journaled = session
        .execute_member(
            intent,
            "forward batch rename observed through retained inode",
            |_| forward_execution(parent, run, classify, observe),
        )
        .map_err(|error| format!("无法保存批量重命名成员记录：{error:?}"))?;
    Ok(finish_journal(journaled))
}

fn forward_execution<T>(
    parent: &DirectoryHandle,
    run: impl FnOnce() -> Result<T, RenameError>,
    classify: impl FnOnce(&T) -> jwm_file_ops::MutationEffect,
    observe: impl FnOnce(
        &T,
    ) -> Option<(
        jwm_file_ops::NamespaceOutput,
        jwm_file_core::NamespaceObservation,
    )>,
) -> jwm_file_ops::ReversibleMutationResult<Result<T, RenameError>> {
    let execution = execute_rename(run, classify, || parent.sync_entries());
    let observed = if execution.effect == jwm_file_ops::MutationEffect::Completed {
        execution.value.as_ref().ok().and_then(observe)
    } else {
        None
    };
    let (output, evidence) = observed.map_or((None, None), |(output, observation)| {
        (
            Some(output),
            Some(jwm_file_ops::NamespaceReversalEvidence {
                original_parent: parent.identity(),
                output: observation,
            }),
        )
    });
    (execution, output, evidence)
}

pub(super) fn forward_observation(
    parent: &DirectoryHandle,
    receipt: &RenameReceipt,
) -> Option<(
    jwm_file_ops::NamespaceOutput,
    jwm_file_core::NamespaceObservation,
)> {
    let observed = receipt.observe_current(parent).ok()?;
    Some((
        jwm_file_ops::NamespaceOutput {
            name: receipt.current_name().to_os_string(),
            identity: observed.metadata.file,
        },
        observed,
    ))
}

fn execute_rename<T>(
    run: impl FnOnce() -> Result<T, RenameError>,
    classify: impl FnOnce(&T) -> jwm_file_ops::MutationEffect,
    sync: impl FnOnce() -> std::io::Result<()>,
) -> jwm_file_ops::MutationExecution<Result<T, RenameError>> {
    use jwm_file_ops::{MutationEffect, MutationExecution};
    let result = run();
    let (mut effect, mut detail) = match &result {
        Ok(value) => (classify(value), String::new()),
        Err(error) => (
            if unchanged_error(error) {
                MutationEffect::Unchanged
            } else {
                MutationEffect::NeedsReview
            },
            error.to_string(),
        ),
    };
    if result.is_ok()
        && matches!(
            &effect,
            MutationEffect::Completed | MutationEffect::NeedsReview
        )
    {
        if let Err(error) = sync() {
            effect = MutationEffect::NeedsReview;
            detail = format!("名称变更已返回，目录同步未确认：{error}");
        } else if matches!(&effect, MutationEffect::NeedsReview) {
            detail = "名称变更已执行，但未能核实变更后的项目。".into();
        }
    }
    MutationExecution {
        value: result,
        effect,
        detail,
    }
}

fn finish_journal<T>(
    journaled: jwm_file_ops::JournaledMutation<Result<T, RenameError>>,
) -> RenameExecution<T> {
    use jwm_file_ops::MutationEffect;
    let mut notice =
        matches!(&journaled.execution.effect, MutationEffect::NeedsReview).then(|| {
            format!(
                "操作 #{} 的重命名结果需要核对：{} 请检查当前名称和文件操作记录，避免直接重试。",
                journaled.id.0, journaled.execution.detail
            )
        });
    if let Some(error) = journaled.record_error {
        let text = format!(
            "操作 #{} 的文件系统结果已返回，最终操作记录未确认：{error}。请核对当前名称和文件操作记录。",
            journaled.id.0
        );
        match notice.as_mut() {
            Some(notice) => {
                notice.push(' ');
                notice.push_str(&text);
            }
            None => notice = Some(text),
        }
    }
    RenameExecution {
        id: journaled.id,
        result: journaled.execution.value,
        notice,
    }
}

pub(super) fn start_batch(state: &Shared, status: &gtk::Label) {
    let mut browser = state.borrow_mut();
    if browser.mutation.is_some() || browser.dialog_open || browser.transfer_queue.has_work() {
        copy_ui::notice(status, "请等当前文件操作和传输队列完成后再撤销。");
        return;
    }
    let Some(RenameUndo::Batch(batch)) = browser.rename_undo.clone() else {
        return;
    };
    if device_release::is_preparing(&batch.path) {
        copy_ui::notice(status, device_release::PREPARING);
        return;
    }
    let detail = format!(
        "{} 个项目，原目录：{}",
        batch.receipts.len(),
        trash_ui::display_path(batch.path.as_os_str())
    );
    let path = batch.path.clone();
    let directory_identity = batch.directory_identity;
    let operations = browser.copy_operations.clone();
    let wake = browser.wake.clone();
    let transfer = Transfer::new(wake.clone(), detail.clone());
    let (cancel, progress) = (transfer.cancel.clone(), transfer.progress.clone());
    let (send, reply) = mpsc::sync_channel(1);
    match thread::Builder::new()
        .name("jwm-files-undo-batch-rename".into())
        .spawn(move || {
            let _notify = SignalOnDrop(wake);
            let _ = send.send(undo(batch, &cancel, &progress, &operations));
        }) {
        Ok(_) => {
            // Only an explicit worker remainder can authorize another try.
            browser.rename_undo = None;
            if let Some(activation) = browser.activation.take() {
                activation.cancel.cancel();
            }
            browser.mutation = Some(MutationWork {
                directory_identity,
                path,
                operation: OPERATION,
                reply,
                copy: Some(transfer),
            });
            copy_ui::notice(status, &format!("正在撤销批量重命名：{detail}"));
        }
        Err(error) => copy_ui::notice(status, &format!("无法开始撤销批量重命名：{error}")),
    }
}

fn undo(
    batch: UndoBatch,
    cancel: &Cancellation,
    progress: &Progress,
    operations: &copy_operations::Client,
) -> Result<MutationOutcome, String> {
    // The guard seals the legacy choice before the first possible mutation and
    // prevents an independent durable inverse from racing this scoped worker.
    let _legacy_lease = if cancel.check().is_ok() {
        batch
            .root
            .map(|root| operations.claim_batch_legacy_undo(root))
            .transpose()?
    } else {
        None
    };
    let directory = if cancel.check().is_err() {
        None
    } else {
        let directory = DirectoryHandle::open(&batch.path)
            .map_err(|error| format!("无法打开原目录，未撤销重命名：{error}"))?;
        if directory.identity() != batch.directory_identity {
            return Err("原目录已变化，未撤销重命名。请检查当前名称。".into());
        }
        Some(directory)
    };
    let UndoBatch {
        root,
        path,
        directory_identity,
        receipts,
    } = batch;
    let count = receipts.len();
    let mut remaining = Vec::new();
    let mut items = Vec::with_capacity(count);
    let mut stopped = false;
    let mut retired = false;
    let mut notices = Vec::new();
    let canonical = directory
        .as_ref()
        .map(jwm_file_ops::canonical_journal_parent)
        .transpose()
        .map_err(|error| format!("无法核对撤销目录，未执行：{error}"))?;
    for (index, (name, receipt)) in receipts.into_iter().rev().enumerate() {
        let result = if stopped || cancel.check().is_err() {
            stopped = true;
            if !retired {
                remaining.push((name.clone(), receipt));
            }
            BatchStatus::NotStarted
        } else {
            progress.update_item(index, count, CopyProgress::Finalizing);
            let directory = directory
                .as_ref()
                .expect("uncancelled undo opened its directory");
            let intent = journal_intent(
                canonical
                    .as_ref()
                    .expect("uncancelled undo captured its directory"),
                directory_identity,
                receipt.current_name(),
                receipt.item_identity(),
                receipt.previous_name(),
            );
            let execution = journal(
                operations,
                directory,
                intent,
                || receipt.undo_verified(directory, &path),
                |verified| {
                    if *verified {
                        jwm_file_ops::MutationEffect::Completed
                    } else {
                        jwm_file_ops::MutationEffect::NeedsReview
                    }
                },
            );
            let execution = match execution {
                Ok(execution) => execution,
                Err(error) => {
                    remaining.push((name.clone(), receipt));
                    stopped = true;
                    items.push((name, BatchStatus::Failed(error)));
                    continue;
                }
            };
            if let Some(notice) = execution.notice {
                notices.push(notice);
            }
            match execution.result {
                Ok(true) => BatchStatus::PublishedRename {
                    entry: PublishedEntry {
                        name: receipt.previous_name().to_os_string(),
                        identity: receipt.item_identity(),
                        kind: receipt.item_kind(),
                    },
                },
                Ok(false) => {
                    stopped = true;
                    BatchStatus::Uncertain(
                        "已执行撤销，但无法核实原名称中的项目。请检查当前名称。".into(),
                    )
                }
                Err(RenameError::Io(error)) if error.kind() == ErrorKind::AlreadyExists => {
                    remaining.push((name.clone(), receipt));
                    BatchStatus::ExistingTarget
                }
                Err(RenameError::Io(error)) if error.kind() == ErrorKind::Interrupted => {
                    remaining.push((name.clone(), receipt));
                    stopped = true;
                    BatchStatus::Cancelled
                }
                Err(RenameError::ParentChanged) => {
                    retired = true;
                    stopped = true;
                    remaining.clear();
                    BatchStatus::Failed("原目录已变化，请检查当前名称，未继续撤销。".into())
                }
                Err(RenameError::SourceChanged) => {
                    BatchStatus::Failed("重命名后的项目已变化，请检查当前名称。".into())
                }
                Err(error) => BatchStatus::Failed(format!("未撤销此项目，请检查当前名称：{error}")),
            }
        };
        items.push((name, result));
    }
    remaining.reverse();
    let remaining = (!remaining.is_empty()).then_some(UndoBatch {
        root,
        path: path.clone(),
        directory_identity,
        receipts: remaining,
    });
    let mut report = BatchCopyReport::from_operations(&path, "撤销重命名", items);
    if let Some(directory) = directory.as_ref() {
        report = report.with_transfer_destination(directory);
    }
    if !notices.is_empty() {
        report.summary.push(' ');
        report.summary.push_str(&notices.join(" "));
    }
    if remaining.is_some() {
        report
            .summary
            .push_str("同名冲突和未执行项目仍可再次撤销。");
    }
    Ok(MutationOutcome::BatchRenameUndo { report, remaining })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{DirBuilderExt, MetadataExt},
        time::{SystemTime, UNIX_EPOCH},
    };

    struct Fixture(PathBuf);

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn identity(path: &Path) -> FileIdentity {
        let metadata = fs::symlink_metadata(path).unwrap();
        FileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }

    #[test]
    fn dependent_undo_keeps_execution_order_and_independent_progress_after_conflicts() {
        let serial = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let fixture = Fixture(std::env::temp_dir().join(format!(
            "jwm-rename-chain-undo-{}-{serial}",
            std::process::id()
        )));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&fixture.0)
            .unwrap();
        let path = &fixture.0;
        for (name, bytes) in [
            ("a", b"original a".as_slice()),
            ("b", b"original b".as_slice()),
            ("x", b"independent".as_slice()),
        ] {
            fs::write(path.join(name), bytes).unwrap();
        }
        let (original_a, original_b, original_x) = (
            identity(&path.join("a")),
            identity(&path.join("b")),
            identity(&path.join("x")),
        );
        let directory = DirectoryHandle::open(path).unwrap();
        let operations = copy_operations::Client::for_profile(path, Some(path.to_path_buf()));
        let mut receipts = Vec::new();
        for (source, target, expected) in [
            ("x", "y", original_x),
            ("b", "c", original_b),
            ("a", "b", original_a),
        ] {
            let receipt = directory
                .rename_child_recorded(
                    path,
                    std::ffi::OsStr::new(source),
                    expected,
                    std::ffi::OsStr::new(target),
                )
                .unwrap()
                .unwrap();
            receipts.push((OsString::from(source), receipt));
        }
        let batch = UndoBatch::new(path, directory.identity(), receipts).unwrap();
        fs::write(path.join("a"), b"foreign original-name sentinel").unwrap();
        let foreign = identity(&path.join("a"));
        let (wake, _notifications) = crate::wake::Wake::channel();
        let transfer = Transfer::new(wake, "dependent rename undo".into());
        let MutationOutcome::BatchRenameUndo { report, remaining } =
            undo(batch, &transfer.cancel, &transfer.progress, &operations).unwrap()
        else {
            panic!("a completed undo must return its exact report and remainder");
        };
        assert!(
            report.summary.contains("已撤销重命名 1"),
            "{}",
            report.summary
        );
        assert!(report.summary.contains("同名跳过 2"), "{}", report.summary);
        assert_eq!(identity(&path.join("x")), original_x);
        assert_eq!(fs::read(path.join("x")).unwrap(), b"independent");
        assert!(!path.join("y").exists());
        assert_eq!(identity(&path.join("a")), foreign);
        assert_eq!(identity(&path.join("b")), original_a);
        assert_eq!(identity(&path.join("c")), original_b);
        let remaining = remaining.expect("both blocked dependent receipts remain available");
        assert_eq!(
            remaining
                .receipts
                .iter()
                .map(|(name, _)| name.as_os_str())
                .collect::<Vec<_>>(),
            [std::ffi::OsStr::new("b"), std::ffi::OsStr::new("a")]
        );

        let cancel = Cancellation::default();
        cancel.cancel();
        let MutationOutcome::BatchRenameUndo { remaining, .. } =
            undo(remaining, &cancel, &transfer.progress, &operations).unwrap()
        else {
            panic!("pre-cancelled undo must return its untouched remainder");
        };
        let remaining = remaining.unwrap();
        assert_eq!(
            remaining
                .receipts
                .iter()
                .map(|(name, _)| name.as_os_str())
                .collect::<Vec<_>>(),
            [std::ffi::OsStr::new("b"), std::ffi::OsStr::new("a")]
        );
        assert_eq!(identity(&path.join("a")), foreign);
        assert_eq!(identity(&path.join("b")), original_a);
        assert_eq!(identity(&path.join("c")), original_b);

        fs::rename(path.join("a"), path.join("foreign-preserved")).unwrap();
        let MutationOutcome::BatchRenameUndo { report, remaining } = undo(
            remaining,
            &Cancellation::default(),
            &transfer.progress,
            &operations,
        )
        .unwrap() else {
            panic!("the explicit retry must complete through the normal undo worker");
        };
        assert!(remaining.is_none());
        assert!(
            report.summary.contains("已撤销重命名 2"),
            "{}",
            report.summary
        );
        assert_eq!(identity(&path.join("a")), original_a);
        assert_eq!(identity(&path.join("b")), original_b);
        assert_eq!(fs::read(path.join("a")).unwrap(), b"original a");
        assert_eq!(fs::read(path.join("b")).unwrap(), b"original b");
        assert!(!path.join("c").exists());
        assert_eq!(identity(&path.join("foreign-preserved")), foreign);
        assert_eq!(
            fs::read(path.join("foreign-preserved")).unwrap(),
            b"foreign original-name sentinel"
        );
    }

    #[test]
    fn directory_sync_uncertainty_preserves_native_receipt_and_journals_reverse_exactly() {
        use std::os::unix::ffi::OsStrExt;
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let fixture = Fixture(std::env::temp_dir().join(format!(
            "jwm-rename-journal-sync-{}-{nonce}",
            std::process::id()
        )));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&fixture.0)
            .unwrap();
        let old = OsStr::from_bytes(b"source-\x80");
        let target = OsStr::from_bytes(b"renamed-\x81");
        fs::write(fixture.0.join(old), b"exact rename payload").unwrap();
        let expected = identity(&fixture.0.join(old));
        let parent = DirectoryHandle::open(&fixture.0).unwrap();
        let state = fixture.0.join("state");
        let operations = copy_operations::Client::for_profile(&fixture.0, Some(state));
        let result = journal_with_sync(
            &operations,
            intent_for(&parent, old, expected, target).unwrap(),
            || parent.rename_child_recorded(&fixture.0, old, expected, target),
            |_| jwm_file_ops::MutationEffect::Completed,
            || Err(std::io::Error::other("injected directory sync failure")),
        )
        .unwrap();
        assert!(result.notice.as_ref().unwrap().contains("需要核对"));
        let receipt = result
            .result
            .unwrap()
            .expect("successful native receipt is preserved");
        assert_eq!(receipt.current_name(), target);
        assert_eq!(identity(&fixture.0.join(target)), expected);
        let records = operations
            .records(jwm_file_ops::OperationId(0), 10, false)
            .unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(
            records[0].state,
            jwm_file_ops::OperationState::NeedsRecovery
        );
        assert_eq!(records[0].intent.sources[0].path, fixture.0.join(old));
        assert_eq!(
            records[0]
                .intent
                .destination
                .as_ref()
                .unwrap()
                .name
                .as_deref(),
            Some(target)
        );
        let reverse = journal(
            &operations,
            &parent,
            intent_for(
                &parent,
                receipt.current_name(),
                expected,
                receipt.previous_name(),
            )
            .unwrap(),
            || receipt.undo_verified(&parent, &fixture.0),
            |verified| {
                if *verified {
                    jwm_file_ops::MutationEffect::Completed
                } else {
                    jwm_file_ops::MutationEffect::NeedsReview
                }
            },
        )
        .unwrap();
        assert!(reverse.result.unwrap());
        assert!(reverse.notice.is_none());
        assert_eq!(
            fs::read(fixture.0.join(old)).unwrap(),
            b"exact rename payload"
        );
        let records = operations
            .records(jwm_file_ops::OperationId(0), 10, false)
            .unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[1].state, jwm_file_ops::OperationState::Completed);
        assert_eq!(records[1].intent.sources[0].path, fixture.0.join(target));
        assert_eq!(
            records[1]
                .intent
                .destination
                .as_ref()
                .unwrap()
                .name
                .as_deref(),
            Some(old)
        );
    }

    #[test]
    fn unavailable_journal_refuses_rename_before_its_executor_runs() {
        use std::os::unix::fs::PermissionsExt;
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let fixture = Fixture(std::env::temp_dir().join(format!(
            "jwm-rename-journal-admission-{}-{nonce}",
            std::process::id()
        )));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&fixture.0)
            .unwrap();
        fs::write(fixture.0.join("source"), b"unchanged").unwrap();
        let unsafe_state = fixture.0.join("unsafe-state");
        fs::create_dir(&unsafe_state).unwrap();
        fs::set_permissions(&unsafe_state, fs::Permissions::from_mode(0o777)).unwrap();
        let operations = copy_operations::Client::for_profile(&fixture.0, Some(unsafe_state));
        let parent = DirectoryHandle::open(&fixture.0).unwrap();
        let expected = identity(&fixture.0.join("source"));
        let called = std::cell::Cell::new(false);
        let outcome = journal(
            &operations,
            &parent,
            intent_for(
                &parent,
                OsStr::new("source"),
                expected,
                OsStr::new("target"),
            )
            .unwrap(),
            || {
                called.set(true);
                parent.rename_child_recorded(
                    &fixture.0,
                    OsStr::new("source"),
                    expected,
                    OsStr::new("target"),
                )
            },
            |_| jwm_file_ops::MutationEffect::Completed,
        );
        assert!(outcome.is_err());
        assert!(!called.get());
        assert_eq!(fs::read(fixture.0.join("source")).unwrap(), b"unchanged");
        assert!(!fixture.0.join("target").exists());
    }

    #[test]
    fn absent_or_wrong_forward_witness_keeps_native_receipt_without_durable_eligibility() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let fixture = Fixture(std::env::temp_dir().join(format!(
            "jwm-rename-forward-witness-{}-{nonce}",
            std::process::id()
        )));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&fixture.0)
            .unwrap();
        let parent = DirectoryHandle::open(&fixture.0).unwrap();
        let operations =
            copy_operations::Client::for_profile(&fixture.0, Some(fixture.0.join("state")));
        for wrong in [false, true] {
            let source = if wrong {
                OsStr::new("wrong-before")
            } else {
                OsStr::new("partial-before")
            };
            let target = if wrong {
                OsStr::new("wrong-after")
            } else {
                OsStr::new("partial-after")
            };
            fs::write(fixture.0.join(source), b"native receipt survives").unwrap();
            let expected = identity(&fixture.0.join(source));
            let execution = journal_forward(
                &operations,
                &parent,
                intent_for(&parent, source, expected, target).unwrap(),
                copy_operations::ReversalScope::Single,
                || parent.rename_child_recorded(&fixture.0, source, expected, target),
                |_| jwm_file_ops::MutationEffect::Completed,
                |receipt| {
                    if !wrong {
                        return None;
                    }
                    let (output, mut observation) =
                        forward_observation(&parent, receipt.as_ref().unwrap()).unwrap();
                    observation.metadata.file.inode =
                        observation.metadata.file.inode.wrapping_add(1);
                    Some((output, observation))
                },
            )
            .unwrap();
            let receipt = execution
                .result
                .unwrap()
                .expect("witness admission must preserve the successful native rename receipt");
            assert_eq!(identity(&fixture.0.join(target)), expected);
            let records = operations
                .records(jwm_file_ops::OperationId(0), 10, false)
                .unwrap();
            let record = records.last().unwrap();
            assert!(record.reversal_evidence.is_none());
            if wrong {
                assert!(execution.notice.is_some());
            } else {
                assert_eq!(record.state, jwm_file_ops::OperationState::Completed);
                assert!(execution.notice.is_none());
            }
            assert!(receipt.undo_verified(&parent, &fixture.0).unwrap());
            assert_eq!(
                fs::read(fixture.0.join(source)).unwrap(),
                b"native receipt survives"
            );
        }
    }
}
