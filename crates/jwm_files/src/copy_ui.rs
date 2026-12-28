use super::{MutationOutcome, Shared};
use crate::{
    batch_copy_result::{BatchCopyReport, BatchStatus, staging_notice},
    context_scope::Scope,
    copy_operations::{self, CopyFailure, ReversalScope},
    navigation::PublishedEntry,
    remote_clipboard,
    remote_download_ui::Downloader,
    remote_upload::SelectedSource,
    remote_workspace::Workspace,
    remote_write_ui::{COPY_BEFORE_UPLOAD, Writer},
    row_model::FileRowModel,
    selection::{self, ObservedSelection},
    system_transfer,
    transfer_queue::{self, CaptureSlot, Job, Reservation},
};
use gtk::prelude::*;
use gtk4 as gtk;
use gtk4::{gio, glib};
use jwm_file_core::{
    Cancellation, CopyDestination, CopyError, CopyEvidence, CopyProgress, CopySource,
    DirectoryHandle, FileIdentity, FileKind, FolderMoveError, FolderMoveSource, ListError,
    MoveAcrossError, MoveAcrossOutcome, MoveAcrossReceipt, MoveCheckpoint, MoveSourceLocation,
    RegularMoveError, RegularMoveSource, TrackedCopyError, TrackedCopyReceipt, TreeCopyCallbacks,
    TreeCopyError, TreeCopyPlan, TreeCopyPlanError, TreeCopyPublication, TreeCopyTargetError,
    copy_tree_keep_both_checkpointed_with_progress,
    copy_tree_no_replace_checkpointed_with_progress, copy_tree_resumable,
    move_folder_across_mounts_resumable_with_receipt,
    move_regular_across_mounts_resumable_with_receipt,
    move_symlink_across_mounts_resumable_with_receipt, plan_tree_copy,
};
use jwm_file_ops::{
    Destination as OperationDestination, FileReference, MutationEffect, MutationExecution,
    OperationIntent, OperationKind, record_move_checkpoint,
};
use std::{
    cell::{Cell, OnceCell, Ref, RefCell},
    ffi::{OsStr, OsString},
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

/// Windows in one Files instance share the anchored clipboard and journal client.
#[derive(Default)]
pub(super) struct ClipboardState {
    stored: RefCell<Option<StoredCopy>>,
    operations: OnceCell<Arc<copy_operations::Client>>,
    pub(super) reversal_busy: Rc<Cell<bool>>,
}

pub(super) type CopyBuffer = Rc<ClipboardState>;

impl ClipboardState {
    #[cfg(test)]
    pub(super) fn with_operations(operations: copy_operations::Client) -> CopyBuffer {
        Rc::new(Self {
            operations: OnceCell::from(Arc::new(operations)),
            ..Self::default()
        })
    }

    pub(super) fn borrow(&self) -> Ref<'_, Option<StoredCopy>> {
        self.stored.borrow()
    }

    pub(super) fn replace(&self, value: Option<StoredCopy>) -> Option<StoredCopy> {
        self.stored.replace(value)
    }

    pub(super) fn take(&self) -> Option<StoredCopy> {
        self.stored.take()
    }

    pub(super) fn operations(&self, home: &Path) -> Arc<copy_operations::Client> {
        self.operations
            .get_or_init(|| Arc::new(copy_operations::Client::new(home)))
            .clone()
    }
}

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

#[derive(Clone, Copy)]
pub(crate) enum PathCopyFormat {
    Plain,
    Terminal,
}

pub(crate) fn copy_paths_in_format(
    widget: &impl IsA<gtk::Widget>,
    paths: &[PathBuf],
    status: &gtk::Label,
    format: PathCopyFormat,
) {
    if matches!(format, PathCopyFormat::Plain) {
        copy_paths_to_clipboard(widget, paths, status);
    } else if !paths.is_empty() && paths.len() <= jwm_file_core::COPY_BATCH_LIMIT {
        gtk::prelude::WidgetExt::display(widget)
            .clipboard()
            .set_text(&crate::native_path::shell_quoted_paths(paths));
        notice(
            status,
            &format!("已复制 {} 个终端参数（Bash/Zsh）。", paths.len()),
        );
    }
}

pub(crate) fn copy_paths_to_clipboard(
    widget: &impl IsA<gtk::Widget>,
    paths: &[PathBuf],
    status: &gtk::Label,
) {
    if paths.is_empty() {
        notice(status, "请选择要复制路径的项目。");
        return;
    }
    if paths.len() == 1 {
        let (text, uri) = crate::native_path::path_text(&paths[0]);
        gtk::prelude::WidgetExt::display(widget)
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
        return;
    }
    let mut lines = Vec::with_capacity(paths.len());
    let mut any_uri = false;
    for path in paths {
        let (text, uri) = crate::native_path::path_text(path);
        any_uri |= uri;
        lines.push(text);
    }
    let joined = lines.join("\n");
    gtk::prelude::WidgetExt::display(widget)
        .clipboard()
        .set_text(&joined);
    notice(
        status,
        &if any_uri {
            format!("已复制 {} 个路径（含文件 URI 编码）。", paths.len())
        } else {
            format!("已复制 {} 个完整路径。", paths.len())
        },
    );
}

fn copy_path(
    window: &gtk::ApplicationWindow,
    state: &Shared,
    selection: &gtk::MultiSelection,
    status: &gtk::Label,
    format: PathCopyFormat,
) {
    if crate::comparison::has_focus(window) {
        return;
    }
    let selected = selection.selection();
    let count = selected.size();
    if count == 0 {
        notice(status, "请选择要复制路径的项目。");
        return;
    }
    if count > jwm_file_core::COPY_BATCH_LIMIT as u64 {
        notice(
            status,
            &format!("一次最多复制 {} 个路径。", jwm_file_core::COPY_BATCH_LIMIT),
        );
        return;
    }
    let paths: Vec<PathBuf> = {
        let browser = state.borrow();
        if browser.pending.is_some() || browser.dialog_open || browser.parent.is_none() {
            return;
        }
        if matches!(format, PathCopyFormat::Terminal)
            && selection
                .model()
                .and_downcast::<FileRowModel>()
                .is_none_or(|model| Scope::observe(&browser, &model).is_none())
        {
            return;
        }
        selection::positions(&selected)
            .filter_map(|pos| {
                browser
                    .entries
                    .get(pos as usize)
                    .map(|entry| browser.path().join(&entry.name))
            })
            .collect()
    };
    copy_paths_in_format(window, &paths, status, format);
}

fn copy_name(
    window: &gtk::ApplicationWindow,
    state: &Shared,
    selection: &gtk::MultiSelection,
    status: &gtk::Label,
) {
    if crate::comparison::has_focus(window) {
        return;
    }
    let selected = selection.selection();
    let count = selected.size();
    if count == 0 {
        notice(status, "请选择要复制名称的项目。");
        return;
    }
    if count > jwm_file_core::COPY_BATCH_LIMIT as u64 {
        notice(
            status,
            &format!("一次最多复制 {} 个名称。", jwm_file_core::COPY_BATCH_LIMIT),
        );
        return;
    }
    let names: Vec<String> = {
        let browser = state.borrow();
        if browser.pending.is_some() || browser.dialog_open || browser.parent.is_none() {
            return;
        }
        selection::positions(&selected)
            .filter_map(|pos| {
                browser
                    .entries
                    .get(pos as usize)
                    .map(|entry| jwm_file_core::display_native_name(&entry.name))
            })
            .collect()
    };
    if names.is_empty() {
        notice(status, "请选择要复制名称的项目。");
        return;
    }
    let joined = names.join("\n");
    gtk::prelude::WidgetExt::display(window)
        .clipboard()
        .set_text(&joined);
    notice(
        status,
        &if names.len() == 1 {
            "已复制名称。".to_string()
        } else {
            format!("已复制 {} 个名称。", names.len())
        },
    );
}

pub(super) fn copy_error_message(error: CopyError) -> String {
    use std::io::ErrorKind;
    match error {
        CopyError::Cancelled => "已取消，未写入目标文件。".into(),
        CopyError::PublicationCheckpoint(error) => {
            format!("无法保存复制发布检查点，目标未写入：{error}")
        }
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
    let (parent, path, operations) = {
        let browser = state.borrow();
        let Some(parent) = browser.parent.clone().filter(|_| browser.pending.is_none()) else {
            notice(status, "请先打开目标目录。");
            return;
        };
        (
            parent,
            browser.path().clone(),
            browser.copy_operations.clone(),
        )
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
                    prepare_external(
                        reserved,
                        parent,
                        path,
                        transfer.paths,
                        transfer.cut,
                        operations,
                    );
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

fn observed_uploads(buffer: &CopyBuffer) -> Option<Result<Vec<SelectedSource>, &'static str>> {
    let stored = buffer.borrow();
    Some(match stored.as_ref()? {
        StoredCopy::Single(source) => Ok(vec![SelectedSource::observed(
            source.path.join(&source.name),
            source.parent.identity(),
            source.identity,
        )]),
        StoredCopy::Batch(source) => Ok(source
            .files
            .iter()
            .map(|(name, identity)| {
                SelectedSource::observed(
                    source.path.join(name),
                    source.parent.identity(),
                    *identity,
                )
            })
            .collect()),
        StoredCopy::Selection(source, SelectionIntent::Copy)
            if source.rows.iter().all(|row| row.kind == FileKind::Regular) =>
        {
            Ok(source
                .rows
                .iter()
                .map(|row| {
                    SelectedSource::observed(
                        source.path.join(&row.name),
                        source.parent.identity(),
                        row.identity,
                    )
                })
                .collect())
        }
        StoredCopy::Cut(..) | StoredCopy::Selection(_, SelectionIntent::Cut) => {
            Err(COPY_BEFORE_UPLOAD)
        }
        StoredCopy::Tree(_) | StoredCopy::Selection(_, SelectionIntent::Copy) => {
            Err("请选择要上传的本地普通文件。")
        }
    })
}

fn paste_files(
    window: &gtk::ApplicationWindow,
    state: &Shared,
    buffer: &CopyBuffer,
    status: &gtk::Label,
    remote: &Workspace,
    writer: &Rc<Writer>,
    downloader: &Rc<Downloader>,
) {
    let clipboard = window.clipboard();
    let remote_sources = remote_clipboard::sources(&clipboard);
    if remote.location().is_some() {
        if let Some(sources) = remote_sources {
            writer.paste_remote(&sources);
        } else {
            let native = system_transfer::owns(&clipboard)
                .then(|| observed_uploads(buffer))
                .flatten();
            writer.paste_upload(&clipboard, native);
        }
    } else if let Some(sources) = remote_sources {
        let destination = {
            let browser = state.borrow();
            browser
                .parent
                .as_ref()
                .filter(|_| browser.pending.is_none() && !browser.dialog_open)
                .map(|parent| (browser.path().clone(), parent.identity()))
        };
        if let Some((directory, identity)) = destination {
            downloader.paste_into(sources.to_vec(), directory, identity);
        } else {
            notice(status, "请先打开要保存文件的本地目录。");
        }
    } else {
        paste(window, state, buffer, status, PasteMode::Main);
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
                dispatch_tree_copy_sibling(state, status, parent, path, source);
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

#[derive(Debug)]
enum CopyOperationError {
    File(CopyError),
    Folder(TreeCopyError),
    Admission(String),
    NeedsReview(String),
}

impl CopyOperationError {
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
            Self::Admission(detail) | Self::NeedsReview(detail) => detail,
        }
    }

    fn uncertain(&self) -> bool {
        matches!(
            self,
            Self::NeedsReview(_)
                | Self::File(CopyError::Io(_))
                | Self::Folder(
                    TreeCopyError::Io(_)
                        | TreeCopyError::File(CopyError::Io(_))
                        | TreeCopyError::CleanupIncomplete { .. }
                )
        )
    }

    fn leaf_failure(self, target: &Path) -> CopyFailure {
        match self {
            Self::File(error) => CopyFailure::NoPublication(error),
            Self::Admission(detail) => CopyFailure::Unavailable(detail),
            error => CopyFailure::NeedsReview(error.message(target)),
        }
    }
}

struct CopyJournalRequest<'a> {
    kind: FileKind,
    operation: OperationKind,
    name: Option<&'a OsStr>,
}

struct CopyPublication<T> {
    value: T,
    output: jwm_file_ops::NamespaceOutput,
    staging_remains: Option<PathBuf>,
}

type CopyPublicationCheckpoint<'a> = &'a dyn Fn(&OsStr, FileIdentity) -> std::io::Result<()>;

fn copy_metadata_matches(left: &std::fs::Metadata, right: &std::fs::Metadata) -> bool {
    left.dev() == right.dev()
        && left.ino() == right.ino()
        && left.mode() == right.mode()
        && left.nlink() == right.nlink()
        && left.len() == right.len()
        && left.mtime() == right.mtime()
        && left.mtime_nsec() == right.mtime_nsec()
        && left.ctime() == right.ctime()
        && left.ctime_nsec() == right.ctime_nsec()
}

fn confirm_copy_publication(
    target: &DirectoryHandle,
    path: &Path,
    output: &jwm_file_ops::NamespaceOutput,
    kind: FileKind,
) -> std::io::Result<()> {
    let pin =
        std::fs::File::from(target.pin_listed_item(path, &output.name, output.identity, kind)?);
    let before = pin.metadata()?;
    target.sync_entries()?;
    let current =
        std::fs::File::from(target.pin_listed_item(path, &output.name, output.identity, kind)?);
    if !copy_metadata_matches(&before, &pin.metadata()?)
        || !copy_metadata_matches(&before, &current.metadata()?)
    {
        return Err(std::io::Error::other(
            "published copy changed during directory sync",
        ));
    }
    Ok(())
}

/// Generic admission precedes staging. Each possible publication is checkpointed
/// with the actual name and staged identity before its syscall. Historical
/// candidates remain observations and never authorize replay or cleanup.
fn journal_copy_publication<T>(
    operations: &copy_operations::Client,
    source: &StashedCopy,
    target: &DirectoryHandle,
    path: &Path,
    request: CopyJournalRequest<'_>,
    transfer: &copy_operations::Transfer<'_>,
    run: impl FnOnce(
        CopyPublicationCheckpoint<'_>,
        &dyn Fn(jwm_file_ops::MutationCheckpoint) -> std::io::Result<()>,
    ) -> Result<CopyPublication<T>, CopyOperationError>,
) -> Result<T, CopyOperationError> {
    let parent = jwm_file_ops::canonical_journal_parent(target)
        .map_err(|error| CopyOperationError::Admission(format!("无法核对复制目标目录：{error}")))?;
    let source_parent = jwm_file_ops::canonical_journal_parent(&source.parent)
        .map_err(|error| CopyOperationError::Admission(format!("无法核对复制源目录：{error}")))?;
    let intent = OperationIntent {
        kind: request.operation,
        sources: vec![FileReference {
            path: source_parent.join(&source.name),
            identity: source.identity,
        }],
        destination: Some(OperationDestination {
            directory: FileReference {
                path: parent.clone(),
                identity: target.identity(),
            },
            name: request.name.map(OsStr::to_os_string),
        }),
    };
    let result = operations
        .run_mutation_checkpointed(intent, "", |checkpoint| {
            let before_publish = |name: &OsStr, identity| {
                checkpoint(jwm_file_ops::MutationCheckpoint::PublicationCandidate(
                    jwm_file_ops::NamespaceOutput {
                        name: name.to_owned(),
                        identity,
                    },
                ))
            };
            match run(&before_publish, checkpoint) {
                Ok(publication) => {
                    let output_path = crate::trash_ui::display_path(
                        parent.join(&publication.output.name).as_os_str(),
                    );
                    let mut detail = format!("实际目标：{output_path}");
                    if let Some(staging) = &publication.staging_remains {
                        detail.push_str(&format!("。{}", staging_notice(staging)));
                    }
                    match confirm_copy_publication(target, path, &publication.output, request.kind)
                    {
                        Ok(()) => (
                            MutationExecution {
                                value: Ok(publication.value),
                                effect: MutationEffect::Completed,
                                detail,
                            },
                            Some(publication.output),
                        ),
                        Err(error) => {
                            detail.push_str(&format!(
                            "。复制已发布，目标身份或同步未确认（{error}），请核对后再继续操作。"
                        ));
                            (
                                MutationExecution {
                                    value: Err(CopyOperationError::NeedsReview(detail.clone())),
                                    effect: MutationEffect::NeedsReview,
                                    detail,
                                },
                                None,
                            )
                        }
                    }
                }
                Err(error) => {
                    let effect = if error.cancelled() {
                        MutationEffect::Cancelled(transfer.progress.cancellation_origin())
                    } else if error.uncertain() {
                        MutationEffect::NeedsReview
                    } else {
                        MutationEffect::Unchanged
                    };
                    let detail = if let CopyOperationError::NeedsReview(detail) = &error {
                        detail.clone()
                    } else if error.uncertain() {
                        format!("复制结果未确认（{error:?}），请核对目标，不要直接重试。")
                    } else {
                        format!("{error:?}")
                    };
                    let error = if error.uncertain() {
                        CopyOperationError::NeedsReview(detail.clone())
                    } else {
                        error
                    };
                    (
                        MutationExecution {
                            value: Err(error),
                            effect,
                            detail,
                        },
                        None,
                    )
                }
            }
        })
        .map_err(CopyOperationError::Admission)?;
    if let Some(error) = result.record_error {
        return Err(CopyOperationError::NeedsReview(format!(
            "操作 #{} 的最终记录未确认（{error}）。{} 请核对目标，不要直接重试。",
            result.id.0, result.execution.detail
        )));
    }
    result.execution.value.map_err(|error| match error {
        CopyOperationError::NeedsReview(detail) => {
            CopyOperationError::NeedsReview(format!("操作 #{}：{detail}", result.id.0))
        }
        error => error,
    })
}

fn duplicate_item(
    operations: &copy_operations::Client,
    source: &StashedCopy,
    kind: FileKind,
    target: &DirectoryHandle,
    path: &Path,
    transfer: &copy_operations::Transfer<'_>,
) -> Result<DuplicateReceipt, CopyOperationError> {
    journal_copy_publication(
        operations,
        source,
        target,
        path,
        CopyJournalRequest {
            kind,
            operation: OperationKind::Duplicate,
            name: None,
        },
        transfer,
        |before_publish, _| {
            let receipt = duplicate_item_unjournaled(
                source,
                kind,
                target,
                path,
                transfer.cancel,
                transfer.report,
                before_publish,
            )?;
            let staging_remains = receipt
                .tree
                .as_ref()
                .and_then(|tree| tree.staging_remains.as_ref())
                .map(|name| path.join(name));
            Ok(CopyPublication {
                output: jwm_file_ops::NamespaceOutput {
                    name: receipt.name.clone(),
                    identity: receipt.identity,
                },
                value: receipt,
                staging_remains,
            })
        },
    )
}

fn duplicate_item_unjournaled(
    source: &StashedCopy,
    kind: FileKind,
    target: &DirectoryHandle,
    path: &Path,
    cancel: &Cancellation,
    progress: &dyn Fn(CopyProgress),
    before_publish: CopyPublicationCheckpoint<'_>,
) -> Result<DuplicateReceipt, CopyOperationError> {
    let canonical_target =
        jwm_file_ops::canonical_journal_parent(target).unwrap_or_else(|_| path.to_path_buf());
    let receipt = match kind {
        FileKind::Directory => {
            return with_tree_plan(source, cancel, progress, |plan| {
                copy_tree_keep_both_checkpointed_with_progress(
                    plan,
                    target,
                    &canonical_target,
                    &source.name,
                    cancel,
                    progress,
                    before_publish,
                )
            })
            .map(|(name, tree)| DuplicateReceipt {
                name,
                identity: tree.identity,
                tree: Some(tree),
            })
            .map_err(CopyOperationError::Folder);
        }
        FileKind::Regular => target.copy_regular_keep_both_checkpointed_with_progress(
            source.as_copy_source(),
            path,
            cancel,
            progress,
            before_publish,
        ),
        FileKind::Symlink => target.copy_symlink_keep_both_checkpointed_with_progress(
            source.as_copy_source(),
            path,
            cancel,
            progress,
            before_publish,
        ),
        FileKind::Other => Err(CopyError::NotRegular),
    }
    .map_err(CopyOperationError::File)?;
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
    let operations = state.borrow().copy_operations.clone();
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
                let report = |phase| progress.update(phase);
                duplicate_mutation(
                    duplicate_item(
                        &operations,
                        &source,
                        kind,
                        &source.parent,
                        &source.path,
                        &copy_operations::Transfer {
                            cancel,
                            progress,
                            report: &report,
                        },
                    ),
                    source.parent.identity(),
                    &source.path,
                )
            }),
        },
    );
}

fn duplicate_mutation(
    result: Result<DuplicateReceipt, CopyOperationError>,
    target: FileIdentity,
    path: &Path,
) -> Result<MutationOutcome, String> {
    match result {
        Ok(duplicate) => Ok(match duplicate.tree {
            Some(receipt) => MutationOutcome::TreeCopyAsSibling {
                name: duplicate.name,
                receipt,
            },
            None => MutationOutcome::CopyAsSibling(duplicate.name),
        }),
        Err(CopyOperationError::NeedsReview(detail)) => {
            Ok(MutationOutcome::CopyUnverified { detail, target })
        }
        Err(error) => Err(error.message(path)),
    }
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
    let operations = state.borrow().copy_operations.clone();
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
                    CopyPolicy::KeepBoth => duplicate_mutation(
                        duplicate_item(
                            &operations,
                            &source,
                            FileKind::Regular,
                            &target,
                            &target_path,
                            &copy_operations::Transfer {
                                cancel,
                                progress,
                                report: &report,
                            },
                        ),
                        target.identity(),
                        &target_path,
                    ),
                    CopyPolicy::NoReplace => copy_mutation(
                        operations.copy_regular(
                            &target,
                            from,
                            destination,
                            &copy_operations::Transfer {
                                cancel,
                                progress,
                                report: &report,
                            },
                            copy_operations::ReversalScope::Single,
                        ),
                        target.identity(),
                        MutationOutcome::FileOperation,
                    ),
                    CopyPolicy::Managed => managed_copy(
                        &operations,
                        &source,
                        &target,
                        &target_path,
                        &copy_operations::Transfer {
                            cancel,
                            progress,
                            report: &report,
                        },
                    ),
                }
            }),
        },
    )
}

fn copy_mutation(
    result: Result<jwm_file_core::CopyReceipt, CopyFailure>,
    target: FileIdentity,
    completed: MutationOutcome,
) -> Result<MutationOutcome, String> {
    match result {
        Ok(_) => Ok(completed),
        Err(CopyFailure::NeedsReview(detail)) => {
            Ok(MutationOutcome::CopyUnverified { detail, target })
        }
        Err(error) => Err(error.message()),
    }
}

fn managed_copy(
    operations: &copy_operations::Client,
    source: &StashedCopy,
    target: &DirectoryHandle,
    path: &Path,
    transfer: &copy_operations::Transfer<'_>,
) -> Result<MutationOutcome, String> {
    let source_parent = jwm_file_ops::canonical_journal_parent(&source.parent)
        .map_err(|error| format!("无法核对复制源目录：{error}"))?;
    let parent = jwm_file_ops::canonical_journal_parent(target)
        .map_err(|error| format!("无法核对复制目标目录：{error}"))?;
    let intent = OperationIntent {
        kind: OperationKind::CopyWithRecord,
        sources: vec![FileReference {
            path: source_parent.join(&source.name),
            identity: source.identity,
        }],
        destination: Some(OperationDestination {
            directory: FileReference {
                path: parent.clone(),
                identity: target.identity(),
            },
            name: Some(source.name.clone()),
        }),
    };
    let result = operations.run_mutation_checkpointed(intent, "", |checkpoint| {
        let before_publish = |name: &OsStr, identity| {
            checkpoint(jwm_file_ops::MutationCheckpoint::PublicationCandidate(
                jwm_file_ops::NamespaceOutput {
                    name: name.to_owned(),
                    identity,
                },
            ))
        };
        if transfer.cancel.check().is_err() {
            return (
                MutationExecution {
                    value: Err(copy_error_message(CopyError::Cancelled)),
                    effect: MutationEffect::Cancelled(transfer.progress.cancellation_origin()),
                    detail: "复制在原日志操作前取消".into(),
                },
                None,
            );
        }
        let state = match crate::copy_journal_ui::open_state(true) {
            Ok(state) => state,
            Err(error) => {
                return (
                    MutationExecution {
                        value: Err("无法打开私有复制记录，目标未写入。".into()),
                        effect: MutationEffect::Unchanged,
                        detail: error.to_string(),
                    },
                    None,
                );
            }
        };
        let result = target.copy_regular_managed_checkpointed_with_progress(
            source.as_copy_source(),
            CopyDestination {
                displayed_parent: path,
                name: &source.name,
            },
            &state,
            transfer.cancel,
            transfer.report,
            &before_publish,
        );
        // Use the identity returned by the same legacy writer invocation,
        // without rebinding a historical slot or inferring a new path's owner.
        let mut confirmation_error = None;
        let output = match &result {
            Ok((receipt, identity)) if matches!(receipt.evidence, CopyEvidence::Recorded) => {
                let output = jwm_file_ops::NamespaceOutput {
                    name: source.name.clone(),
                    identity: *identity,
                };
                match confirm_copy_publication(target, path, &output, FileKind::Regular) {
                    Ok(()) => Some(output),
                    Err(error) => {
                        confirmation_error = Some(error);
                        None
                    }
                }
            }
            _ => None,
        };
        let effect = match &result {
            Ok(_) if output.is_some() => MutationEffect::Completed,
            Ok(_) => MutationEffect::NeedsReview,
            Err(TrackedCopyError::Copy {
                error: CopyError::Cancelled,
                ..
            }) => MutationEffect::Cancelled(transfer.progress.cancellation_origin()),
            Err(TrackedCopyError::Copy {
                error: CopyError::Io(_),
                ..
            }) => MutationEffect::NeedsReview,
            Err(_) => MutationEffect::Unchanged,
        };
        let value = result
            .map(|(receipt, _)| receipt)
            .map_err(managed_copy_error);
        let mut detail = match &value {
            Ok(receipt) => format!(
                "实际目标：{}。原复制日志记录 {:02}。{}",
                crate::trash_ui::display_path(parent.join(&source.name).as_os_str()),
                receipt.slot + 1,
                if matches!(receipt.evidence, CopyEvidence::Recorded) {
                    "原日志已确认发布和同步"
                } else {
                    "原日志结果待核对"
                }
            ),
            Err(detail) => detail.clone(),
        };
        if let Some(error) = confirmation_error {
            detail.push_str(&format!("。当前目标身份或同步未确认（{error}）"));
        }
        (
            MutationExecution {
                value,
                effect,
                detail,
            },
            output,
        )
    })?;
    if result.record_error.is_some() || result.execution.effect == MutationEffect::NeedsReview {
        let mut detail = format!("操作 #{} 需核对。{}", result.id.0, result.execution.detail);
        if let Some(error) = result.record_error {
            detail.push_str(&format!("。最终操作记录未确认（{error}）"));
        }
        detail.push_str("。请查看原复制记录并核对目标，避免重复粘贴。");
        return Ok(MutationOutcome::CopyUnverified {
            detail,
            target: target.identity(),
        });
    }
    result.execution.value.map(MutationOutcome::ManagedCopy)
}

fn managed_copy_error(error: TrackedCopyError) -> String {
    match error {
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
    }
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
    let operations = state.borrow().copy_operations.clone();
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
                let report = |phase| progress.update(phase);
                copy_into_listed_folder(
                    &operations,
                    &folder,
                    &path_for_worker,
                    &source,
                    kind,
                    &copy_operations::Transfer {
                        cancel,
                        progress,
                        report: &report,
                    },
                )
            }),
        },
    )
}

pub(super) fn dispatch_drop_many_into_current(
    state: &Shared,
    status: &gtk::Label,
    parent: Arc<DirectoryHandle>,
    path: PathBuf,
    items: Vec<(StashedCopy, FileKind)>,
) -> bool {
    if items.is_empty() {
        return false;
    }
    let inputs = items
        .into_iter()
        .map(|(source, kind)| TransferSource::Observed(source, kind))
        .collect();
    dispatch_many(state, status, parent, path, inputs, SelectionIntent::Copy)
}

pub(super) fn dispatch_drop_many_into_folder(
    state: &Shared,
    status: &gtk::Label,
    folder: StashedCopy,
    items: Vec<(StashedCopy, FileKind)>,
) -> bool {
    if items.is_empty() {
        return false;
    }
    let operations = state.borrow().copy_operations.clone();
    let target_path = folder.path.join(&folder.name);
    let detail = format!(
        "{} 个项目 → {}",
        items.len(),
        crate::trash_ui::display_path(target_path.as_os_str())
    );
    let parent = folder.parent.clone();
    let initial_status = format!("正在复制：{detail}");
    let path_for_worker = target_path.clone();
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
                let target = folder
                    .parent
                    .open_listed_child(&folder.path, &folder.name, folder.identity)
                    .map_err(|_| String::from("目标文件夹已变化或不可访问，未写入。"))?;
                let target = Arc::new(target);
                let count = items.len();
                let mut stop = false;
                let results = items
                    .into_iter()
                    .enumerate()
                    .map(|(index, (source, kind))| {
                        let name = source.name.clone();
                        if stop || cancel.check().is_err() {
                            return (name, BatchStatus::NotStarted);
                        }
                        if target.identity() == source.parent.identity()
                            || target.identity() == source.identity
                        {
                            return (name, BatchStatus::ExistingTarget);
                        }
                        let report = |phase| progress.update_item(index, count, phase);
                        report(CopyProgress::Preparing);
                        let transfer = copy_operations::Transfer {
                            cancel,
                            progress,
                            report: &report,
                        };
                        let result = copy_selected_item(
                            &operations,
                            &source,
                            kind,
                            &target,
                            &path_for_worker,
                            &transfer,
                            copy_operations::ReversalScope::BatchMember,
                        );
                        stop |=
                            matches!(result, BatchStatus::Cancelled | BatchStatus::Uncertain(_));
                        (name, result)
                    });
                let report = BatchCopyReport::from_operations(&path_for_worker, "复制", results)
                    .with_transfer_destination(&target);
                Ok(MutationOutcome::BatchOperation(report))
            }),
        },
    )
}

pub(super) fn dispatch_drop_into_path(
    state: &Shared,
    status: &gtk::Label,
    target_path: PathBuf,
    items: Vec<(StashedCopy, FileKind)>,
) -> bool {
    if items.is_empty() {
        return false;
    }
    let operations = state.borrow().copy_operations.clone();
    let detail = if items.len() == 1 {
        format!(
            "{} → {}",
            crate::trash_ui::display_path(items[0].0.path.join(&items[0].0.name).as_os_str()),
            crate::trash_ui::display_path(target_path.as_os_str())
        )
    } else {
        format!(
            "{} 个项目 → {}",
            items.len(),
            crate::trash_ui::display_path(target_path.as_os_str())
        )
    };
    prepare_job(state, status, detail, move |cancel| {
        cancel.check().map_err(|_| String::from("已取消复制。"))?;
        let target = DirectoryHandle::open(&target_path)
            .map_err(|_| String::from("目标目录不可访问，未写入。"))?;
        let target = Arc::new(target);
        if items
            .iter()
            .all(|(source, _)| target.identity() == source.parent.identity())
        {
            return Err("请选择不同的目标目录。同名项目不会被覆盖。".into());
        }
        let inputs = items
            .into_iter()
            .map(|(source, kind)| TransferSource::Observed(source, kind))
            .collect();
        Ok(many_job(
            target,
            target_path,
            inputs,
            BatchMode::Transfer(SelectionIntent::Copy),
            operations,
        ))
    })
}

fn copy_into_listed_folder(
    operations: &copy_operations::Client,
    folder: &StashedCopy,
    target_path: &std::path::Path,
    source: &StashedCopy,
    kind: FileKind,
    transfer: &copy_operations::Transfer<'_>,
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
            return copy_mutation(
                copy_leaf(
                    operations,
                    source,
                    kind,
                    &target,
                    target_path,
                    transfer,
                    copy_operations::ReversalScope::Single,
                ),
                target.identity(),
                MutationOutcome::FolderDrop {
                    identity: target.identity(),
                    tree: None,
                },
            );
        }
        FileKind::Directory => {
            match copy_selected_tree(operations, source, &target, target_path, transfer) {
                Ok(receipt) => Some(receipt),
                Err(CopyOperationError::NeedsReview(detail)) => {
                    return Ok(MutationOutcome::CopyUnverified {
                        detail,
                        target: target.identity(),
                    });
                }
                Err(error) => return Err(error.message(target_path)),
            }
        }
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
            "源目录及跨挂载点移动使用的普通目标目录必须归你所有，且仅允许所有者写入。".into()
        }
        RegularMoveError::RenameDestinationNotProtected => {
            "目标目录必须归你所有，且不能向所有用户开放写入。".into()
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

/// The durable gate protects the initial move. Regular cross-mount moves also
/// record typed recovery evidence before publication and source retirement.
fn move_selected_item(
    operations: &copy_operations::Client,
    source: &StashedCopy,
    kind: FileKind,
    target: &DirectoryHandle,
    target_path: &Path,
    transfer: &copy_operations::Transfer<'_>,
    scope: ReversalScope,
) -> BatchStatus {
    let (source_parent, destination_parent) = match (|| {
        let source_parent = jwm_file_ops::canonical_journal_parent(&source.parent)?;
        let destination_parent = jwm_file_ops::canonical_journal_parent(target)?;
        Ok::<_, std::io::Error>((source_parent, destination_parent))
    })() {
        Ok(paths) => paths,
        Err(error) => {
            return BatchStatus::Failed(format!("无法核对移动记录的目录，未移动：{error}"));
        }
    };
    let intent = OperationIntent {
        kind: OperationKind::Move,
        sources: vec![FileReference {
            path: source_parent.join(&source.name),
            identity: source.identity,
        }],
        destination: Some(OperationDestination {
            directory: FileReference {
                path: destination_parent.clone(),
                identity: target.identity(),
            },
            name: Some(source.name.clone()),
        }),
    };
    let canonical_source = StashedCopy {
        parent: source.parent.clone(),
        path: source_parent,
        name: source.name.clone(),
        identity: source.identity,
    };
    let _ = target_path;
    let journaled = operations.run_mutation_reversible(
        intent,
        "move requires verified destination before source retirement",
        scope,
        |checkpoint| {
            let reversal = RefCell::new(None);
            let move_checkpoint = |phase| {
                record_move_checkpoint(phase, checkpoint, |proof| {
                    reversal.replace(Some(proof));
                    Ok(())
                })
            };
            let value = execute_move_selected_item(
                &canonical_source,
                kind,
                target,
                &destination_parent,
                transfer.cancel,
                transfer.report,
                &move_checkpoint,
            );
            let effect = match &value {
                BatchStatus::Published
                | BatchStatus::PublishedWithStaging(_)
                | BatchStatus::PublishedMove { .. } => MutationEffect::Completed,
                BatchStatus::Cancelled => {
                    MutationEffect::Cancelled(transfer.progress.cancellation_origin())
                }
                BatchStatus::Uncertain(_) => MutationEffect::NeedsReview,
                _ => MutationEffect::Unchanged,
            };
            let detail = match &value {
                BatchStatus::Uncertain(detail) | BatchStatus::Failed(detail) => detail.clone(),
                BatchStatus::PublishedWithStaging(path)
                | BatchStatus::PublishedMove {
                    staging_remains: Some(path),
                    ..
                } => staging_notice(path),
                _ => String::new(),
            };
            let output = match &value {
                BatchStatus::PublishedMove { entry, .. } => Some(jwm_file_ops::NamespaceOutput {
                    name: entry.name.clone(),
                    identity: entry.identity,
                }),
                _ => None,
            };
            let reversal = if effect == MutationEffect::Completed {
                reversal.into_inner()
            } else {
                None
            };
            (
                MutationExecution {
                    value,
                    effect,
                    detail,
                },
                output,
                reversal,
            )
        },
    );
    match journaled {
        Ok(result) => {
            if let Some(error) = result.record_error {
                return BatchStatus::Uncertain(format!(
                    "移动操作 #{} 的最终记录未确认（{error}）。{} 请核对源和目标，不要直接重试。",
                    result.id.0, result.execution.detail,
                ));
            }
            if kind == FileKind::Regular
                && matches!(&result.execution.value, BatchStatus::PublishedMove { staging_remains: None, entry } if entry.identity == source.identity)
            {
                operations.retarget_knowledge(result.id);
            }
            match result.execution.value {
                BatchStatus::Uncertain(detail) => {
                    BatchStatus::Uncertain(format!("操作 #{}：{detail}", result.id.0))
                }
                value => value,
            }
        }
        Err(error) => BatchStatus::Failed(format!("无法保存可靠的移动记录，未移动：{error}")),
    }
}

fn execute_move_selected_item(
    source: &StashedCopy,
    kind: FileKind,
    target: &DirectoryHandle,
    target_path: &Path,
    cancel: &Cancellation,
    progress: &dyn Fn(CopyProgress),
    checkpoint: &dyn Fn(MoveCheckpoint) -> std::io::Result<()>,
) -> BatchStatus {
    #[cfg(test)]
    let _test_gate = MOVE_TEST_GATE.lock().unwrap();
    let stage_observed = Cell::new(false);
    let destination_confirmed = Cell::new(false);
    let resumable_checkpoint = |phase| {
        if matches!(
            &phase,
            MoveCheckpoint::RegularStaging { .. }
                | MoveCheckpoint::TreeStaging { .. }
                | MoveCheckpoint::SymlinkStaging(_)
        ) {
            stage_observed.set(true);
        }
        let synced = matches!(
            &phase,
            MoveCheckpoint::RegularDestinationSynced { .. }
                | MoveCheckpoint::TreeDestinationSynced { .. }
                | MoveCheckpoint::SymlinkDestinationSynced { .. }
        );
        checkpoint(phase)?;
        if synced {
            destination_confirmed.set(true);
        }
        Ok(())
    };
    let result = match kind {
        FileKind::Regular => move_regular_across_mounts_resumable_with_receipt(
            source.as_move_source(),
            target,
            target_path,
            cancel,
            progress,
            &resumable_checkpoint,
        ),
        FileKind::Symlink => move_symlink_across_mounts_resumable_with_receipt(
            source.as_move_source(),
            target,
            target_path,
            cancel,
            progress,
            &resumable_checkpoint,
        ),
        FileKind::Directory => move_folder_across_mounts_resumable_with_receipt(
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
            &resumable_checkpoint,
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
                "目标副本已发布，源移除的持久化未确认（{reason}）。请核对源位置 {} 和目标副本 {} 后再继续操作。",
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
                    source: location,
                    reason,
                    destination_staging_remains,
                },
            ..
        }) => {
            if stage_observed.get() && !destination_confirmed.get() {
                let original = source.path.join(&source.name);
                let destination = target_path.join(&source.name);
                BatchStatus::Uncertain(format!(
                    "目标发布结果待核对（{reason}）。请检查源位置 {} 和目标 {}。",
                    crate::trash_ui::display_path(original.as_os_str()),
                    crate::trash_ui::display_path(destination.as_os_str()),
                ))
            } else {
                BatchStatus::Uncertain(retained_move_notice(
                    location,
                    &reason,
                    destination_staging_remains.as_deref(),
                ))
            }
        }
        Err(
            MoveAcrossError::Copy(CopyError::DestinationExists)
            | MoveAcrossError::Regular(RegularMoveError::DestinationExists),
        ) if kind == FileKind::Symlink && stage_observed.get() => BatchStatus::Uncertain(
            "目标已被其他项目占用。请从文件操作记录核对符号链接暂存。".into(),
        ),
        Err(
            MoveAcrossError::Regular(RegularMoveError::DestinationExists)
            | MoveAcrossError::Folder(FolderMoveError::Guard(RegularMoveError::DestinationExists))
            | MoveAcrossError::Copy(CopyError::DestinationExists)
            | MoveAcrossError::TreeCopy(TreeCopyError::DestinationExists),
        ) => BatchStatus::ExistingTarget,
        Err(MoveAcrossError::TreeCopy(
            TreeCopyError::Cancelled | TreeCopyError::File(CopyError::Cancelled),
        )) if stage_observed.get() => {
            BatchStatus::Uncertain("文件夹移动已暂停。请从文件操作记录核对暂存并继续。".into())
        }
        Err(
            MoveAcrossError::Regular(RegularMoveError::Cancelled)
            | MoveAcrossError::Copy(CopyError::Cancelled),
        ) if kind == FileKind::Symlink && stage_observed.get() => {
            BatchStatus::Uncertain("符号链接移动已暂停。请从文件操作记录核对暂存并继续。".into())
        }
        Err(
            MoveAcrossError::Regular(RegularMoveError::Cancelled)
            | MoveAcrossError::Folder(FolderMoveError::Guard(RegularMoveError::Cancelled))
            | MoveAcrossError::Copy(CopyError::Cancelled)
            | MoveAcrossError::TreeCopy(TreeCopyError::Cancelled)
            | MoveAcrossError::Plan(TreeCopyPlanError::Walk(ListError::Cancelled)),
        ) => BatchStatus::Cancelled,
        Err(error) => {
            let uncertain = matches!(
                &error,
                MoveAcrossError::Regular(RegularMoveError::Io(_))
                    | MoveAcrossError::Folder(FolderMoveError::Guard(RegularMoveError::Io(_)))
                    | MoveAcrossError::Copy(CopyError::Io(_))
                    | MoveAcrossError::TreeCopy(
                        TreeCopyError::Io(_)
                            | TreeCopyError::File(CopyError::Io(_))
                            | TreeCopyError::CleanupIncomplete { .. }
                    )
            ) || (stage_observed.get()
                && matches!(
                    &error,
                    MoveAcrossError::Copy(
                        CopyError::ProgressCheckpoint(_) | CopyError::PublicationCheckpoint(_)
                    ) | MoveAcrossError::TreeCopy(TreeCopyError::File(
                        CopyError::ProgressCheckpoint(_) | CopyError::PublicationCheckpoint(_)
                    ))
                ))
                || (kind == FileKind::Symlink && stage_observed.get());
            if uncertain {
                return BatchStatus::Uncertain(format!(
                    "文件系统在移动边界返回错误（{error:?}）。移动结果尚未确认，请核对源和目标，不要直接重试。"
                ));
            }
            BatchStatus::Failed(match error {
                MoveAcrossError::Checkpoint(error) => {
                    format!("移动发布前的操作记录未能保存，源和目标未移动：{error}")
                }
                MoveAcrossError::Regular(error) => move_error(error),
                MoveAcrossError::Folder(error) => folder_move_error(error),
                MoveAcrossError::Copy(error) => copy_error_message(error),
                MoveAcrossError::TreeCopy(error) => tree_error(error, target_path),
                MoveAcrossError::Plan(error) => plan_error(error),
            })
        }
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
    let operations = state.borrow().copy_operations.clone();
    if will_wait(state) {
        let detail = format!(
            "核对剪切项目 → {}",
            crate::trash_ui::display_path(path.as_os_str())
        );
        return prepare_job(state, status, detail, move |cancel| {
            let file_kind = move_kind(kind);
            let pin = pin_source(&source, file_kind, cancel)?;
            let mut job = move_job(parent, path, source, kind, operations);
            let run = job.run;
            job.run = Box::new(move |cancel, progress| {
                let _pin = pin;
                run(cancel, progress)
            });
            Ok(job)
        });
    }
    transfer_queue::submit(
        state,
        status,
        move_job(parent, path, source, kind, operations),
    )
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
    operations: Arc<copy_operations::Client>,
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
            let report = |phase| progress.update(phase);
            match move_selected_item(
                &operations,
                &source,
                kind,
                &target,
                &target_path,
                &copy_operations::Transfer {
                    cancel,
                    progress,
                    report: &report,
                },
                ReversalScope::Single,
            ) {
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
            "请选择可安全暂存的目标：你拥有且仅由你写入的目录、由你或系统管理员拥有的 sticky 目录，或你拥有且在同一挂载点有受保护上级目录的组可写目录。".into()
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

fn dispatch_tree_copy_sibling(
    state: &Shared,
    status: &gtk::Label,
    parent: Arc<DirectoryHandle>,
    path: PathBuf,
    source: StashedCopy,
) -> bool {
    let operations = state.borrow().copy_operations.clone();
    let source_root = source.path.join(&source.name);
    let detail = format!(
        "{} → {}",
        crate::trash_ui::display_path(source_root.as_os_str()),
        crate::trash_ui::display_path(path.as_os_str())
    );
    let (target, target_path) = (parent.clone(), path.clone());
    let initial_status = format!("正在复制文件夹（保留两份）：{detail}");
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
                let report = |phase| progress.update(phase);
                duplicate_mutation(
                    duplicate_item(
                        &operations,
                        &source,
                        FileKind::Directory,
                        &target,
                        &target_path,
                        &copy_operations::Transfer {
                            cancel,
                            progress,
                            report: &report,
                        },
                    ),
                    target.identity(),
                    &target_path,
                )
            }),
        },
    )
}

/// Acknowledges only a worker dispatch, not publication of a copied tree.
pub(super) fn dispatch_tree_copy(
    state: &Shared,
    status: &gtk::Label,
    parent: Arc<DirectoryHandle>,
    path: PathBuf,
    source: StashedCopy,
) -> bool {
    let operations = state.borrow().copy_operations.clone();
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
                let report = |phase| progress.update(phase);
                match copy_selected_tree(
                    &operations,
                    &source,
                    &target,
                    &target_path,
                    &copy_operations::Transfer {
                        cancel,
                        progress,
                        report: &report,
                    },
                ) {
                    Ok(receipt) => Ok(MutationOutcome::TreeCopy(receipt)),
                    Err(CopyOperationError::NeedsReview(detail)) => {
                        Ok(MutationOutcome::CopyUnverified {
                            detail,
                            target: target.identity(),
                        })
                    }
                    Err(error) => Err(error.message(&target_path)),
                }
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
    let inputs = source
        .files
        .into_iter()
        .map(|(name, identity)| {
            TransferSource::Observed(
                StashedCopy {
                    parent: source.parent.clone(),
                    path: source.path.clone(),
                    name,
                    identity,
                },
                FileKind::Regular,
            )
        })
        .collect();
    dispatch_many_with_mode(state, status, parent, path, inputs, BatchMode::PickedFiles)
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
    let canonical_parent =
        jwm_file_ops::canonical_journal_parent(&directory).unwrap_or_else(|_| parent.to_owned());
    let pin = directory
        .pin_listed_item(&canonical_parent, name, identity, kind)
        .map_err(|error| format!("源项目已变化，无法排入队列：{error}"))?;
    cancel.check().map_err(|_| "已取消读取文件列表。")?;
    Ok(TransferSource::Captured(
        StashedCopy {
            parent: Arc::new(directory),
            path: canonical_parent,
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
    operations: Arc<copy_operations::Client>,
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
        Ok(many_job(
            parent,
            path,
            sources,
            BatchMode::Transfer(intent),
            operations,
        ))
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
    operations: &copy_operations::Client,
    source: &StashedCopy,
    kind: FileKind,
    target: &DirectoryHandle,
    path: &Path,
    transfer: &copy_operations::Transfer<'_>,
    scope: copy_operations::ReversalScope,
) -> Result<jwm_file_core::CopyReceipt, CopyFailure> {
    let destination = CopyDestination {
        displayed_parent: path,
        name: &source.name,
    };
    if kind == FileKind::Symlink {
        journal_copy_publication(
            operations,
            source,
            target,
            path,
            CopyJournalRequest {
                kind,
                operation: OperationKind::CopySymlink,
                name: Some(&source.name),
            },
            transfer,
            |before_publish, _| {
                let receipt = target
                    .copy_symlink_no_replace_checkpointed_with_progress(
                        source.as_copy_source(),
                        destination,
                        transfer.cancel,
                        transfer.report,
                        before_publish,
                    )
                    .map_err(CopyOperationError::File)?;
                Ok(CopyPublication {
                    output: jwm_file_ops::NamespaceOutput {
                        name: source.name.clone(),
                        identity: receipt.identity,
                    },
                    value: receipt,
                    staging_remains: None,
                })
            },
        )
        .map_err(|error| error.leaf_failure(path))
    } else {
        operations.copy_regular(
            target,
            source.as_copy_source(),
            destination,
            transfer,
            scope,
        )
    }
}

fn copy_selected_tree(
    operations: &copy_operations::Client,
    source: &StashedCopy,
    target: &DirectoryHandle,
    path: &Path,
    transfer: &copy_operations::Transfer<'_>,
) -> Result<jwm_file_core::TreeCopyReceipt, CopyOperationError> {
    journal_copy_publication(
        operations,
        source,
        target,
        path,
        CopyJournalRequest {
            kind: FileKind::Directory,
            operation: OperationKind::CopyTree,
            name: Some(&source.name),
        },
        transfer,
        |before_publish, checkpoint| {
            let stage_seen = Cell::new(false);
            let canonical_target = jwm_file_ops::canonical_journal_parent(target)
                .unwrap_or_else(|_| path.to_path_buf());
            let outcome = with_tree_plan(source, transfer.cancel, transfer.report, |plan| {
                let result = copy_tree_resumable(
                    plan,
                    target,
                    &canonical_target,
                    &source.name,
                    transfer.cancel,
                    TreeCopyCallbacks {
                        progress: transfer.report,
                        checkpoint: &|stage| {
                            stage_seen.set(true);
                            checkpoint(jwm_file_ops::MutationCheckpoint::TreeCopyStaging(
                                stage.clone(),
                            ))
                        },
                        before_publish: &|identity| before_publish(&source.name, identity),
                        after_sync: Some(&|identity| {
                            checkpoint(jwm_file_ops::MutationCheckpoint::TreeCopySynced(identity))
                        }),
                    },
                );
                if !stage_seen.get()
                    && (matches!(&result, Err(TreeCopyError::TargetNotPrivate))
                        || matches!(&result, Err(TreeCopyError::Io(error)) if error.kind() == std::io::ErrorKind::Unsupported))
                {
                    return copy_tree_no_replace_checkpointed_with_progress(
                        plan,
                        target,
                        &canonical_target,
                        &source.name,
                        transfer.cancel,
                        transfer.report,
                        before_publish,
                    );
                }
                match result {
                    Ok(outcome) => match outcome.publication {
                        TreeCopyPublication::Synced => Ok(outcome.receipt),
                        TreeCopyPublication::PublishedUnconfirmed(error)
                        | TreeCopyPublication::PublicationUnconfirmed(error) => {
                            Err(TreeCopyError::Io(error))
                        }
                    },
                    Err(error) => Err(error),
                }
            });
            let receipt = match outcome {
                Ok(receipt) => receipt,
                Err(error) if stage_seen.get() => {
                    return Err(CopyOperationError::NeedsReview(format!(
                        "文件夹复制已停止。请从文件操作记录核对暂存和目标。{}",
                        tree_error(error, path),
                    )));
                }
                Err(error) => return Err(CopyOperationError::Folder(error)),
            };
            let staging_remains = receipt.staging_remains.as_ref().map(|name| path.join(name));
            Ok(CopyPublication {
                output: jwm_file_ops::NamespaceOutput {
                    name: source.name.clone(),
                    identity: receipt.identity,
                },
                value: receipt,
                staging_remains,
            })
        },
    )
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
    let canonical_source = jwm_file_ops::canonical_journal_parent(&source.parent)
        .unwrap_or_else(|_| source.path.clone());
    let _held_source = source
        .parent
        .open_listed_child(&canonical_source, &source.name, source.identity)
        .map_err(|_| TreeCopyError::SourceChanged)?;
    progress(CopyProgress::Preparing);
    let plan = plan_tree_copy(
        &canonical_source.join(&source.name),
        source.identity,
        cancel,
    )
    .map_err(|error| match error {
        TreeCopyPlanError::Walk(ListError::Cancelled) => TreeCopyError::Cancelled,
        error => TreeCopyError::Target(TreeCopyTargetError::Plan(error)),
    })?;
    copy(&plan)
}

fn copy_selected_item(
    operations: &copy_operations::Client,
    source: &StashedCopy,
    kind: FileKind,
    target: &DirectoryHandle,
    path: &Path,
    transfer: &copy_operations::Transfer<'_>,
    scope: copy_operations::ReversalScope,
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
        match copy_selected_tree(operations, source, target, path, transfer) {
            Ok(receipt) => published(
                receipt.identity,
                receipt.staging_remains.map(|name| path.join(name)),
            ),
            Err(CopyOperationError::Folder(TreeCopyError::DestinationExists)) => {
                BatchStatus::ExistingTarget
            }
            Err(error) if error.cancelled() => BatchStatus::Cancelled,
            Err(CopyOperationError::NeedsReview(detail)) => BatchStatus::Uncertain(detail),
            Err(error) => BatchStatus::Failed(error.message(path)),
        }
    } else {
        leaf_batch_status(
            source,
            kind,
            copy_leaf(operations, source, kind, target, path, transfer, scope),
        )
    }
}

fn leaf_batch_status(
    source: &StashedCopy,
    kind: FileKind,
    result: Result<jwm_file_core::CopyReceipt, CopyFailure>,
) -> BatchStatus {
    match result {
        Ok(receipt) => BatchStatus::PublishedCopy {
            copy: PublishedEntry {
                name: source.name.clone(),
                identity: receipt.identity,
                kind,
            },
            staging_remains: None,
        },
        Err(CopyFailure::NoPublication(CopyError::DestinationExists)) => {
            BatchStatus::ExistingTarget
        }
        Err(CopyFailure::NoPublication(CopyError::Cancelled)) => BatchStatus::Cancelled,
        Err(CopyFailure::NeedsReview(detail)) => BatchStatus::Uncertain(detail),
        Err(error) => BatchStatus::Failed(error.message()),
    }
}

#[derive(Clone, Copy)]
enum BatchMode {
    Transfer(SelectionIntent),
    PickedFiles,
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
    let operations = state.borrow().copy_operations.clone();
    if matches!(
        mode,
        BatchMode::Transfer(SelectionIntent::Cut) | BatchMode::Duplicate
    ) && will_wait(state)
    {
        let (verb, cancelled) = if matches!(mode, BatchMode::Duplicate) {
            ("待创建副本", "已取消核对待创建副本的项目。")
        } else {
            ("剪切", "已取消核对剪切项目。")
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
            Ok(many_job(parent, path, pinned, mode, operations))
        });
    }
    transfer_queue::submit(
        state,
        status,
        many_job(parent, path, inputs, mode, operations),
    )
}

fn many_job(
    parent: Arc<DirectoryHandle>,
    path: PathBuf,
    inputs: Vec<TransferSource>,
    mode: BatchMode,
    operations: Arc<copy_operations::Client>,
) -> Job {
    let (operation, verb) = match mode {
        BatchMode::Duplicate => (DUPLICATE_OPERATION, DUPLICATE_OPERATION),
        BatchMode::PickedFiles => ("批量复制", "复制"),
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
            let reversal_scope = if count == 1 {
                ReversalScope::Single
            } else {
                ReversalScope::BatchMember
            };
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
                let transfer = copy_operations::Transfer {
                    cancel,
                    progress,
                    report: &report,
                };
                let result = match mode {
                    BatchMode::Duplicate => {
                        match duplicate_item(
                            &operations,
                            &source,
                            kind,
                            &target,
                            &target_path,
                            &transfer,
                        ) {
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
                            Err(CopyOperationError::NeedsReview(detail)) => {
                                BatchStatus::Uncertain(detail)
                            }
                            Err(error) => BatchStatus::Failed(error.message(&target_path)),
                        }
                    }
                    BatchMode::Transfer(_) if source.parent.identity() == target.identity() => {
                        BatchStatus::ExistingTarget
                    }
                    BatchMode::Transfer(SelectionIntent::Cut) => move_selected_item(
                        &operations,
                        &source,
                        kind,
                        &target,
                        &target_path,
                        &transfer,
                        reversal_scope,
                    ),
                    BatchMode::Transfer(SelectionIntent::Copy) => copy_selected_item(
                        &operations,
                        &source,
                        kind,
                        &target,
                        &target_path,
                        &transfer,
                        reversal_scope,
                    ),
                    BatchMode::PickedFiles => {
                        let result = copy_leaf(
                            &operations,
                            &source,
                            kind,
                            &target,
                            &target_path,
                            &transfer,
                            copy_operations::ReversalScope::BatchMember,
                        );
                        // These files all use one parent and staging facility.
                        stop = matches!(
                            &result,
                            Err(CopyFailure::NoPublication(
                                CopyError::ParentChanged | CopyError::StagingUnavailable(_)
                            ) | CopyFailure::Unavailable(_))
                        );
                        leaf_batch_status(&source, kind, result)
                    }
                };
                stop |= matches!(result, BatchStatus::Cancelled | BatchStatus::Uncertain(_));
                (name, result)
            });
            let report = BatchCopyReport::from_operations(&target_path, verb, items)
                .with_transfer_destination(&target);
            Ok(MutationOutcome::BatchOperation(report))
        }),
    }
}

pub(super) struct Panes<'a> {
    pub(super) local: &'a gtk::Stack,
    pub(super) remote: &'a Rc<Workspace>,
    pub(super) writer: &'a Rc<Writer>,
    pub(super) downloader: &'a Rc<Downloader>,
}

pub(super) fn install(
    window: &gtk::ApplicationWindow,
    menu_button: &gtk::MenuButton,
    state: &Shared,
    buffer: &CopyBuffer,
    selection: &gtk::MultiSelection,
    status: &gtk::Label,
    Panes {
        local,
        remote,
        writer,
        downloader,
    }: Panes<'_>,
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
    files.append(Some("撤销文件操作（Ctrl+Z）"), Some("win.undo"));
    files.append(Some("重做文件操作（Ctrl+Shift+Z）"), Some("win.redo"));
    files.append(Some("撤销本窗口重命名"), Some("win.undo-rename"));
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
    transfers.append(Some("查看文件操作记录"), Some("win.operation-history"));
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
        ("copy-item-name", "复制名称（Ctrl+Alt+C）"),
        (
            "copy-terminal-arguments",
            "复制为终端参数（Ctrl+Alt+Shift+C）",
        ),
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
        let (remote, writer, downloader) = (remote.clone(), writer.clone(), downloader.clone());
        let weak_window = window.downgrade();
        action.connect_activate(move |action, _| {
            let Some(window) = weak_window.upgrade() else {
                return;
            };
            if name != "cancel-file-copy" && state.borrow().in_knowledge() {
                return;
            }
            match action.name().as_str() {
                "copy-file" if remote.location().is_some() => {
                    if remote.copy_files(&window.clipboard()) {
                        buffer.take();
                        sync_cut_visuals(&buffer);
                    }
                }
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
                "copy-item-path" if remote.location().is_some() => {
                    remote.copy_address(&window.clipboard());
                }
                "copy-item-path" => {
                    copy_path(&window, &state, &selection, &status, PathCopyFormat::Plain)
                }
                "copy-item-name" if remote.location().is_some() => {}
                "copy-item-name" => copy_name(&window, &state, &selection, &status),
                "copy-terminal-arguments" if remote.location().is_some() => {}
                "copy-terminal-arguments" => copy_path(
                    &window,
                    &state,
                    &selection,
                    &status,
                    PathCopyFormat::Terminal,
                ),
                "paste-file" => paste_files(
                    &window,
                    &state,
                    &buffer,
                    &status,
                    &remote,
                    &writer,
                    &downloader,
                ),
                "paste-as-copy" => paste(&window, &state, &buffer, &status, PasteMode::Sibling),
                "paste-with-record" => paste(&window, &state, &buffer, &status, PasteMode::Managed),
                _ => {
                    let browser = state.borrow();
                    if let Some(work) = &browser.mutation
                        && let Some(transfer) = &work.copy
                    {
                        transfer.request_cancel(jwm_file_ops::CancellationOrigin::User);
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
    tools.append(Some("空间分析…（Alt+U）"), Some("win.space-analyzer"));
    tools.append(Some("查找重复文件…（Alt+D）"), Some("win.find-duplicates"));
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
    let primary = local.downgrade();
    let remote_pane = remote.pane().downgrade();
    let buffer = buffer.clone();
    let browser = Rc::downgrade(state);
    keys.connect_key_pressed(move |_, key, _, modifiers| {
        use gtk::gdk::{Key, ModifierType};
        if browser
            .upgrade()
            .is_some_and(|browser| browser.borrow().in_knowledge())
        {
            return glib::Propagation::Proceed;
        }
        let delete = matches!(key, Key::Delete | Key::KP_Delete)
            && (modifiers - ModifierType::LOCK_MASK).is_empty();
        let copy_name_key = matches!(key, Key::c | Key::C)
            && modifiers.contains(ModifierType::CONTROL_MASK | ModifierType::ALT_MASK)
            && !modifiers.intersects(ModifierType::SHIFT_MASK | ModifierType::SUPER_MASK);
        let terminal_arguments_key = matches!(key, Key::c | Key::C)
            && (modifiers & gtk::accelerator_get_default_mod_mask())
                == (ModifierType::CONTROL_MASK | ModifierType::ALT_MASK | ModifierType::SHIFT_MASK);
        if !delete
            && !copy_name_key
            && !terminal_arguments_key
            && (!modifiers.contains(ModifierType::CONTROL_MASK)
                || modifiers.intersects(ModifierType::ALT_MASK | ModifierType::SUPER_MASK))
        {
            return glib::Propagation::Proceed;
        }
        let shifted = modifiers.contains(ModifierType::SHIFT_MASK);
        let action = match (key, shifted) {
            (Key::Delete | Key::KP_Delete, false) if delete => "win.move-to-home-trash",
            (Key::c | Key::C, true) if terminal_arguments_key => "win.copy-terminal-arguments",
            (Key::c | Key::C, false) if copy_name_key => "win.copy-item-name",
            (Key::c | Key::C, true) => "win.copy-item-path",
            (Key::d | Key::D, true) => "win.duplicate-file",
            (Key::c, false) => "win.copy-file",
            (Key::x, false) => "win.cut-file",
            (Key::v, false) => "win.paste-file",
            (Key::v | Key::V, true) => "win.paste-as-copy",
            (Key::z | Key::Z, false) => "win.undo",
            (Key::z | Key::Z, true) => "win.redo",
            _ => return glib::Propagation::Proceed,
        };
        let Some(window) = weak_window.upgrade() else {
            return glib::Propagation::Proceed;
        };
        if crate::comparison::has_focus(&window) {
            return glib::Propagation::Proceed;
        }
        let needs_primary = delete
            || terminal_arguments_key
            || matches!(action, "win.cut-file" | "win.undo" | "win.redo")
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
                .is_some_and(|pane| pane.upcast_ref::<gtk::Widget>() == &widget)
                || remote_pane
                    .upgrade()
                    .is_some_and(|pane| pane.upcast_ref::<gtk::Widget>() == &widget);
            focused = widget.parent();
        }
        if needs_primary && !in_primary {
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
    fn generic_copy_receipts_refuse_replaced_outputs_before_recording_completion() {
        use jwm_file_ops::{EffectState, OperationId, OperationState, OperationStore};
        use std::{
            fs,
            os::unix::fs::{DirBuilderExt, symlink},
            time::{SystemTime, UNIX_EPOCH},
        };
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("jwm-copy-receipt-{}-{stamp}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let _cleanup = Cleanup(root.clone());
        let home = root.join("home");
        let source_path = root.join("source");
        let target_path = root.join("target");
        for path in [&home, &source_path, &target_path] {
            fs::DirBuilder::new().mode(0o700).create(path).unwrap();
        }
        fs::write(source_path.join("source"), b"source").unwrap();
        let metadata = fs::metadata(source_path.join("source")).unwrap();
        let source = StashedCopy {
            parent: Arc::new(DirectoryHandle::open(&source_path).unwrap()),
            path: source_path,
            name: "source".into(),
            identity: FileIdentity {
                device: metadata.dev(),
                inode: metadata.ino(),
            },
        };
        let target = DirectoryHandle::open(&target_path).unwrap();
        let operations = copy_operations::Client::for_profile(&home, None);
        let (wake, _receiver) = crate::wake::Wake::channel();
        let control = crate::transfer_progress::Transfer::new(wake, "copy fixture".into());
        let report = |phase| control.progress.update(phase);
        for (index, kind) in [FileKind::Regular, FileKind::Directory, FileKind::Symlink]
            .into_iter()
            .enumerate()
        {
            let name = OsString::from(format!("output-{index}"));
            let path = target_path.join(&name);
            let held = target_path.join(format!("held-{index}"));
            let create = |path: &Path| match kind {
                FileKind::Directory => fs::DirBuilder::new().mode(0o700).create(path).unwrap(),
                FileKind::Symlink => symlink("missing", path).unwrap(),
                _ => fs::write(path, b"sentinel").unwrap(),
            };
            let result = journal_copy_publication(
                &operations,
                &source,
                &target,
                &target_path,
                CopyJournalRequest {
                    kind,
                    operation: OperationKind::Duplicate,
                    name: None,
                },
                &copy_operations::Transfer {
                    cancel: &control.cancel,
                    progress: &control.progress,
                    report: &report,
                },
                |before_publish, _| {
                    create(&held);
                    let original = fs::symlink_metadata(&held).unwrap();
                    before_publish(
                        &name,
                        FileIdentity {
                            device: original.dev(),
                            inode: original.ino(),
                        },
                    )
                    .map_err(|error| {
                        CopyOperationError::File(CopyError::PublicationCheckpoint(error))
                    })?;
                    fs::rename(&held, &path).unwrap();
                    fs::rename(&path, &held).unwrap();
                    create(&path);
                    Ok(CopyPublication {
                        value: (),
                        output: jwm_file_ops::NamespaceOutput {
                            name: name.clone(),
                            identity: FileIdentity {
                                device: original.dev(),
                                inode: original.ino(),
                            },
                        },
                        staging_remains: None,
                    })
                },
            );
            assert!(matches!(result, Err(CopyOperationError::NeedsReview(_))));
            assert!(fs::symlink_metadata(path).is_ok());
            assert!(fs::symlink_metadata(held).is_ok());
        }
        let state_root = jwm_file_core::open_files_state_root(Some(&home), None, false).unwrap();
        let reader = OperationStore::open_existing(&state_root).unwrap().unwrap();
        let records = reader.list(OperationId(0), 10).unwrap();
        assert_eq!(records.len(), 3);
        for record in records {
            assert_eq!(record.state, OperationState::NeedsRecovery);
            assert_eq!(record.effect, EffectState::Uncertain);
            assert!(record.namespace_output.is_none());
            assert_eq!(record.mutation_progress.publication_attempts, 1);
            assert!(record.mutation_progress.publication_candidate.is_some());
            assert!(record.detail.contains("实际目标"));
        }
    }

    #[test]
    fn journaled_cross_volume_move_retains_the_exact_source_recovery_hint() {
        use jwm_file_ops::{EffectState, OperationId, OperationState, OperationStore};
        use std::{
            cell::Cell,
            ffi::OsStr,
            fs,
            os::unix::{ffi::OsStrExt, fs::DirBuilderExt},
            time::{SystemTime, UNIX_EPOCH},
        };

        struct Cleanup(PathBuf, PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
                let _ = fs::remove_dir_all(&self.1);
            }
        }
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let fixture_name = format!("jwm-journaled-move-{}-{stamp}", std::process::id());
        let root = std::env::temp_dir().join(&fixture_name);
        let target_path = Path::new("/dev/shm").join(fixture_name);
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&target_path)
            .unwrap();
        let _cleanup = Cleanup(root.clone(), target_path.clone());
        let home = root.join("home");
        let source_path = root.join("source");
        for path in [&home, &source_path] {
            fs::DirBuilder::new().mode(0o700).create(path).unwrap();
        }
        let name = OsStr::from_bytes(b"source-%\x80");
        let original = source_path.join(name);
        fs::write(&original, b"retained original").unwrap();
        let metadata = fs::symlink_metadata(&original).unwrap();
        let source = StashedCopy {
            parent: Arc::new(DirectoryHandle::open(&source_path).unwrap()),
            path: source_path.clone(),
            name: name.into(),
            identity: FileIdentity {
                device: metadata.dev(),
                inode: metadata.ino(),
            },
        };
        let target = DirectoryHandle::open(&target_path).unwrap();
        assert_ne!(source.parent.identity().device, target.identity().device);
        let operations = copy_operations::Client::for_profile(&home, None);
        let (wake, _receive) = crate::wake::Wake::channel();
        let transfer = crate::transfer_progress::Transfer::new(wake, "move fixture".into());
        let interrupted = Cell::new(false);
        let report = |phase| {
            transfer.progress.update(phase);
            if phase == CopyProgress::Retiring && !interrupted.replace(true) {
                fs::write(&original, b"new occupant").unwrap();
                transfer.request_cancel(jwm_file_ops::CancellationOrigin::User);
            }
        };
        let result = move_selected_item(
            &operations,
            &source,
            FileKind::Regular,
            &target,
            &target_path,
            &copy_operations::Transfer {
                cancel: &transfer.cancel,
                progress: &transfer.progress,
                report: &report,
            },
            ReversalScope::Single,
        );
        let BatchStatus::Uncertain(message) = result else {
            panic!("a published copy with retained source must require review");
        };
        assert!(interrupted.get());
        let retirement = fs::read_dir(&source_path)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .as_bytes()
                    .starts_with(b".jwm-files-move-")
            })
            .unwrap()
            .join("item");
        let hint = crate::trash_ui::display_path(retirement.as_os_str());
        assert!(message.contains(&hint));
        assert_eq!(fs::read(&retirement).unwrap(), b"retained original");
        assert_eq!(fs::read(&original).unwrap(), b"new occupant");
        assert_eq!(
            fs::read(target_path.join(name)).unwrap(),
            b"retained original"
        );
        let state_root = jwm_file_core::open_files_state_root(Some(&home), None, false).unwrap();
        let reader = OperationStore::open_existing(&state_root).unwrap().unwrap();
        let records = reader.list(OperationId(0), 10).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].intent.kind, OperationKind::Move);
        assert_eq!(records[0].state, OperationState::NeedsRecovery);
        assert_eq!(records[0].effect, EffectState::Uncertain);
        assert!(records[0].detail.contains(&hint));
        let phase = &records[0].mutation_progress;
        assert_eq!(phase.publication_attempts, 1);
        let candidate = phase.publication_candidate.as_ref().unwrap();
        assert_eq!(candidate.name, name);
        let published = fs::symlink_metadata(target_path.join(name)).unwrap();
        assert_eq!(
            candidate.identity,
            FileIdentity {
                device: published.dev(),
                inode: published.ino()
            }
        );
        assert_eq!(phase.move_destination_synced.as_ref(), Some(candidate));
        let saved_hold = phase.move_retirement.as_ref().unwrap();
        assert_eq!(saved_hold.path, retirement);
        assert_eq!(saved_hold.identity, source.identity);
        assert_eq!(saved_hold.path.file_name(), Some(OsStr::new("item")));
        let held = fs::symlink_metadata(&saved_hold.path).unwrap();
        assert_eq!(
            saved_hold.identity,
            FileIdentity {
                device: held.dev(),
                inode: held.ino()
            }
        );
        drop(reader);
        let reader = OperationStore::open_existing(&state_root).unwrap().unwrap();
        let reopened = reader.list(OperationId(0), 10).unwrap();
        assert_eq!(reopened[0].mutation_progress, records[0].mutation_progress);
    }

    #[test]
    fn unconfirmed_folder_drop_refreshes_the_held_child_and_keeps_the_outcome_uncertain() {
        let child = FileIdentity {
            device: 5,
            inode: 19,
        };
        let result = copy_mutation(
            Err(CopyFailure::NeedsReview("操作 #8 待核对".into())),
            child,
            MutationOutcome::FolderDrop {
                identity: child,
                tree: None,
            },
        );
        assert!(matches!(
            result,
            Ok(MutationOutcome::CopyUnverified { detail, target })
                if target == child && detail == "操作 #8 待核对"
        ));
    }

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
