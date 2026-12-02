//! Undo the exact verified Trash entries from the latest window operation.
use crate::{
    MutationOutcome, MutationWork, Shared, SignalOnDrop,
    batch_copy_result::{BatchCopyReport, BatchStatus},
    copy_ui, device_release,
    navigation::PublishedEntry,
    selection::ObservedSelection,
    transfer_progress::{Progress, Transfer},
    trash_ui,
};
use gtk4::{self as gtk, gio, prelude::*};
use jwm_file_core::{
    Cancellation, CopyProgress, FileIdentity, HomeTrashRestoreOutcome, ObservedDirectory,
    TrashUndoReceipt,
};
use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    thread,
};

pub(super) const OPERATION: &str = "撤销移到回收站";

#[derive(Clone)]
pub(super) struct UndoBatch {
    path: PathBuf,
    directory_identity: FileIdentity,
    receipts: Vec<Arc<TrashUndoReceipt>>,
}

impl UndoBatch {
    pub(super) fn new(source: &ObservedSelection, receipts: Vec<TrashUndoReceipt>) -> Option<Self> {
        if receipts.is_empty()
            || receipts.len() > source.rows.len()
            || receipts
                .iter()
                .any(|receipt| receipt.original_path().parent() != Some(source.path.as_path()))
        {
            return None;
        }
        Some(Self {
            path: source.path.clone(),
            directory_identity: source.parent.identity(),
            receipts: receipts.into_iter().map(Arc::new).collect(),
        })
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

pub(super) fn install(window: &gtk::ApplicationWindow, state: &Shared, status: &gtk::Label) {
    let action = gio::SimpleAction::new("undo-trash", None);
    let (weak_window, state, status) = (
        window.downgrade(),
        std::rc::Rc::downgrade(state),
        status.downgrade(),
    );
    action.connect_activate(move |_, _| {
        let (Some(_window), Some(state), Some(status)) =
            (weak_window.upgrade(), state.upgrade(), status.upgrade())
        else {
            return;
        };
        dispatch(&state, &status);
    });
    window.add_action(&action);
}

fn dispatch(state: &Shared, status: &gtk::Label) {
    let mut browser = state.borrow_mut();
    if browser.mutation.is_some() || browser.dialog_open || browser.transfer_queue.has_work() {
        copy_ui::notice(status, "请等当前文件操作和传输队列完成后再撤销。");
        return;
    }
    let Some(batch) = browser.trash_undo.clone() else {
        copy_ui::notice(status, "当前窗口没有可撤销的回收站操作。");
        return;
    };
    if device_release::is_preparing(batch.path()) {
        copy_ui::notice(status, device_release::PREPARING);
        return;
    }
    let count = batch.receipts.len();
    let detail = format!(
        "{} 个项目，原目录：{}",
        count,
        trash_ui::display_path(batch.path.as_os_str())
    );
    let wake = browser.wake.clone();
    let operations = browser.copy_operations.clone();
    let transfer = Transfer::new(wake.clone(), detail.clone());
    let (cancel, progress) = (transfer.cancel.clone(), transfer.progress.clone());
    let path = batch.path.clone();
    let directory_identity = batch.directory_identity;
    let (send, reply) = mpsc::sync_channel(1);
    match thread::Builder::new()
        .name("jwm-files-undo-trash".into())
        .spawn(move || {
            let _notify = SignalOnDrop(wake);
            let _ = send.send(Ok(restore(batch, &cancel, &progress, &operations)));
        }) {
        Ok(_) => {
            // A disconnected worker cannot authorize a replay. Only its
            // explicit remainder restores the window's undo authority.
            browser.trash_undo = None;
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
            copy_ui::notice(status, &format!("正在恢复原件：{detail}"));
        }
        Err(error) => {
            copy_ui::notice(status, &format!("无法开始撤销移到回收站：{error}"));
        }
    }
}

fn restore(
    batch: UndoBatch,
    cancel: &Cancellation,
    progress: &Progress,
    operations: &crate::copy_operations::Client,
) -> MutationOutcome {
    let UndoBatch {
        path,
        directory_identity,
        receipts,
    } = batch;
    let count = receipts.len();
    let mut remaining = Vec::new();
    let mut items = Vec::with_capacity(count);
    let mut stopped = false;
    let mut warnings = Vec::new();
    let mut destination: Option<ObservedDirectory> = None;
    let mut compatible_destination = true;
    for (index, receipt) in receipts.into_iter().enumerate() {
        let name = receipt
            .original_path()
            .file_name()
            .expect("recorded Trash originals have a basename")
            .to_owned();
        let status = if stopped || cancel.check().is_err() {
            stopped = true;
            remaining.push(receipt);
            BatchStatus::NotStarted
        } else {
            progress.update_item(index, count, CopyProgress::Finalizing);
            let result = match trash_ui::undo_recorded(operations, &receipt, cancel, &|| {
                progress.cancellation_origin()
            }) {
                Ok((result, warning)) => {
                    warnings.extend(warning);
                    result
                }
                Err(error) => {
                    remaining.push(receipt);
                    items.push((
                        name,
                        BatchStatus::Failed(format!("未恢复，操作记录不可用：{error}")),
                    ));
                    continue;
                }
            };
            match result {
                Ok((HomeTrashRestoreOutcome::Restored, Some(restored))) => {
                    compatible_destination &= restored.directory.path == path
                        && restored.directory.identity == directory_identity
                        && destination
                            .as_ref()
                            .is_none_or(|observed| observed == &restored.directory);
                    if destination.is_none() {
                        destination = Some(restored.directory);
                    }
                    BatchStatus::PublishedRestore {
                        entry: PublishedEntry {
                            name: restored.name,
                            identity: restored.identity,
                            kind: restored.kind,
                        },
                    }
                }
                Ok((HomeTrashRestoreOutcome::Restored, None)) => BatchStatus::Published,
                Ok((HomeTrashRestoreOutcome::RestoredWithMetadataRemnant, _)) => {
                    BatchStatus::Uncertain(
                        "原件已恢复，回收站记录或目录持久化待核对。请检查回收站。".into(),
                    )
                }
                Ok((HomeTrashRestoreOutcome::RenamedUnverified, _)) => {
                    stopped = true;
                    BatchStatus::Uncertain(
                        "已执行恢复，但无法核实原位置中的项目。请检查原位置和回收站。".into(),
                    )
                }
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                    remaining.push(receipt);
                    BatchStatus::ExistingTarget
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => {
                    remaining.push(receipt);
                    stopped = true;
                    BatchStatus::Cancelled
                }
                Err(error) => BatchStatus::Failed(format!(
                    "{} 请从回收站检查此项目后再操作。",
                    trash_ui::restore_refusal(&error)
                )),
            }
        };
        items.push((name, status));
    }
    let remaining = (!remaining.is_empty()).then_some(UndoBatch {
        path: path.clone(),
        directory_identity,
        receipts: remaining,
    });
    let mut report = BatchCopyReport::from_operations(&path, "恢复原件", items);
    if compatible_destination && let Some(destination) = destination {
        report = report.with_observed_destination(destination);
    }
    for warning in warnings {
        report.summary.push_str(&format!(" {warning}"));
        report.details.push_str(&format!("\n{warning}"));
    }
    if remaining.is_some() {
        report
            .summary
            .push_str("未执行的项目仍可在此窗口再次撤销。");
    }
    MutationOutcome::TrashUndo { report, remaining }
}
