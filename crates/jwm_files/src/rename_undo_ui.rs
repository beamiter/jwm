//! One latest rename action, with explicit remainder after partial batch undo.
use crate::{
    MutationOutcome, MutationWork, Shared, SignalOnDrop,
    batch_copy_result::{BatchCopyReport, BatchStatus},
    copy_ui, device_release,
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
    ffi::OsString,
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
        receipt: Arc<RenameReceipt>,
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
    path: PathBuf,
    directory_identity: FileIdentity,
    receipts: Vec<(OsString, Arc<RenameReceipt>)>,
}

impl UndoBatch {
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
            path: path.to_path_buf(),
            directory_identity,
            receipts: receipts
                .into_iter()
                .map(|(name, receipt)| (name, Arc::new(receipt)))
                .collect(),
        })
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
    let wake = browser.wake.clone();
    let transfer = Transfer::new(wake.clone(), detail.clone());
    let (cancel, progress) = (transfer.cancel.clone(), transfer.progress.clone());
    let (send, reply) = mpsc::sync_channel(1);
    match thread::Builder::new()
        .name("jwm-files-undo-batch-rename".into())
        .spawn(move || {
            let _notify = SignalOnDrop(wake);
            let _ = send.send(undo(batch, &cancel, &progress));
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
) -> Result<MutationOutcome, String> {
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
        path,
        directory_identity,
        receipts,
    } = batch;
    let count = receipts.len();
    let mut remaining = Vec::new();
    let mut items = Vec::with_capacity(count);
    let mut stopped = false;
    let mut retired = false;
    for (index, (name, receipt)) in receipts.into_iter().rev().enumerate() {
        let result = if stopped || cancel.check().is_err() {
            stopped = true;
            if !retired {
                remaining.push((name.clone(), receipt));
            }
            BatchStatus::NotStarted
        } else {
            progress.update_item(index, count, CopyProgress::Finalizing);
            match receipt.undo_verified(
                directory
                    .as_ref()
                    .expect("uncancelled undo opened its directory"),
                &path,
            ) {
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
        path: path.clone(),
        directory_identity,
        receipts: remaining,
    });
    let mut report = BatchCopyReport::from_operations(&path, "撤销重命名", items);
    if let Some(directory) = directory.as_ref() {
        report = report.with_transfer_destination(directory);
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
        os::unix::fs::MetadataExt,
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
        fs::create_dir(&fixture.0).unwrap();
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
            undo(batch, &transfer.cancel, &transfer.progress).unwrap()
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
            undo(remaining, &cancel, &transfer.progress).unwrap()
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
        let MutationOutcome::BatchRenameUndo { report, remaining } =
            undo(remaining, &Cancellation::default(), &transfer.progress).unwrap()
        else {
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
}
