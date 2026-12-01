use super::{MutationOutcome, Shared};
use crate::{
    batch_copy_result::{BatchCopyReport, BatchStatus, staging_notice},
    context_scope::Scope,
    navigation::PublishedEntry,
    row_model::FileRowModel,
    selection::{self, ObservedSelection, PrimarySelectionExt},
    system_transfer,
    transfer_queue::{self, CaptureSlot, Job, Reservation},
};
use gtk::prelude::*;
use gtk4 as gtk;
use gtk4::{gio, glib};
use jwm_file_core::{
    Cancellation, CopyDestination, CopyError, CopyEvidence, CopyProgress, CopySource,
    DirectoryHandle, FileIdentity, FileKind, FolderMoveError, FolderMoveSource, ListError,
    MoveAcrossError, MoveAcrossOutcome, MoveAcrossReceipt, MoveSourceLocation, RegularMoveError,
    RegularMoveSource, TrackedCopyError, TrackedCopyReceipt, TreeCopyError, TreeCopyPlan,
    TreeCopyPlanError, TreeCopyTargetError, copy_tree_keep_both_with_progress,
    copy_tree_no_replace_with_progress, move_folder_across_mounts_no_replace_with_receipt,
    move_regular_across_mounts_no_replace_with_receipt,
    move_symlink_across_mounts_no_replace_with_receipt, plan_tree_copy,
};
use std::{
    cell::RefCell,
    ffi::OsString,
    os::{fd::OwnedFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    thread,
};

#[derive(Clone)]
pub(super) struct StashedCopy {
    pub(super) parent: Arc<DirectoryHandle>,
    pub(super) path: PathBuf,
    pub(super) name: OsString,
    pub(super) identity: FileIdentity,
}

impl StashedCopy {
    fn as_copy_source(&self) -> CopySource<'_> {
        CopySource {
            parent: &self.parent,
            displayed_parent: &self.path,
            name: &self.name,
            expected_file: self.identity,
        }
    }

    fn as_move_source(&self) -> RegularMoveSource<'_> {
        RegularMoveSource {
            parent: &self.parent,
            displayed_parent: &self.path,
            name: &self.name,
            identity: self.identity,
        }
    }
}

#[derive(Clone)]
pub(super) struct BatchSource {
    pub(super) parent: Arc<DirectoryHandle>,
    pub(super) path: PathBuf,
    pub(super) files: Vec<(OsString, FileIdentity)>,
}

#[derive(Clone)]
pub(super) enum StoredCopy {
    Single(StashedCopy),
    Tree(StashedCopy),
    Cut(StashedCopy, MoveKind),
    Batch(BatchSource),
    Selection(ObservedSelection, SelectionIntent),
}

#[derive(Clone, Copy)]
pub(super) enum MoveKind {
    Regular,
    Folder,
    Symlink,
}

/// Keep anchored identities when pasting a file selection from this process.
pub(super) type CopyBuffer = Rc<RefCell<Option<StoredCopy>>>;

pub(super) fn clipboard_source_paths(buffer: &CopyBuffer) -> Vec<PathBuf> {
    match buffer.borrow().as_ref() {
        Some(
            StoredCopy::Single(source) | StoredCopy::Tree(source) | StoredCopy::Cut(source, _),
        ) => {
            vec![source.path.clone(), source.path.join(&source.name)]
        }
        Some(StoredCopy::Batch(source)) => std::iter::once(source.path.clone())
            .chain(source.files.iter().map(|(name, _)| source.path.join(name)))
            .collect(),
        Some(StoredCopy::Selection(source, _)) => std::iter::once(source.path.clone())
            .chain(source.rows.iter().map(|row| source.path.join(&row.name)))
            .collect(),
        None => Vec::new(),
    }
}

pub(super) fn sync_cut_visuals(buffer: &CopyBuffer) {
    let paths = match buffer.borrow().as_ref() {
        Some(StoredCopy::Cut(source, _)) => {
            std::iter::once(source.path.join(&source.name)).collect()
        }
        Some(StoredCopy::Selection(source, SelectionIntent::Cut)) => source
            .rows
            .iter()
            .map(|row| source.path.join(&row.name))
            .collect(),
        _ => std::collections::HashSet::new(),
    };
    crate::row_model::sync_cut_paths(paths);
}

pub(super) fn release_clipboard_on_mount(
    buffer: &CopyBuffer,
    clipboard: &gtk::gdk::Clipboard,
    under: &dyn Fn(&Path) -> bool,
) {
    if clipboard_source_paths(buffer)
        .iter()
        .any(|path| under(path))
    {
        buffer.take();
        sync_cut_visuals(buffer);
        system_transfer::clear_owned(clipboard);
    }
}

pub(super) fn notice(label: &gtk::Label, text: &str) {
    label.set_text(text);
    label.set_visible(!text.is_empty());
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SelectionIntent {
    Copy,
    Cut,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PasteMode {
    Main,
    Sibling,
    ComparisonCopy,
    Managed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CopyPolicy {
    NoReplace,
    KeepBoth,
    Managed,
}

pub(super) const DUPLICATE_OPERATION: &str = "创建副本";

fn stash(
    window: &gtk::ApplicationWindow,
    state: &Shared,
    buffer: &CopyBuffer,
    selection: &gtk::MultiSelection,
    status: &gtk::Label,
    intent: SelectionIntent,
) {
    let browser = state.borrow();
    if browser.dialog_open {
        return;
    }
    let clipboard = gtk::prelude::WidgetExt::display(window).clipboard();
    let picked = match selection::observe(&browser, selection) {
        Ok(picked) => picked,
        Err(error) => {
            buffer.replace(None);
            sync_cut_visuals(buffer);
            system_transfer::clear_owned(&clipboard);
            notice(status, &error);
            return;
        }
    };
    drop(browser);
    let cut = intent == SelectionIntent::Cut;
    let paths = picked
        .rows
        .iter()
        .map(|row| picked.path.join(&row.name))
        .collect::<Vec<_>>();
    let detail = if paths.len() == 1 {
        crate::trash_ui::display_path(paths[0].as_os_str())
    } else {
        format!("{} 个项目", paths.len())
    };
    let stored = match picked.rows.as_slice() {
        [row] => {
            let source = StashedCopy {
                parent: picked.parent.clone(),
                path: picked.path.clone(),
                name: row.name.clone(),
                identity: row.identity,
            };
            match (intent, row.kind) {
                (SelectionIntent::Cut, FileKind::Regular) => {
                    StoredCopy::Cut(source, MoveKind::Regular)
                }
                (SelectionIntent::Cut, FileKind::Directory) => {
                    StoredCopy::Cut(source, MoveKind::Folder)
                }
                (SelectionIntent::Cut, FileKind::Symlink) => {
                    StoredCopy::Cut(source, MoveKind::Symlink)
                }
                (SelectionIntent::Copy, FileKind::Regular) => StoredCopy::Single(source),
                (SelectionIntent::Copy, FileKind::Directory) => StoredCopy::Tree(source),
                _ => StoredCopy::Selection(picked, intent),
            }
        }
        _ => StoredCopy::Selection(picked, intent),
    };
    match system_transfer::publish(&clipboard, &paths, cut) {
        Ok(()) => {
            let tree = matches!(&stored, StoredCopy::Tree(_));
            buffer.replace(Some(stored));
            sync_cut_visuals(buffer);
            if cut {
                notice(status, &format!("已剪切：{detail}。粘贴后才会移动。"));
            } else if tree {
                notice(status, &format!("已选定复制文件夹：{detail}"));
            } else {
                notice(status, &format!("已选定复制：{detail}"));
            }
        }
        Err(error) => {
            buffer.replace(None);
            sync_cut_visuals(buffer);
            system_transfer::clear_owned(&clipboard);
            notice(status, error);
        }
    }
}

fn pending_cut(buffer: &CopyBuffer) -> bool {
    matches!(
        buffer.borrow().as_ref(),
        Some(StoredCopy::Cut(..) | StoredCopy::Selection(_, SelectionIntent::Cut))
    )
}

fn copy_path(window: &gtk::ApplicationWindow, state: &Shared, selected: u32, status: &gtk::Label) {
    if crate::comparison::has_focus(window) {
        return;
    }
    let path = {
        let browser = state.borrow();
        if browser.pending.is_some() || browser.dialog_open || browser.parent.is_none() {
            return;
        }
        browser
            .entries
            .get(selected as usize)
            .map(|entry| browser.path().join(&entry.name))
    };
    let Some(path) = path else {
        notice(status, "请选择要复制路径的项目。");
        return;
    };
    let (text, uri) = crate::native_path::path_text(&path);
    gtk::prelude::WidgetExt::display(window)
        .clipboard()
        .set_text(&text);
    notice(
        status,
        if uri {
            "已复制文件 URI，保留完整路径。"
        } else {
            "已复制完整路径。"
        },
    );
}

pub(super) fn copy_error_message(error: CopyError) -> String {
    use std::io::ErrorKind;
    match error {
        CopyError::Cancelled => "已取消，未写入目标文件。".into(),
        CopyError::DestinationExists => "目标已有同名项目，未覆盖。".into(),
        CopyError::SiblingNamesExhausted => "没有可用的副本名，已有文件未更改。".into(),
        CopyError::ParentChanged | CopyError::SourceChanged | CopyError::NotRegular => {
            "源或目标已改变，未写入目标文件。".into()
        }
        CopyError::StagingUnavailable(ref reason) if reason.kind() == ErrorKind::Unsupported => {
            "目标文件系统不支持安全复制。请选择其他目标目录。".into()
        }
        CopyError::StagingUnavailable(ref reason)
            if reason.kind() == ErrorKind::PermissionDenied =>
        {
            "无法写入目标目录，请检查目录权限。".into()
        }
        CopyError::Io(ref reason) if reason.kind() == ErrorKind::PermissionDenied => {
            "无法读取源文件或写入目标目录，请检查权限。".into()
        }
        _ => format!("复制失败：{error}"),
    }
}

fn paste(
    window: &gtk::ApplicationWindow,
    state: &Shared,
    buffer: &CopyBuffer,
    status: &gtk::Label,
    mode: PasteMode,
) {
    let (parent, path) = {
        let browser = state.borrow();
        let Some(parent) = browser.parent.clone().filter(|_| browser.pending.is_none()) else {
            notice(status, "请先打开目标目录。");
            return;
        };
        (parent, browser.path().clone())
    };
    let clipboard = gtk::prelude::WidgetExt::display(window).clipboard();
    if system_transfer::owns(&clipboard) && buffer.borrow().is_some() {
        let cut = pending_cut(buffer);
        paste_with_mode(state, buffer, status, parent, path, mode);
        if cut && buffer.borrow().is_none() {
            system_transfer::clear_owned(&clipboard);
        }
    } else if mode == PasteMode::Main && system_transfer::has_files(&clipboard) {
        let detail = format!(
            "剪贴板 → {}",
            crate::trash_ui::display_path(path.as_os_str())
        );
        let Some(reserved) = transfer_queue::reserve(state, status, detail) else {
            return;
        };
        let read = system_transfer::read(&clipboard);
        glib::MainContext::default().spawn_local(async move {
            match read.await {
                Ok(transfer) => {
                    prepare_external(reserved, parent, path, transfer.paths, transfer.cut);
                }
                Err(error) => {
                    reserved.0.complete(Err(error));
                }
            }
        });
    } else {
        notice(status, "请先复制或剪切要粘贴的项目。");
    }
}

/// The destination is the clicked pane's committed directory, never the
/// currently focused path at a later point in the worker.
pub(super) fn paste_into(
    state: &Shared,
    buffer: &CopyBuffer,
    status: &gtk::Label,
    parent: Arc<DirectoryHandle>,
    path: PathBuf,
) {
    paste_with_mode(
        state,
        buffer,
        status,
        parent,
        path,
        PasteMode::ComparisonCopy,
    );
}

fn paste_with_mode(
    state: &Shared,
    buffer: &CopyBuffer,
    status: &gtk::Label,
    parent: Arc<DirectoryHandle>,
    path: PathBuf,
    mode: PasteMode,
) {
    let browser = state.borrow();
    if browser.dialog_open {
        notice(status, "请先关闭当前对话框。");
        return;
    }
    let Some(source) = buffer.borrow().clone() else {
        notice(status, "请先复制或剪切要粘贴的项目。");
        return;
    };
    if mode == PasteMode::Managed && !matches!(&source, StoredCopy::Single(_)) {
        notice(
            status,
            "保留复制记录仅支持单个普通文件，不会执行剪切或批量操作。",
        );
        return;
    }
    let source = match source {
        StoredCopy::Single(source) => source,
        StoredCopy::Cut(source, kind) => {
            drop(browser);
            if mode == PasteMode::Sibling && matches!(kind, MoveKind::Regular) {
                // This explicit action copies only. Once dispatched, there
                // must not be a latent cut that a later Ctrl+V could move.
                if dispatch_regular_copy(state, status, parent, path, source, true) {
                    buffer.replace(None);
                    sync_cut_visuals(buffer);
                }
            } else if mode != PasteMode::Main {
                notice(status, "此剪切项目只支持粘贴到主文件列表。");
            } else if parent.identity() == source.parent.identity() {
                notice(status, "请选择不同的目标目录。");
            } else {
                // Consume on dispatch, before any other Files window can start
                // using the same cut. A failed move requires a fresh selection.
                if paste_move(state, status, parent, path, source, kind) {
                    buffer.replace(None);
                    sync_cut_visuals(buffer);
                }
            }
            return;
        }
        StoredCopy::Tree(source) => {
            drop(browser);
            if mode == PasteMode::Sibling {
                notice(status, "文件夹复制不支持自动改名，请使用 Ctrl+V。");
            } else {
                dispatch_tree_copy(state, status, parent, path, source);
            }
            return;
        }
        StoredCopy::Selection(selection, intent) => {
            drop(browser);
            if mode == PasteMode::Sibling
                || (mode == PasteMode::ComparisonCopy && intent == SelectionIntent::Cut)
            {
                notice(status, "此选区请用 Ctrl+V 粘贴到主文件列表。");
                return;
            }
            if selection.parent.identity() == parent.identity() {
                notice(status, "请选择不同的目标目录。同名项目不会被覆盖。");
                return;
            }
            let inputs = selection
                .rows
                .into_iter()
                .map(|row| {
                    TransferSource::Observed(
                        StashedCopy {
                            parent: selection.parent.clone(),
                            path: selection.path.clone(),
                            name: row.name,
                            identity: row.identity,
                        },
                        row.kind,
                    )
                })
                .collect();
            if dispatch_many(state, status, parent, path, inputs, intent)
                && intent == SelectionIntent::Cut
            {
                buffer.replace(None);
                sync_cut_visuals(buffer);
            }
            return;
        }
        StoredCopy::Batch(source) => {
            drop(browser);
            if mode == PasteMode::Sibling {
                notice(status, "批量复制仅支持跳过同名项目，请使用 Ctrl+V。");
            } else {
                paste_batch(state, status, parent, path, source);
            }
            return;
        }
    };
    drop(browser);
    let policy = match mode {
        PasteMode::Managed => CopyPolicy::Managed,
        PasteMode::Sibling => CopyPolicy::KeepBoth,
        PasteMode::Main | PasteMode::ComparisonCopy => CopyPolicy::NoReplace,
    };
    let _ = dispatch_regular_copy_with_policy(state, status, parent, path, source, policy);
}

fn duplicate_selected(state: &Shared, selection: &gtk::MultiSelection, status: &gtk::Label) {
    let picked = {
        let browser = state.borrow();
        let ready = selection
            .model()
            .and_downcast::<FileRowModel>()
            .is_some_and(|model| Scope::observe(&browser, &model).is_some());
        if ready {
            selection::observe(&browser, selection)
        } else {
            Err("当前目录尚未就绪。".into())
        }
    };
    let ObservedSelection { parent, path, rows } = match picked {
        Ok(picked) => picked,
        Err(error) => {
            notice(status, &error);
            return;
        }
    };
    let count = rows.len();
    let mut sources = rows.into_iter().map(|row| {
        (
            StashedCopy {
                parent: parent.clone(),
                path: path.clone(),
                name: row.name,
                identity: row.identity,
            },
            row.kind,
        )
    });
    if count == 1 {
        if let Some((source, kind)) = sources.next() {
            dispatch_single_duplicate(state, status, source, kind);
        }
    } else {
        let inputs = sources
            .map(|(source, kind)| TransferSource::Observed(source, kind))
            .collect();
        dispatch_many_with_mode(state, status, parent, path, inputs, BatchMode::Duplicate);
    }
}

struct DuplicateReceipt {
    name: OsString,
    identity: FileIdentity,
    tree: Option<jwm_file_core::TreeCopyReceipt>,
}

enum DuplicateError {
    File(CopyError),
    Folder(TreeCopyError),
}

impl DuplicateError {
    fn cancelled(&self) -> bool {
        matches!(
            self,
            Self::File(CopyError::Cancelled) | Self::Folder(TreeCopyError::Cancelled)
        )
    }

    fn message(self, target: &Path) -> String {
        match self {
            Self::File(error) => copy_error_message(error),
            Self::Folder(error) => format!(
                "{} 目标：{}",
                tree_error(error, target),
                crate::trash_ui::display_path(target.as_os_str())
            ),
        }
    }
}

fn duplicate_item(
    source: &StashedCopy,
    kind: FileKind,
    target: &DirectoryHandle,
    path: &Path,
    cancel: &Cancellation,
    progress: &dyn Fn(CopyProgress),
) -> Result<DuplicateReceipt, DuplicateError> {
    let receipt = match kind {
        FileKind::Directory => {
            return with_tree_plan(source, cancel, progress, |plan| {
                copy_tree_keep_both_with_progress(
                    plan,
                    target,
                    path,
                    &source.name,
                    cancel,
                    progress,
                )
            })
            .map(|(name, tree)| DuplicateReceipt {
                name,
                identity: tree.identity,
                tree: Some(tree),
            })
            .map_err(DuplicateError::Folder);
        }
        FileKind::Regular => target.copy_regular_keep_both_with_progress(
            source.as_copy_source(),
            path,
            cancel,
            progress,
        ),
        FileKind::Symlink => target.copy_symlink_keep_both_with_progress(
            source.as_copy_source(),
            path,
            cancel,
            progress,
        ),
        FileKind::Other => Err(CopyError::NotRegular),
    }
    .map_err(DuplicateError::File)?;
    Ok(DuplicateReceipt {
        name: receipt.name,
        identity: receipt.identity,
        tree: None,
    })
}

fn dispatch_single_duplicate(
    state: &Shared,
    status: &gtk::Label,
    source: StashedCopy,
    kind: FileKind,
) {
    let detail = crate::trash_ui::display_path(source.path.join(&source.name).as_os_str());
    let initial_status = format!("正在创建副本：{detail}");
    transfer_queue::submit(
        state,
        status,
        Job {
            parent: source.parent.clone(),
            path: source.path.clone(),
            operation: DUPLICATE_OPERATION,
            detail,
            initial_status,
            run: Box::new(move |cancel, progress| {
                let duplicate = duplicate_item(
                    &source,
                    kind,
                    &source.parent,
                    &source.path,
                    cancel,
                    &|phase| progress.update(phase),
                )
                .map_err(|error| error.message(&source.path))?;
                Ok(match duplicate.tree {
                    Some(receipt) => MutationOutcome::TreeCopyAsSibling {
                        name: duplicate.name,
                        receipt,
                    },
                    None => MutationOutcome::CopyAsSibling(duplicate.name),
                })
            }),
        },
    );
}

/// True indicates worker dispatch, not a disk result. A future internal
/// drop may acknowledge the gesture here, but only the worker publishes.
pub(super) fn dispatch_regular_copy(
    state: &Shared,
    status: &gtk::Label,
    parent: Arc<DirectoryHandle>,
    path: PathBuf,
    source: StashedCopy,
    keep_both: bool,
) -> bool {
    let policy = if keep_both {
        CopyPolicy::KeepBoth
    } else {
        CopyPolicy::NoReplace
    };
    dispatch_regular_copy_with_policy(state, status, parent, path, source, policy)
}

fn dispatch_regular_copy_with_policy(
    state: &Shared,
    status: &gtk::Label,
    parent: Arc<DirectoryHandle>,
    path: PathBuf,
    source: StashedCopy,
    policy: CopyPolicy,
) -> bool {
    if policy != CopyPolicy::KeepBoth && parent.identity() == source.parent.identity() {
        notice(status, "请选择不同的目标目录。同名项目不会被覆盖。");
        return false;
    }
    let (target, target_path) = (parent.clone(), path.clone());
    let label = format!(
        "{} → {}",
        crate::trash_ui::display_path(source.path.join(&source.name).as_os_str()),
        crate::trash_ui::display_path(path.as_os_str())
    );
    let initial_status = format!("正在复制：{label}");
    transfer_queue::submit(
        state,
        status,
        Job {
            parent,
            path,
            operation: "复制",
            detail: label,
            initial_status,
            run: Box::new(move |cancel, progress| {
                let from = CopySource {
                    parent: &source.parent,
                    displayed_parent: &source.path,
                    name: &source.name,
                    expected_file: source.identity,
                };
                let destination = CopyDestination {
                    displayed_parent: &target_path,
                    name: &source.name,
                };
                let report = |phase| progress.update(phase);
                match policy {
                    CopyPolicy::KeepBoth => target
                        .copy_regular_keep_both_with_progress(from, &target_path, cancel, &report)
                        .map(|receipt| MutationOutcome::CopyAsSibling(receipt.name))
                        .map_err(copy_error_message),
                    CopyPolicy::NoReplace => target
                        .copy_regular_no_replace_with_progress(from, destination, cancel, &report)
                        .map(|_| MutationOutcome::FileOperation)
                        .map_err(copy_error_message),
                    CopyPolicy::Managed => {
                        managed_copy(&target, from, destination, cancel, &report)
                            .map(MutationOutcome::ManagedCopy)
                    }
                }
            }),
        },
    )
}

fn managed_copy(
    target: &DirectoryHandle,
    source: CopySource<'_>,
    destination: CopyDestination<'_>,
    cancel: &Cancellation,
    progress: &dyn Fn(CopyProgress),
) -> Result<TrackedCopyReceipt, String> {
    if cancel.check().is_err() {
        return Err(copy_error_message(CopyError::Cancelled));
    }
    let state = crate::copy_journal_ui::open_state(true)
        .map_err(|_| String::from("无法打开私有复制记录，目标未写入。"))?;
    target
        .copy_regular_managed_with_progress(source, destination, &state, cancel, progress)
        .map_err(|error| match error {
            TrackedCopyError::Intent(error) if error.kind() == std::io::ErrorKind::StorageFull => {
                "复制记录已满。请先移出旧记录；目标未写入。".into()
            }
            TrackedCopyError::Intent(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                "另有复制日志操作正在进行，目标未写入。".into()
            }
            TrackedCopyError::Intent(_) => "无法保存复制开始记录，目标未写入。".into(),
            TrackedCopyError::Copy { error, intent_slot } => {
                let mut message = copy_error_message(error);
                if let Some(slot) = intent_slot {
                    message.push_str(&format!(
                        " 已留下开始记录 {:02}，可在「查看复制记录」核对。",
                        slot + 1
                    ));
                }
                message
            }
        })
}

pub(super) fn managed_copy_notice(receipt: TrackedCopyReceipt) -> String {
    let slot = receipt.slot + 1;
    match receipt.evidence {
        CopyEvidence::Recorded => format!("已复制并保存记录 {slot:02}。"),
        CopyEvidence::DestinationSyncUnconfirmed(_) => {
            format!("已复制，目标目录写入未确认。请核对目标和记录 {slot:02}，勿重复粘贴。")
        }
        CopyEvidence::Unattributed | CopyEvidence::RecordUnavailable(_) => {
            format!("已写入目标，但记录 {slot:02} 未能确认结果。请检查目标，不要直接重试。")
        }
    }
}

pub(super) fn dispatch_drop_into_folder(
    state: &Shared,
    status: &gtk::Label,
    folder: StashedCopy,
    source: StashedCopy,
    kind: FileKind,
) -> bool {
    let target_path = folder.path.join(&folder.name);
    let path_for_worker = target_path.clone();
    let detail = format!(
        "{} → {}",
        crate::trash_ui::display_path(source.path.join(&source.name).as_os_str()),
        crate::trash_ui::display_path(target_path.as_os_str())
    );
    let parent = folder.parent.clone();
    let initial_status = format!("正在复制：{detail}");
    transfer_queue::submit(
        state,
        status,
        Job {
            parent,
            path: target_path,
            operation: "复制到文件夹",
            detail,
            initial_status,
            run: Box::new(move |cancel, progress| {
                copy_into_listed_folder(
                    &folder,
                    &path_for_worker,
                    &source,
                    kind,
                    cancel,
                    &|phase| progress.update(phase),
                )
            }),
        },
    )
}

fn copy_into_listed_folder(
    folder: &StashedCopy,
    target_path: &std::path::Path,
    source: &StashedCopy,
    kind: FileKind,
    cancel: &Cancellation,
    progress: &dyn Fn(CopyProgress),
) -> Result<MutationOutcome, String> {
    let target = folder
        .parent
        .open_listed_child(&folder.path, &folder.name, folder.identity)
        .map_err(|_| String::from("目标文件夹已变化或不可访问，未写入。"))?;
    if target.identity() == source.parent.identity() {
        return Err("请选择不同的目标目录。同名项目不会被覆盖。".into());
    }
    let tree = match kind {
        FileKind::Regular | FileKind::Symlink => {
            copy_leaf(source, kind, &target, target_path, cancel, progress)
                .map_err(copy_error_message)?;
            None
        }
        FileKind::Directory => Some(
            copy_selected_tree(source, &target, target_path, cancel, progress)
                .map_err(|error| tree_error(error, target_path))?,
        ),
        FileKind::Other => return Err("此项目不支持拖拽复制。".into()),
    };
    Ok(MutationOutcome::FolderDrop {
        identity: target.identity(),
        tree,
    })
}

pub(super) const MOVE_OPERATION: &str = "移动文件";

fn move_error(error: RegularMoveError) -> String {
    match error {
        RegularMoveError::InvalidName => "文件名无效，未移动。".into(),
        RegularMoveError::SameDirectory => "源和目标是同一个目录，未移动。".into(),
        RegularMoveError::ParentChanged => "源或目标目录已变化，未移动。".into(),
        RegularMoveError::ParentNotPrivate => {
            "只支持你拥有、且未向组或其他用户开放写入的源和目标目录。".into()
        }
        RegularMoveError::SourceChanged | RegularMoveError::NotRegular => {
            "源文件已变化或不再是普通文件，未移动。".into()
        }
        RegularMoveError::DestinationExists => "目标已有同名项目，未覆盖，源文件未移动。".into(),
        RegularMoveError::CrossMount => "未能安全完成跨挂载点移动，源文件未移动。".into(),
        RegularMoveError::Cancelled => "已取消，源文件未移动。".into(),
        RegularMoveError::Io(error) => format!("无法移动文件：{error}"),
    }
}

fn folder_move_error(error: FolderMoveError) -> String {
    match error {
        FolderMoveError::Guard(RegularMoveError::SourceChanged) | FolderMoveError::NotDirectory => {
            "源文件夹已变化或不再是普通文件夹，未移动。".into()
        }
        FolderMoveError::Guard(RegularMoveError::DestinationExists) => {
            "目标已有同名项目，未覆盖，源文件夹未移动。".into()
        }
        FolderMoveError::Guard(RegularMoveError::Cancelled)
        | FolderMoveError::Plan(TreeCopyPlanError::Walk(ListError::Cancelled))
        | FolderMoveError::Target(TreeCopyTargetError::Plan(TreeCopyPlanError::Walk(
            ListError::Cancelled,
        ))) => "已取消，源文件夹未移动。".into(),
        FolderMoveError::Guard(RegularMoveError::CrossMount)
        | FolderMoveError::MountIdentityUnavailable(_) => {
            "未能确认源和目标在同一挂载点，源文件夹未移动。".into()
        }
        FolderMoveError::Guard(RegularMoveError::Io(error)) => {
            format!("无法移动文件夹：{error}")
        }
        FolderMoveError::Guard(other) => move_error(other),
        FolderMoveError::SourceNotPrivate => {
            "只支持你拥有、且未向组或其他用户开放写入的源文件夹。".into()
        }
        FolderMoveError::Target(TreeCopyTargetError::TargetInsideSource) => {
            "不能将文件夹移动到自身或子目录。".into()
        }
        FolderMoveError::Plan(TreeCopyPlanError::NestedMount)
        | FolderMoveError::Target(TreeCopyTargetError::Plan(TreeCopyPlanError::NestedMount)) => {
            "源文件夹内有其他挂载点，未移动。".into()
        }
        FolderMoveError::Plan(TreeCopyPlanError::Unsupported(_))
        | FolderMoveError::Target(TreeCopyTargetError::Plan(TreeCopyPlanError::Unsupported(_))) => {
            "源文件夹含不支持的特殊文件，未移动。".into()
        }
        FolderMoveError::Plan(_) | FolderMoveError::Target(_) => {
            "无法完整核对源文件夹或目标目录，未移动。".into()
        }
    }
}

fn retained_move_notice(
    source: MoveSourceLocation,
    reason: &std::io::Error,
    destination_staging: Option<&Path>,
) -> String {
    let (location, path) = match source {
        MoveSourceLocation::Original(path) => ("源项目原路径", path),
        MoveSourceLocation::Retirement(path) => ("源暂存路径（可能仅保留部分数据）", path),
    };
    let mut message = format!(
        "目标副本已发布，源清理未完成。请核对目标副本和{location} {}（{reason}）。",
        crate::trash_ui::display_path(path.as_os_str())
    );
    if let Some(path) = destination_staging {
        message.push_str(&staging_notice(path));
    }
    message.push_str("核对完成后再继续操作。");
    message
}

fn move_selected_item(
    source: &StashedCopy,
    kind: FileKind,
    target: &DirectoryHandle,
    target_path: &Path,
    cancel: &Cancellation,
    progress: &dyn Fn(CopyProgress),
) -> BatchStatus {
    #[cfg(test)]
    let _test_gate = MOVE_TEST_GATE.lock().unwrap();
    let result = match kind {
        FileKind::Regular => move_regular_across_mounts_no_replace_with_receipt(
            source.as_move_source(),
            target,
            target_path,
            cancel,
            progress,
        ),
        FileKind::Symlink => move_symlink_across_mounts_no_replace_with_receipt(
            source.as_move_source(),
            target,
            target_path,
            cancel,
            progress,
        ),
        FileKind::Directory => move_folder_across_mounts_no_replace_with_receipt(
            FolderMoveSource {
                parent: &source.parent,
                displayed_parent: &source.path,
                name: &source.name,
                identity: source.identity,
            },
            target,
            target_path,
            cancel,
            progress,
        ),
        FileKind::Other => return BatchStatus::Failed("不支持移动此项目。".into()),
    };
    let published = |identity, staging_remains: Option<PathBuf>| {
        if let Some(identity) = identity {
            BatchStatus::PublishedMove {
                entry: PublishedEntry {
                    name: source.name.clone(),
                    identity,
                    kind,
                },
                staging_remains,
            }
        } else {
            staging_remains.map_or(BatchStatus::Published, BatchStatus::PublishedWithStaging)
        }
    };
    match result {
        Ok(MoveAcrossReceipt {
            outcome: MoveAcrossOutcome::Moved,
            identity,
        }) => published(identity, None),
        Ok(MoveAcrossReceipt {
            outcome: MoveAcrossOutcome::MovedWithStaging { staging_remains },
            identity,
        }) => published(identity, Some(staging_remains)),
        Ok(MoveAcrossReceipt {
            outcome: MoveAcrossOutcome::MovedUnverified,
            ..
        }) => {
            BatchStatus::Uncertain("移动已执行，但无法确认目标。请检查两处，不要直接重试。".into())
        }
        Ok(MoveAcrossReceipt {
            outcome:
                MoveAcrossOutcome::SourceSyncUnconfirmed {
                    reason,
                    destination_staging_remains,
                },
            ..
        }) => {
            let original = source.path.join(&source.name);
            let destination = target_path.join(&source.name);
            let mut message = format!(
                "目标副本已发布，源目录移除的持久化未确认（{reason}）。请核对源位置 {} 和目标副本 {} 后再继续操作。",
                crate::trash_ui::display_path(original.as_os_str()),
                crate::trash_ui::display_path(destination.as_os_str()),
            );
            if let Some(path) = destination_staging_remains {
                message.push_str(&staging_notice(&path));
            }
            BatchStatus::Uncertain(message)
        }
        Ok(MoveAcrossReceipt {
            outcome:
                MoveAcrossOutcome::CopiedSourceRetained {
                    source,
                    reason,
                    destination_staging_remains,
                },
            ..
        }) => BatchStatus::Uncertain(retained_move_notice(
            source,
            &reason,
            destination_staging_remains.as_deref(),
        )),
        Err(
            MoveAcrossError::Regular(RegularMoveError::DestinationExists)
            | MoveAcrossError::Folder(FolderMoveError::Guard(RegularMoveError::DestinationExists))
            | MoveAcrossError::Copy(CopyError::DestinationExists)
            | MoveAcrossError::TreeCopy(TreeCopyError::DestinationExists),
        ) => BatchStatus::ExistingTarget,
        Err(
            MoveAcrossError::Regular(RegularMoveError::Cancelled)
            | MoveAcrossError::Folder(FolderMoveError::Guard(RegularMoveError::Cancelled))
            | MoveAcrossError::Copy(CopyError::Cancelled)
            | MoveAcrossError::TreeCopy(TreeCopyError::Cancelled)
            | MoveAcrossError::Plan(TreeCopyPlanError::Walk(ListError::Cancelled)),
        ) => BatchStatus::Cancelled,
        Err(error) => BatchStatus::Failed(match error {
            MoveAcrossError::Regular(error) => move_error(error),
            MoveAcrossError::Folder(error) => folder_move_error(error),
            MoveAcrossError::Copy(error) => copy_error_message(error),
            MoveAcrossError::TreeCopy(error) => tree_error(error, target_path),
            MoveAcrossError::Plan(error) => plan_error(error),
        }),
    }
}

fn will_wait(state: &Shared) -> bool {
    let browser = state.borrow();
    browser.mutation.is_some() || browser.transfer_queue.has_pending()
}

fn paste_move(
    state: &Shared,
    status: &gtk::Label,
    parent: Arc<DirectoryHandle>,
    path: PathBuf,
    source: StashedCopy,
    kind: MoveKind,
) -> bool {
    if will_wait(state) {
        let detail = format!(
            "核对剪切项目 → {}",
            crate::trash_ui::display_path(path.as_os_str())
        );
        return prepare_job(state, status, detail, move |cancel| {
            let file_kind = move_kind(kind);
            let pin = pin_source(&source, file_kind, cancel)?;
            let mut job = move_job(parent, path, source, kind);
            let run = job.run;
            job.run = Box::new(move |cancel, progress| {
                let _pin = pin;
                run(cancel, progress)
            });
            Ok(job)
        });
    }
    transfer_queue::submit(state, status, move_job(parent, path, source, kind))
}

fn move_kind(kind: MoveKind) -> FileKind {
    match kind {
        MoveKind::Regular => FileKind::Regular,
        MoveKind::Folder => FileKind::Directory,
        MoveKind::Symlink => FileKind::Symlink,
    }
}

fn move_job(
    parent: Arc<DirectoryHandle>,
    path: PathBuf,
    source: StashedCopy,
    kind: MoveKind,
) -> Job {
    let detail = format!(
        "{} → {}",
        crate::trash_ui::display_path(source.path.join(&source.name).as_os_str()),
        crate::trash_ui::display_path(path.join(&source.name).as_os_str())
    );
    let (target, target_path) = (parent.clone(), path.clone());
    let initial_status = format!("正在移动：{detail}");
    Job {
        parent,
        path,
        operation: MOVE_OPERATION,
        detail,
        initial_status,
        run: Box::new(move |cancel, progress| {
            let kind = move_kind(kind);
            match move_selected_item(&source, kind, &target, &target_path, cancel, &|phase| {
                progress.update(phase)
            }) {
                BatchStatus::Published
                | BatchStatus::PublishedRename { .. }
                | BatchStatus::PublishedRestore { .. }
                | BatchStatus::PublishedCopy {
                    staging_remains: None,
                    ..
                }
                | BatchStatus::PublishedAsSibling {
                    staging_remains: None,
                    ..
                }
                | BatchStatus::PublishedMove {
                    staging_remains: None,
                    ..
                } => Ok(MutationOutcome::FileOperation),
                BatchStatus::PublishedWithStaging(path)
                | BatchStatus::PublishedCopy {
                    staging_remains: Some(path),
                    ..
                }
                | BatchStatus::PublishedAsSibling {
                    staging_remains: Some(path),
                    ..
                }
                | BatchStatus::PublishedMove {
                    staging_remains: Some(path),
                    ..
                } => Ok(MutationOutcome::MoveWithStaging(path)),
                BatchStatus::Unchanged => Err("项目未发生移动。".into()),
                BatchStatus::Uncertain(detail) => Ok(MutationOutcome::MoveUnverified(detail)),
                BatchStatus::ExistingTarget if kind == FileKind::Directory => Err(
                    folder_move_error(FolderMoveError::Guard(RegularMoveError::DestinationExists)),
                ),
                BatchStatus::ExistingTarget => Err(move_error(RegularMoveError::DestinationExists)),
                BatchStatus::Cancelled | BatchStatus::NotStarted => {
                    Err(move_error(RegularMoveError::Cancelled))
                }
                BatchStatus::Failed(error) => Err(error),
            }
        }),
    }
}

#[cfg(test)]
pub(super) static MOVE_TEST_GATE: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn plan_error(error: TreeCopyPlanError) -> String {
    match error {
        TreeCopyPlanError::Walk(ListError::Cancelled) => "已取消，未发布目标文件夹。".into(),
        TreeCopyPlanError::Walk(ListError::ReadDirectory { .. }) => {
            "无法读取源文件夹，或源文件夹已变化。".into()
        }
        TreeCopyPlanError::Incomplete | TreeCopyPlanError::PathBudget => {
            "目录扫描不完整或超出限制，未发布目标文件夹。".into()
        }
        TreeCopyPlanError::NestedMount => "源文件夹内有挂载点，未发布目标文件夹。".into(),
        TreeCopyPlanError::Unsupported(path) => format!(
            "源文件夹含不支持的特殊文件，未复制：{}",
            crate::trash_ui::display_path(path.as_os_str())
        ),
    }
}

fn tree_error(error: TreeCopyError, target: &std::path::Path) -> String {
    match error {
        TreeCopyError::InvalidName => "目标名称无效。".into(),
        TreeCopyError::TargetNotPrivate => {
            "整目录复制只支持你拥有、且未向组或其他用户开放写入的目标目录。".into()
        }
        TreeCopyError::Target(TreeCopyTargetError::TargetInsideSource) => {
            "不能将文件夹复制到自身或子目录。".into()
        }
        TreeCopyError::Target(
            TreeCopyTargetError::TargetUnavailable(_) | TreeCopyTargetError::TargetChanged,
        ) => "目标文件夹已变化或无法读取。".into(),
        TreeCopyError::Target(TreeCopyTargetError::SourceChanged)
        | TreeCopyError::SourceChanged => "源文件夹或内容已变化，未发布目标文件夹。".into(),
        TreeCopyError::Target(TreeCopyTargetError::Plan(error)) => plan_error(error),
        TreeCopyError::DestinationExists => "目标已有同名项目，未覆盖。".into(),
        TreeCopyError::SiblingNamesExhausted => "没有可用的文件夹副本名。".into(),
        TreeCopyError::Cancelled => "已取消，未发布目标文件夹。".into(),
        TreeCopyError::StagingChanged => "临时文件夹发生变化，未发布目标文件夹。".into(),
        TreeCopyError::ByteBudget => "文件夹内容超过可处理的大小，未复制。".into(),
        TreeCopyError::File(error) => format!("未发布目标文件夹：{}", copy_error_message(error)),
        TreeCopyError::Io(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            "无法访问复制所需的目录或文件，请检查访问权限。".into()
        }
        TreeCopyError::Io(error) => format!("无法复制文件夹：{error}"),
        TreeCopyError::CleanupIncomplete {
            cause,
            staging_name,
        } => format!(
            "{} 临时目录可能保留：{}",
            tree_error(*cause, target),
            crate::trash_ui::display_path(target.join(staging_name).as_os_str())
        ),
    }
}

#[cfg(test)]
pub(super) static TREE_COPY_TEST_GATE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Acknowledges only a worker dispatch, not publication of a copied tree.
pub(super) fn dispatch_tree_copy(
    state: &Shared,
    status: &gtk::Label,
    parent: Arc<DirectoryHandle>,
    path: PathBuf,
    source: StashedCopy,
) -> bool {
    let source_root = source.path.join(&source.name);
    let detail = format!(
        "{} → {}",
        crate::trash_ui::display_path(source_root.as_os_str()),
        crate::trash_ui::display_path(path.as_os_str())
    );
    let (target, target_path) = (parent.clone(), path.clone());
    let initial_status = format!("正在复制文件夹：{detail}");
    transfer_queue::submit(
        state,
        status,
        Job {
            parent,
            path,
            operation: "复制文件夹",
            detail,
            initial_status,
            run: Box::new(move |cancel, progress| {
                copy_selected_tree(&source, &target, &target_path, cancel, &|phase| {
                    progress.update(phase)
                })
                .map(MutationOutcome::TreeCopy)
                .map_err(|error| {
                    let destination = crate::trash_ui::display_path(target_path.as_os_str());
                    format!("{} 目标：{destination}", tree_error(error, &target_path))
                })
            }),
        },
    )
}

fn paste_batch(
    state: &Shared,
    status: &gtk::Label,
    parent: Arc<DirectoryHandle>,
    path: PathBuf,
    source: BatchSource,
) -> bool {
    if parent.identity() == source.parent.identity() {
        notice(status, "请选择不同的目标目录。同名项目不会被覆盖。");
        return false;
    }
    let detail = format!(
        "{} 个文件 → {}",
        source.files.len(),
        crate::trash_ui::display_path(path.as_os_str())
    );
    let target = parent.clone();
    let target_path = path.clone();
    let initial_status = format!("正在批量复制：{detail}");
    transfer_queue::submit(
        state,
        status,
        Job {
            parent,
            path,
            operation: "批量复制",
            detail,
            initial_status,
            run: Box::new(move |cancel, progress| {
                let sources = source
                    .files
                    .iter()
                    .map(|(name, identity)| CopySource {
                        parent: &source.parent,
                        displayed_parent: &source.path,
                        name,
                        expected_file: *identity,
                    })
                    .collect::<Vec<_>>();
                target
                    .copy_regular_batch_no_replace_with_progress(
                        &sources,
                        &target_path,
                        cancel,
                        &|index, total, phase| progress.update_item(index, total, phase),
                    )
                    .map(|results| {
                        let items = source
                            .files
                            .iter()
                            .map(|(name, _)| name.clone())
                            .zip(results)
                            .collect();
                        let report = BatchCopyReport::from_items(&target_path, items)
                            .with_transfer_destination(&target);
                        MutationOutcome::BatchOperation(report)
                    })
                    .map_err(|error| format!("批量复制未开始：{error:?}"))
            }),
        },
    )
}

enum TransferSource {
    Observed(StashedCopy, FileKind),
    Captured(StashedCopy, FileKind, OwnedFd),
    Refused(PathBuf, String),
}

impl TransferSource {
    fn source_parent(&self) -> Option<&Path> {
        match self {
            Self::Observed(source, _) | Self::Captured(source, _, _) => Some(&source.path),
            Self::Refused(path, _) => path.parent(),
        }
    }

    fn report_label(&self, show_source_path: bool) -> OsString {
        let source = match self {
            Self::Observed(source, _) | Self::Captured(source, _, _) => source,
            Self::Refused(path, _) => return path.as_os_str().to_owned(),
        };
        if show_source_path {
            source.path.join(&source.name).into_os_string()
        } else {
            source.name.clone()
        }
    }
}

fn capture_external(path: &Path, cancel: &Cancellation) -> Result<TransferSource, String> {
    cancel.check().map_err(|_| "已取消读取文件列表。")?;
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err("文件列表中的路径无效。".into());
    };
    let directory =
        DirectoryHandle::open(parent).map_err(|error| format!("无法打开源目录：{error}"))?;
    let metadata =
        std::fs::symlink_metadata(path).map_err(|error| format!("无法读取源项目：{error}"))?;
    let kind = if metadata.is_symlink() {
        FileKind::Symlink
    } else if metadata.is_dir() {
        FileKind::Directory
    } else if metadata.is_file() {
        FileKind::Regular
    } else {
        return Err("此项目是特殊文件，无法复制或移动。".into());
    };
    let identity = FileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    };
    let pin = directory
        .pin_listed_item(parent, name, identity, kind)
        .map_err(|error| format!("源项目已变化，无法排入队列：{error}"))?;
    cancel.check().map_err(|_| "已取消读取文件列表。")?;
    Ok(TransferSource::Captured(
        StashedCopy {
            parent: Arc::new(directory),
            path: parent.to_owned(),
            name: name.to_owned(),
            identity,
        },
        kind,
        pin,
    ))
}

pub(super) fn prepare_external(
    reserved: (Reservation, CaptureSlot),
    parent: Arc<DirectoryHandle>,
    path: PathBuf,
    paths: Vec<PathBuf>,
    cut: bool,
) -> bool {
    if paths.is_empty() || paths.len() > jwm_file_core::COPY_BATCH_LIMIT {
        reserved
            .0
            .complete(Err("请选择 1 至 128 个本地项目。".into()));
        return false;
    }
    let intent = if cut {
        SelectionIntent::Cut
    } else {
        SelectionIntent::Copy
    };
    prepare_reserved(reserved, move |cancel| {
        let sources = paths
            .into_iter()
            .map(|path| {
                cancel
                    .check()
                    .map_err(|_| "已取消读取文件列表。".to_owned())?;
                Ok(capture_external(&path, cancel)
                    .unwrap_or_else(|error| TransferSource::Refused(path, error)))
            })
            .collect::<Result<Vec<_>, String>>()?;
        Ok(many_job(parent, path, sources, BatchMode::Transfer(intent)))
    })
}

fn prepare_job(
    state: &Shared,
    status: &gtk::Label,
    detail: String,
    prepare: impl FnOnce(&Cancellation) -> Result<Job, String> + Send + 'static,
) -> bool {
    let Some((reservation, slot)) = transfer_queue::reserve(state, status, detail) else {
        return false;
    };
    prepare_reserved((reservation, slot), prepare)
}

fn prepare_reserved(
    (reservation, slot): (Reservation, CaptureSlot),
    prepare: impl FnOnce(&Cancellation) -> Result<Job, String> + Send + 'static,
) -> bool {
    let cancel = reservation.cancel();
    if cancel.check().is_err() {
        return false;
    }
    let (send, receive) = futures_channel::oneshot::channel();
    if let Err(error) = thread::Builder::new()
        .name("jwm-files-capture-sources".into())
        .spawn(move || {
            let _slot = slot;
            let _ = send.send(prepare(&cancel));
        })
    {
        reservation.complete(Err(format!("无法读取文件列表：{error}")));
        return false;
    }
    glib::MainContext::default().spawn_local(async move {
        let result = receive
            .await
            .map_err(|_| "文件列表读取未返回结果。".to_owned())
            .and_then(|result| result);
        reservation.complete(result);
    });
    true
}

fn pin_source(
    source: &StashedCopy,
    kind: FileKind,
    cancel: &Cancellation,
) -> Result<OwnedFd, String> {
    cancel.check().map_err(|_| "已取消核对剪切项目。")?;
    let pin = source
        .parent
        .pin_listed_item(&source.path, &source.name, source.identity, kind)
        .map_err(|error| format!("源项目已变化，无法排入队列：{error}"))?;
    cancel.check().map_err(|_| "已取消核对剪切项目。")?;
    Ok(pin)
}

fn copy_leaf(
    source: &StashedCopy,
    kind: FileKind,
    target: &DirectoryHandle,
    path: &Path,
    cancel: &Cancellation,
    progress: &dyn Fn(CopyProgress),
) -> Result<jwm_file_core::CopyReceipt, CopyError> {
    let destination = CopyDestination {
        displayed_parent: path,
        name: &source.name,
    };
    if kind == FileKind::Symlink {
        target.copy_symlink_no_replace_with_progress(
            source.as_copy_source(),
            destination,
            cancel,
            progress,
        )
    } else {
        target.copy_regular_no_replace_with_progress(
            source.as_copy_source(),
            destination,
            cancel,
            progress,
        )
    }
}

fn copy_selected_tree(
    source: &StashedCopy,
    target: &DirectoryHandle,
    path: &Path,
    cancel: &Cancellation,
    progress: &dyn Fn(CopyProgress),
) -> Result<jwm_file_core::TreeCopyReceipt, TreeCopyError> {
    with_tree_plan(source, cancel, progress, |plan| {
        copy_tree_no_replace_with_progress(plan, target, path, &source.name, cancel, progress)
    })
}

fn with_tree_plan<T>(
    source: &StashedCopy,
    cancel: &Cancellation,
    progress: &dyn Fn(CopyProgress),
    copy: impl FnOnce(&TreeCopyPlan) -> Result<T, TreeCopyError>,
) -> Result<T, TreeCopyError> {
    #[cfg(test)]
    let _test_gate = TREE_COPY_TEST_GATE.lock().unwrap();
    cancel.check().map_err(|_| TreeCopyError::Cancelled)?;
    let _held_source = source
        .parent
        .open_listed_child(&source.path, &source.name, source.identity)
        .map_err(|_| TreeCopyError::SourceChanged)?;
    progress(CopyProgress::Preparing);
    let plan = plan_tree_copy(&source.path.join(&source.name), source.identity, cancel).map_err(
        |error| match error {
            TreeCopyPlanError::Walk(ListError::Cancelled) => TreeCopyError::Cancelled,
            error => TreeCopyError::Target(TreeCopyTargetError::Plan(error)),
        },
    )?;
    copy(&plan)
}

fn copy_selected_item(
    source: &StashedCopy,
    kind: FileKind,
    target: &DirectoryHandle,
    path: &Path,
    cancel: &Cancellation,
    progress: &dyn Fn(CopyProgress),
) -> BatchStatus {
    let published = |identity, staging_remains| BatchStatus::PublishedCopy {
        copy: PublishedEntry {
            name: source.name.clone(),
            identity,
            kind,
        },
        staging_remains,
    };
    if kind == FileKind::Directory {
        match copy_selected_tree(source, target, path, cancel, progress) {
            Ok(receipt) => published(
                receipt.identity,
                receipt.staging_remains.map(|name| path.join(name)),
            ),
            Err(TreeCopyError::DestinationExists) => BatchStatus::ExistingTarget,
            Err(TreeCopyError::Cancelled) => BatchStatus::Cancelled,
            Err(error) => BatchStatus::Failed(tree_error(error, path)),
        }
    } else {
        match copy_leaf(source, kind, target, path, cancel, progress) {
            Ok(receipt) => published(receipt.identity, None),
            Err(CopyError::DestinationExists) => BatchStatus::ExistingTarget,
            Err(CopyError::Cancelled) => BatchStatus::Cancelled,
            Err(error) => BatchStatus::Failed(copy_error_message(error)),
        }
    }
}

#[derive(Clone, Copy)]
enum BatchMode {
    Transfer(SelectionIntent),
    Duplicate,
}

fn dispatch_many(
    state: &Shared,
    status: &gtk::Label,
    parent: Arc<DirectoryHandle>,
    path: PathBuf,
    inputs: Vec<TransferSource>,
    intent: SelectionIntent,
) -> bool {
    dispatch_many_with_mode(
        state,
        status,
        parent,
        path,
        inputs,
        BatchMode::Transfer(intent),
    )
}

fn dispatch_many_with_mode(
    state: &Shared,
    status: &gtk::Label,
    parent: Arc<DirectoryHandle>,
    path: PathBuf,
    inputs: Vec<TransferSource>,
    mode: BatchMode,
) -> bool {
    if matches!(
        mode,
        BatchMode::Transfer(SelectionIntent::Cut) | BatchMode::Duplicate
    ) && will_wait(state)
    {
        let (verb, cancelled) = match mode {
            BatchMode::Duplicate => ("待创建副本", "已取消核对待创建副本的项目。"),
            BatchMode::Transfer(_) => ("剪切", "已取消核对剪切项目。"),
        };
        let detail = format!(
            "核对 {} 个{verb}项目 → {}",
            inputs.len(),
            crate::trash_ui::display_path(path.as_os_str())
        );
        return prepare_job(state, status, detail, move |cancel| {
            let pinned = inputs
                .into_iter()
                .map(|input| match input {
                    TransferSource::Observed(source, kind) => {
                        let pin = pin_source(&source, kind, cancel);
                        cancel.check().map_err(|_| cancelled.to_owned())?;
                        Ok(match pin {
                            Ok(pin) => TransferSource::Captured(source, kind, pin),
                            Err(error) => {
                                TransferSource::Refused(source.path.join(&source.name), error)
                            }
                        })
                    }
                    input => Ok(input),
                })
                .collect::<Result<Vec<_>, String>>()?;
            Ok(many_job(parent, path, pinned, mode))
        });
    }
    transfer_queue::submit(state, status, many_job(parent, path, inputs, mode))
}

fn many_job(
    parent: Arc<DirectoryHandle>,
    path: PathBuf,
    inputs: Vec<TransferSource>,
    mode: BatchMode,
) -> Job {
    let (operation, verb) = match mode {
        BatchMode::Duplicate => (DUPLICATE_OPERATION, DUPLICATE_OPERATION),
        BatchMode::Transfer(SelectionIntent::Cut) => (MOVE_OPERATION, "移动"),
        BatchMode::Transfer(SelectionIntent::Copy) => ("复制", "复制"),
    };
    let detail = format!(
        "{} 个项目 → {}",
        inputs.len(),
        crate::trash_ui::display_path(path.as_os_str())
    );
    let (target, target_path) = (parent.clone(), path.clone());
    let initial_status = format!("正在{verb}：{detail}");
    Job {
        parent,
        path,
        operation,
        detail,
        initial_status,
        run: Box::new(move |cancel, progress| {
            let mut stop = false;
            let count = inputs.len();
            let show_source_paths = inputs.split_first().is_some_and(|(first, remaining)| {
                let parent = first.source_parent();
                remaining
                    .iter()
                    .any(|source| source.source_parent() != parent)
            });
            let items = inputs.into_iter().enumerate().map(|(index, input)| {
                let name = input.report_label(show_source_paths);
                let (source, kind, _pin) = match input {
                    TransferSource::Observed(source, kind) => (source, kind, None),
                    TransferSource::Captured(source, kind, pin) => (source, kind, Some(pin)),
                    TransferSource::Refused(_, error) => return (name, BatchStatus::Failed(error)),
                };
                if stop || cancel.check().is_err() {
                    return (name, BatchStatus::NotStarted);
                }
                let report = |phase| progress.update_item(index, count, phase);
                report(CopyProgress::Preparing);
                let result = match mode {
                    BatchMode::Duplicate => {
                        match duplicate_item(&source, kind, &target, &target_path, cancel, &report)
                        {
                            Ok(receipt) => BatchStatus::PublishedAsSibling {
                                copy: PublishedEntry {
                                    name: receipt.name,
                                    identity: receipt.identity,
                                    kind,
                                },
                                staging_remains: receipt
                                    .tree
                                    .and_then(|tree| tree.staging_remains)
                                    .map(|name| target_path.join(name)),
                            },
                            Err(error) if error.cancelled() => BatchStatus::Cancelled,
                            Err(error) => BatchStatus::Failed(error.message(&target_path)),
                        }
                    }
                    BatchMode::Transfer(_) if source.parent.identity() == target.identity() => {
                        BatchStatus::ExistingTarget
                    }
                    BatchMode::Transfer(SelectionIntent::Cut) => {
                        move_selected_item(&source, kind, &target, &target_path, cancel, &report)
                    }
                    BatchMode::Transfer(SelectionIntent::Copy) => {
                        copy_selected_item(&source, kind, &target, &target_path, cancel, &report)
                    }
                };
                stop = matches!(result, BatchStatus::Cancelled | BatchStatus::Uncertain(_));
                (name, result)
            });
            let report = BatchCopyReport::from_operations(&target_path, verb, items)
                .with_transfer_destination(&target);
            Ok(MutationOutcome::BatchOperation(report))
        }),
    }
}

pub(super) fn install(
    window: &gtk::ApplicationWindow,
    menu_button: &gtk::MenuButton,
    state: &Shared,
    buffer: &CopyBuffer,
    selection: &gtk::MultiSelection,
    status: &gtk::Label,
    primary: &gtk::Stack,
) {
    let menu = gio::Menu::new();
    let files = gio::Menu::new();
    let archives = gio::Menu::new();
    let tabs = gio::Menu::new();
    let places = gio::Menu::new();
    let trash = gio::Menu::new();
    let transfers = gio::Menu::new();

    files.append(Some("新建文件夹…（Ctrl+Shift+N）"), Some("win.new-folder"));
    files.append(Some("新建文件…（Ctrl+Alt+N）"), Some("win.new-file"));
    files.append(Some("新建符号链接…"), Some("win.new-symlink"));
    files.append(Some("打开选中项目"), Some("win.open-selection"));
    files.append(Some("打开方式…（Ctrl+Alt+O）"), Some("win.open-with"));
    files.append(Some("快速预览（空格）"), Some("win.quick-preview"));
    files.append(Some("属性（Alt+Enter）"), Some("win.item-properties"));
    files.append(Some("重命名…（F2）"), Some("win.rename"));
    files.append(Some("批量重命名…"), Some("win.batch-rename"));
    files.append(Some("撤销重命名（Ctrl+Z）"), Some("win.undo-rename"));
    crate::archive_ui::install(window, &archives, state, selection, status);

    tabs.append(Some("新建标签页（Ctrl+T）"), Some("win.new-tab"));
    tabs.append(Some("切换标签页（Ctrl+Shift+L）"), Some("win.switch-tabs"));
    tabs.append(Some("复制当前标签页"), Some("win.duplicate-current-tab"));
    tabs.append(Some("固定当前标签页"), Some("win.pin-current-tab"));
    tabs.append(
        Some("恢复关闭的标签页（Ctrl+Shift+T）"),
        Some("win.reopen-tab"),
    );
    let recent_closed = crate::recently_closed_menu::append(&tabs);
    tabs.append(
        Some("保存此窗口标签页（Ctrl+Alt+S）"),
        Some("win.save-tabs"),
    );
    tabs.append(
        Some("恢复已保存标签页（Ctrl+Alt+R）"),
        Some("win.restore-tabs"),
    );

    places.append(Some("在当前目录查找（Ctrl+F）"), Some("win.find-in-folder"));
    places.append(Some("查找子目录文件名"), Some("win.search-subdirectories"));
    places.append(Some("在此处打开终端"), Some("win.folder-terminal"));
    places.append(
        Some("将当前文件夹加入书签（Ctrl+D）"),
        Some("win.bookmark-current-folder"),
    );

    trash.append(
        Some(crate::trash_move_ui::OPERATION),
        Some("win.move-to-home-trash"),
    );
    trash.append(Some("撤销上次移到回收站"), Some("win.undo-trash"));
    trash.append(Some("主目录回收站"), Some("win.home-trash"));
    trash.append(Some("当前卷回收站"), Some("win.volume-trash"));

    transfers.append(Some("选择多个文件复制"), Some("win.pick-batch-copy"));
    crate::batch_copy_picker::install(window, state, buffer, status);
    transfers.append(Some("查看批量操作结果"), Some("win.batch-copy-result"));
    transfers.append(Some("查看复制记录"), Some("win.copy-journal"));
    transfers.append(
        Some("查看本目录移动记录"),
        Some("win.move-intent-inventory"),
    );
    let clipboard = gio::Menu::new();
    for (name, label) in [
        ("copy-file", "复制选中项目（Ctrl+C）"),
        ("duplicate-file", "创建副本（Ctrl+Shift+D）"),
        ("cut-file", "剪切选中项目（Ctrl+X）"),
        ("copy-item-path", "复制完整路径（Ctrl+Shift+C）"),
        ("paste-file", "粘贴到当前目录（Ctrl+V）"),
        ("paste-as-copy", "粘贴为副本（Ctrl+Shift+V）"),
        ("paste-with-record", "粘贴并保留复制记录"),
        ("cancel-file-copy", "取消正在进行的文件传输"),
    ] {
        let action = gio::SimpleAction::new(name, None);
        let (state, buffer, selection, status) = (
            state.clone(),
            buffer.clone(),
            selection.clone(),
            status.clone(),
        );
        let weak_window = window.downgrade();
        action.connect_activate(move |action, _| {
            let Some(window) = weak_window.upgrade() else {
                return;
            };
            match action.name().as_str() {
                "copy-file" => stash(
                    &window,
                    &state,
                    &buffer,
                    &selection,
                    &status,
                    SelectionIntent::Copy,
                ),
                "duplicate-file" if !crate::comparison::has_focus(&window) => {
                    duplicate_selected(&state, &selection, &status);
                }
                "duplicate-file" => {}
                "cut-file" => stash(
                    &window,
                    &state,
                    &buffer,
                    &selection,
                    &status,
                    SelectionIntent::Cut,
                ),
                "copy-item-path" => copy_path(&window, &state, selection.selected(), &status),
                "paste-file" => paste(&window, &state, &buffer, &status, PasteMode::Main),
                "paste-as-copy" => paste(&window, &state, &buffer, &status, PasteMode::Sibling),
                "paste-with-record" => paste(&window, &state, &buffer, &status, PasteMode::Managed),
                _ => {
                    let browser = state.borrow();
                    if let Some(work) = &browser.mutation
                        && let Some(transfer) = &work.copy
                    {
                        transfer.cancel.cancel();
                        browser.wake.signal();
                        let text = match work.operation {
                            crate::archive_ui::EXTRACT => "正在取消解压…",
                            crate::archive_ui::COMPRESS => "正在取消压缩…",
                            MOVE_OPERATION | crate::trash_move_ui::OPERATION => "正在取消移动…",
                            crate::rename_batch_ui::OPERATION
                            | crate::rename_undo_ui::OPERATION => "正在取消重命名…",
                            _ => "正在取消复制…",
                        };
                        notice(&status, text);
                    }
                }
            }
        });
        window.add_action(&action);
        let target = match name {
            "paste-with-record" | "cancel-file-copy" => &transfers,
            _ => &clipboard,
        };
        target.append(Some(label), Some(&format!("win.{name}")));
    }
    files.append_section(None, &clipboard);
    let items = gio::Menu::new();
    items.append_submenu(Some("文件操作"), &files);
    items.append_submenu(Some("压缩与解压"), &archives);
    crate::selection_actions::append_menu(&items);
    items.append_submenu(Some("回收站"), &trash);
    menu.append_section(None, &items);

    let navigation = gio::Menu::new();
    navigation.append(Some("新建窗口"), Some("win.new-window"));
    navigation.append_submenu(Some("标签页"), &tabs);
    navigation.append_submenu(Some("查找与位置"), &places);
    navigation.append(Some("目录对照栏（F3）"), Some("win.comparison-pane"));
    menu.append_section(None, &navigation);

    let tools = gio::Menu::new();
    tools.append_submenu(Some("传输与记录"), &transfers);
    crate::recent_content_ui::install(window, state);
    tools.append(Some("最近打开的内容…"), Some("win.recent-content"));
    crate::content_search_ui::install(window, state);
    tools.append(Some("搜索内容…"), Some("win.content-search"));
    crate::default_handler_ui::install(window);
    tools.append(Some("默认文件管理器…"), Some("win.folder-default"));
    tools.append(Some("快捷键一览（F1）"), Some("win.show-shortcuts"));
    menu.append_section(None, &tools);
    menu_button.set_menu_model(Some(&menu));
    crate::recently_closed_menu::install(menu_button, &recent_closed, state);

    let keys = gtk::EventControllerKey::new();
    #[cfg(test)]
    keys.set_property("name", "jwm-files-file-shortcuts");
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let weak_window = window.downgrade();
    let primary = primary.downgrade();
    let buffer = buffer.clone();
    keys.connect_key_pressed(move |_, key, _, modifiers| {
        use gtk::gdk::{Key, ModifierType};
        let delete = matches!(key, Key::Delete | Key::KP_Delete)
            && (modifiers - ModifierType::LOCK_MASK).is_empty();
        if !delete
            && (!modifiers.contains(ModifierType::CONTROL_MASK)
                || modifiers.intersects(ModifierType::ALT_MASK | ModifierType::SUPER_MASK))
        {
            return glib::Propagation::Proceed;
        }
        let shifted = modifiers.contains(ModifierType::SHIFT_MASK);
        let action = match (key, shifted) {
            (Key::Delete | Key::KP_Delete, false) if delete => "win.move-to-home-trash",
            (Key::c | Key::C, true) => "win.copy-item-path",
            (Key::d | Key::D, true) => "win.duplicate-file",
            (Key::c, false) => "win.copy-file",
            (Key::x, false) => "win.cut-file",
            (Key::v, false) => "win.paste-file",
            (Key::v | Key::V, true) => "win.paste-as-copy",
            (Key::z, false) => "win.undo-rename",
            _ => return glib::Propagation::Proceed,
        };
        let Some(window) = weak_window.upgrade() else {
            return glib::Propagation::Proceed;
        };
        if crate::comparison::has_focus(&window) {
            return glib::Propagation::Proceed;
        }
        let focus_guarded_move = delete
            || action == "win.cut-file"
            || (action == "win.paste-file" && {
                let clipboard = gtk::prelude::WidgetExt::display(&window).clipboard();
                if system_transfer::owns(&clipboard) {
                    pending_cut(&buffer)
                } else {
                    system_transfer::has_files(&clipboard)
                }
            });
        let primary = primary.upgrade();
        if action == "win.duplicate-file"
            && primary
                .as_ref()
                .and_then(crate::primary_list::focused_view)
                .is_none()
        {
            return glib::Propagation::Proceed;
        }
        let mut in_primary = false;
        let mut focused = gtk::prelude::GtkWindowExt::focus(&window);
        while let Some(widget) = focused {
            if widget.is::<gtk::Editable>() || widget.is::<gtk::TextView>() {
                return glib::Propagation::Proceed;
            }
            in_primary |= primary
                .as_ref()
                .is_some_and(|pane| pane.upcast_ref::<gtk::Widget>() == &widget);
            focused = widget.parent();
        }
        if focus_guarded_move && !in_primary {
            return glib::Propagation::Proceed;
        }
        if gtk::prelude::WidgetExt::activate_action(&window, action, None).is_ok() {
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    window.add_controller(keys);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Error, ErrorKind};

    #[test]
    #[ignore = "requires a private graphical display and clipboard"]
    fn releasing_a_volume_drops_only_its_own_file_clipboard() {
        gtk::init().unwrap();
        let clipboard = gtk::gdk::Display::default().unwrap().clipboard();
        let root = std::env::temp_dir();
        let source = StashedCopy {
            parent: Arc::new(DirectoryHandle::open(&root).unwrap()),
            path: root.clone(),
            name: "clipboard-fixture".into(),
            identity: FileIdentity {
                device: 1,
                inode: 1,
            },
        };
        let buffer = CopyBuffer::default();
        buffer.replace(Some(StoredCopy::Single(source.clone())));
        system_transfer::publish(&clipboard, &[root.join(&source.name)], false).unwrap();
        release_clipboard_on_mount(&buffer, &clipboard, &|_| false);
        assert!(buffer.borrow().is_some());
        assert!(system_transfer::owns(&clipboard));

        release_clipboard_on_mount(&buffer, &clipboard, &|path| path.starts_with(&root));
        assert!(buffer.borrow().is_none());
        assert!(!system_transfer::owns(&clipboard));

        buffer.replace(Some(StoredCopy::Cut(source, MoveKind::Regular)));
        clipboard.set_text("another clipboard selection");
        let other = clipboard.content();
        release_clipboard_on_mount(&buffer, &clipboard, &|path| path.starts_with(&root));
        assert!(buffer.borrow().is_none());
        assert_eq!(clipboard.content(), other);
    }

    #[test]
    fn copied_text_is_literal_or_round_trips_raw_bytes_without_a_newline() {
        use crate::native_path::path_text as text_path;
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt, path::Path};

        let ordinary = Path::new("/tmp/a folder % 你好");
        let expected = (ordinary.to_str().unwrap().into(), false);
        assert_eq!(text_path(ordinary), expected);
        let raw = Path::new(OsStr::from_bytes(b"/tmp/path%\n\x80"));
        let (text, uri) = text_path(raw);
        assert!(uri && text.starts_with("file:///") && !text.contains('\n'));
        assert_eq!(gio::File::for_uri(&text).path().as_deref(), Some(raw));
    }

    #[test]
    fn compound_archive_sibling_retains_native_filename_mime_type() {
        let mime = |name: &str| gio::content_type_guess(Some(name), None::<&[u8]>).0;
        let original = mime("archive.tar.gz");
        assert_eq!(original, "application/x-compressed-tar");
        assert_ne!(mime("archive.tar (copy).gz"), original);
        assert_eq!(mime("archive (copy).tar.gz"), original);
        assert_eq!(mime("archive (copy 2).TAR.XZ"), mime("archive.TAR.XZ"));
    }

    #[test]
    fn copy_errors_distinguish_unsupported_storage_permissions_and_cancellation() {
        let unsupported =
            copy_error_message(CopyError::StagingUnavailable(ErrorKind::Unsupported.into()));
        let denied = copy_error_message(CopyError::StagingUnavailable(Error::from(
            ErrorKind::PermissionDenied,
        )));
        let cancelled = copy_error_message(CopyError::Cancelled);
        assert!(unsupported.contains("不支持安全复制"));
        assert!(denied.contains("目录权限"));
        assert!(cancelled.contains("已取消"));
    }

    #[test]
    fn interrupted_move_reports_exact_original_and_retirement_paths() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

        let reason = Error::other("move cancelled");
        let original = PathBuf::from(OsStr::from_bytes(b"/tmp/source%\x80/name\n\x81"));
        let message = retained_move_notice(MoveSourceLocation::Original(original), &reason, None);
        assert!(message.contains(r"源项目原路径 /tmp/source%\x80/name\n\x81"));
        assert!(message.contains("目标副本已发布"));
        assert!(!message.contains('\n'));

        let retirement = PathBuf::from(OsStr::from_bytes(
            b"/tmp/source%\x80/.jwm-files-move-1/item",
        ));
        let staging = Path::new(OsStr::from_bytes(b"/tmp/target%\x82/.jwm-files-copy-1"));
        let message = retained_move_notice(
            MoveSourceLocation::Retirement(retirement),
            &reason,
            Some(staging),
        );
        assert!(
            message.contains(
                r"源暂存路径（可能仅保留部分数据） /tmp/source%\x80/.jwm-files-move-1/item"
            )
        );
        assert!(message.contains("move cancelled"));
        assert!(message.contains(r"目标侧暂存目录 /tmp/target%\x82/.jwm-files-copy-1"));
    }
}
