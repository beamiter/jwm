mod archive_ui;
mod batch_copy_picker;
mod batch_copy_result;
#[cfg(all(test, target_os = "linux"))]
mod batch_tabs_acceptance;
#[cfg(all(test, target_os = "linux"))]
mod bench_ui;
mod breadcrumb;
mod browser_chrome;
mod browser_launch;
mod browser_toolbar;
mod checksum_ui;
mod command_palette;
mod comparison;
mod content_search_ui;
mod context_scope;
mod copy_journal_ui;
mod copy_operations;
mod copy_ui;
mod default_handler_ui;
mod device_release;
#[cfg(all(test, target_os = "linux"))]
mod device_release_acceptance;
#[cfg(all(test, target_os = "linux"))]
mod directory_usage_acceptance;
mod directory_usage_ui;
mod drop_copy_ui;
#[cfg(all(test, target_os = "linux"))]
mod duplicate_acceptance;
mod duplicate_finder_ui;
mod empty_folder;
mod file_manager_bus;
mod file_tags;
mod find_in_folder;
#[cfg(all(test, target_os = "linux"))]
mod find_selection_acceptance;
mod folder_context;
#[cfg(all(test, target_os = "linux"))]
mod folder_context_acceptance;
mod folder_terminal_handoff;
mod grid;
#[cfg(all(test, target_os = "linux"))]
mod grid_activation_acceptance;
#[cfg(all(test, target_os = "linux"))]
mod grid_row_context_acceptance;
mod grid_thumbnails;
#[cfg(all(test, target_os = "linux"))]
mod grid_tooltip_acceptance;
mod grid_tooltips;
mod gtk_bookmarks;
#[cfg(all(test, target_os = "linux"))]
mod index_native_name_acceptance;
mod index_search_ui;
mod index_worker;
mod inspector_ui;
mod knowledge_ui;
mod language;
mod listing_preview;
mod local_cancellation;
mod move_intent_ui;
mod name_form;
mod native_path;
mod navigation;
mod navigation_history;
#[cfg(all(test, target_os = "linux"))]
mod navigation_history_acceptance;
#[cfg(all(test, target_os = "linux"))]
mod navigation_shortcut_acceptance;
mod open_with;
mod operation_history;
#[cfg(all(test, target_os = "linux"))]
mod operation_shortcuts_acceptance;
mod path_completion;
#[cfg(all(test, target_os = "linux"))]
mod path_completion_acceptance;
mod path_completion_ui;
mod path_query;
mod permissions_ui;
#[cfg(all(test, target_os = "linux"))]
mod pointer_evolution_acceptance;
mod popup_list;
mod preview_race;
mod preview_ui;
mod primary_list;
mod profile_route;
mod profile_sftp;
mod properties_ui;
mod recent_content_ui;
#[cfg(all(test, target_os = "linux"))]
mod recent_tabs_acceptance;
mod recently_closed_menu;
mod remote_clipboard;
mod remote_connect_ui;
mod remote_copy;
mod remote_docker;
mod remote_download;
mod remote_download_ui;
mod remote_location;
mod remote_open;
mod remote_open_storage;
mod remote_preview_ui;
mod remote_rename;
mod remote_row_model;
mod remote_ssh;
mod remote_transfer;
mod remote_upload;
mod remote_view;
mod remote_view_cache;
mod remote_workspace;
mod remote_write_ui;
#[cfg(all(test, target_os = "linux"))]
mod rename_batch_acceptance;
mod rename_batch_ui;
mod rename_undo_ui;
#[cfg(all(test, target_os = "linux"))]
mod reveal_tab_acceptance;
mod reveal_windows;
mod row_context;
mod row_model;
mod saved_session;
mod select_pattern_ui;
mod selection;
mod selection_actions;
#[cfg(all(test, target_os = "linux"))]
mod selection_actions_acceptance;
mod selection_summary;
#[cfg(all(test, target_os = "linux"))]
mod selection_summary_acceptance;
mod session_ui;
mod shortcuts_ui;
#[cfg(all(test, target_os = "linux"))]
mod sortable_headings_acceptance;
mod space_analyzer_ui;
mod storage_tools;
mod system_transfer;
mod tab_context;
#[cfg(all(test, target_os = "linux"))]
mod tab_context_acceptance;
#[cfg(all(test, target_os = "linux"))]
mod tab_duplicate_acceptance;
mod tab_strip;
mod tab_switcher;
#[cfg(all(test, target_os = "linux"))]
mod tab_switcher_acceptance;
mod tab_switcher_data;
mod tab_transfer;
#[cfg(all(test, target_os = "linux"))]
mod tab_transfer_acceptance;
mod tabs;
mod tabs_batch_ui;
mod task_center_ui;
mod text_find;
#[cfg(all(test, target_os = "linux"))]
mod thumbnail_acceptance;
mod thumbnail_loader;
mod transfer_progress;
mod transfer_queue;
#[cfg(all(test, target_os = "linux"))]
mod transfer_queue_acceptance;
mod trash_move_ui;
#[cfg(all(test, target_os = "linux"))]
mod trash_restore_acceptance;
mod trash_ui;
mod trash_undo_ui;
#[cfg(target_os = "linux")]
mod tree;
mod type_ahead;
#[cfg(all(test, target_os = "linux"))]
mod type_ahead_acceptance;
#[cfg(all(test, target_os = "linux"))]
mod ui_evolution_acceptance;
#[cfg(all(test, target_os = "linux"))]
mod ui_upgrade_acceptance;
mod view_preferences;
#[cfg(all(test, target_os = "linux"))]
mod view_preferences_acceptance;
mod volumes;
mod wake;

use gtk::prelude::*;
use gtk::{gio, glib};
use gtk4 as gtk;
use jwm_file_core::{DirectoryChange, DirectoryHandle, FileIdentity, RenameError, RenameReceipt};
use jwm_file_core::{
    DirectoryOrder, FileEntry, FileKind, FilesViewPreferencePatch, ListOptions, LocalProvider,
    Location, ScanId, ScanWorker,
};
use navigation::{Destination, TabRevealDirectory};
use remote_location::RemoteLocation;
use rename_undo_ui::RenameUndo;
use selection::PrimarySelectionExt;
use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use tabs::{TabId, Tabs};
use wake::{SignalOnDrop, Wake};

const APP_ID: &str = "org.jwm.Files";
const WINDOW_LIMIT: usize = 8;

fn browser_title(path: &std::ffi::OsStr) -> String {
    format!("JWM Files · {}", jwm_file_core::display_native_name(path))
}

struct Browser {
    worker: ScanWorker,
    empty_folder: empty_folder::EmptyFolder,
    listing_preview: Rc<listing_preview::ListingPreview>,
    wake: Wake,
    tabs: Tabs,
    pending: Option<(ScanId, Destination)>,
    remote_pending: Option<gio::Cancellable>,
    remote_view: Rc<remote_view::RemoteView>,
    remote_opener: Rc<remote_open::Opener>,
    show_hidden: bool,
    order: DirectoryOrder,
    committed_order: DirectoryOrder,
    entries: Arc<Vec<FileEntry>>,
    folder_filter: Option<find_in_folder::FilteredView>,
    parent: Option<Arc<DirectoryHandle>>,
    selection_summary: gtk::Label,
    disk_space: gtk::Label,
    selection_epoch: Rc<Cell<u64>>,
    mutation: Option<MutationWork>,
    transfer_queue: transfer_queue::Queue,
    copy_operations: Arc<copy_operations::Client>,
    last_copy_batch: Option<Rc<batch_copy_result::BatchCopyReport>>,
    rename_undo: Option<RenameUndo>,
    trash_undo: Option<trash_undo_ui::UndoBatch>,
    activation: Option<Activation>,
    active_scan: Option<ScanId>,
    comparison_scan_epoch: u64,
    automatic_scan: Option<ScanId>,
    reload_due: Option<Rc<Cell<bool>>>,
    dialog_open: bool,
}

impl Browser {
    fn in_knowledge(&self) -> bool {
        self.tabs.active().knowledge.active
    }

    fn cancel_remote(&mut self) {
        self.remote_opener.cancel();
        if let Some(cancel) = self.remote_pending.take() {
            cancel.cancel();
            self.remote_view.set_loading(false);
        }
    }

    fn path(&self) -> &PathBuf {
        &self.tabs.active().path
    }

    fn requested_destination(&self) -> Destination {
        self.pending.as_ref().map_or_else(
            || self.current_tab_destination(),
            |(_, destination)| match destination {
                Destination::Refresh { path, .. }
                | Destination::RefreshReveal { path, .. }
                | Destination::VisitReveal { path, .. } => Destination::Visit(path.clone()),
                Destination::NewTab { .. }
                | Destination::NewTabs { .. }
                | Destination::RevealTab { .. }
                | Destination::IndexedRevealTab { .. } => self.current_tab_destination(),
                destination => destination.clone(),
            },
        )
    }

    fn current_tab_destination(&self) -> Destination {
        self.tabs.active().first_open.as_ref().map_or_else(
            || Destination::Visit(self.path().clone()),
            |directory| Destination::FirstOpen(directory.clone()),
        )
    }

    fn refresh_destination(&self) -> Option<Destination> {
        self.parent.as_ref().map(|parent| Destination::Refresh {
            path: self.path().clone(),
            parent: parent.clone(),
        })
    }

    fn refresh_reveal_destination(&self, name: OsString) -> Option<Destination> {
        self.parent
            .as_ref()
            .map(|parent| Destination::RefreshReveal {
                path: self.path().clone(),
                parent: parent.clone(),
                name,
            })
    }

    fn parent_destination(&self) -> Option<Destination> {
        let requested = self.requested_destination();
        let path = requested.path();
        let parent = path.parent()?.to_path_buf();
        if self.pending.is_none()
            && path == self.path()
            && let (Some(directory), Some(child)) = (&self.parent, path.file_name())
        {
            Some(Destination::Parent {
                path: parent,
                child: child.to_os_string(),
                identity: directory.identity(),
            })
        } else {
            Some(Destination::Visit(parent))
        }
    }

    fn full_entries(&self) -> &Arc<Vec<FileEntry>> {
        self.folder_filter
            .as_ref()
            .map_or(&self.entries, |view| &view.full)
    }

    fn selection_snapshot<'a>(
        &'a self,
        selected: &'a gtk::Bitset,
    ) -> (&'a [FileEntry], &'a gtk::Bitset) {
        if let Some(view) = &self.folder_filter
            && let Some(deferred) = &view.deferred
        {
            (&view.full, deferred)
        } else {
            (&self.entries, selected)
        }
    }

    fn view_offsets(&self) -> listing_preview::ScrollOffsets {
        self.folder_filter
            .as_ref()
            .and_then(|view| view.scroll)
            .unwrap_or_else(|| self.listing_preview.offsets())
    }

    fn remember_view(&mut self, selected: &gtk::Bitset) {
        let Some(parent) = &self.parent else {
            return;
        };
        let (entries, selected) = self.selection_snapshot(selected);
        let view = navigation::ViewState {
            parent: parent.identity(),
            selection: selection::SavedSelection::capture(entries, selected),
            offsets: self.view_offsets(),
            order: self.committed_order,
        };
        self.tabs.active_mut().navigation.remember_view(view);
    }

    fn invalidate_directory(&mut self) {
        self.empty_folder.hide();
        self.folder_filter = None;
        self.reload_due = None;
        self.parent = None;
        self.active_scan = None;
        selection_summary::hide(&self.selection_summary);
        self.disk_space.set_visible(false);
    }

    fn requested_path(&self) -> &Path {
        self.pending
            .as_ref()
            .map_or(self.path().as_path(), |(_, target)| target.path())
    }
}

type Shared = Rc<RefCell<Browser>>;

struct Activation {
    path: PathBuf,
    cancel: gio::Cancellable,
}

fn current_activation(state: &Shared, cancel: &gio::Cancellable) -> bool {
    state
        .borrow()
        .activation
        .as_ref()
        .is_some_and(|active| &active.cancel == cancel && !cancel.is_cancelled())
}

fn finish_activation(state: &Shared, cancel: &gio::Cancellable) -> bool {
    if !current_activation(state, cancel) {
        return false;
    }
    let mut browser = state.borrow_mut();
    browser.activation = None;
    browser.wake.signal();
    true
}

fn safe_document(path: &Path, content_type: Option<&str>, can_execute: bool) -> bool {
    let launcher_name = path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("desktop"));
    !launcher_name
        && content_type.is_some_and(|kind| {
            !(kind == "application/x-desktop"
                || gio::content_type_is_unknown(kind)
                || gio::content_type_is_a(kind, "application/x-executable")
                || can_execute && gio::content_type_can_be_executable(kind))
        })
}

fn activate_entry(
    state: &Shared,
    path: PathBuf,
    listed_kind: FileKind,
    address: &gtk::Entry,
    status: &gtk::Label,
) {
    let cancel = {
        let mut browser = state.borrow_mut();
        if browser.pending.is_some()
            || browser.parent.is_none()
            || browser.dialog_open
            || browser
                .activation
                .as_ref()
                .is_some_and(|active| active.path == path)
        {
            return;
        }
        if let Some(previous) = browser.activation.take() {
            previous.cancel.cancel();
        }
        let cancel = gio::Cancellable::new();
        browser.activation = Some(Activation {
            path: path.clone(),
            cancel: cancel.clone(),
        });
        cancel
    };

    status.set_text("正在检查所选项目…");
    let file = gio::File::for_path(&path);
    let (state, address, status) = (state.clone(), address.clone(), status.clone());
    let callback_cancel = cancel.clone();
    let uri = file.uri();
    file.query_info_async(
        "standard::type,standard::content-type,access::can-execute",
        gio::FileQueryInfoFlags::NONE,
        glib::Priority::DEFAULT,
        Some(&cancel),
        move |result| {
            let cancel = callback_cancel;
            if !current_activation(&state, &cancel) {
                return;
            }
            let info = match result {
                Ok(info) => info,
                Err(error) => {
                    finish_activation(&state, &cancel);
                    status.set_text(&format!("无法打开所选项目：{error}"));
                    return;
                }
            };
            match info.file_type() {
                gio::FileType::Directory
                    if matches!(listed_kind, FileKind::Directory | FileKind::Symlink) =>
                {
                    finish_activation(&state, &cancel);
                    start_scan(&state, path, &address, &status);
                }
                gio::FileType::Regular
                    if matches!(listed_kind, FileKind::Regular | FileKind::Symlink)
                        && safe_document(
                            &path,
                            info.content_type().as_deref(),
                            info.boolean("access::can-execute"),
                        ) =>
                {
                    let done_token = cancel.clone();
                    gio::AppInfo::launch_default_for_uri_async(
                        &uri,
                        None::<&gio::AppLaunchContext>,
                        Some(&cancel),
                        move |result| {
                            if finish_activation(&state, &done_token) {
                                match result {
                                    Ok(()) => status.set_text("已交给系统应用打开"),
                                    Err(error) => {
                                        status.set_text(&format!("无法打开文件：{error}"))
                                    }
                                }
                            }
                        },
                    );
                }
                _ => {
                    finish_activation(&state, &cancel);
                    status.set_text("该项目不是可打开的文档或目录。");
                }
            }
        },
    );
}

struct MutationWork {
    directory_identity: FileIdentity,
    path: PathBuf,
    operation: &'static str,
    reply: mpsc::Receiver<Result<MutationOutcome, String>>,
    copy: Option<transfer_progress::Transfer>,
}

enum MutationOutcome {
    FileOperation,
    ArchiveOutput(OsString),
    CreatedNode(OsString),
    CopyAsSibling(OsString),
    ManagedCopy(jwm_file_core::TrackedCopyReceipt),
    CopyUnverified {
        detail: String,
        target: FileIdentity,
    },
    MoveWithStaging(PathBuf),
    MoveUnverified(String),
    TrashMove {
        unverified: Option<OsString>,
        undo: Option<trash_undo_ui::UndoBatch>,
    },
    TrashBatch {
        report: batch_copy_result::BatchCopyReport,
        undo: Option<trash_undo_ui::UndoBatch>,
    },
    TrashUndo {
        report: batch_copy_result::BatchCopyReport,
        remaining: Option<trash_undo_ui::UndoBatch>,
    },
    TreeCopy(jwm_file_core::TreeCopyReceipt),
    TreeCopyAsSibling {
        name: OsString,
        receipt: jwm_file_core::TreeCopyReceipt,
    },
    FolderDrop {
        identity: FileIdentity,
        tree: Option<jwm_file_core::TreeCopyReceipt>,
    },
    BatchOperation(batch_copy_result::BatchCopyReport),
    BatchRename {
        report: batch_copy_result::BatchCopyReport,
        undo: Option<rename_undo_ui::UndoBatch>,
    },
    BatchRenameUndo {
        report: batch_copy_result::BatchCopyReport,
        remaining: Option<rename_undo_ui::UndoBatch>,
    },
    Rename {
        receipt: Option<RenameReceipt>,
        notice: Option<String>,
        operation: jwm_file_ops::OperationId,
    },
    RenameUndone {
        notice: Option<String>,
    },
}

#[derive(Clone)]
enum Mutation {
    NewFolder,
    NewFile,
    NewSymlink(OsString),
    Rename {
        source: OsString,
        identity: FileIdentity,
        kind: FileKind,
    },
}

fn format_create_error(error: jwm_file_core::MakeDirectoryError) -> String {
    match error {
        jwm_file_core::MakeDirectoryError::InvalidName => {
            "名称无效，请输入单个名称且不要包含 /。".to_string()
        }
        jwm_file_core::MakeDirectoryError::ParentChanged => {
            "当前目录已变化，未执行操作。".to_string()
        }
        jwm_file_core::MakeDirectoryError::Io(ref inner)
            if inner.kind() == std::io::ErrorKind::AlreadyExists =>
        {
            "已存在同名项目，未覆盖。".to_string()
        }
        jwm_file_core::MakeDirectoryError::Io(ref inner)
            if inner.kind() == std::io::ErrorKind::PermissionDenied =>
        {
            "没有在此目录写入的权限。".to_string()
        }
        other => other.to_string(),
    }
}

enum CreatedNodeKind<'a> {
    Directory,
    File,
    Symlink(&'a std::ffi::OsStr),
}

fn create_node(
    operations: &copy_operations::Client,
    parent: &DirectoryHandle,
    path: &Path,
    name: &std::ffi::OsStr,
    kind: CreatedNodeKind<'_>,
) -> Result<MutationOutcome, String> {
    use jwm_file_core::{MakeDirectoryError, MakeDirectoryOutcome};
    use jwm_file_ops::{
        Destination, FileReference, MutationEffect, MutationExecution, NamespaceOutput,
        OperationIntent, OperationKind, canonical_journal_parent,
    };
    let canonical = canonical_journal_parent(parent)
        .map_err(|error| format!("无法核对创建目录，未执行：{error}"))?;
    let target_path = canonical.join(name);
    let (kind_id, gate_detail) = match kind {
        CreatedNodeKind::Directory => (OperationKind::CreateDirectory, String::new()),
        CreatedNodeKind::File => (OperationKind::CreateFile, String::new()),
        CreatedNodeKind::Symlink(target) => (
            OperationKind::CreateSymlink,
            format!("请求的链接文本：{}", trash_ui::display_path(target)),
        ),
    };
    let intent = OperationIntent {
        kind: kind_id,
        sources: Vec::new(),
        destination: Some(Destination {
            directory: FileReference {
                path: canonical,
                identity: parent.identity(),
            },
            name: Some(name.to_os_string()),
        }),
    };
    let recorded = operations.run_mutation_recording(intent, &gate_detail, || {
        let created = match kind {
            CreatedNodeKind::Directory => parent
                .create_directory_synced_at(path, name)
                .map(|outcome| (outcome, None)),
            CreatedNodeKind::File => parent.create_file_recorded_at(path, name),
            CreatedNodeKind::Symlink(target) => parent
                .create_symlink_synced_at(path, name, target)
                .map(|outcome| (outcome, None)),
        };
        let (effect, detail, output) = match &created {
            Ok((MakeDirectoryOutcome::Created, identity)) => (
                MutationEffect::Completed,
                "已创建并确认目录同步。".into(),
                identity.map(|identity| NamespaceOutput {
                    name: name.to_os_string(),
                    identity,
                }),
            ),
            Ok((MakeDirectoryOutcome::CreatedSyncUnconfirmed(error), _)) => (
                MutationEffect::NeedsReview,
                format!("已创建，最终确认失败：{error}"),
                None,
            ),
            Err(error) => {
                use std::io::ErrorKind;
                let unchanged = match error {
                    MakeDirectoryError::InvalidName | MakeDirectoryError::ParentChanged => true,
                    MakeDirectoryError::Io(error) => matches!(
                        error.kind(),
                        ErrorKind::AlreadyExists
                            | ErrorKind::PermissionDenied
                            | ErrorKind::InvalidInput
                            | ErrorKind::NotFound
                            | ErrorKind::NotADirectory
                            | ErrorKind::ReadOnlyFilesystem
                    ),
                };
                (
                    if unchanged {
                        MutationEffect::Unchanged
                    } else {
                        MutationEffect::NeedsReview
                    },
                    error.to_string(),
                    None,
                )
            }
        };
        (
            MutationExecution {
                value: created,
                effect,
                detail,
            },
            output,
        )
    })?;
    if recorded.execution.effect == MutationEffect::NeedsReview
        || recorded.record_error.is_some() && recorded.execution.effect == MutationEffect::Completed
    {
        let note = recorded
            .record_error
            .map_or(recorded.execution.detail, |error| {
                format!("最终记录未确认：{error}")
            });
        return Ok(MutationOutcome::CopyUnverified {
            detail: format!(
                "操作 #{} 的创建结果需要核对。{} 目标：{}",
                recorded.id.0,
                note,
                trash_ui::display_path(target_path.as_os_str()),
            ),
            target: parent.identity(),
        });
    }
    recorded
        .execution
        .value
        .map(|_| MutationOutcome::CreatedNode(name.to_os_string()))
        .map_err(format_create_error)
}

fn format_rename_error(error: RenameError) -> String {
    match error {
        RenameError::InvalidName => "名称无效，请输入单个名称且不要包含 /。".to_string(),
        RenameError::ParentChanged | RenameError::SourceChanged => {
            "原目录或所选项目已变化，未执行重命名。".to_string()
        }
        RenameError::Io(ref inner) if inner.kind() == std::io::ErrorKind::AlreadyExists => {
            "目标名称已被占用，未覆盖。".to_string()
        }
        RenameError::Io(ref inner) if inner.kind() == std::io::ErrorKind::PermissionDenied => {
            "没有在此目录重命名的权限。".to_string()
        }
        other => other.to_string(),
    }
}

fn rename_selection_end(name: &str, kind: FileKind) -> i32 {
    if kind == FileKind::Directory {
        return -1;
    }
    let lower = name.to_ascii_lowercase();
    for suffix in [".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst"] {
        if let Some(stem) = lower.strip_suffix(suffix)
            && !stem.is_empty()
            && stem != "."
        {
            return name[..stem.len()].chars().count() as i32;
        }
    }
    if let Some(dot) = name.rfind('.')
        && dot > 0
        && dot + 1 < name.len()
    {
        return name[..dot].chars().count() as i32;
    }
    -1
}

impl Mutation {
    fn operation(&self) -> &'static str {
        match self {
            Self::NewFolder => "创建文件夹",
            Self::NewFile => "创建文件",
            Self::NewSymlink(_) => "创建符号链接",
            Self::Rename { .. } => "重命名",
        }
    }

    fn title(&self) -> &'static str {
        match self {
            Self::NewFolder => "JWM Files · New Folder",
            Self::NewFile => "JWM Files · New File",
            Self::NewSymlink(_) => "JWM Files · New Symlink",
            Self::Rename { .. } => "JWM Files · Rename",
        }
    }

    fn placeholder(&self) -> &'static str {
        match self {
            Self::NewFolder => "输入新文件夹名称",
            Self::NewFile => "输入新文件名称（例如 notes.txt）",
            Self::NewSymlink(_) => "输入新符号链接名称",
            Self::Rename { .. } => "输入新名称",
        }
    }

    fn apply(
        &self,
        operations: &copy_operations::Client,
        parent: &DirectoryHandle,
        path: &Path,
        name: &std::ffi::OsStr,
    ) -> Result<MutationOutcome, String> {
        match self {
            Self::NewFolder => {
                create_node(operations, parent, path, name, CreatedNodeKind::Directory)
            }
            Self::NewFile => create_node(operations, parent, path, name, CreatedNodeKind::File),
            Self::NewSymlink(target) => create_node(
                operations,
                parent,
                path,
                name,
                CreatedNodeKind::Symlink(target),
            ),
            Self::Rename {
                source,
                identity,
                kind,
            } => {
                let intent = rename_undo_ui::intent_for(parent, source, *identity, name)?;
                let execution = rename_undo_ui::journal_forward(
                    operations,
                    parent,
                    intent,
                    copy_operations::ReversalScope::Single,
                    || parent.rename_child_recorded(path, source, *identity, name),
                    |receipt| {
                        if receipt.is_some() {
                            jwm_file_ops::MutationEffect::Completed
                        } else {
                            jwm_file_ops::MutationEffect::NeedsReview
                        }
                    },
                    |receipt| {
                        receipt.as_ref().and_then(|receipt| {
                            rename_undo_ui::forward_observation(parent, receipt)
                        })
                    },
                )?;
                match execution.result {
                    Ok(receipt) => {
                        if *kind == FileKind::Regular
                            && receipt.is_some()
                            && execution.notice.is_none()
                        {
                            operations.retarget_knowledge(execution.id);
                        }
                        Ok(MutationOutcome::Rename {
                            receipt,
                            notice: execution.notice,
                            operation: execution.id,
                        })
                    }
                    Err(error) => {
                        let mut message = format_rename_error(error);
                        if let Some(notice) = execution.notice {
                            message.push(' ');
                            message.push_str(&notice);
                        }
                        Err(message)
                    }
                }
            }
        }
    }
}

fn start_undo_rename(state: &Shared, status: &gtk::Label) {
    let mut browser = state.borrow_mut();
    if browser.mutation.is_some() || browser.dialog_open {
        status.set_text("有文件操作正在进行，请稍候。");
        return;
    }
    let Some(RenameUndo::Single {
        directory,
        operation: root,
        ..
    }) = browser.rename_undo.clone()
    else {
        status.set_text("没有可撤销的重命名。");
        return;
    };
    let Some(parent) = browser.parent.clone().filter(|_| browser.pending.is_none()) else {
        status.set_text("请等目录加载完成再撤销。");
        return;
    };
    if parent.identity() != directory {
        status.set_text("请回到执行重命名的目录再撤销。");
        return;
    }

    let path = browser.path().clone();
    let operations = browser.copy_operations.clone();
    let wake = browser.wake.clone();
    let (send, reply) = mpsc::sync_channel(1);
    let operation = "撤销重命名";
    match thread::Builder::new()
        .name("jwm-file-undo-rename".into())
        .spawn(move || {
            let _notify = SignalOnDrop(wake);
            let result = (|| {
                use jwm_file_ops::{ReversalApplied, ReversalDirection};
                let Some(plan) = operations
                    .prepare_reversal(root)?
                    .filter(|plan| plan.direction() == ReversalDirection::Undo)
                else {
                    return Err("没有可撤销的重命名。".to_owned());
                };
                let notice = match operations.apply_reversal(plan)? {
                    ReversalApplied::Undone => None,
                    ReversalApplied::NeedsReview(detail) => {
                        Some(format!("撤销重命名的结果需要核对。{detail}"))
                    }
                    ReversalApplied::Redone => unreachable!("an Undo plan cannot apply Redo"),
                };
                Ok(MutationOutcome::RenameUndone { notice })
            })();
            let _ = send.send(result);
        }) {
        Ok(_) => {
            browser.mutation = Some(MutationWork {
                directory_identity: parent.identity(),
                path,
                operation,
                reply,
                copy: None,
            });
            status.set_text("正在撤销重命名…");
        }
        Err(error) => status.set_text(&format!("无法启动{operation}：{error}")),
    }
}

fn show_name_dialog(
    window: &gtk::ApplicationWindow,
    state: &Shared,
    status: &gtk::Label,
    mutation: Mutation,
) {
    let (path, parent, existing_names, show_hidden) = {
        let mut browser = state.borrow_mut();
        if browser.mutation.is_some() || browser.dialog_open {
            status.set_text("正在处理文件，请稍候。");
            return;
        }
        let Some(parent) = browser.parent.clone().filter(|_| browser.pending.is_none()) else {
            status.set_text("请先打开一个可读目录。");
            return;
        };
        if let Some(activation) = browser.activation.take() {
            activation.cancel.cancel();
        }
        browser.dialog_open = true;
        let existing: std::collections::HashSet<OsString> = browser
            .full_entries()
            .iter()
            .map(|entry| entry.name.clone())
            .collect();
        (
            browser.path().clone(),
            parent,
            existing,
            browser.show_hidden,
        )
    };
    let form = name_form::NameForm::new(window, &mutation, &path, existing_names, show_hidden);
    let (state, status) = (state.clone(), status.clone());
    form.present(mutation, move |result| {
        {
            let mut browser = state.borrow_mut();
            browser.dialog_open = false;
            browser.wake.signal();
        }
        let Some((mutation, value)) = result else {
            return;
        };
        let mut browser = state.borrow_mut();
        if browser.mutation.is_some()
            || browser.pending.is_some()
            || browser.path() != &path
            || browser
                .parent
                .as_ref()
                .is_none_or(|current| !Arc::ptr_eq(current, &parent))
        {
            status.set_text("目录已变化，未执行文件操作。");
            return;
        }
        let (send, reply) = mpsc::sync_channel(1);
        let target = parent.clone();
        let original_path = path.clone();
        let operation = mutation.operation();
        let operations = browser.copy_operations.clone();
        let wake = browser.wake.clone();
        match thread::Builder::new()
            .name("jwm-file-mutation".into())
            .spawn(move || {
                let _notify = SignalOnDrop(wake);
                let send = send;
                let _ = send.send(mutation.apply(&operations, &target, &original_path, &value));
            }) {
            Ok(_) => {
                browser.mutation = Some(MutationWork {
                    directory_identity: parent.identity(),
                    path: path.clone(),
                    operation,
                    reply,
                    copy: None,
                });
                status.set_text(&format!("正在{operation}…"));
            }
            Err(error) => status.set_text(&format!("无法启动{operation}：{error}")),
        }
    });
}

fn start_scan(state: &Shared, path: PathBuf, address: &gtk::Entry, status: &gtk::Label) {
    request_scan(state, Destination::Visit(path), address, status);
}

fn request_scan(state: &Shared, target: Destination, address: &gtk::Entry, status: &gtk::Label) {
    request_scan_with_observation(state, target, address, status, None);
}

fn submit_directory(
    worker: &ScanWorker,
    path: &Path,
    show_hidden: bool,
    order: DirectoryOrder,
    observed: Option<IndexedReveal>,
) -> ScanId {
    let options = ListOptions { show_hidden };
    match observed {
        Some(observed) => worker.submit_indexed_ordered(observed, options, order),
        None => worker.submit_ordered(Location::Local(path.to_path_buf()), options, order),
    }
}

fn request_scan_with_observation(
    state: &Shared,
    target: Destination,
    address: &gtk::Entry,
    status: &gtk::Label,
    observed: Option<IndexedReveal>,
) {
    request_directory_scan(state, target, address, status, observed, false);
}

// A same-directory refresh can arrive between Ctrl+L and Return. The
// visible entry belongs to the editor, including its caret and selection.
fn preserve_location_edit(target: &Destination, address: &gtk::Entry) -> bool {
    matches!(
        target,
        Destination::Refresh { .. } | Destination::RefreshReveal { .. }
    ) && address.is_mapped()
}

fn request_directory_scan(
    state: &Shared,
    target: Destination,
    address: &gtk::Entry,
    status: &gtk::Label,
    observed: Option<IndexedReveal>,
    preserve_selection: bool,
) -> bool {
    let guarded = {
        let browser = state.borrow();
        let initial = browser.tabs.active().first_open.as_ref();
        if let Destination::Visit(path) = &target {
            initial
                .filter(|directory| directory.path() == path)
                .cloned()
        } else {
            None
        }
    };
    let target = guarded.map_or(target, Destination::FirstOpen);
    let path = target.path().to_path_buf();
    if path.as_os_str().is_empty() {
        return false;
    }
    let new_tab = matches!(
        &target,
        Destination::NewTab { .. } | Destination::NewTabs { .. }
    );
    let tab_reveal = matches!(
        &target,
        Destination::RevealTab { .. } | Destination::IndexedRevealTab { .. }
    );
    if device_release::is_preparing(&path) {
        status.set_text(device_release::PREPARING);
        if let Some(feedback) = target.location_feedback() {
            feedback(Err(device_release::PREPARING));
        }
        return false;
    }
    let editing = preserve_location_edit(&target, address);
    let (preview, summary) = {
        let mut browser = state.borrow_mut();
        browser.cancel_remote();
        let options = ListOptions {
            show_hidden: browser.show_hidden || target.includes_hidden_outputs(),
        };
        let id =
            match &target {
                Destination::Observed(directory)
                | Destination::ObservedOutputs { directory, .. } => browser
                    .worker
                    .submit_observed_ordered(directory.clone(), options, browser.order),
                Destination::RevealTab { directory, .. } => match directory {
                    TabRevealDirectory::Visited(directory) => browser
                        .worker
                        .submit_observed_ordered(directory.clone(), options, browser.order),
                    TabRevealDirectory::Deferred(directory) => {
                        browser.worker.submit_observed_listed_ordered(
                            directory.clone(),
                            Vec::new(),
                            options,
                            browser.order,
                        )
                    }
                },
                Destination::Refresh { parent, .. } | Destination::RefreshReveal { parent, .. } => {
                    browser.worker.submit_refresh_ordered(
                        path.clone(),
                        parent.clone(),
                        options,
                        browser.order,
                    )
                }
                Destination::NewTab { directory, .. } => browser
                    .worker
                    .submit_listed_directory_ordered(directory.clone(), options, browser.order),
                Destination::NewTabs {
                    first, following, ..
                } => browser.worker.submit_observed_listed_ordered(
                    first.clone(),
                    following.clone(),
                    options,
                    browser.order,
                ),
                Destination::FirstOpen(directory) => browser.worker.submit_observed_listed_ordered(
                    directory.clone(),
                    Vec::new(),
                    options,
                    browser.order,
                ),
                Destination::IndexedRevealTab { .. } => submit_directory(
                    &browser.worker,
                    &path,
                    options.show_hidden,
                    browser.order,
                    observed,
                ),
                _ => submit_directory(
                    &browser.worker,
                    &path,
                    browser.show_hidden,
                    browser.order,
                    observed,
                ),
            };
        if let Some(activation) = browser.activation.take() {
            activation.cancel.cancel();
        }
        browser.comparison_scan_epoch = browser.comparison_scan_epoch.wrapping_add(1);
        browser.empty_folder.hide();
        browser.pending = Some((id, target));
        browser.automatic_scan = preserve_selection.then_some(id);
        (
            browser.listing_preview.clone(),
            browser.selection_summary.clone(),
        )
    };
    selection_summary::hide(&summary);
    preview.restore();
    if tab_reveal {
        status.set_text("正在核对要定位的文件…");
    } else if new_tab {
        status.set_text("正在核对新标签页的文件夹…");
    } else {
        if !editing {
            address.set_text(&native_path::path_text(&path).0);
        }
        status.set_text("正在读取目录…");
    }
    true
}

fn place_locations(
    home: &Path,
    special: &[(glib::UserDirectory, Option<PathBuf>)],
) -> Vec<(&'static str, PathBuf)> {
    let mut locations = vec![("主目录", home.to_path_buf())];
    for (kind, path) in special {
        let label = match kind {
            glib::UserDirectory::Desktop => "桌面",
            glib::UserDirectory::Documents => "文档",
            glib::UserDirectory::Downloads => "下载",
            glib::UserDirectory::Pictures => "图片",
            glib::UserDirectory::Music => "音乐",
            glib::UserDirectory::Videos => "视频",
            _ => continue,
        };
        if let Some(path) = path
            .as_ref()
            .filter(|path| path.is_absolute() && path != &home)
            && path != Path::new("/")
            && !locations.iter().any(|(_, existing)| existing == path)
        {
            locations.push((label, path.clone()));
        }
    }
    if home != Path::new("/") {
        locations.push(("根目录", PathBuf::from("/")));
    }
    locations
}

fn primary_has_focus(window: &gtk::ApplicationWindow, views: &gtk::Stack) -> bool {
    gtk::prelude::GtkWindowExt::focus(window).is_some_and(|focus| {
        focus == *views.upcast_ref::<gtk::Widget>() || focus.is_ancestor(views)
    })
}

fn focus_current_view(views: &glib::WeakRef<gtk::Stack>) {
    if let Some(views) = views.upgrade()
        && !primary_list::active_view(&views).is_some_and(|content| content.grab_focus())
    {
        // An empty list or grid may have no row to focus. Keep keyboard
        // focus in the primary pane so Paste still targets this directory.
        views.grab_focus();
    }
}

fn browser_window_count(app: &gtk::Application) -> usize {
    app.windows()
        .iter()
        .filter(|window| window.is::<gtk::ApplicationWindow>())
        .count()
}

fn open_window(
    app: &gtk::Application,
    initial: &Path,
    home: &Path,
    special: &[(glib::UserDirectory, Option<PathBuf>)],
    copy_buffer: &copy_ui::CopyBuffer,
) {
    open_window_with_reveal(app, initial, home, special, copy_buffer, None);
}

fn open_window_for_anchor(
    app: &gtk::Application,
    home: &Path,
    special: &[(glib::UserDirectory, Option<PathBuf>)],
    copy_buffer: &copy_ui::CopyBuffer,
    id: String,
) {
    let mut tabs = Tabs::new(home.to_path_buf());
    tabs.active_mut().knowledge = knowledge_ui::TabState::for_excerpt(id);
    open_window_with_tabs(app, tabs, home, special, copy_buffer, None);
}

type RevealCallback = Box<dyn FnOnce(Result<(), &'static str>)>;
enum RevealPlacement {
    Current,
    Existing(TabId, TabRevealDirectory, String),
    IndexedNew(PathBuf),
}

struct RevealRequest {
    names: Vec<OsString>,
    indexed: Option<IndexedReveal>,
    complete: Option<RevealCallback>,
    expires: Option<Instant>,
    expected_selection: Option<gtk::Bitset>,
}

type IndexedReveal = jwm_file_core::IndexedLocation;

impl RevealRequest {
    fn includes_hidden(&self) -> bool {
        self.names
            .iter()
            .any(|name| name.as_encoded_bytes().first() == Some(&b'.'))
            || self.indexed.as_ref().is_some_and(|item| {
                item.relative.components().any(|component| {
                    matches!(component, std::path::Component::Normal(name)
                        if name.as_encoded_bytes().first() == Some(&b'.'))
                })
            })
    }

    fn expired(&self) -> bool {
        self.expires
            .is_some_and(|expires| Instant::now() >= expires)
    }

    fn tracked(mut self, in_flight: &Rc<Cell<usize>>) -> Self {
        in_flight.set(in_flight.get() + 1);
        let prior = self.complete.take();
        let in_flight = in_flight.clone();
        self.complete = Some(Box::new(move |result| {
            in_flight.set(in_flight.get() - 1);
            if let Some(prior) = prior {
                prior(result);
            }
        }));
        self
    }

    fn reply(mut self, result: Result<(), &'static str>) {
        if let Some(complete) = self.complete.take() {
            complete(result);
        }
    }
}

impl Drop for RevealRequest {
    fn drop(&mut self) {
        if let Some(complete) = self.complete.take() {
            complete(Err("The reveal was cancelled before selection"));
        }
    }
}

#[derive(Default)]
struct RevealWidget {
    position: Cell<Option<u32>>,
    item: glib::WeakRef<gtk::ListItem>,
    grid_item: glib::WeakRef<gtk::ListItem>,
}

fn visible_in_file_view(label: &gtk::Widget, view: &impl IsA<gtk::Widget>) -> bool {
    label.is_mapped()
        && view.height() > 0
        && label.compute_bounds(view).is_some_and(|bounds| {
            bounds.height() > 0.0
                && bounds.y() >= 0.0
                && bounds.y() + bounds.height() <= view.height() as f32
        })
}

fn open_window_with_reveal(
    app: &gtk::Application,
    initial: &Path,
    home: &Path,
    special: &[(glib::UserDirectory, Option<PathBuf>)],
    copy_buffer: &copy_ui::CopyBuffer,
    reveal: Option<RevealRequest>,
) {
    open_window_with_tabs(
        app,
        Tabs::new(initial.into()),
        home,
        special,
        copy_buffer,
        reveal,
    );
}

fn open_window_with_tabs(
    app: &gtk::Application,
    initial_tabs: Tabs,
    home: &Path,
    special: &[(glib::UserDirectory, Option<PathBuf>)],
    copy_buffer: &copy_ui::CopyBuffer,
    reveal: Option<RevealRequest>,
) {
    open_window_for_tabs(app, initial_tabs, home, special, copy_buffer, reveal, None);
}

fn open_window_for_tabs(
    app: &gtk::Application,
    mut initial_tabs: Tabs,
    home: &Path,
    special: &[(glib::UserDirectory, Option<PathBuf>)],
    copy_buffer: &copy_ui::CopyBuffer,
    reveal: Option<RevealRequest>,
    mut transfer: Option<tab_transfer::Transfer>,
) {
    let mut reveal = reveal;
    if device_release::is_preparing(&initial_tabs.active().path) {
        if let Some(transfer) = transfer.take() {
            transfer.finish(Err(device_release::PREPARING));
            return;
        }
        initial_tabs.active_mut().path = if device_release::is_preparing(home) {
            PathBuf::from("/")
        } else {
            home.to_path_buf()
        };
        reveal = None;
    }
    let initial = initial_tabs.active().path.clone();
    let initial_remote = initial_tabs.active().remote.is_some();
    let initial_show_hidden = transfer.as_ref().map_or_else(
        || reveal.as_ref().is_some_and(RevealRequest::includes_hidden),
        |transfer| transfer.show_hidden,
    );
    let initial_view = transfer
        .as_ref()
        .map_or_else(view_preferences::current, |transfer| transfer.view);
    let initial_icons = initial_view.icons && reveal.is_none();
    let initial_destination = if let Some(directory) = &initial_tabs.active().first_open {
        Destination::FirstOpen(directory.clone())
    } else if let Some(parent) = transfer
        .as_mut()
        .and_then(|transfer| transfer.parent.take())
    {
        Destination::Refresh {
            path: initial.clone(),
            parent,
        }
    } else if transfer.is_some()
        && let Some(directory) = &initial_tabs.active().observed_directory
    {
        // A background tab has already released its directory handle. Reopen
        // its saved observation, including birth time on filesystems with it.
        Destination::Observed(directory.clone())
    } else {
        Destination::Visit(initial.clone())
    };
    // Build the GTK window and enumerate its initial directory concurrently.
    // The bounded mailbox keeps the latest result until the UI pump attaches.
    let (wake, mut notifications) = Wake::channel();
    let scan_wake = wake.clone();
    let scanner =
        ScanWorker::start_progressive_notifying(LocalProvider, move || scan_wake.signal());
    let initial_worker = scanner.map(|worker| {
        let options = ListOptions {
            show_hidden: initial_show_hidden,
        };
        let id = (!initial_remote).then(|| match &initial_destination {
            Destination::FirstOpen(directory) => worker.submit_observed_listed_ordered(
                directory.clone(),
                Vec::new(),
                options,
                initial_view.order,
            ),
            Destination::Refresh { path, parent } => worker.submit_refresh_ordered(
                path.clone(),
                parent.clone(),
                options,
                initial_view.order,
            ),
            Destination::Observed(directory) => {
                worker.submit_observed_ordered(directory.clone(), options, initial_view.order)
            }
            _ => submit_directory(
                &worker,
                &initial,
                initial_show_hidden,
                initial_view.order,
                reveal.as_ref().and_then(|request| request.indexed.clone()),
            ),
        });
        (worker, id)
    });
    let window = gtk::ApplicationWindow::builder()
        .application(app)
        .title("JWM Files")
        .default_width(1120)
        .default_height(720)
        .build();
    browser_chrome::style(&window);
    browser_chrome::install_appearance_actions(&window);
    let layout = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let browser_toolbar::Toolbar {
        container: header,
        location_bar,
        address,
        history,
        task_center: task_center_button,
        file_actions,
        hidden,
        view_toggle,
        zoom_reset,
    } = browser_toolbar::Toolbar::new(initial_show_hidden, initial_icons);
    window.add_action(&gio::PropertyAction::new("show-hidden", &hidden, "active"));
    app.set_accels_for_action("win.show-hidden", &["<Control>h"]);
    layout.append(&header);
    let tabs = Rc::new(tab_strip::TabStrip::new());
    tabs.container.set_widget_name("jwm-files-tab-bar");
    layout.append(&tabs.container);
    let find_bar = gtk::Revealer::new();
    layout.append(&find_bar);
    let drop_strip = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let drag_selected = gtk::Label::new(Some(drop_copy_ui::SOURCE));
    let drop_here = gtk::Label::new(Some(drop_copy_ui::TARGET));
    drag_selected.set_tooltip_text(Some("可直接拖动图标或文件名，复制到文件夹或其他窗口"));
    drop_here.set_tooltip_text(Some("只复制到当前目录，不移动或覆盖原文件"));
    for label in [&drag_selected, &drop_here] {
        label.add_css_class("jwm-drop-handle");
        label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        drop_strip.append(label);
    }

    let locations = Rc::new(place_locations(home, special));
    let places = browser_chrome::places(&locations);
    let model = row_model::FileRowModel::new();
    let selection = gtk::MultiSelection::new(Some(model.clone()));
    let selection_epoch = Rc::new(Cell::new(0u64));
    selection.connect_selected_notify({
        let epoch = selection_epoch.clone();
        move |_| epoch.set(epoch.get().wrapping_add(1))
    });
    selection.connect_selection_changed({
        let epoch = selection_epoch.clone();
        move |selection, start, length| {
            preview_race::record(preview_race::Event::Selection, || {
                let count = selection.n_items();
                let mask = (0..count.min(6)).fold(0, |mask, row| {
                    mask | (u64::from(selection.is_selected(row)) << row)
                });
                [epoch.get(), start.into(), length.into(), mask, count.into()]
            });
        }
    });
    // A reveal can outlive the first map tick. Track only its target's
    // realized list item so an action submission is never mistaken for visibility.
    let reveal_widget = Rc::new(RevealWidget::default());
    let row_drag_view = Rc::new(RefCell::new(std::rc::Weak::new()));
    let row_drag_enabled = drop_copy_ui::available();
    let folder_drop_rows = Rc::new(drop_copy_ui::FolderRowTargets::default());
    let compact_factory = primary_list::factory(
        &model,
        &reveal_widget,
        &row_drag_view,
        &folder_drop_rows,
        false,
    );
    let detailed_factory = primary_list::factory(
        &model,
        &reveal_widget,
        &row_drag_view,
        &folder_drop_rows,
        true,
    );
    let list = gtk::ListView::new(
        Some(selection.clone()),
        Some(if initial_view.details {
            detailed_factory.clone()
        } else {
            compact_factory.clone()
        }),
    );
    list.set_widget_name("jwm-files-list");
    list.set_enable_rubberband(true);
    let grid_rows = Rc::new(drop_copy_ui::FolderRowTargets::default());
    let (grid, grid_zoom, initialize_grid) = grid::new(
        &window,
        &selection,
        &model,
        reveal_widget.clone(),
        row_drag_view.clone(),
        grid_rows.clone(),
    );
    let initialize_grid = Rc::new(initialize_grid);
    grid.set_widget_name("jwm-files-grid");
    grid_zoom.install_actions(app, &window, &zoom_reset);
    let views = gtk::Stack::builder()
        .focusable(true)
        .hexpand(true)
        .vexpand(true)
        .build();
    let primary_overlay = gtk::Overlay::new();
    primary_overlay.set_child(Some(&views));
    type_ahead::install(
        &primary_overlay,
        &[
            (list.upcast_ref(), &folder_drop_rows),
            (grid.upcast_ref(), &grid_rows),
        ],
        &selection,
        &model,
        "jwm-files-type-ahead",
    );
    for view in [list.upcast_ref::<gtk::Widget>(), grid.upcast_ref()] {
        let enter = gtk::EventControllerKey::new();
        enter.set_propagation_phase(gtk::PropagationPhase::Capture);
        let selection = selection.clone();
        let weak_view = view.downgrade();
        enter.connect_key_pressed(move |_, key, code, modifiers| {
            preview_race::primary_key(key, code, modifiers);
            if key == gtk::gdk::Key::space
                && !modifiers.intersects(
                    gtk::gdk::ModifierType::CONTROL_MASK
                        | gtk::gdk::ModifierType::ALT_MASK
                        | gtk::gdk::ModifierType::SUPER_MASK
                        | gtk::gdk::ModifierType::SHIFT_MASK,
                )
                && let Some(view) = weak_view.upgrade()
                && gtk::prelude::WidgetExt::activate_action(&view, "win.quick-preview", None)
                    .is_ok()
            {
                return glib::Propagation::Stop;
            }
            if key == gtk::gdk::Key::BackSpace
                && !modifiers.intersects(
                    gtk::gdk::ModifierType::CONTROL_MASK
                        | gtk::gdk::ModifierType::ALT_MASK
                        | gtk::gdk::ModifierType::SUPER_MASK
                        | gtk::gdk::ModifierType::SHIFT_MASK,
                )
                && let Some(view) = weak_view.upgrade()
                && gtk::prelude::WidgetExt::activate_action(&view, "win.up", None).is_ok()
            {
                return glib::Propagation::Stop;
            }
            if !matches!(key, gtk::gdk::Key::Return | gtk::gdk::Key::KP_Enter)
                || modifiers.intersects(
                    gtk::gdk::ModifierType::CONTROL_MASK
                        | gtk::gdk::ModifierType::ALT_MASK
                        | gtk::gdk::ModifierType::SUPER_MASK,
                )
            {
                return glib::Propagation::Proceed;
            }
            if let Some(view) = weak_view.upgrade()
                && selection.selected() != gtk::INVALID_LIST_POSITION
            {
                view.emit_by_name::<()>("activate", &[&selection.selected()]);
            }
            glib::Propagation::Stop
        });
        view.add_controller(enter);
    }

    list.set_single_click_activate(false);
    let list_panel = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let headings = primary_list::local_headings();
    list_panel.append(&headings.widget);
    let list_scroller = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .child(&list)
        .build();
    headings.align_with(&list_scroller);
    list_panel.append(&list_scroller);
    views.add_named(&list_panel, Some("list"));
    views.add_named(
        &gtk::ScrolledWindow::builder()
            .vexpand(true)
            .child(&grid)
            .build(),
        Some("grid"),
    );
    let details_action = primary_list::install_details(
        &window,
        &list,
        &headings.widget,
        compact_factory,
        detailed_factory,
        &view_toggle,
        initial_view.details,
    );
    // A transferred tab can carry a saved grid scroll position even when
    // the destination window initially shows its list.
    if initial_icons || transfer.is_some() {
        initialize_grid.initialize();
    }
    views.set_visible_child_name(if initial_icons { "grid" } else { "list" });
    {
        let (views, list, grid) = (views.downgrade(), list.downgrade(), grid.downgrade());
        let initialize_grid = initialize_grid.clone();
        view_toggle.connect_toggled(move |toggle| {
            if let (Some(views), Some(list), Some(grid)) =
                (views.upgrade(), list.upgrade(), grid.upgrade())
            {
                if toggle.is_active() {
                    initialize_grid.initialize();
                }
                let show_grid = toggle.is_active();
                views.set_visible_child_name(if show_grid { "grid" } else { "list" });
                if show_grid {
                    grid.grab_focus();
                } else {
                    list.grab_focus();
                }
            }
        });
    }
    view_toggle.connect_clicked({
        let app = app.downgrade();
        move |toggle| {
            if let Some(app) = app.upgrade() {
                view_preferences::remember(
                    &app,
                    FilesViewPreferencePatch {
                        icons: Some(toggle.is_active()),
                        ..Default::default()
                    },
                );
            }
        }
    });
    for (name, active, key) in [
        ("show-list", false, "<Control>1"),
        ("show-grid", true, "<Control>2"),
    ] {
        let action = gio::SimpleAction::new(name, None);
        let (toggle, app_ref, views, header) = (
            view_toggle.downgrade(),
            app.downgrade(),
            views.downgrade(),
            header.downgrade(),
        );
        action.connect_activate(move |_, _| {
            if header.upgrade().is_some_and(|header| !header.is_visible()) {
                return;
            }
            if let Some(toggle) = toggle.upgrade() {
                toggle.set_active(active);
                focus_current_view(&views);
                if let Some(app) = app_ref.upgrade() {
                    view_preferences::remember(
                        &app,
                        FilesViewPreferencePatch {
                            icons: Some(active),
                            ..Default::default()
                        },
                    );
                }
            }
        });
        window.add_action(&action);
        app.set_accels_for_action(&format!("win.{name}"), &[key]);
    }
    let panes = gtk::Paned::new(gtk::Orientation::Horizontal);
    let sidebar = gtk::Box::new(gtk::Orientation::Vertical, 4);
    sidebar.set_widget_name("jwm-files-sidebar");
    sidebar.add_css_class("jwm-sidebar");
    sidebar.append(&browser_chrome::section_title("位置"));
    sidebar.append(&places);
    sidebar.append(&browser_chrome::trash_shortcut());
    sidebar.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    panes.set_start_child(Some(&sidebar));
    let comparison_split = gtk::Paned::new(gtk::Orientation::Horizontal);
    let empty_folder = empty_folder::EmptyFolder::new(&primary_overlay, &hidden);
    comparison_split.set_start_child(Some(&primary_overlay));
    let remote_view = remote_view::RemoteView::new();
    remote_view.set_details(initial_view.details);
    details_action.connect_state_notify({
        let view = Rc::downgrade(&remote_view);
        move |action| {
            if let Some(view) = view.upgrade()
                && let Some(details) = action.state().and_then(|value| value.get::<bool>())
            {
                view.set_details(details);
            }
        }
    });
    let workspace_stack = gtk::Stack::builder()
        .hhomogeneous(false)
        .vhomogeneous(false)
        .hexpand(true)
        .vexpand(true)
        .build();
    workspace_stack.add_named(&comparison_split, Some("local"));
    workspace_stack.add_named(&remote_view.widget, Some("remote"));
    let workspace_row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    workspace_row.set_hexpand(true);
    workspace_row.set_vexpand(true);
    workspace_row.append(&workspace_stack);
    panes.set_end_child(Some(&workspace_row));
    panes.set_position(216);
    panes.set_resize_start_child(false);
    let modes = gtk::Stack::builder()
        .hhomogeneous(false)
        .vhomogeneous(false)
        .vexpand(true)
        .build();
    modes.add_named(&panes, Some("files"));
    layout.append(&modes);

    let show_sidebar = gio::SimpleAction::new_stateful("show-sidebar", None, &true.to_variant());
    show_sidebar.connect_change_state({
        let (sidebar, window, views, modes) = (
            sidebar.downgrade(),
            window.downgrade(),
            views.downgrade(),
            modes.downgrade(),
        );
        move |action, value| {
            if modes
                .upgrade()
                .is_some_and(|modes| modes.visible_child_name().as_deref() == Some("knowledge"))
            {
                return;
            }
            let (Some(visible), Some(sidebar)) = (
                value.and_then(|value| value.get::<bool>()),
                sidebar.upgrade(),
            ) else {
                return;
            };
            if !visible
                && window
                    .upgrade()
                    .and_then(|window| gtk::prelude::GtkWindowExt::focus(&window))
                    .is_some_and(|focus| focus.is_ancestor(&sidebar))
            {
                focus_current_view(&views);
            }
            sidebar.set_visible(visible);
            action.set_state(&visible.to_variant());
        }
    });
    window.add_action(&show_sidebar);
    app.set_accels_for_action("win.show-sidebar", &["F9"]);

    let status = gtk::Label::new(None);
    status.set_widget_name("jwm-files-directory-status");
    status.set_xalign(0.0);
    status.set_hexpand(true);
    status.set_ellipsize(gtk::pango::EllipsizeMode::End);
    let disk_space = gtk::Label::new(None);
    disk_space.set_widget_name("jwm-files-disk-space");
    disk_space.add_css_class("dim-label");
    disk_space.add_css_class("jwm-disk-space");
    disk_space.add_css_class("jwm-numeric");
    disk_space.set_tooltip_text(Some("可用空间 · 点击打开当前目录空间分析（Alt+U）"));
    disk_space.set_visible(false);
    {
        let click = gtk::GestureClick::new();
        let win = window.downgrade();
        click.connect_released(move |_, _, _, _| {
            if let Some(win) = win.upgrade() {
                let _ = WidgetExt::activate_action(&win, "win.space-analyzer", None);
            }
        });
        disk_space.add_controller(click);
    }
    let summary = selection_summary::new_label();
    let footer = gtk::Box::new(gtk::Orientation::Vertical, 0);
    footer.add_css_class("jwm-footer");
    let directory_status = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    directory_status.add_css_class("jwm-directory-status");
    directory_status.append(&status);
    directory_status.append(&disk_space);
    directory_status.append(&summary);
    {
        let quick_bar = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        quick_bar.set_widget_name("jwm-files-selection-quick-bar");
        quick_bar.add_css_class("jwm-selection-quick-bar");
        quick_bar.set_visible(false);
        let mut preview_btn = None;
        let mut open_tab_btn = None;
        let mut rename_btn = None;
        for (icon, action, tip, danger, id) in [
            (
                "view-reveal-symbolic",
                "win.quick-preview",
                "快速预览（Space）",
                false,
                Some("jwm-files-quick-preview"),
            ),
            (
                "tab-new-symbolic",
                "win.open-folder-in-tab",
                "在新标签页打开（Ctrl+Enter）",
                false,
                Some("jwm-files-quick-open-tab"),
            ),
            (
                "edit-copy-symbolic",
                "win.copy-file",
                "复制所选项目（Ctrl+C）",
                false,
                None,
            ),
            (
                "edit-cut-symbolic",
                "win.cut-file",
                "剪切所选项目（Ctrl+X）",
                false,
                Some("jwm-files-quick-cut"),
            ),
            (
                "document-edit-symbolic",
                "win.rename",
                "重命名（F2）",
                false,
                Some("jwm-files-quick-rename"),
            ),
            (
                "dialog-information-symbolic",
                "win.item-properties",
                "查看属性（Alt+Enter）",
                false,
                None,
            ),
            (
                "user-trash-symbolic",
                "win.move-to-home-trash",
                "移到回收站（Delete）",
                true,
                None,
            ),
            (
                "window-close-symbolic",
                "win.clear-selection",
                "清除选区（Ctrl+Shift+A）",
                false,
                Some("jwm-files-quick-clear"),
            ),
        ] {
            let btn = gtk::Button::from_icon_name(icon);
            if let Some(widget_name) = id {
                btn.set_widget_name(widget_name);
            }
            btn.add_css_class("flat");
            if danger {
                btn.add_css_class("jwm-quick-danger");
            }
            btn.set_action_name(Some(action));
            btn.set_tooltip_text(Some(tip));
            browser_chrome::accessible_text(&btn, tip, None);
            if action == "win.quick-preview" {
                preview_btn = Some(btn.clone());
            } else if action == "win.open-folder-in-tab" {
                btn.set_visible(false);
                open_tab_btn = Some(btn.clone());
            } else if action == "win.rename" {
                rename_btn = Some(btn.clone());
            }
            quick_bar.append(&btn);
        }
        if let (Some(preview_btn), Some(open_tab_btn), Some(rename_btn)) =
            (preview_btn, open_tab_btn, rename_btn)
        {
            let (preview_weak, open_tab_weak, rename_weak, model_weak) = (
                preview_btn.downgrade(),
                open_tab_btn.downgrade(),
                rename_btn.downgrade(),
                model.downgrade(),
            );
            selection.connect_selected_notify(move |sel| {
                let (Some(preview_btn), Some(open_tab_btn), Some(rename_btn), Some(model)) = (
                    preview_weak.upgrade(),
                    open_tab_weak.upgrade(),
                    rename_weak.upgrade(),
                    model_weak.upgrade(),
                ) else {
                    return;
                };
                let selected = sel.selection();
                let count = selected.size();
                let single_regular =
                    count == 1 && model.kind_at(selected.minimum()) == Some(FileKind::Regular);
                let all_folders = count > 0
                    && count < crate::saved_session::MAX_TABS as u64
                    && selection::positions(&selected)
                        .all(|pos| model.kind_at(pos) == Some(FileKind::Directory));
                preview_btn.set_visible(single_regular);
                open_tab_btn.set_visible(all_folders);
                let rename_label = if count > 1 {
                    "批量重命名（F2）"
                } else {
                    "重命名（F2）"
                };
                if rename_btn.tooltip_text().as_deref() != Some(rename_label) {
                    rename_btn.set_tooltip_text(Some(rename_label));
                    browser_chrome::accessible_text(&rename_btn, rename_label, None);
                }
            });
        }
        summary
            .bind_property("visible", &quick_bar, "visible")
            .sync_create()
            .build();
        directory_status.append(&quick_bar);
    }
    if drop_copy_ui::available() {
        directory_status.append(&drop_strip);
    }
    {
        let quick_views = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        quick_views.set_widget_name("jwm-files-footer-view-switcher");
        let list_btn = gtk::ToggleButton::new();
        list_btn.set_icon_name("view-list-symbolic");
        list_btn.set_action_name(Some("win.show-list"));
        list_btn.set_tooltip_text(Some("列表视图（Ctrl+1）"));
        browser_chrome::accessible_text(&list_btn, "列表视图", Some("Ctrl+1"));
        let grid_btn = gtk::ToggleButton::new();
        grid_btn.set_icon_name("view-grid-symbolic");
        grid_btn.set_action_name(Some("win.show-grid"));
        grid_btn.set_tooltip_text(Some("图标视图（Ctrl+2）"));
        browser_chrome::accessible_text(&grid_btn, "图标视图", Some("Ctrl+2"));
        view_toggle
            .bind_property("active", &grid_btn, "active")
            .sync_create()
            .build();
        view_toggle
            .bind_property("active", &list_btn, "active")
            .invert_boolean()
            .sync_create()
            .build();
        quick_views.append(&list_btn);
        quick_views.append(&grid_btn);
        directory_status.append(&quick_views);
    }
    footer.append(&directory_status);
    let operation_banner = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    operation_banner.add_css_class("jwm-operation-banner");
    operation_banner.set_visible(false);
    let copy_status = gtk::Label::new(None);
    copy_status.set_widget_name("jwm-files-operation-status");
    copy_status.set_xalign(0.0);
    copy_status.set_hexpand(true);
    copy_status.set_ellipsize(gtk::pango::EllipsizeMode::End);
    copy_status.set_visible(false);
    copy_status
        .bind_property("visible", &operation_banner, "visible")
        .sync_create()
        .build();
    let dismiss_notice = gtk::Button::from_icon_name("window-close-symbolic");
    dismiss_notice.set_widget_name("jwm-files-operation-dismiss");
    dismiss_notice.add_css_class("flat");
    dismiss_notice.add_css_class("jwm-banner-dismiss");
    dismiss_notice.set_tooltip_text(Some("关闭提示"));
    browser_chrome::accessible_text(&dismiss_notice, "关闭提示", None);
    {
        let status = copy_status.downgrade();
        dismiss_notice.connect_clicked(move |_| {
            if let Some(status) = status.upgrade() {
                copy_ui::notice(&status, "");
            }
        });
    }
    operation_banner.append(&copy_status);
    operation_banner.append(&dismiss_notice);
    footer.append(&operation_banner);
    let transfer_panel = transfer_progress::Panel::new(&footer);
    layout.append(&footer);
    window.set_child(Some(&layout));
    gtk::prelude::GtkWindowExt::set_focus(&window, Some(&views));
    let (worker, initial_scan) = match initial_worker {
        Ok(started) => started,
        Err(e) => {
            if let Some(transfer) = transfer.take() {
                transfer.finish(Err(tab_transfer::SCAN_UNAVAILABLE));
                window.destroy();
                return;
            }
            status.set_text(&format!("无法启动目录读取：{e}"));
            window.present();
            return;
        }
    };
    let listing_preview = Rc::new(listing_preview::ListingPreview::new(
        &list, &grid, &selection,
    ));
    listing_preview.install_home_key(&window);
    let state = Rc::new(RefCell::new(Browser {
        worker,
        empty_folder,
        listing_preview: listing_preview.clone(),
        wake,
        tabs: initial_tabs,
        pending: initial_scan.map(|id| (id, initial_destination)),
        remote_pending: None,
        remote_opener: remote_open::Opener::install(&window, &footer, &status),
        remote_view,
        show_hidden: initial_show_hidden,
        order: initial_view.order,
        committed_order: initial_view.order,
        entries: Arc::default(),
        folder_filter: None,
        parent: None,
        selection_summary: summary.clone(),
        disk_space: disk_space.clone(),
        selection_epoch,
        mutation: None,
        transfer_queue: transfer_queue::Queue::default(),
        copy_operations: copy_buffer.operations(home),
        last_copy_batch: None,
        rename_undo: None,
        trash_undo: None,
        activation: None,
        active_scan: None,
        comparison_scan_epoch: 1,
        automatic_scan: None,
        reload_due: None,
        dialog_open: false,
    }));
    let knowledge = knowledge_ui::View::install(
        &window,
        &modes,
        &state,
        knowledge_ui::FileWidgets {
            header: &header,
            finder: &find_bar,
            status: &directory_status,
            views: &views,
            selection: &selection,
        },
    );
    tabs.set_knowledge(knowledge.clone());
    app.set_accels_for_action("win.toggle-knowledge", &["<Alt>k"]);
    selection_summary::install(&summary, &state, &selection, &model, &status);
    let open_report_destination: batch_copy_result::OpenDestination = {
        let (state, address, status) = (
            Rc::downgrade(&state),
            address.downgrade(),
            status.downgrade(),
        );
        Rc::new(move |target| {
            let (Some(state), Some(address), Some(status)) =
                (state.upgrade(), address.upgrade(), status.upgrade())
            else {
                return false;
            };
            if state.borrow().dialog_open {
                let message = "请先关闭当前文件操作对话框。";
                status.set_text(message);
                if let Some(feedback) = target.location_feedback() {
                    feedback(Err(message));
                }
                return false;
            }
            request_directory_scan(&state, target, &address, &status, None, false)
        })
    };
    batch_copy_result::install(
        &window,
        &state,
        &copy_status,
        open_report_destination.clone(),
    );
    let queue_panel = transfer_queue::Panel::new(&header, &state, &window, open_report_destination);
    row_drag_view.replace(Rc::downgrade(&state));
    folder_context::install(
        &views,
        &state.borrow().empty_folder.panel,
        [
            (list.upcast_ref(), &folder_drop_rows),
            (grid.upcast_ref(), &grid_rows),
        ],
        &state,
        &model,
        &selection,
    );
    tabs.sync(&state.borrow().tabs);
    tabs.switcher.install(app, &window, &state);
    let mounts = volumes::install({
        let (state, address, status) = (state.clone(), address.clone(), status.clone());
        move |mount| start_scan(&state, mount, &address, &status)
    });
    sidebar.append(&mounts);
    gtk_bookmarks::install_actions(&window, &state, &status);
    let order_action = primary_list::install_order(&window, {
        let (state, address, status) = (state.clone(), address.clone(), status.clone());
        let app = app.downgrade();
        move |order| {
            let target = {
                let mut browser = state.borrow_mut();
                if browser.order == order
                    || browser.dialog_open
                    || (browser.pending.is_some() && browser.automatic_scan.is_none())
                {
                    return false;
                }
                if browser.tabs.active().remote.is_some() {
                    let view = browser.remote_view.clone();
                    browser.order = order;
                    drop(browser);
                    view.set_order(order);
                    None
                } else {
                    if device_release::is_preparing(browser.path()) {
                        return false;
                    }
                    let Some(target) = browser.refresh_destination() else {
                        return false;
                    };
                    browser.order = order;
                    Some(target)
                }
            };
            let submitted = target.is_none_or(|target| {
                request_directory_scan(&state, target, &address, &status, None, true)
            });
            if submitted && let Some(app) = app.upgrade() {
                view_preferences::remember(
                    &app,
                    FilesViewPreferencePatch {
                        order: Some(order),
                        ..Default::default()
                    },
                );
            }
            submitted
        }
    });
    primary_list::sync_order(&order_action, initial_view.order);
    headings.bind_order(&order_action);
    state.borrow().remote_view.bind_order(&order_action);
    let finder = find_in_folder::install(
        app,
        &window,
        find_bar.clone(),
        &state,
        &selection,
        &views,
        initialize_grid.clone(),
    );
    selection_actions::install(&window, &state, &selection, &model, &views, &finder);
    select_pattern_ui::install(app, &window, &state, &selection, &copy_status);
    let language = language::Language::current();
    let inspector =
        inspector_ui::Inspector::install(app, &window, &state, &selection, &views, language);
    workspace_row.append(&inspector.container);
    file_tags::install_actions(&window, &state, &selection, &copy_status, {
        let inspector = Rc::downgrade(&inspector);
        move || {
            if let Some(inspector) = inspector.upgrade() {
                inspector.refresh();
            }
        }
    });
    let task_center = task_center_ui::TaskCenter::install(&task_center_button, &state);
    {
        let nav_action = gio::SimpleAction::new(
            "navigate-local-path",
            Some(glib::VariantTy::new("ay").expect("path bytes")),
        );
        let (state, address, status) = (state.clone(), address.clone(), status.clone());
        nav_action.connect_activate(move |_, param| {
            let Some(bytes) = param.and_then(|v| v.get::<Vec<u8>>()) else {
                return;
            };
            use std::os::unix::ffi::OsStringExt;
            let path = PathBuf::from(std::ffi::OsString::from_vec(bytes));
            start_scan(&state, path, &address, &status);
        });
        window.add_action(&nav_action);
    }
    let comparison = comparison::install(
        &window,
        &comparison_split,
        &state,
        &selection,
        &status,
        home,
        (copy_buffer, &copy_status),
    );
    app.set_accels_for_action("win.comparison-pane", &["F3"]);
    {
        let toggle_focus = gio::SimpleAction::new("toggle-pane-focus", None);
        let (window_ref, views_ref, comparison_ref) =
            (window.downgrade(), views.downgrade(), comparison.clone());
        toggle_focus.connect_activate(move |_, _| {
            let Some(window) = window_ref.upgrade() else {
                return;
            };
            if !comparison_ref.is_open() {
                return;
            }
            if comparison::has_focus(&window) {
                focus_current_view(&views_ref);
            } else {
                comparison_ref.focus_list();
            }
        });
        window.add_action(&toggle_focus);
        app.set_accels_for_action("win.toggle-pane-focus", &["F6"]);
    }
    device_release::register(
        &window,
        &state,
        device_release::View {
            home,
            address: &address,
            status: &status,
            model: &model,
            selection: &selection,
            comparison,
            copy_buffer,
            knowledge: &knowledge,
        },
    );
    let reveal_pending = Rc::new(RefCell::new(None::<(ScanId, RevealRequest)>));
    let reveal_in_flight = Rc::new(Cell::new(0usize));
    let submit_reveal = {
        let (state, address, status, toggle, hidden, selection) = (
            Rc::downgrade(&state),
            address.downgrade(),
            status.downgrade(),
            view_toggle.downgrade(),
            hidden.downgrade(),
            selection.downgrade(),
        );
        let (pending, in_flight) = (reveal_pending.clone(), reveal_in_flight.clone());
        move |placement: RevealPlacement, mut request: RevealRequest| {
            let (
                Some(state),
                Some(address),
                Some(status),
                Some(toggle),
                Some(hidden),
                Some(selection),
            ) = (
                state.upgrade(),
                address.upgrade(),
                status.upgrade(),
                toggle.upgrade(),
                hidden.upgrade(),
                selection.upgrade(),
            )
            else {
                return;
            };
            if state.borrow().pending.is_some() {
                request.reply(Err("目录正在读取，请稍后重试定位。"));
                return;
            }
            let preserve_current = matches!(&placement, RevealPlacement::Current);
            let target = match placement {
                RevealPlacement::Current => {
                    let folder = state.borrow().path().clone();
                    if device_release::is_preparing(&folder) {
                        return;
                    }
                    if request.includes_hidden() {
                        hidden.set_active(true);
                    }
                    toggle.set_active(false); // Reveal uses the list's exact visible row.
                    Destination::Visit(folder)
                }
                RevealPlacement::Existing(tab, directory, startup) => {
                    let browser = state.borrow();
                    Destination::RevealTab {
                        directory,
                        tab,
                        origin: browser.tabs.active_id(),
                        selection_epoch: browser.selection_epoch.get(),
                        show_hidden: request.includes_hidden(),
                        startup,
                    }
                }
                RevealPlacement::IndexedNew(path) => {
                    let browser = state.borrow();
                    if !browser.tabs.can_open_tabs(1) {
                        request.reply(Err("最多可打开 16 个标签页，请关闭一个后重试。"));
                        return;
                    }
                    Destination::IndexedRevealTab {
                        path,
                        origin: browser.tabs.active_id(),
                        selection_epoch: browser.selection_epoch.get(),
                        show_hidden: request.includes_hidden(),
                    }
                }
            };
            request.expected_selection = Some(selection.selection().copy());
            if request_directory_scan(
                &state,
                target,
                &address,
                &status,
                request.indexed.clone(),
                preserve_current,
            ) && let Some((id, _)) = state.borrow().pending.as_ref()
            {
                pending.replace(Some((*id, request.tracked(&in_flight))));
            }
        }
    };
    reveal_windows::register(&window, &state, &reveal_in_flight, {
        let submit_reveal = submit_reveal.clone();
        move |request, background: Option<(TabId, TabRevealDirectory, String)>| {
            let placement = background
                .map_or(RevealPlacement::Current, |(tab, directory, startup)| {
                    RevealPlacement::Existing(tab, directory, startup)
                });
            submit_reveal(placement, request);
        }
    });
    let reveal_indexed = move |folder, request| {
        submit_reveal(RevealPlacement::IndexedNew(folder), request);
    };
    storage_tools::install(
        app,
        &window,
        &state,
        &status,
        language,
        reveal_indexed.clone(),
    );
    index_search_ui::install(&window, &state, &status, &views, &finder, reveal_indexed);
    app.set_accels_for_action("win.search-subdirectories", &["<Control><Shift>f"]);
    folder_terminal_handoff::install(&window, &state, &status);
    app.set_accels_for_action("win.folder-terminal", &["<Control><Shift>Return"]);
    session_ui::install(app, &window, &state, &status, home, special, copy_buffer);
    shortcuts_ui::install(app, &window);
    copy_journal_ui::install(&window);
    operation_history::install(&window, state.borrow().copy_operations.clone());
    operation_history::install_recent(
        &window,
        &copy_status,
        state.borrow().copy_operations.clone(),
        copy_buffer.reversal_busy.clone(),
    );
    move_intent_ui::install(&window, &state, &status);
    trash_ui::install(&window, &state.borrow().copy_operations);
    trash_ui::install_current_volume(&window, &state, &status);
    trash_move_ui::install(&window, &state, &selection, &copy_status);
    trash_undo_ui::install(&window, &state, &copy_status);
    if row_drag_enabled {
        tabs.set_file_drop(&state, &copy_status);
        drop_copy_ui::install(&drag_selected, &drop_here, &state, &selection, &copy_status);
        system_transfer::install_drop(&primary_overlay, &state, &copy_status);
        drop_copy_ui::install_view(&list, &model, &state, &copy_status, Some(folder_drop_rows));
        drop_copy_ui::install_view(&grid, &model, &state, &copy_status, Some(grid_rows));
        drop_copy_ui::install_view(
            &state.borrow().empty_folder.panel,
            &model,
            &state,
            &copy_status,
            None,
        );
        for (index, (_, place_path)) in locations.iter().enumerate() {
            if let Some(row) = places.row_at_index(index as i32) {
                drop_copy_ui::install_path_drop(&row, place_path.clone(), &state, &copy_status);
            }
        }
    }
    // Mouse side buttons (Back = 8, Forward = 9) navigate history across the browser.
    {
        let side_buttons = gtk::GestureClick::new();
        side_buttons.set_button(0);
        side_buttons.set_propagation_phase(gtk::PropagationPhase::Capture);
        let window_ref = window.downgrade();
        side_buttons.connect_pressed(move |gesture, _, x, y| {
            let action = match gesture.current_button() {
                8 => "win.back",
                9 => "win.forward",
                _ => return,
            };
            if let Some(window) = window_ref.upgrade() {
                // Let the comparison pane handle its own back/forward when hovered.
                let mut hit = window.pick(x, y, gtk::PickFlags::DEFAULT);
                while let Some(widget) = hit {
                    if widget.has_css_class(comparison::FOCUS_CLASS) {
                        return;
                    }
                    hit = widget.parent();
                }
                gesture.set_state(gtk::EventSequenceState::Claimed);
                let _ = WidgetExt::activate_action(&window, action, None);
            }
        });
        window.add_controller(side_buttons);
    }
    let breadcrumb_drop = row_drag_enabled.then(|| {
        let (state, status) = (state.clone(), copy_status.clone());
        Rc::new(move |button: &gtk::Button, path: PathBuf| {
            drop_copy_ui::install_path_drop(button, path, &state, &status);
        }) as Rc<dyn Fn(&gtk::Button, PathBuf)>
    });
    let breadcrumb = breadcrumb::Breadcrumb::with_new_tab_and_drop(
        {
            let (state, address, status) = (state.clone(), address.clone(), status.clone());
            move |path| start_scan(&state, path, &address, &status)
        },
        {
            let window = window.downgrade();
            move |path| {
                if let Some(window) = window.upgrade() {
                    let bytes = path.as_os_str().as_encoded_bytes().to_vec();
                    let _ = gtk::prelude::WidgetExt::activate_action(
                        &window,
                        "win.open-path-in-tab",
                        Some(&bytes.to_variant()),
                    );
                }
            }
        },
        breadcrumb_drop,
    );
    location_bar.add_named(&breadcrumb.container, Some("path"));
    location_bar.set_visible_child_name("path");
    let remote_downloader = remote_download_ui::Downloader::install(&window, &footer);
    let remote = remote_workspace::Workspace::install(
        &state,
        &window,
        remote_workspace::Widgets {
            content: &workspace_stack,
            location_bar: &location_bar,
            address: &address,
            status: &status,
            tabs: &tabs,
            local_selection: &selection,
            local_model: &model,
            finder: &find_bar,
            drop_strip: &drop_strip,
            downloader: &remote_downloader,
        },
    );
    let remote_writer = remote_write_ui::Writer::install(&window, &footer, &remote);
    preview_ui::install(&window, &state, &selection, &views, &status, &remote);
    properties_ui::install(&window, &state, &selection, &status, &remote);
    copy_ui::install(
        &window,
        &file_actions,
        &state,
        copy_buffer,
        &selection,
        &copy_status,
        copy_ui::Panes {
            local: &views,
            remote: &remote,
            writer: &remote_writer,
            downloader: &remote_downloader,
        },
    );
    sidebar.insert_child_after(&remote.connection_button(), sidebar.first_child().as_ref());
    let open_folder = {
        let (state, address, status) = (state.clone(), address.clone(), status.clone());
        move |path| start_scan(&state, path, &address, &status)
    };
    let open_remote = {
        let remote = remote.clone();
        move |location| remote.open(location)
    };
    let bookmark_drop = row_drag_enabled.then(|| {
        let (state, status) = (state.clone(), copy_status.clone());
        Rc::new(move |button: &gtk::Button, path: PathBuf| {
            drop_copy_ui::install_path_drop(button, path, &state, &status);
        }) as Rc<dyn Fn(&gtk::Button, PathBuf)>
    });
    let bookmarks = gtk_bookmarks::install_with_remote_and_drop(
        glib::user_config_dir(),
        open_folder.clone(),
        open_remote.clone(),
        bookmark_drop,
    );
    command_palette::install(
        app,
        &window,
        &state,
        locations.clone(),
        knowledge.clone(),
        language,
        move |target| match target {
            gtk_bookmarks::BookmarkTarget::Native(path) => open_folder(path),
            gtk_bookmarks::BookmarkTarget::Remote(location) => open_remote(location),
        },
    );
    // Keep devices, bookmarks, tags, and the folder tree in sidebar order.
    sidebar.insert_child_after(&bookmarks, Some(&mounts));
    let sidebar_tags = file_tags::sidebar_section(&window, {
        let (state, address, status) = (state.clone(), address.clone(), status.clone());
        move |path| start_scan(&state, path, &address, &status)
    });
    sidebar.insert_child_after(&sidebar_tags, Some(&bookmarks));
    #[cfg(target_os = "linux")]
    {
        let tree_hidden = Rc::new(Cell::new(hidden.is_active()));
        let (tree_state, tree_address, tree_status) =
            (state.clone(), address.clone(), status.clone());
        let tree_window = window.downgrade();
        let tree_drop = row_drag_enabled.then(|| (state.clone(), copy_status.clone()));
        match tree::TreeSidebar::new_with_drop(
            tree_hidden.clone(),
            move |path| {
                start_scan(&tree_state, path, &tree_address, &tree_status);
            },
            move |path| {
                if let Some(window) = tree_window.upgrade() {
                    let bytes = path.as_os_str().as_encoded_bytes().to_vec();
                    let _ = gtk::prelude::WidgetExt::activate_action(
                        &window,
                        "win.open-path-in-tab",
                        Some(&bytes.to_variant()),
                    );
                }
            },
            tree_drop,
        ) {
            Ok(tree) => {
                let tree_root = if initial_remote {
                    home.to_path_buf()
                } else {
                    initial.clone()
                };
                tree.set_root(tree_root.clone());
                let root_here = gtk::Button::from_icon_name("find-location-symbolic");
                root_here.add_css_class("flat");
                root_here.set_tooltip_text(Some("以当前目录为树根"));
                browser_chrome::accessible_text(&root_here, "以当前目录为树根", None);
                let tree_header = gtk::Box::new(gtk::Orientation::Horizontal, 4);
                tree_header.append(&browser_chrome::section_title("目录树"));
                tree_header.append(&root_here);
                sidebar.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
                sidebar.append(&tree_header);
                sidebar.append(&tree.view);
                let tree = Rc::new(tree);
                let root_path = Rc::new(RefCell::new(tree_root));
                {
                    let (tree, root_path, state) = (tree.clone(), root_path.clone(), state.clone());
                    root_here.connect_clicked(move |_| {
                        let path = state.borrow().path().clone();
                        if path.as_os_str().is_empty() {
                            return;
                        }
                        *root_path.borrow_mut() = path.clone();
                        tree.set_root(path);
                    });
                }
                hidden.connect_toggled(move |toggle| {
                    tree_hidden.set(toggle.is_active());
                    tree.set_root(root_path.borrow().clone());
                });
            }
            Err(err) => {
                let unavailable = gtk::Label::new(Some("目录树不可用"));
                unavailable.set_tooltip_text(Some(&err.to_string()));
                sidebar.append(&unavailable);
            }
        }
    }
    {
        let (state, address, status) = (state.clone(), address.clone(), status.clone());
        let locations_mid = locations.clone();
        let locations_click = locations.clone();
        places.connect_row_activated(move |_, row| {
            if let Some((_, path)) = locations_click.get(row.index() as usize) {
                start_scan(&state, path.clone(), &address, &status);
            }
        });
        let middle = gtk::GestureClick::new();
        middle.set_button(gtk::gdk::BUTTON_MIDDLE);
        let (places_ref, window_ref) = (places.downgrade(), window.downgrade());
        middle.connect_pressed(move |gesture, _, _, y| {
            let (Some(places), Some(window)) = (places_ref.upgrade(), window_ref.upgrade()) else {
                return;
            };
            if let Some(row) = places.row_at_y(y as i32)
                && let Some((_, path)) = locations_mid.get(row.index() as usize)
            {
                gesture.set_state(gtk::EventSequenceState::Claimed);
                let bytes = path.as_os_str().as_encoded_bytes().to_vec();
                let _ = gtk::prelude::WidgetExt::activate_action(
                    &window,
                    "win.open-path-in-tab",
                    Some(&bytes.to_variant()),
                );
            }
        });
        places.add_controller(middle);
    }
    {
        let (state, address, status) = (state.clone(), address.clone(), status.clone());
        let action = gio::SimpleAction::new("up", None);
        let remote = remote.clone();
        let window_ref = window.downgrade();
        action.connect_activate(move |_, _| {
            if window_ref.upgrade().is_some_and(|w| {
                comparison::trigger_button_if_active(&w, "jwm-files-comparison-up")
            }) {
                return;
            }
            if state.borrow().in_knowledge() {
                return;
            }
            if let Some(location) = remote.displayed_location() {
                if let Some(parent) = location.parent() {
                    remote.visit(parent, None);
                }
                return;
            }
            let target = state.borrow().parent_destination();
            if let Some(target) = target {
                request_scan(&state, target, &address, &status);
            }
        });
        window.add_action(&action);
        app.set_accels_for_action("win.up", &["<Alt>Up"]);
    }
    {
        let (state, address, status) = (state.clone(), address.clone(), status.clone());
        let action = gio::SimpleAction::new("refresh", None);
        let remote = remote.clone();
        let window_ref = window.downgrade();
        action.connect_activate(move |_, _| {
            if window_ref.upgrade().is_some_and(|w| {
                comparison::trigger_button_if_active(&w, "jwm-files-comparison-reload")
            }) {
                return;
            }
            if state.borrow().in_knowledge() {
                if let Some(window) = window_ref.upgrade() {
                    let _ = gtk::prelude::WidgetExt::activate_action(
                        &window,
                        "win.knowledge-refresh",
                        None,
                    );
                }
                return;
            }
            if remote.refresh() {
                return;
            }
            let target = state.borrow().requested_destination();
            request_scan(&state, target, &address, &status);
        });
        window.add_action(&action);
        app.set_accels_for_action("win.refresh", &["F5"]);
    }
    {
        let (state, address, status) = (state.clone(), address.clone(), status.clone());
        hidden.connect_toggled(move |toggle| {
            let target = {
                let mut browser = state.borrow_mut();
                if browser.in_knowledge() {
                    return;
                }
                let active = toggle.is_active();
                if browser.show_hidden == active {
                    return;
                }
                browser.show_hidden = active;
                if browser.tabs.active().remote.is_some() {
                    browser.remote_view.set_show_hidden(active);
                    return;
                }
                browser
                    .pending
                    .as_ref()
                    .map(|(_, destination)| destination.clone())
                    .or_else(|| browser.refresh_destination())
            };
            if let Some(target) = target {
                request_scan(&state, target, &address, &status);
            }
        });
    }
    {
        let (state, status, home) = (state.clone(), status.clone(), home.to_path_buf());
        let (weak_bar, weak_views) = (location_bar.downgrade(), views.downgrade());
        let remote = remote.clone();
        address.connect_activate(move |entry| {
            let input = entry.text();
            if input.is_empty() {
                return;
            }
            if let Some(parsed) = RemoteLocation::parse(&input) {
                match parsed {
                    Ok(location) => remote.open(location),
                    Err(error) => status.set_text(error),
                }
                return;
            }
            if let Some(location) = remote.displayed_location() {
                if input.starts_with("file://") {
                    match native_path::local_file_uri(&input, native_path::ADDRESS_URI_LIMIT) {
                        Ok(path) => start_scan(&state, path, entry, &status),
                        Err(_) => status.set_text("仅支持有效的本地文件 URI。"),
                    }
                } else if input.contains("://") {
                    status.set_text("支持 ssh://、sftp:// 和 docker:// 远程地址。");
                } else {
                    match location.resolve_path(&input) {
                        Ok(target) => remote.visit(target, None),
                        Err(error) => status.set_text(error),
                    }
                }
                return;
            }
            let target = state.borrow().requested_destination();
            let (current_text, _) = native_path::path_text(target.path());
            if input.as_str() == current_text.as_str() {
                request_scan(&state, target, entry, &status);
            } else {
                match native_path::resolve_location(input.as_str(), target.path(), &home) {
                    Ok(path) if path.as_path() == target.path() => {
                        request_scan(&state, target, entry, &status);
                    }
                    Ok(path) => start_scan(&state, path, entry, &status),
                    Err(_) => {
                        status.set_text("仅支持有效的本地文件 URI。");
                        return;
                    }
                }
            }
            if let Some(bar) = weak_bar.upgrade() {
                bar.set_visible_child_name("path");
            }
            focus_current_view(&weak_views);
        });
    }
    let address_keys = gtk::EventControllerKey::new();
    address_keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    {
        let state = state.clone();
        let remote = remote.clone();
        let (bar, entry, views) = (
            location_bar.downgrade(),
            address.downgrade(),
            views.downgrade(),
        );
        address_keys.connect_key_pressed(move |_, key, _, _| {
            if key != gtk::gdk::Key::Escape {
                return glib::Propagation::Proceed;
            }
            if remote.restore_address() {
                return glib::Propagation::Stop;
            }
            if let Some(entry) = entry.upgrade() {
                let destination = state.borrow().requested_destination();
                entry.set_text(&native_path::path_text(destination.path()).0);
            }
            if let Some(bar) = bar.upgrade() {
                bar.set_visible_child_name("path");
            }
            focus_current_view(&views);
            glib::Propagation::Stop
        });
    }
    address.add_controller(address_keys);
    path_completion_ui::install(&address, &state, home, &status);
    {
        let selection_status = status.downgrade();
        let open_state = Rc::downgrade(&state);
        let (state, address, status) = (state.clone(), address.clone(), status.clone());
        let activate = move |index| {
            let row = {
                let browser = state.borrow();
                if browser.pending.is_some() || browser.in_knowledge() {
                    return;
                }
                browser
                    .entries
                    .get(index as usize)
                    .map(|e| (e.kind, e.location.clone()))
            };
            if let Some((kind, Location::Local(path))) = row {
                activate_entry(&state, path, kind, &address, &status);
            }
        };
        let list_activation = activate.clone();
        list.connect_activate(move |_, row| list_activation(row));
        let grid_activation = activate.clone();
        grid.connect_activate(move |_, row| grid_activation(row));
        let open = gio::SimpleAction::new("open-selection", None);
        let (parent, selection) = (window.downgrade(), selection.downgrade());
        let remote = remote.clone();
        open.connect_activate(move |_, _| {
            if open_state
                .upgrade()
                .is_some_and(|state| state.borrow().in_knowledge())
            {
                return;
            }
            if remote.open_selection() {
                return;
            }
            let (Some(window), Some(selection), Some(status)) = (
                parent.upgrade(),
                selection.upgrade(),
                selection_status.upgrade(),
            ) else {
                return;
            };
            if comparison::has_focus(&window) {
                return;
            }
            let row = selection.selected();
            if row == gtk::INVALID_LIST_POSITION {
                status.set_text("请选择一个要打开的项目。");
            } else {
                activate(row);
            }
        });
        window.add_action(&open);
    }
    tabs_batch_ui::install(
        &window, &views, &state, &selection, &model, &address, &status,
    );
    open_with::install(&window, &state, &selection, &status);
    app.set_accels_for_action("win.open-with", &["<Control><Alt>o"]);
    let action = gtk::gio::SimpleAction::new("location", None);
    let (weak, weak_bar) = (address.downgrade(), location_bar.downgrade());
    let location_state = Rc::downgrade(&state);
    let location_window = window.downgrade();
    action.connect_activate(move |_, _| {
        if location_state
            .upgrade()
            .is_some_and(|state| state.borrow().in_knowledge())
        {
            return;
        }
        if location_window
            .upgrade()
            .is_some_and(|window| comparison::focus_path_if_active(&window))
        {
            return;
        }
        if let (Some(address), Some(bar)) = (weak.upgrade(), weak_bar.upgrade()) {
            bar.set_visible_child_name("entry");
            address.grab_focus();
            address.select_region(0, -1);
        }
    });
    window.add_action(&action);
    app.set_accels_for_action("win.location", &["<Control>l"]);

    for (is_back, name, accel) in [
        (true, "back", "<Alt>Left"),
        (false, "forward", "<Alt>Right"),
    ] {
        let action = gtk::gio::SimpleAction::new(name, None);
        let (state, address, status) = (state.clone(), address.clone(), status.clone());
        let remote = remote.clone();
        let window_ref = window.downgrade();
        action.connect_activate(move |_, _| {
            let comp_btn = if is_back {
                "jwm-files-comparison-back"
            } else {
                "jwm-files-comparison-forward"
            };
            if window_ref
                .upgrade()
                .is_some_and(|w| comparison::trigger_button_if_active(&w, comp_btn))
            {
                return;
            }
            if state.borrow().in_knowledge() {
                return;
            }
            if remote.history(is_back) {
                return;
            }
            let target = {
                let browser = state.borrow();
                if is_back {
                    browser.tabs.active().navigation.back()
                } else {
                    browser.tabs.active().navigation.forward()
                }
            };
            if let Some(target) = target {
                request_scan(&state, target, &address, &status);
            }
        });
        window.add_action(&action);
        action.set_enabled(false);
        let detailed = format!("win.{name}");
        app.set_accels_for_action(&detailed, &[accel]);
    }
    navigation_history::install(&window, &history, &views, &state, &model, {
        let (state, address, status, bar, views) = (
            Rc::downgrade(&state),
            address.downgrade(),
            status.downgrade(),
            location_bar.downgrade(),
            views.downgrade(),
        );
        let remote = remote.clone();
        move |target| {
            let target = match target {
                navigation_history::Target::Native(target) => target,
                navigation_history::Target::Remote(index, location) => {
                    remote.visit(location, Some(index));
                    return;
                }
            };
            let (Some(state), Some(address), Some(status)) =
                (state.upgrade(), address.upgrade(), status.upgrade())
            else {
                return;
            };
            if request_directory_scan(&state, target, &address, &status, None, false) {
                if let Some(bar) = bar.upgrade() {
                    bar.set_visible_child_name("path");
                }
                focus_current_view(&views);
            }
        }
    });

    let mkdir_action = gtk::gio::SimpleAction::new("new-folder", None);
    let weak_window = window.downgrade();
    let (mkdir_state, mkdir_status) = (state.clone(), status.clone());
    let remote_for_mkdir = remote.clone();
    let remote_mkdir_writer = remote_writer.clone();
    mkdir_action.connect_activate(move |_, _| {
        if mkdir_state.borrow().in_knowledge() {
            return;
        }
        if remote_for_mkdir.location().is_some() {
            remote_mkdir_writer.create_directory();
            return;
        }
        if let Some(window) = weak_window.upgrade()
            && !comparison::has_focus(&window)
        {
            show_name_dialog(&window, &mkdir_state, &mkdir_status, Mutation::NewFolder);
        }
    });
    window.add_action(&mkdir_action);
    app.set_accels_for_action("win.new-folder", &["<Control><Shift>n"]);
    let mkfile_action = gtk::gio::SimpleAction::new("new-file", None);
    let weak_window = window.downgrade();
    let (mkfile_state, mkfile_status) = (state.clone(), status.clone());
    mkfile_action.connect_activate(move |_, _| {
        if let Some(window) = weak_window.upgrade()
            && !mkfile_state.borrow().in_knowledge()
            && !comparison::has_focus(&window)
        {
            show_name_dialog(&window, &mkfile_state, &mkfile_status, Mutation::NewFile);
        }
    });
    window.add_action(&mkfile_action);
    app.set_accels_for_action("win.new-file", &["<Control><Alt>n"]);
    let symlink_action = gtk::gio::SimpleAction::new("new-symlink", None);
    {
        let weak_window = window.downgrade();
        let (state, status, selection) = (state.clone(), status.clone(), selection.clone());
        symlink_action.connect_activate(move |_, _| {
            if let Some(window) = weak_window.upgrade()
                && !state.borrow().in_knowledge()
                && !comparison::has_focus(&window)
            {
                let prefill = if selection.selection().size() == 1 {
                    let browser = state.borrow();
                    browser
                        .entries
                        .get(selection.selected() as usize)
                        .map(|entry| entry.name.clone())
                } else {
                    None
                };
                show_name_dialog(
                    &window,
                    &state,
                    &status,
                    Mutation::NewSymlink(prefill.unwrap_or_default()),
                );
            }
        });
    }
    window.add_action(&symlink_action);

    let reveal_symlink = gtk::gio::SimpleAction::new("reveal-symlink-target", None);
    {
        let weak_window = window.downgrade();
        let (state, selection, address, status, copy_status) = (
            state.clone(),
            selection.clone(),
            address.clone(),
            status.clone(),
            copy_status.clone(),
        );
        reveal_symlink.connect_activate(move |_, _| {
            let Some(window) = weak_window.upgrade() else {
                return;
            };
            if comparison::has_focus(&window) || selection.selection().size() != 1 {
                return;
            }
            let target = {
                let browser = state.borrow();
                if browser.pending.is_some() {
                    return;
                }
                let Some(parent) = browser.parent.clone() else {
                    return;
                };
                let Some(entry) = browser.entries.get(selection.selected() as usize) else {
                    return;
                };
                if entry.kind != FileKind::Symlink {
                    return;
                }
                let Some(identity) = entry.identity else {
                    return;
                };
                (parent, browser.path().clone(), entry.name.clone(), identity)
            };
            let (parent, displayed, name, identity) = target;
            let (send, receive) = futures_channel::oneshot::channel();
            if thread::Builder::new()
                .name("jwm-symlink-target".into())
                .spawn(move || {
                    let _ = send.send(parent.resolve_symlink_target(&displayed, &name, identity));
                })
                .is_err()
            {
                copy_ui::notice(&copy_status, "无法解析符号链接目标。");
                return;
            }
            let (state, address, status, copy_status) = (
                Rc::downgrade(&state),
                address.downgrade(),
                status.downgrade(),
                copy_status.downgrade(),
            );
            glib::spawn_future_local(async move {
                let Ok(result) = receive.await else {
                    return;
                };
                let (Some(state), Some(address), Some(status), Some(copy_status)) = (
                    state.upgrade(),
                    address.upgrade(),
                    status.upgrade(),
                    copy_status.upgrade(),
                ) else {
                    return;
                };
                match result {
                    Ok(resolved) => {
                        copy_ui::notice(
                            &copy_status,
                            &format!(
                                "已定位链接目标：{}",
                                trash_ui::display_path(resolved.target.as_os_str())
                            ),
                        );
                        request_scan(
                            &state,
                            Destination::VisitReveal {
                                path: resolved.parent,
                                name: resolved.name,
                            },
                            &address,
                            &status,
                        );
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        copy_ui::notice(&copy_status, "符号链接目标不存在（已断开）。");
                    }
                    Err(error) => {
                        copy_ui::notice(&copy_status, &format!("无法定位链接目标：{error}"));
                    }
                }
            });
        });
    }
    window.add_action(&reveal_symlink);
    let rename = gtk::gio::SimpleAction::new("rename", None);
    let weak_window = window.downgrade();
    let (rename_state, rename_status) = (state.clone(), status.clone());
    let rename_selection = selection.clone();
    let rename_batch_status = copy_status.clone();
    let (rename_remote, rename_writer) = (remote.clone(), remote_writer.clone());
    rename.connect_activate(move |_, _| {
        let Some(window) = weak_window.upgrade() else {
            return;
        };
        if comparison::has_focus(&window) || rename_state.borrow().in_knowledge() {
            return;
        }
        if rename_remote.location().is_some() {
            if !gtk::prelude::GtkWindowExt::focus(&window)
                .is_some_and(|focus| focus.is::<gtk::Editable>() || focus.is::<gtk::TextView>())
            {
                rename_writer.rename_selection();
            }
            return;
        }
        if rename_selection.selection().size() > 1 {
            rename_batch_ui::show(
                &window,
                &rename_state,
                &rename_selection,
                &rename_batch_status,
            );
            return;
        }
        let target = {
            let browser = rename_state.borrow();
            if browser.pending.is_some() {
                return;
            }
            browser
                .entries
                .get(rename_selection.selected() as usize)
                .and_then(|entry| Some((entry.name.clone(), entry.identity?, entry.kind)))
        };
        if let Some((source, identity, kind)) = target {
            show_name_dialog(
                &window,
                &rename_state,
                &rename_status,
                Mutation::Rename {
                    source,
                    identity,
                    kind,
                },
            );
        } else {
            rename_status.set_text("请先选择一个项目。");
        }
    });
    window.add_action(&rename);
    app.set_accels_for_action("win.rename", &["F2"]);
    rename_batch_ui::install(&window, &state, &selection, &copy_status);

    let undo = gio::SimpleAction::new("undo-rename", None);
    undo.connect_activate({
        let (state, status, copy_status) = (state.clone(), status.clone(), copy_status.clone());
        move |_, _| {
            if matches!(
                state.borrow().rename_undo.as_ref(),
                Some(RenameUndo::Batch(_))
            ) {
                rename_undo_ui::start_batch(&state, &copy_status);
            } else {
                start_undo_rename(&state, &status);
            }
        }
    });
    window.add_action(&undo);

    let new_window = gio::SimpleAction::new("new-window", None);
    new_window.connect_activate({
        let (window, state, status) = (window.downgrade(), state.clone(), status.clone());
        let (home, special, copy_buffer) =
            (home.to_path_buf(), special.to_vec(), copy_buffer.clone());
        move |_, _| {
            let Some(app) = window.upgrade().and_then(|window| window.application()) else {
                return;
            };
            if browser_window_count(&app) >= WINDOW_LIMIT {
                status.set_text(&format!("最多可打开 {WINDOW_LIMIT} 个文件窗口。"));
                return;
            }
            let (path, remote) = {
                let browser = state.borrow();
                if browser.dialog_open {
                    return;
                }
                // Follow the committed directory, not a typed or pending path.
                (browser.path().clone(), browser.tabs.active().remote.clone())
            };
            if let Some(remote) = remote {
                open_window_with_tabs(
                    &app,
                    Tabs::new_remote(remote.location().clone()),
                    &home,
                    &special,
                    &copy_buffer,
                    None,
                );
            } else {
                open_window(&app, &path, &home, &special, &copy_buffer);
            }
        }
    });
    window.add_action(&new_window);
    app.set_accels_for_action("win.new-window", &["<Control>n"]);

    {
        const PINNED_CLOSE: &str = "标签页已固定，取消固定后可关闭。";
        let pin_current = tabs.pin_current.clone();
        let (places, locations) = (places.clone(), locations.clone());
        let (tab_state, tabs, breadcrumb, weak_window) = (
            state.clone(),
            Rc::downgrade(&tabs),
            breadcrumb.clone(),
            window.downgrade(),
        );
        let tab_notice = copy_status.clone();
        let (address, status, location_bar, views, model, tab_selection) = (
            address.clone(),
            status.clone(),
            location_bar.downgrade(),
            views.downgrade(),
            model.clone(),
            selection.clone(),
        );
        let remote = remote.clone();
        let finder = finder.clone();
        let open_tab = move |name: &str, parameter: Option<&glib::Variant>| {
            let (state, selection) = (&tab_state, &tab_selection);
            let (Some(window), Some(tabs)) = (weak_window.upgrade(), tabs.upgrade()) else {
                return;
            };
            if name == "reopen-closed-tab" && !window.is_mapped() {
                return;
            }
            let target = {
                let mut browser = state.borrow_mut();
                if browser.dialog_open {
                    return;
                }
                browser.remember_view(&selection.selection());
                let active = browser.tabs.active_id();
                let tab_id = parameter
                    .and_then(glib::Variant::get::<u64>)
                    .map(TabId::from_action_parameter);
                let reopening = match name {
                    "reopen-tab" => browser.tabs.closed_tabs().next(),
                    "reopen-closed-tab" => browser
                        .tabs
                        .closed_tabs()
                        .find(|(id, _)| Some(*id) == tab_id),
                    _ => None,
                };
                if reopening.is_some_and(|(_, path)| device_release::is_preparing(path)) {
                    status.set_text(device_release::PREPARING);
                    return;
                }
                let open_path = if name == "open-path-in-tab" {
                    #[cfg(unix)]
                    let path = parameter
                        .and_then(glib::Variant::get::<Vec<u8>>)
                        .filter(|bytes| !bytes.is_empty())
                        .map(|bytes| {
                            use std::os::unix::ffi::OsStringExt;
                            PathBuf::from(OsString::from_vec(bytes))
                        });
                    #[cfg(not(unix))]
                    let path = parameter
                        .and_then(glib::Variant::get::<Vec<u8>>)
                        .and_then(|bytes| String::from_utf8(bytes).ok())
                        .filter(|s| !s.is_empty())
                        .map(PathBuf::from);
                    if path.as_deref().is_some_and(device_release::is_preparing) {
                        status.set_text(device_release::PREPARING);
                        return;
                    }
                    path
                } else {
                    None
                };
                let changed = match name {
                    "new-tab" => browser.tabs.new_next(),
                    "open-path-in-tab" => {
                        open_path.is_some_and(|path| browser.tabs.new_next_at(path))
                    }
                    "duplicate-current-tab" => browser.tabs.duplicate_after(active),
                    "duplicate-tab-by-id" => {
                        tab_id.is_some_and(|id| browser.tabs.duplicate_after(id))
                    }
                    "pin-current-tab" => {
                        let pinned = parameter
                            .and_then(glib::Variant::get::<bool>)
                            .unwrap_or(!browser.tabs.active().pinned);
                        browser.tabs.set_pinned(active, pinned)
                    }
                    "toggle-pin-tab" => tab_id.is_some_and(|id| {
                        browser
                            .tabs
                            .tab(id)
                            .map(|tab| !tab.pinned)
                            .is_some_and(|pinned| browser.tabs.set_pinned(id, pinned))
                    }),
                    "close-tab" => browser.tabs.close_active(),
                    "close-tab-by-id" => tab_id.is_some_and(|id| browser.tabs.close(id)),
                    "detach-tab-by-id" => tab_id.is_some_and(|id| browser.tabs.detach(id)),
                    "close-other-tabs" => tab_id.is_some_and(|id| browser.tabs.close_others(id)),
                    "close-tabs-to-right" => tab_id.is_some_and(|id| browser.tabs.close_right(id)),
                    "move-tab" => parameter
                        .and_then(glib::Variant::get::<(u64, u64, bool)>)
                        .is_some_and(|(source, target, after)| {
                            browser.tabs.move_tab(
                                TabId::from_action_parameter(source),
                                TabId::from_action_parameter(target),
                                after,
                            )
                        }),
                    "reopen-tab" => browser.tabs.reopen_latest(),
                    "reopen-closed-tab" => tab_id.is_some_and(|id| browser.tabs.reopen_closed(id)),
                    "next-tab" => browser.tabs.cycle(false),
                    "previous-tab" => browser.tabs.cycle(true),
                    "activate-tab" => tab_id.is_some_and(|id| browser.tabs.activate(id)),
                    _ => false,
                };
                if !changed {
                    match name {
                        "new-tab" | "open-path-in-tab" | "duplicate-current-tab" => {
                            status.set_text("最多可打开 16 个标签页。");
                        }
                        "reopen-tab" | "reopen-closed-tab" if browser.tabs.is_full() => {
                            status.set_text("最多可打开 16 个标签页。");
                        }
                        "reopen-tab" => status.set_text("此窗口没有可恢复的标签页。"),
                        "reopen-closed-tab" => status.set_text("这条关闭记录已失效。"),
                        "close-tab" | "close-tab-by-id"
                            if browser
                                .tabs
                                .tab(tab_id.unwrap_or(active))
                                .is_some_and(|tab| tab.pinned) =>
                        {
                            copy_ui::notice(&tab_notice, PINNED_CLOSE);
                        }
                        _ => {}
                    }
                    return;
                }
                if browser.tabs.active_id() == active {
                    drop(browser);
                    tabs.sync(&state.borrow().tabs);
                    if matches!(name, "pin-current-tab" | "toggle-pin-tab")
                        && tab_notice.text() == PINNED_CLOSE
                    {
                        copy_ui::notice(&tab_notice, "");
                    }
                    return;
                }
                let target = browser
                    .tabs
                    .active()
                    .remote
                    .is_none()
                    .then(|| browser.current_tab_destination());
                // Reload using the shared scanner. A tab holds navigation and
                // view observations, so the old rows and handle can be released.
                browser.cancel_remote();
                if target.is_none() {
                    browser.pending = None;
                    drop(browser.worker.release_directory());
                }
                browser.entries = Arc::default();
                browser.invalidate_directory();
                target
            };
            finder.activate_tab();
            let Some(target) = target else {
                remote.show_active();
                return;
            };
            remote.show_local();
            let path = target.path().to_path_buf();
            request_scan(state, target, &address, &status);
            tabs.sync(&state.borrow().tabs);
            browser_toolbar::sync_navigation(&window, &state.borrow().tabs.active().navigation);
            breadcrumb.show(&path);
            browser_chrome::show_place(&places, &locations, &path);
            window.set_title(Some("JWM Files · 正在读取"));
            if let Some(location_bar) = location_bar.upgrade() {
                location_bar.set_visible_child_name("path");
            }
            selection.set_selected(gtk::INVALID_LIST_POSITION);
            model.replace(Arc::default());
            focus_current_view(&views);
        };
        for (name, accel) in [
            ("new-tab", "<Control>t"),
            ("open-path-in-tab", ""),
            ("duplicate-current-tab", ""),
            ("duplicate-tab-by-id", ""),
            ("close-tab", "<Control>w"),
            ("reopen-tab", "<Control><Shift>t"),
            ("reopen-closed-tab", ""),
            ("next-tab", "<Control>Page_Down"),
            ("previous-tab", "<Control>Page_Up"),
            ("activate-tab", ""),
            ("close-tab-by-id", ""),
            ("toggle-pin-tab", ""),
            ("close-other-tabs", ""),
            ("close-tabs-to-right", ""),
            ("move-tab", ""),
        ] {
            let parameter = match name {
                "activate-tab"
                | "close-tab-by-id"
                | "close-other-tabs"
                | "close-tabs-to-right"
                | "duplicate-tab-by-id"
                | "toggle-pin-tab"
                | "reopen-closed-tab" => Some(glib::VariantTy::UINT64),
                "move-tab" => Some(glib::VariantTy::new("(ttb)").expect("tab move parameter")),
                "open-path-in-tab" => Some(glib::VariantTy::new("ay").expect("tab path parameter")),
                _ => None,
            };
            let action = gio::SimpleAction::new(name, parameter);
            let open_tab = open_tab.clone();
            action.connect_activate(move |_, parameter| {
                if name == "reopen-closed-tab" {
                    // Let GTK finish the submenu activation before changing the strip.
                    let (open_tab, parameter) = (open_tab.clone(), parameter.cloned());
                    glib::idle_add_local_once(move || open_tab(name, parameter.as_ref()));
                } else {
                    open_tab(name, parameter);
                }
            });
            window.add_action(&action);
            if !accel.is_empty() {
                app.set_accels_for_action(&format!("win.{name}"), &[accel]);
            }
        }
        pin_current.connect_activate({
            let open_tab = open_tab.clone();
            move |_, _| open_tab("pin-current-tab", None)
        });
        pin_current.connect_change_state({
            let open_tab = open_tab.clone();
            move |_, pinned| open_tab("pin-current-tab", pinned)
        });
        window.add_action(&pin_current);
        for digit in 1u8..=9 {
            let action_name = format!("jump-tab-{digit}");
            let action = gio::SimpleAction::new(&action_name, None);
            let (state_ref, win_ref) = (state.clone(), window.downgrade());
            action.connect_activate(move |_, _| {
                let target_id = {
                    let browser = state_ref.borrow();
                    let ids: Vec<_> = browser.tabs.iter().map(|(id, _)| id).collect();
                    if digit == 9 && ids.len() > 9 {
                        ids.last().copied()
                    } else {
                        ids.get(usize::from(digit - 1)).copied()
                    }
                };
                if let (Some(id), Some(win)) = (target_id, win_ref.upgrade()) {
                    let _ = WidgetExt::activate_action(
                        &win,
                        "win.activate-tab",
                        Some(&id.action_parameter().to_variant()),
                    );
                }
            });
            window.add_action(&action);
            app.set_accels_for_action(&format!("win.{action_name}"), &[&format!("<Alt>{digit}")]);
        }
        let detach = move |id: TabId| {
            open_tab(
                "detach-tab-by-id",
                Some(&id.action_parameter().to_variant()),
            );
        };
        let (home, special, copy_buffer) =
            (home.to_path_buf(), special.to_vec(), copy_buffer.clone());
        tab_transfer::install(
            &window,
            &state,
            &selection,
            &copy_status,
            &view_toggle,
            detach,
            move |app, tabs, transfer| {
                open_window_for_tabs(
                    app,
                    tabs,
                    &home,
                    &special,
                    &copy_buffer,
                    None,
                    Some(transfer),
                );
            },
        );
    }

    {
        let state = state.clone();
        window.connect_close_request(move |_| {
            let mut state = state.borrow_mut();
            state.cancel_remote();
            if let Some(active) = state.activation.take() {
                active.cancel.cancel();
            }
            if let Some(transfer) = state.mutation.as_ref().and_then(|work| work.copy.as_ref()) {
                transfer.request_cancel(jwm_file_ops::CancellationOrigin::System);
            }
            state.transfer_queue.close();
            glib::Propagation::Proceed
        });
    }
    if initial_remote {
        remote.show_active();
    } else {
        address.set_text(&native_path::path_text(&initial).0);
        status.set_text("正在读取目录…");
    }
    let weak_window = window.downgrade();
    let weak_primary = views.downgrade();
    let hidden_on_commit = hidden.downgrade();
    let list_on_reveal = view_toggle.downgrade();
    let location_on_reveal = location_bar.downgrade();
    // Associate each reveal only with its own scan, never a later visit.
    reveal_pending
        .replace(initial_scan.zip(reveal.map(|request| request.tracked(&reveal_in_flight))));
    let reveal_on_destroy = reveal_pending.clone();
    let receiving_transfer = transfer.is_some();
    let transfer_pending = Rc::new(RefCell::new(transfer));
    let transfer_on_destroy = transfer_pending.clone();
    let process = move || {
        let Some(window) = weak_window.upgrade() else {
            return glib::ControlFlow::Break;
        };
        let mut browser = state.borrow_mut();
        if browser
            .pending
            .as_ref()
            .is_none_or(|(id, _)| Some(*id) != initial_scan)
            && let Some(transfer) = transfer_pending.take()
        {
            drop(browser);
            transfer.finish(Err(tab_transfer::DIRECTORY_CHANGED));
            window.destroy();
            return glib::ControlFlow::Break;
        }
        if reveal_pending
            .borrow()
            .as_ref()
            .is_some_and(|(id, request)| {
                request.expired()
                    || request
                        .expected_selection
                        .as_ref()
                        .is_some_and(|expected| !expected.equals(&selection.selection()))
                    || browser
                        .pending
                        .as_ref()
                        .is_none_or(|(current, _)| current != id)
            })
        {
            reveal_pending.take();
        }
        queue_panel.update(&browser.transfer_queue);
        let mut replaced = false;
        let mut can_splice = false;
        let mut restore_selection = None;
        let mut restore_scroll = None;
        let mut reveal_selection = None;
        let mut reveal_hidden_outputs = false;
        let mut reveal_into_tab = false;
        let mut background_startup = None;
        let mut location_feedback = None;
        if let Some((reply, watch)) = browser.worker.take_reply_for_commit()
            && browser
                .pending
                .as_ref()
                .is_some_and(|(id, _)| *id == reply.id)
            && let Some((id, requested)) = browser.pending.take()
        {
            let automatic = browser.automatic_scan.take() == Some(id);
            let requested_item = reveal_pending.take().filter(|(initial, _)| *initial == id);
            let output_feedback = requested.location_feedback();
            match reply.result {
                Ok(snapshot) => {
                    let wrong_transfer_directory =
                        transfer_pending.borrow().as_ref().is_some_and(|transfer| {
                            !transfer.matches_directory(snapshot.local_parent.as_deref())
                        });
                    if wrong_transfer_directory && let Some(transfer) = transfer_pending.take() {
                        drop(browser);
                        transfer.finish(Err(tab_transfer::DIRECTORY_CHANGED));
                        window.destroy();
                        return glib::ControlFlow::Break;
                    }
                    if automatic
                        && browser
                            .parent
                            .as_ref()
                            .zip(snapshot.local_parent.as_ref())
                            .is_some_and(|(old, new)| old.identity() == new.identity())
                    {
                        let selected = selection.selection();
                        let (before, selected) = browser.selection_snapshot(&selected);
                        let rows = selection::restore_rows(
                            before,
                            &snapshot.entries,
                            selected,
                            browser.committed_order,
                            browser.order,
                        );
                        restore_selection = Some((rows, id));
                        if requested_item.is_none() {
                            if browser.committed_order == browser.order
                                && (browser.folder_filter.is_some()
                                    || model.splits_replacement(snapshot.entries.len()))
                            {
                                restore_scroll = Some((browser.view_offsets(), id));
                            }
                            // A different sort can move just a few entries.
                            // The model verifies both unchanged ranges and
                            // the retained selection before reusing any row.
                            can_splice = matches!(requested, Destination::Refresh { .. })
                                && browser.folder_filter.is_none()
                                && !browser.tabs.active().finder.needs_projection()
                                && model.represents(&browser.entries);
                        }
                    }
                    let reveal_rows = requested_item.as_ref().and_then(|(_, request)| {
                        selection::reveal_rows(
                            &snapshot.entries,
                            browser.order,
                            &request.names,
                            |entry| {
                                request.indexed.as_ref().is_none_or(|indexed| {
                                    indexed.matches(snapshot.local_parent.as_deref(), entry)
                                })
                            },
                        )
                    });
                    if reveal_rows.is_none()
                        && requested_item
                            .as_ref()
                            .is_some_and(|(_, request)| request.indexed.is_some())
                    {
                        address.set_text(&native_path::path_text(browser.path()).0);
                        status.set_text("文件已变化或不能定位，请重新搜索。");
                        browser.wake.signal();
                        if let Some((_, request)) = requested_item {
                            request.reply(Err(index_search_ui::CHANGED_ITEM));
                        }
                        return glib::ControlFlow::Continue;
                    }
                    let output_rows = if let Destination::ObservedOutputs {
                        entries, kind, ..
                    } = &requested
                    {
                        let names = entries
                            .iter()
                            .map(|output| output.name.clone())
                            .collect::<Vec<_>>();
                        let rows = snapshot.local_parent.as_ref().and_then(|_| {
                            selection::reveal_rows(
                                &snapshot.entries,
                                browser.order,
                                &names,
                                |entry| {
                                    entries.iter().any(|output| {
                                        entry.name == output.name
                                            && entry.kind == output.kind
                                            && entry.identity == Some(output.identity)
                                    })
                                },
                            )
                        });
                        if rows.is_none() {
                            address.set_text(&native_path::path_text(browser.path()).0);
                            let message = match kind {
                                navigation::LocateKind::Copies => "副本已变化，无法定位。",
                                navigation::LocateKind::Moves => "移动结果已变化，无法定位。",
                                navigation::LocateKind::Renames => "重命名结果已变化，无法定位。",
                                navigation::LocateKind::Restores => "恢复结果已变化，无法定位。",
                            };
                            status.set_text(message);
                            let order = browser.committed_order;
                            browser.order = order;
                            browser.wake.signal();
                            drop(browser);
                            primary_list::sync_order(&order_action, order);
                            listing_preview.restore();
                            if let Some(feedback) = output_feedback {
                                feedback(Err(message));
                            }
                            return glib::ControlFlow::Continue;
                        }
                        location_feedback = output_feedback;
                        rows
                    } else {
                        None
                    };
                    let created_rows = match &requested {
                        Destination::RefreshReveal { name, .. }
                        | Destination::VisitReveal { name, .. }
                            if snapshot.local_parent.is_some() =>
                        {
                            selection::reveal_rows(
                                &snapshot.entries,
                                browser.order,
                                std::slice::from_ref(name),
                                |_| true,
                            )
                        }
                        _ => None,
                    };
                    let exited_rows = match &requested {
                        Destination::Parent {
                            child, identity, ..
                        } if snapshot.local_parent.is_some()
                            && browser
                                .parent
                                .as_ref()
                                .is_some_and(|parent| parent.identity() == *identity) =>
                        {
                            selection::reveal_rows(
                                &snapshot.entries,
                                browser.order,
                                std::slice::from_ref(child),
                                |entry| {
                                    entry.kind == FileKind::Directory
                                        && entry.identity == Some(*identity)
                                },
                            )
                        }
                        _ => None,
                    };
                    let path = requested.path().to_path_buf();
                    let new_tab = matches!(
                        requested,
                        Destination::NewTab { .. }
                            | Destination::NewTabs { .. }
                            | Destination::IndexedRevealTab { .. }
                    );
                    let includes_hidden_outputs = requested.includes_hidden_outputs();
                    let requested = match requested {
                        Destination::IndexedRevealTab {
                            origin,
                            selection_epoch,
                            ..
                        } => {
                            if browser.tabs.active_id() != origin
                                || browser.selection_epoch.get() != selection_epoch
                                || browser.dialog_open
                                || device_release::is_preparing(&path)
                                || requested_item.is_none()
                                || snapshot.local_parent.is_none()
                            {
                                let message = "未完成定位，当前标签页已保留。";
                                status.set_text(message);
                                browser.wake.signal();
                                if let Some((_, request)) = requested_item {
                                    request.reply(Err(message));
                                }
                                return glib::ControlFlow::Continue;
                            }
                            browser.remember_view(&selection.selection());
                            if !browser.tabs.new_next_at(path.clone()) {
                                let message = "最多可打开 16 个标签页，请关闭一个后重试。";
                                status.set_text(message);
                                browser.wake.signal();
                                if let Some((_, request)) = requested_item {
                                    request.reply(Err(message));
                                }
                                return glib::ControlFlow::Continue;
                            }
                            reveal_into_tab = true;
                            Destination::Visit(path.clone())
                        }
                        Destination::RevealTab {
                            directory,
                            tab,
                            origin,
                            selection_epoch,
                            startup,
                            ..
                        } => {
                            let current = browser.tabs.active_id() == origin
                                && browser.selection_epoch.get() == selection_epoch
                                && !browser.dialog_open
                                && !device_release::is_preparing(&path)
                                && browser
                                    .tabs
                                    .tab(tab)
                                    .is_some_and(|record| directory.matches(record));
                            if !current
                                || requested_item
                                    .as_ref()
                                    .is_none_or(|(_, request)| request.expired())
                                || reveal_rows.is_none()
                                || snapshot.local_parent.is_none()
                            {
                                let message =
                                    if current && requested_item.is_some() && reveal_rows.is_none()
                                    {
                                        "A requested native item was not found in its parent folder"
                                    } else {
                                        "The background tab reveal was cancelled"
                                    };
                                status.set_text("无法定位该文件，当前标签页已保留。");
                                browser.wake.signal();
                                drop(browser);
                                if let Some((_, request)) = requested_item {
                                    request.reply(Err(message));
                                }
                                return glib::ControlFlow::Continue;
                            }
                            browser.remember_view(&selection.selection());
                            if !browser.tabs.activate(tab) {
                                status.set_text("无法切换到要定位的标签页。");
                                browser.wake.signal();
                                return glib::ControlFlow::Continue;
                            }
                            reveal_into_tab = true;
                            background_startup = Some(startup);
                            Destination::Visit(path.clone())
                        }
                        Destination::NewTab {
                            origin,
                            selection: expected,
                            ..
                        } => {
                            if browser.tabs.active_id() != origin
                                || !expected.equals(&selection.selection())
                            {
                                status.set_text("选区已变化，未打开新标签页。");
                                browser.wake.signal();
                                return glib::ControlFlow::Continue;
                            }
                            browser.remember_view(&selection.selection());
                            if !browser.tabs.new_next_at(path.clone()) {
                                status.set_text("最多可打开 16 个标签页。");
                                browser.wake.signal();
                                return glib::ControlFlow::Continue;
                            }
                            Destination::Visit(path.clone())
                        }
                        Destination::NewTabs {
                            origin,
                            selection: expected,
                            selection_epoch,
                            following,
                            ..
                        } => {
                            if browser.tabs.active_id() != origin
                                || browser.selection_epoch.get() != selection_epoch
                                || !expected.equals(&selection.selection())
                            {
                                status.set_text("选区已变化，未打开新标签页。");
                                browser.wake.signal();
                                return glib::ControlFlow::Continue;
                            }
                            if device_release::is_preparing(&path)
                                || following
                                    .iter()
                                    .any(|folder| device_release::is_preparing(folder.path()))
                            {
                                status.set_text(device_release::PREPARING);
                                browser.wake.signal();
                                return glib::ControlFlow::Continue;
                            }
                            browser.remember_view(&selection.selection());
                            if !browser.tabs.insert_verified_block(path.clone(), following) {
                                status.set_text("最多可打开 16 个标签页。");
                                browser.wake.signal();
                                return glib::ControlFlow::Continue;
                            }
                            Destination::Visit(path.clone())
                        }
                        requested => requested,
                    };
                    let history = matches!(requested, Destination::History { .. });
                    let resume_view = browser.parent.is_none() || history;
                    if history || path != *browser.path() {
                        browser.remember_view(&selection.selection());
                    }
                    let order = browser.order;
                    let tab = browser.tabs.active_mut();
                    if !tab.navigation.accept(requested) {
                        browser.wake.signal();
                        drop(browser);
                        listing_preview.restore();
                        return glib::ControlFlow::Continue;
                    }
                    if resume_view
                        && requested_item.is_none()
                        && let Some(view) = tab.navigation.current_view()
                        && snapshot
                            .local_parent
                            .as_ref()
                            .is_some_and(|parent| parent.identity() == view.parent)
                    {
                        let rows = view.selection.rows_for(&snapshot.entries, order);
                        restore_selection = Some((rows, id));
                        if view.order == order {
                            restore_scroll = Some((view.offsets, id));
                        }
                    }
                    tab.path = path;
                    tab.remote = None;
                    tab.first_open = None;
                    tab.observed_directory = reply.observed_directory;
                    if new_tab || background_startup.is_some() {
                        address.set_text(&native_path::path_text(&tab.path).0);
                    }
                    watch.commit();
                    browser.active_scan = Some(id);
                    browser.reload_due = None;
                    browser.folder_filter = None;
                    browser.entries = Arc::new(snapshot.entries);
                    browser.committed_order = browser.order;
                    browser.parent = snapshot.local_parent;
                    if let Some(space) = snapshot.storage_space {
                        let available = glib::format_size_full(
                            space.available_bytes,
                            glib::FormatSizeFlags::IEC_UNITS,
                        );
                        let total = glib::format_size_full(
                            space.total_bytes,
                            glib::FormatSizeFlags::IEC_UNITS,
                        );
                        let used = space.total_bytes.saturating_sub(space.available_bytes);
                        let used_pct =
                            ((u128::from(used) * 100) / u128::from(space.total_bytes)).min(100);
                        browser.disk_space.set_text(&format!("可用 {available}"));
                        browser.disk_space.set_tooltip_text(Some(&format!(
                            "可用：{available} / 总计：{total}（已用 {used_pct}%）"
                        )));
                        if used_pct >= 90 {
                            browser.disk_space.add_css_class("jwm-disk-space-low");
                        } else {
                            browser.disk_space.remove_css_class("jwm-disk-space-low");
                        }
                        browser.disk_space.set_visible(true);
                    } else {
                        browser.disk_space.remove_css_class("jwm-disk-space-low");
                        browser.disk_space.set_visible(false);
                    }
                    if includes_hidden_outputs {
                        browser.show_hidden = true;
                        reveal_hidden_outputs = true;
                    }
                    replaced = true;
                    if browser.entries.is_empty()
                        && snapshot.skipped_entries == 0
                        && browser.parent.is_some()
                    {
                        browser.empty_folder.show(browser.show_hidden);
                    }
                    let (mut dirs, mut regulars, mut links, mut others) =
                        (0usize, 0usize, 0usize, 0usize);
                    for entry in browser.entries.iter() {
                        match entry.kind {
                            FileKind::Directory => dirs += 1,
                            FileKind::Regular => regulars += 1,
                            FileKind::Symlink => links += 1,
                            FileKind::Other => others += 1,
                        }
                    }
                    let mut breakdown = Vec::new();
                    if dirs > 0 {
                        breakdown.push(format!("{dirs} 个文件夹"));
                    }
                    if regulars > 0 {
                        breakdown.push(format!("{regulars} 个文件"));
                    }
                    if links > 0 {
                        breakdown.push(format!("{links} 个链接"));
                    }
                    if others > 0 {
                        breakdown.push(format!("{others} 个其他项"));
                    }
                    if breakdown.is_empty() {
                        status.set_tooltip_text(Some("当前目录没有可见项目"));
                    } else {
                        status.set_tooltip_text(Some(&format!(
                            "共 {} 项（{}）",
                            browser.entries.len(),
                            breakdown.join("，")
                        )));
                    }
                    let base = format!("{} 项", browser.entries.len());
                    let label = if snapshot.skipped_entries == 0 {
                        base
                    } else {
                        format!("{base} · {} 项读取失败", snapshot.skipped_entries)
                    };
                    if let Some((_, request)) = requested_item {
                        if let Some((anchor, rows)) = reveal_rows {
                            restore_selection = None;
                            reveal_selection = Some((Some(request), anchor, rows, id));
                            status.set_text(&label);
                        } else {
                            status.set_text(&format!("{label} · 未找到要定位的项目"));
                            request.reply(Err(
                                "A requested native item was not found in its parent folder",
                            ));
                        }
                    } else {
                        if let Some((anchor, rows)) = output_rows.or(exited_rows).or(created_rows) {
                            restore_selection = None;
                            restore_scroll = None;
                            reveal_selection = Some((None, anchor, rows, id));
                        }
                        status.set_text(&label);
                    }
                    window.set_title(Some(&crate::browser_title(browser.path().as_os_str())));
                }
                Err(error) => {
                    if let Some(transfer) = transfer_pending.take() {
                        drop(browser);
                        transfer.finish(Err(tab_transfer::DIRECTORY_CHANGED));
                        window.destroy();
                        return glib::ControlFlow::Break;
                    }
                    if !preserve_location_edit(&requested, &address) {
                        address.set_text(&native_path::path_text(browser.path()).0);
                    }
                    let failed_background = matches!(&requested, Destination::RevealTab { .. });
                    let failed_indexed = matches!(&requested, Destination::IndexedRevealTab { .. });
                    match requested {
                        Destination::Refresh { .. } | Destination::RefreshReveal { .. } => {
                            browser.invalidate_directory();
                            drop(browser.worker.release_directory());
                            selection.set_selected(gtk::INVALID_LIST_POSITION);
                            status.set_text("目录已移动或不可用，请刷新或重新打开。");
                        }
                        Destination::Observed(_) | Destination::ObservedOutputs { .. } => {
                            status.set_text("记录中的目标目录已变化或不可访问。");
                        }
                        Destination::NewTab { .. } | Destination::NewTabs { .. } => {
                            status.set_text("文件夹已变化或不可访问，未打开新标签页。");
                        }
                        Destination::RevealTab { .. } => {
                            status.set_text("后台标签页的目录已变化或不可访问。");
                        }
                        Destination::IndexedRevealTab { .. } => {
                            status.set_text(index_search_ui::CHANGED_ITEM);
                        }
                        Destination::FirstOpen(_) => {
                            status.set_text("文件夹已变化或不可访问，未加载标签页。");
                        }
                        _ => status.set_text(&format!("无法读取目录：{error}")),
                    }
                    let restore_remote = browser.tabs.active().remote.is_some();
                    if !restore_remote {
                        browser.order = browser.committed_order;
                    }
                    let order = browser.order;
                    if !restore_remote {
                        window.set_title(Some(&crate::browser_title(browser.path().as_os_str())));
                    }
                    browser.wake.signal();
                    drop(browser);
                    if restore_remote {
                        remote.restore_address();
                    }
                    primary_list::sync_order(&order_action, order);
                    listing_preview.restore();
                    if let Some((_, request)) = requested_item {
                        if failed_indexed {
                            request.reply(Err(index_search_ui::CHANGED_ITEM));
                        } else if failed_background {
                            request.reply(Err(
                                "The background tab directory changed or could not be opened",
                            ));
                        }
                    }
                    if let Some(feedback) = output_feedback {
                        feedback(Err("记录中的目标目录已变化或不可访问。"));
                    }
                    return glib::ControlFlow::Continue;
                }
            }
        }
        if replaced {
            // A reply and a notice/mutation may have shared one wake. Process
            // remaining results in a separate turn after replacing GTK rows.
            browser.wake.signal();
            let path = browser.path().clone();
            let revealing = reveal_selection.is_some();
            if !revealing && browser.tabs.active().finder.needs_projection() {
                let restore = restore_selection.take().map(|(rows, _)| rows);
                let scroll = restore_scroll.take().map(|(offsets, _)| offsets);
                find_in_folder::FilteredView::defer(&mut browser, restore, scroll);
            }
            let entries = browser.entries.clone();
            let home_scope = browser.active_scan.map(|id| (id, browser.tabs.active_id()));
            let pending_home = listing_preview.take_home(&window).filter(|home| {
                home_scope.is_some_and(|scope| home.matches(scope, entries.first()))
            });
            tabs.sync(&browser.tabs);
            browser_toolbar::sync_navigation(&window, &browser.tabs.active().navigation);
            drop(browser);
            remote.show_local();
            if reveal_hidden_outputs && let Some(hidden) = hidden_on_commit.upgrade() {
                hidden.set_active(true);
            }
            if reveal_into_tab {
                if let Some(toggle) = list_on_reveal.upgrade() {
                    toggle.set_active(false);
                }
                if let Some(location) = location_on_reveal.upgrade() {
                    location.set_visible_child_name("path");
                }
            }
            let retain_primary = weak_primary
                .upgrade()
                .is_some_and(|views| primary_has_focus(&window, &views));
            breadcrumb.show(&path);
            browser_chrome::show_place(&places, &locations, &path);
            let position = reveal_selection.as_ref().map(|(_, anchor, _, _)| *anchor);
            reveal_widget.position.set(position);
            reveal_widget.item.set(None);
            reveal_widget.grid_item.set(None);
            if !Arc::ptr_eq(&state.borrow().entries, &entries) {
                return glib::ControlFlow::Continue;
            }
            let retained =
                restore_selection
                    .as_ref()
                    .filter(|_| can_splice)
                    .and_then(|(rows, _)| {
                        model.splice_refresh_with_selection(&entries, &selection, rows)
                    });
            if retained.is_none() {
                selection.set_selected(gtk::INVALID_LIST_POSITION);
                if !Arc::ptr_eq(&state.borrow().entries, &entries) {
                    return glib::ControlFlow::Continue;
                }
            }
            if retained.is_some() || (can_splice && model.splice_refresh(&entries)) {
                // GTK retained the viewport anchors. A delayed scroll would
                // override an intervening gesture or a shifted anchor.
                restore_scroll = None;
            } else {
                initialize_grid.prepare_snapshot(&weak_primary, model.n_items(), entries.len());
                if !Arc::ptr_eq(&state.borrow().entries, &entries) {
                    return glib::ControlFlow::Continue;
                }
                model.replace(entries.clone());
            }
            if !model.represents(&entries) {
                return glib::ControlFlow::Continue;
            }
            listing_preview.restore();
            finder.snapshot_changed(revealing);
            inspector.refresh();
            if retain_primary
                && let Some(views) = weak_primary.upgrade()
                && !primary_has_focus(&window, &views)
            {
                focus_current_view(&weak_primary);
            }
            if let Some(startup) = background_startup {
                if !startup.is_empty() {
                    window.set_startup_id(&startup);
                }
                window.present();
                focus_current_view(&weak_primary);
            }
            // An items-changed handler may have made a newer selection.
            if let Some((rows, id)) = restore_selection
                && !rows.is_empty()
                && retained.as_ref().map_or_else(
                    || selection.selection().is_empty(),
                    |base| !rows.equals(base) && selection.selection().equals(base),
                )
                && {
                    let state = state.borrow();
                    state.active_scan == Some(id) && state.pending.is_none()
                }
            {
                selection.set_selection(&rows, &rows);
            }
            if reveal_selection.is_none()
                && pending_home.is_some()
                && selection.selection().is_empty()
                && listing_preview.list_is_focused(&window)
                && {
                    let state = state.borrow();
                    state.pending.is_none()
                        && state.active_scan.map(|id| (id, state.tabs.active_id())) == home_scope
                }
            {
                selection.select_item(0, true);
            }
            if let Some((offsets, id)) = restore_scroll {
                finder.restore_offsets(offsets, id);
            }
            if let Some((request, anchor, rows, id)) = reveal_selection
                && {
                    let state = state.borrow();
                    state.active_scan == Some(id) && state.pending.is_none()
                }
                && selection.selection().is_empty()
            {
                selection.set_selection(&rows, &rows);
                if selection.selection().equals(&rows)
                    && let Some(feedback) = location_feedback.take()
                {
                    feedback(Ok(()));
                }
                if let Some(views) = weak_primary.upgrade() {
                    let reveal = reveal_widget.clone();
                    let (state, selection) = (Rc::downgrade(&state), selection.downgrade());
                    let paint_deadline = Instant::now() + Duration::from_secs(4);
                    let list_only = request.is_some();
                    let deadline = request
                        .as_ref()
                        .and_then(|request| request.expires)
                        .map_or(paint_deadline, |expires| expires.min(paint_deadline));
                    let request = RefCell::new(request);
                    let last_scroll = Cell::new(None);
                    views.add_tick_callback(move |views, _| {
                        let valid = state.upgrade().zip(selection.upgrade()).filter(
                            |(state, selection)| {
                                let state = state.borrow();
                                state.active_scan == Some(id)
                                    && state.pending.is_none()
                                    && selection.selection().equals(&rows)
                            },
                        );
                        let view = primary_list::active_view(views)
                            .filter(|view| !list_only || view.is::<gtk::ListView>());
                        let visible = view.as_ref().zip(valid.as_ref()).is_some_and(
                            |(view, (_, selection))| {
                                let item = if view.is::<gtk::GridView>() {
                                    reveal.grid_item.upgrade()
                                } else {
                                    reveal.item.upgrade()
                                };
                                item.is_some_and(|item| {
                                    item.position() == anchor
                                        && item.item() == selection.item(anchor)
                                        && item
                                            .child()
                                            .is_some_and(|child| visible_in_file_view(&child, view))
                                })
                            },
                        );
                        let now = Instant::now();
                        if !visible && valid.is_some() && now < deadline {
                            if let Some(view) = view
                                && view.is_mapped()
                                && view
                                    .dynamic_cast_ref::<gtk::Scrollable>()
                                    .and_then(gtk::prelude::ScrollableExt::vadjustment)
                                    .is_some_and(|a| a.page_size() > 0.0)
                                && last_scroll.get().is_none_or(|last| {
                                    now.duration_since(last) >= Duration::from_millis(80)
                                })
                            {
                                // The view may be mapped before it is laid out.
                                let _ = view.activate_action(
                                    "list.scroll-to-item",
                                    Some(&anchor.to_variant()),
                                );
                                last_scroll.set(Some(now));
                            }
                            return glib::ControlFlow::Continue;
                        }
                        if let Some(request) = request.take() {
                            let expired = request.expired();
                            request.reply(if visible && !expired {
                                Ok(())
                            } else {
                                Err("The requested item could not be shown in the active list")
                            });
                        }
                        glib::ControlFlow::Break
                    });
                }
            }
            if let Some(feedback) = location_feedback {
                feedback(Err("当前选区已变化，请重新定位。"));
            }
            if let (Some(transfer), Some(initial_scan)) = (transfer_pending.take(), initial_scan) {
                transfer.present_when_ready(&window, &state, initial_scan);
            }
            return glib::ControlFlow::Continue;
        }
        if let Some(prefix) = browser.worker.take_preview()
            && !browser.tabs.active().finder.needs_projection()
            && browser.pending.as_ref().is_some_and(|(id, requested)| {
                *id == prefix.id && !matches!(requested, Destination::ObservedOutputs { .. })
            })
            && browser.automatic_scan.is_none()
            && reveal_pending
                .borrow()
                .as_ref()
                .is_none_or(|(id, _)| *id != prefix.id)
        {
            // A prefix has no operation context. History, parent FD, selection,
            // reveal completion and the item count change only on a full reply.
            browser.wake.signal();
            let scope = (prefix.id, browser.tabs.active_id());
            drop(browser);
            listing_preview.show(prefix.entries, Some(scope));
            return glib::ControlFlow::Continue;
        }
        let mut worker_lost = false;
        let completed = browser
            .mutation
            .as_ref()
            .and_then(|work| match work.reply.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Disconnected) => {
                    worker_lost = true;
                    let message = if work.operation == copy_ui::MOVE_OPERATION {
                        "移动未返回结果。请检查源和目标，不要直接重试。"
                    } else if work.operation == trash_move_ui::OPERATION {
                        "移到回收站未返回结果。请检查源和回收站，不要直接重试。"
                    } else if work.operation == trash_undo_ui::OPERATION {
                        "撤销未返回结果。请检查原位置和回收站，不要直接重试。"
                    } else if work.operation == rename_batch_ui::OPERATION {
                        "批量重命名未返回结果。请核对当前名称。"
                    } else if work.operation == rename_undo_ui::OPERATION {
                        "批量撤销重命名未返回结果。请核对当前名称。"
                    } else {
                        "文件操作未返回结果，无法确认哪些文件已写入。"
                    };
                    Some(Err(message.into()))
                }
                Err(mpsc::TryRecvError::Empty) => None,
            });
        if let Some(result) = completed
            && let Some(work) = browser.mutation.take()
        {
            if worker_lost && work.operation == trash_move_ui::OPERATION {
                browser.trash_undo = None;
            }
            if worker_lost && work.operation == rename_batch_ui::OPERATION {
                browser.rename_undo = None;
            }
            transfer_panel.update(None);
            let mut batch = None;
            let mut tree = None;
            let mut actual_target = work.directory_identity;
            let mut archive_output = None;
            let mut created_output: Option<OsString> = None;
            let mut managed_copy = None;
            let mut copy_unverified = None;
            let mut move_status = None;
            let mut trash_unverified = None;
            let result = result.map(|outcome| match outcome {
                MutationOutcome::Rename {
                    receipt,
                    notice,
                    operation,
                } => {
                    copy_unverified = notice;
                    browser.rename_undo = receipt.map(|receipt| RenameUndo::Single {
                        path: work.path.clone(),
                        directory: receipt.directory_identity(),
                        operation,
                    });
                    None
                }
                MutationOutcome::RenameUndone { notice } => {
                    copy_unverified = notice;
                    browser.rename_undo = None;
                    None
                }
                MutationOutcome::FileOperation => None,
                MutationOutcome::CreatedNode(name) => {
                    created_output = Some(name);
                    None
                }
                MutationOutcome::ArchiveOutput(name) => {
                    archive_output = Some(work.path.join(&name));
                    created_output = Some(name);
                    None
                }
                MutationOutcome::CopyAsSibling(name) => Some(name),
                MutationOutcome::ManagedCopy(receipt) => {
                    managed_copy = Some(receipt);
                    None
                }
                MutationOutcome::CopyUnverified { detail, target } => {
                    copy_unverified = Some(detail);
                    actual_target = target;
                    None
                }
                MutationOutcome::MoveWithStaging(path) => {
                    move_status = Some(format!(
                        "已移动。{}",
                        batch_copy_result::staging_notice(&path)
                    ));
                    None
                }
                MutationOutcome::MoveUnverified(detail) => {
                    move_status = Some(detail);
                    None
                }
                MutationOutcome::TrashMove { unverified, undo } => {
                    trash_unverified = unverified;
                    browser.trash_undo = undo;
                    None
                }
                MutationOutcome::TrashBatch { mut report, undo } => {
                    if undo.is_some() {
                        report.summary.push_str(" 可在操作菜单撤销已核实的项目。");
                    }
                    if report.has_publication {
                        browser.trash_undo = undo;
                    }
                    batch = Some(report);
                    None
                }
                MutationOutcome::TrashUndo { report, remaining } => {
                    browser.trash_undo = remaining;
                    batch = Some(report);
                    None
                }
                MutationOutcome::TreeCopy(receipt) => {
                    tree = Some(receipt);
                    None
                }
                MutationOutcome::TreeCopyAsSibling { name, receipt } => {
                    tree = Some(receipt);
                    Some(name)
                }
                MutationOutcome::FolderDrop {
                    identity,
                    tree: receipt,
                } => {
                    actual_target = identity;
                    tree = receipt;
                    None
                }
                MutationOutcome::BatchOperation(report) => {
                    batch = Some(report);
                    None
                }
                MutationOutcome::BatchRename { report, undo } => {
                    if report.has_publication {
                        browser.rename_undo = undo.map(RenameUndo::Batch);
                    }
                    batch = Some(report);
                    None
                }
                MutationOutcome::BatchRenameUndo { report, remaining } => {
                    browser.rename_undo = remaining.map(RenameUndo::Batch);
                    batch = Some(report);
                    None
                }
            });
            let should_refresh = browser.pending.is_none()
                && browser.path() == &work.path
                && browser
                    .parent
                    .as_ref()
                    .is_some_and(|p| p.identity() == actual_target);
            let batch = batch.map(Rc::new);
            if let Some(output) = archive_output {
                let output = trash_ui::display_path(output.as_os_str());
                copy_ui::notice(&copy_status, &format!("已{}到：{output}", work.operation));
            } else if let Some(receipt) = managed_copy {
                copy_ui::notice(&copy_status, &copy_ui::managed_copy_notice(receipt));
            } else if let Some(detail) = copy_unverified {
                copy_ui::notice(&copy_status, &detail);
            } else if let Some(report) = &batch {
                copy_ui::notice(&copy_status, &report.summary);
            } else if let Some(receipt) = tree {
                let counts = format!("{} 个文件，{} 个目录。", receipt.files, receipt.directories);
                let mut text = if let Ok(Some(name)) = &result {
                    format!(
                        "已复制为副本：{} · {counts}",
                        trash_ui::display_path(name.as_os_str())
                    )
                } else {
                    format!(
                        "已复制文件夹：{counts} 目标：{}",
                        trash_ui::display_path(work.path.as_os_str())
                    )
                };
                if let Some(residue) = receipt.staging_remains {
                    text.push(' ');
                    text.push_str(&batch_copy_result::staging_notice(&work.path.join(residue)));
                }
                copy_ui::notice(&copy_status, &text);
            } else if work.operation == trash_move_ui::OPERATION
                && let Some(transfer) = &work.copy
            {
                let detail = &transfer.detail;
                let text = match &result {
                    Ok(_) => match trash_unverified {
                        Some(key) => {
                            let key = trash_ui::display_path(&key);
                            format!(
                                "已执行移动，但无法核实回收站项目 {key}。请检查两处，不要重试：{detail}"
                            )
                        }
                        None if browser.trash_undo.is_some() => {
                            format!("已移到回收站：{detail}。可在操作菜单撤销。")
                        }
                        None => format!("已移到回收站：{detail}"),
                    },
                    Err(error) => format!("{error} 项目：{detail}"),
                };
                copy_ui::notice(&copy_status, &text);
            } else if work.operation == copy_ui::MOVE_OPERATION
                && let Some(transfer) = &work.copy
            {
                let detail = &transfer.detail;
                let text = match &result {
                    Ok(_) => move_status.map_or_else(
                        || format!("已移动：{detail}"),
                        |outcome| format!("{outcome} 操作路径：{detail}"),
                    ),
                    Err(error) => format!("{error} 操作路径：{detail}"),
                };
                copy_ui::notice(&copy_status, &text);
            } else if let Some(transfer) = &work.copy {
                let detail = &transfer.detail;
                let text = match &result {
                    Ok(Some(name)) if work.operation == copy_ui::DUPLICATE_OPERATION => {
                        format!("已复制为副本：{}", trash_ui::display_path(name.as_os_str()))
                    }
                    Ok(Some(name)) => format!("已复制为副本：{name:?}"),
                    Ok(None) => format!("已复制：{detail}"),
                    Err(error) => error.to_string(),
                };
                copy_ui::notice(&copy_status, &text);
            }
            let refresh_batch = batch.as_ref().is_none_or(|report| report.has_publication);
            if let Some(report) = &batch {
                browser.last_copy_batch = Some(report.clone());
            }
            if work.copy.is_some() {
                let message = batch.as_ref().map_or_else(
                    || copy_status.text().to_string(),
                    |report| report.summary.clone(),
                );
                browser.transfer_queue.finish(message, batch);
                queue_panel.update(&browser.transfer_queue);
            }
            if should_refresh && refresh_batch {
                match result {
                    Ok(_) => {
                        let target = created_output
                            .and_then(|name| browser.refresh_reveal_destination(name))
                            .or_else(|| browser.refresh_destination());
                        if let Some(target) = target {
                            browser.wake.signal();
                            drop(browser);
                            request_directory_scan(
                                &state,
                                target,
                                &address,
                                &status,
                                None,
                                work.operation == copy_ui::DUPLICATE_OPERATION,
                            );
                            return glib::ControlFlow::Continue;
                        }
                    }
                    Err(error) if work.copy.is_none() => {
                        status.set_text(&format!("无法{}：{error}", work.operation));
                    }
                    Err(_) => {}
                }
            }
        }
        transfer_panel.update(
            browser
                .mutation
                .as_ref()
                .and_then(|work| work.copy.as_ref().map(|copy| (copy, work.operation))),
        );
        let active_task = browser.mutation.as_ref().map(|work| {
            let detail = work
                .copy
                .as_ref()
                .map(|copy| copy.detail.as_str())
                .unwrap_or("正在执行文件操作…");
            (work.operation, detail)
        });
        task_center.sync_activity(active_task, browser.transfer_queue.queued_count());
        if browser.pending.is_none()
            && browser.mutation.is_none()
            && !browser.dialog_open
            && browser.activation.is_none()
        {
            if let Some(notice) = browser.worker.take_directory_change()
                && browser.active_scan == Some(notice.id)
            {
                match notice.change {
                    DirectoryChange::Dirty => {
                        if browser.reload_due.is_none() {
                            let due = Rc::new(Cell::new(false));
                            browser.reload_due = Some(due.clone());
                            let wake = browser.wake.clone();
                            glib::timeout_add_local_once(Duration::from_millis(150), move || {
                                due.set(true);
                                wake.signal();
                            });
                        }
                    }
                    DirectoryChange::Invalidated => {
                        browser.invalidate_directory();
                        selection.set_selected(gtk::INVALID_LIST_POSITION);
                        status.set_text("目录已移动或不可用，请刷新或重新打开。");
                    }
                    DirectoryChange::Unchanged => {}
                }
            }
            if browser.reload_due.as_ref().is_some_and(|due| due.get()) {
                browser.reload_due = None;
                let path = browser.path().clone();
                if !device_release::is_preparing(&path)
                    && let Some(parent) = browser.parent.clone()
                {
                    let id = browser.worker.submit_refresh_ordered(
                        path.clone(),
                        parent.clone(),
                        ListOptions {
                            show_hidden: browser.show_hidden,
                        },
                        browser.order,
                    );
                    browser.automatic_scan = Some(id);
                    browser.comparison_scan_epoch = browser.comparison_scan_epoch.wrapping_add(1);
                    browser.empty_folder.hide();
                    browser.pending = Some((id, Destination::Refresh { path, parent }));
                    selection_summary::hide(&browser.selection_summary);
                }
            }
        }

        drop(browser);
        transfer_queue::start_next(&state, &copy_status);
        glib::ControlFlow::Continue
    };
    let pump = glib::MainContext::default().spawn_local(async move {
        while notifications.recv().await.is_ok() {
            if process() == glib::ControlFlow::Break {
                break;
            }
        }
    });
    window.connect_destroy({
        let state = row_drag_view.borrow().clone();
        move |_| {
            reveal_on_destroy.take();
            transfer_on_destroy.take();
            pump.abort();
            if let Some(state) = state.upgrade()
                && let Ok(mut state) = state.try_borrow_mut()
            {
                state.cancel_remote();
                if let Some(transfer) = state.mutation.as_ref().and_then(|work| work.copy.as_ref())
                {
                    transfer.request_cancel(jwm_file_ops::CancellationOrigin::System);
                }
                state.transfer_queue.close();
            }
        }
    });
    if !receiving_transfer {
        window.present();
    }
}

fn launch_directory(
    cwd: &Path,
    args: impl IntoIterator<Item = OsString>,
) -> Result<browser_launch::LaunchLocation, &'static str> {
    use browser_launch::LaunchLocation;
    let mut args = args.into_iter();
    let argument = args.next();
    if argument.as_deref() == Some(std::ffi::OsStr::new("--knowledge")) {
        let path = args.next();
        if args.next().is_some() {
            return Err("--knowledge accepts at most one local directory");
        }
        return Ok(LaunchLocation::Knowledge(path.map(|path| cwd.join(path))));
    }
    if argument.as_deref() == Some(std::ffi::OsStr::new("--reveal")) {
        let path = cwd.join(args.next().ok_or("--reveal requires a local item path")?);
        if args.next().is_some() || path.file_name().is_none() {
            return Err("--reveal requires exactly one local item path");
        }
        return Ok(LaunchLocation::Reveal(path));
    }
    if argument.as_deref() == Some(std::ffi::OsStr::new("--open-anchor")) {
        let uri = args.next().ok_or("--open-anchor requires an excerpt URI")?;
        let id = uri
            .to_str()
            .and_then(jwm_markdown::references::excerpt_id)
            .ok_or("expected a jwm-knowledge:excerpt URI")?;
        if args.next().is_some() {
            return Err("--open-anchor requires exactly one excerpt URI");
        }
        return Ok(LaunchLocation::OpenAnchor(id.to_owned()));
    }
    let path = if argument.as_deref() == Some(std::ffi::OsStr::new("--")) {
        args.next()
    } else {
        argument
    };
    if args.next().is_some() {
        return Err("expected at most one directory or remote URI");
    }
    if let Some(location) = path
        .as_deref()
        .and_then(std::ffi::OsStr::to_str)
        .and_then(RemoteLocation::parse)
    {
        return location.map(LaunchLocation::Remote);
    }
    Ok(LaunchLocation::Native(
        path.map_or_else(|| cwd.to_path_buf(), |path| cwd.join(path)),
    ))
}

fn export_knowledge(mut arguments: impl Iterator<Item = OsString>) -> glib::ExitCode {
    let destination = arguments.next();
    let option = arguments.next();
    let include_originals = option.as_deref() == Some(std::ffi::OsStr::new("--include-originals"));
    let Some(destination) = destination
        .filter(|_| (option.is_none() || include_originals) && arguments.next().is_none())
    else {
        eprintln!("Usage: jwm-files --export-knowledge DEST [--include-originals]");
        return glib::ExitCode::FAILURE;
    };
    let exported = jwm_knowledge::store::Store::from_environment().and_then(|store| {
        store.export_bundle(
            Path::new(&destination),
            include_originals,
            &jwm_file_core::Cancellation::default(),
        )
    });
    match exported {
        Ok(summary) => {
            println!(
                "Knowledge backup saved to {} ({} source copies, {} unavailable)",
                Path::new(&destination).display(),
                summary.copied_sources,
                summary.unavailable_sources,
            );
            glib::ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("Knowledge export failed: {error}");
            glib::ExitCode::FAILURE
        }
    }
}

fn export_notebook(mut arguments: impl Iterator<Item = OsString>) -> glib::ExitCode {
    let (Some(source), Some(destination), None) =
        (arguments.next(), arguments.next(), arguments.next())
    else {
        eprintln!("Usage: jwm-files --export-notebook SOURCE DEST");
        return glib::ExitCode::FAILURE;
    };
    let destination = Path::new(&destination);
    match jwm_knowledge::store::export_notebook(
        Path::new(&source),
        destination,
        &jwm_file_core::Cancellation::default(),
    ) {
        Ok(summary) => {
            println!(
                "Notebook saved to {} ({} notes, {} attachments, {} history versions)",
                destination.display(),
                summary.notes,
                summary.attachments,
                summary.history_versions,
            );
            glib::ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("Notebook export failed: {error}");
            glib::ExitCode::FAILURE
        }
    }
}

fn main() -> glib::ExitCode {
    // WebKit's DMA-BUF path can invalidate GTK's current GL context on
    // NVIDIA X11, aborting GSK on the next frame. Keep GTK accelerated and
    // select shared memory for WebKit unless the user chose a transport.
    if std::env::var_os("DISPLAY").is_some()
        && std::env::var_os("WAYLAND_DISPLAY").is_none()
        && Path::new("/sys/module/nvidia_drm").is_dir()
        && [
            "WEBKIT_DISABLE_DMABUF_RENDERER",
            "WEBKIT_FORCE_DMABUF_RENDERER",
            "WEBKIT_DMABUF_RENDERER_FORCE_SHM",
            "WEBKIT_DISABLE_COMPOSITING_MODE",
        ]
        .iter()
        .all(|name| std::env::var_os(name).is_none())
    {
        // SAFETY: first action in main, before GTK, GStreamer or workers start.
        unsafe { std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1") };
    }
    if let Some(result) = profile_sftp::run_askpass_if_requested() {
        return if result == std::process::ExitCode::SUCCESS {
            glib::ExitCode::SUCCESS
        } else {
            glib::ExitCode::FAILURE
        };
    }
    let mut worker_args = std::env::args_os().skip(1);
    let first = worker_args.next();
    if first.as_deref()
        == Some(std::ffi::OsStr::new(
            jwm_content_index::PHOTO_WORKER_ARGUMENT,
        ))
    {
        return if worker_args.next().is_none() && jwm_content_index::photo_worker().is_ok() {
            glib::ExitCode::SUCCESS
        } else {
            glib::ExitCode::FAILURE
        };
    }
    if first.as_deref() == Some(std::ffi::OsStr::new("--export-knowledge")) {
        return export_knowledge(worker_args);
    }
    if first.as_deref() == Some(std::ffi::OsStr::new("--export-notebook")) {
        return export_notebook(worker_args);
    }
    if let Some(code) = folder_terminal_handoff::run_if_child() {
        return code;
    }
    preview_race::init();
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| cwd.clone());
    let mut arguments = std::env::args_os().skip(1).peekable();
    let export_file_manager = arguments
        .peek()
        .is_some_and(|arg| arg == "--file-manager-service");
    if export_file_manager {
        arguments.next();
    }
    let activated = export_file_manager
        && arguments
            .peek()
            .is_some_and(|arg| arg == "--dbus-activated");
    if activated {
        arguments.next();
    }
    let session =
        if export_file_manager && arguments.peek().is_some_and(|arg| arg == "--jwm-session") {
            arguments.next();
            let session = arguments
                .next()
                .and_then(|raw| raw.to_str()?.parse::<u32>().ok())
                .and_then(file_manager_bus::JwmSession::new);
            let Some(session) = session.filter(|_| !activated) else {
                eprintln!("A JWM FileManager1 service requires the live JWM session PID");
                return glib::ExitCode::FAILURE;
            };
            Some(session)
        } else {
            None
        };
    let background = activated || session.is_some();
    if background && arguments.peek().is_some() {
        eprintln!("Background FileManager1 does not accept an initial directory");
        return glib::ExitCode::FAILURE;
    }
    let initial = match launch_directory(&cwd, arguments) {
        Ok(initial) => initial,
        Err(error) => {
            eprintln!(
                "Usage: jwm-files [--file-manager-service] [--] [directory] | jwm-files --knowledge [directory] | jwm-files --reveal PATH | jwm-files --open-anchor URI | jwm-files --export-knowledge DEST [--include-originals] | jwm-files --export-notebook SOURCE DEST: {error}"
            );
            return glib::ExitCode::FAILURE;
        }
    };
    if export_file_manager
        && matches!(
            initial,
            browser_launch::LaunchLocation::Knowledge(_)
                | browser_launch::LaunchLocation::OpenAnchor(_)
        )
    {
        eprintln!("Use --knowledge and --open-anchor without --file-manager-service");
        return glib::ExitCode::FAILURE;
    }
    // Keep the launch directory for relative arguments without letting the
    // process working directory pin a removable mount after navigation.
    if let Err(error) = std::env::set_current_dir("/") {
        eprintln!("Unable to release the launch directory: {error}");
    }
    // GLib may consult the desktop's XDG user-directories file on first use.
    // Do so once before GTK event processing, not on the navigation path.
    let special = [
        glib::UserDirectory::Desktop,
        glib::UserDirectory::Documents,
        glib::UserDirectory::Downloads,
        glib::UserDirectory::Pictures,
        glib::UserDirectory::Music,
        glib::UserDirectory::Videos,
    ]
    .map(|kind| (kind, glib::user_special_dir(kind)));
    view_preferences::initialize();
    browser_chrome::initialize_appearance();
    if !export_file_manager || session.is_some() {
        return browser_launch::run(initial, &home, &special, session);
    }
    let app = gtk::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    let copy_buffer = copy_ui::CopyBuffer::default();
    {
        let (copy_buffer, home, special) = (copy_buffer.clone(), home.clone(), special.clone());
        app.connect_startup(move |app| {
            file_manager_bus::install(
                app,
                copy_buffer.clone(),
                home.clone(),
                special.to_vec(),
                activated,
            )
        });
    }
    app.connect_activate(move |app| {
        if background {
            return;
        }
        if let Some(window) = app.active_window() {
            window.present();
        } else {
            initial.clone().open(app, &home, &special, &copy_buffer);
        }
    });
    app.run_with_args(&["jwm-files"])
}

#[cfg(test)]
mod activation_tests {
    use super::*;

    #[test]
    fn creation_handlers_journal_distinct_kinds_and_refuse_replacement() {
        use jwm_file_ops::{OperationId, OperationKind, OperationState};
        use std::{ffi::OsStr, fs, os::unix::fs::DirBuilderExt};

        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let fixture = Fixture(
            std::env::temp_dir().join(format!("jwm-create-journal-{}-{stamp}", std::process::id())),
        );
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&fixture.0)
            .unwrap();
        let directory = DirectoryHandle::open(&fixture.0).unwrap();
        let client = copy_operations::Client::for_profile(&fixture.0, None);
        for (name, kind) in [
            ("directory", CreatedNodeKind::Directory),
            ("file", CreatedNodeKind::File),
            ("link", CreatedNodeKind::Symlink(OsStr::new("file"))),
        ] {
            assert!(matches!(
                create_node(&client, &directory, &fixture.0, OsStr::new(name), kind),
                Ok(MutationOutcome::CreatedNode(created)) if created == name
            ));
        }
        fs::write(fixture.0.join("file"), b"preserve").unwrap();
        assert!(
            create_node(
                &client,
                &directory,
                &fixture.0,
                OsStr::new("file"),
                CreatedNodeKind::File
            )
            .is_err()
        );
        assert_eq!(fs::read(fixture.0.join("file")).unwrap(), b"preserve");
        assert_eq!(
            fs::read_link(fixture.0.join("link")).unwrap(),
            Path::new("file")
        );
        let records = client.records(OperationId(0), 10, false).unwrap();
        assert_eq!(records.len(), 4);
        assert_eq!(
            records[..3]
                .iter()
                .map(|record| record.intent.kind)
                .collect::<Vec<_>>(),
            [
                OperationKind::CreateDirectory,
                OperationKind::CreateFile,
                OperationKind::CreateSymlink
            ],
        );
        assert!(
            records[..3]
                .iter()
                .all(|record| record.state == OperationState::Completed)
        );
        assert_eq!(records[1].namespace_output.as_ref().unwrap().name, "file");
        assert_eq!(records[3].state, OperationState::Failed);
    }
    #[test]
    fn desktop_launch_preserves_literal_local_directory_argument() {
        use browser_launch::LaunchLocation;
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let cwd = Path::new("/tmp/jwm");
        let raw = OsString::from_vec(b"-\xe7\xa9\xba \xe6\xa0\xbc%\x80".to_vec());
        assert_eq!(
            launch_directory(cwd, []).unwrap(),
            LaunchLocation::Native(cwd.into())
        );
        assert_eq!(
            launch_directory(cwd, ["--".into()]).unwrap(),
            LaunchLocation::Native(cwd.into())
        );
        let LaunchLocation::Native(path) = launch_directory(cwd, ["--".into(), raw]).unwrap()
        else {
            panic!("expected a native path");
        };
        assert_eq!(
            path.as_os_str().as_bytes(),
            b"/tmp/jwm/-\xe7\xa9\xba \xe6\xa0\xbc%\x80"
        );
        assert_eq!(
            launch_directory(cwd, ["/home/test/space name".into()]).unwrap(),
            LaunchLocation::Native("/home/test/space name".into())
        );
        assert!(launch_directory(cwd, ["--".into(), "one".into(), "two".into()]).is_err());
    }

    #[test]
    fn desktop_places_use_configured_paths_without_duplicates() {
        use glib::UserDirectory::{Documents, Downloads};
        let home = Path::new("/home/example");
        let custom = home.join("资料");
        let actual = place_locations(
            home,
            &[
                (Documents, Some(custom.clone())),
                (Downloads, Some(custom.clone())),
                (Downloads, Some(PathBuf::from("/"))),
                (Downloads, Some(PathBuf::from("relative"))),
                (Downloads, Some(home.to_path_buf())),
                (Downloads, None),
            ],
        );
        assert_eq!(
            actual,
            [
                ("主目录", home.to_path_buf()),
                ("文档", custom),
                ("根目录", PathBuf::from("/")),
            ]
        );
    }

    #[test]
    fn desktop_places_include_standard_xdg_directories_and_smart_rename_stem() {
        use glib::UserDirectory::{Desktop, Documents, Downloads, Music, Pictures, Videos};
        let home = Path::new("/home/example");
        let actual = place_locations(
            home,
            &[
                (Desktop, Some(home.join("Desktop"))),
                (Documents, Some(home.join("Documents"))),
                (Downloads, Some(home.join("Downloads"))),
                (Pictures, Some(home.join("Pictures"))),
                (Music, Some(home.join("Music"))),
                (Videos, Some(home.join("Videos"))),
            ],
        );
        let labels: Vec<_> = actual.iter().map(|(label, _)| *label).collect();
        assert_eq!(
            labels,
            [
                "主目录",
                "桌面",
                "文档",
                "下载",
                "图片",
                "音乐",
                "视频",
                "根目录"
            ]
        );
        assert_eq!(rename_selection_end("report.txt", FileKind::Regular), 6);
        assert_eq!(rename_selection_end("年度报告.docx", FileKind::Regular), 4);
        assert_eq!(
            rename_selection_end("archive.2026.tar.gz", FileKind::Regular),
            12
        );
        assert_eq!(rename_selection_end("backup.TAR.XZ", FileKind::Regular), 6);
        assert_eq!(rename_selection_end(".bashrc", FileKind::Regular), -1);
        assert_eq!(rename_selection_end(".env.local", FileKind::Regular), 4);
        assert_eq!(
            rename_selection_end("project.2026", FileKind::Directory),
            -1
        );
        assert_eq!(rename_selection_end("README", FileKind::Regular), -1);
    }

    #[test]
    fn permits_ordinary_text_but_not_launchers_or_executables() {
        assert!(safe_document(
            Path::new("report.txt"),
            Some("text/plain"),
            false
        ));
        assert!(!safe_document(
            Path::new("report.txt"),
            Some("text/plain"),
            true
        ));
        assert!(!safe_document(
            Path::new("test.DESKTOP"),
            Some("text/plain"),
            false
        ));
        assert!(!safe_document(
            Path::new("alias"),
            Some("application/x-desktop"),
            false
        ));
        assert!(!safe_document(
            Path::new("program"),
            Some("application/x-executable"),
            false
        ));
        assert!(!safe_document(Path::new("unknown"), None, false));
    }

    #[test]
    fn gio_uri_round_trips_exact_native_path_bytes() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let original = PathBuf::from(OsString::from_vec(b"/tmp/test space%\xff.txt".to_vec()));
        let uri = gio::File::for_path(&original).uri();
        assert!(uri.contains("%20") && uri.contains("%25") && uri.contains("%FF"));
        assert_eq!(
            gio::File::for_uri(&uri).path().as_deref(),
            Some(original.as_path())
        );
    }
}

#[cfg(all(test, target_os = "linux"))]
mod wayland_acceptance {
    use super::*;
    use std::{fs, os::unix::ffi::OsStrExt, time::Instant};

    fn descendants(widget: &gtk::Widget) -> Vec<gtk::Widget> {
        let mut result = vec![widget.clone()];
        let mut child = widget.first_child();
        while let Some(widget) = child {
            child = widget.next_sibling();
            result.extend(descendants(&widget));
        }
        result
    }

    fn until(mut check: impl FnMut() -> bool, description: &str) {
        let context = glib::MainContext::default();
        let end = Instant::now() + Duration::from_secs(6);
        while !check() {
            assert!(Instant::now() < end, "Wayland timed out: {description}");
            for _ in 0..16 {
                if !context.iteration(false) {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(8));
        }
    }

    fn tab_to(popup: &gtk::Window, target: &gtk::Widget, key: &impl Fn(&str), description: &str) {
        let focused = || {
            descendants(popup.upcast_ref())
                .into_iter()
                .find(|widget| widget.has_focus())
        };
        for _ in 0..8 {
            if target.has_focus() {
                return;
            }
            let before = focused();
            key("Tab");
            until(
                || focused().is_some_and(|widget| before.as_ref() != Some(&widget)),
                "native Tab changed preview focus",
            );
        }
        assert!(target.has_focus(), "{description}");
    }

    fn text_clipboard(display: &gtk::gdk::Display) -> String {
        let received = Rc::new(RefCell::new(None));
        let out = received.clone();
        let clipboard = display.clipboard();
        clipboard.read_text_async(None::<&gio::Cancellable>, move |result| {
            out.replace(Some(result));
        });
        until(|| received.borrow().is_some(), "native text clipboard");
        let result = received.take().expect("clipboard callback");
        let text = result.expect("read published clipboard text");
        text.expect("nonempty clipboard contents").to_string()
    }

    fn first_label(model: &row_model::FileRowModel) -> Option<String> {
        model
            .item(0)
            .and_downcast::<glib::BoxedAnyObject>()
            .map(|row| {
                row.borrow::<row_model::RowPresentation>()
                    .list_label()
                    .to_owned()
            })
    }

    #[test]
    #[ignore = "requires a private native X11 display, XTEST and xdotool"]
    fn native_x11_drop_copies_one_exact_file() {
        run_native_drag_copy(false);
    }

    #[test]
    #[ignore = "requires a private nested JWM Wayland compositor and physical host pointer"]
    fn native_jwm_wayland_drop_copies_one_exact_file() {
        run_native_drag_copy(true);
    }

    #[test]
    #[ignore = "requires private X11 and the disposable ext4 volume-trash harness"]
    fn native_volume_trash_round_trip() {
        use std::{
            ffi::OsStr,
            os::unix::{
                ffi::OsStrExt,
                fs::{MetadataExt, PermissionsExt},
            },
        };

        let fixture = PathBuf::from(std::env::var_os("JWM_FILE_VOLUME_TRASH_FIXTURE").unwrap());
        let volume = fixture.join("volume");
        let data = fixture.join("data");
        assert_eq!(fixture.parent(), Some(Path::new("/tmp")));
        assert!(fixture.file_name().is_some_and(|name| {
            name.as_encoded_bytes()
                .starts_with(b"jwm-files-volume-trash.")
        }));
        assert_eq!(glib::user_data_dir(), data);
        let volume_meta = fs::metadata(&volume).unwrap();
        assert_ne!(volume_meta.dev(), fs::metadata(&data).unwrap().dev());
        let uid = volume_meta.uid().to_string();
        let source = volume.join("source");
        let folder = source.join("a folder");
        let name = OsStr::from_bytes(b"draft %\x80.txt");
        let file = source.join(name);
        fs::create_dir_all(&folder).unwrap();
        fs::write(&file, b"exact volume data").unwrap();
        std::os::unix::fs::symlink("../draft absent", folder.join("link")).unwrap();
        let original_inode = fs::metadata(&file).unwrap().ino();
        let original_folder = fs::symlink_metadata(&folder).unwrap();
        let original_link = fs::symlink_metadata(folder.join("link")).unwrap();

        let shared = volume.join(".Trash");
        fs::create_dir(&shared).unwrap();
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o1777)).unwrap();
        let private = volume.join(format!(".Trash-{uid}"));
        fs::create_dir(&private).unwrap();
        fs::set_permissions(&private, fs::Permissions::from_mode(0o700)).unwrap();
        for subdirectory in ["files", "info"] {
            fs::create_dir(private.join(subdirectory)).unwrap();
            fs::set_permissions(
                private.join(subdirectory),
                fs::Permissions::from_mode(0o700),
            )
            .unwrap();
        }
        fs::write(private.join("files/older"), b"private trash entry").unwrap();
        fs::write(
            private.join("info/older.trashinfo"),
            b"[Trash Info]\nPath=source/older.txt\nDeletionDate=2025-06-11T12:00:00\n",
        )
        .unwrap();

        gtk::init().unwrap();
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.VolumeTrashAcceptance")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(None::<&gio::Cancellable>).unwrap();
        open_window(
            &app,
            &source,
            &fixture,
            &[],
            &copy_ui::CopyBuffer::default(),
        );
        let browser = app.active_window().unwrap();
        let title = crate::browser_title(source.as_os_str());
        let listing = || {
            descendants(browser.upcast_ref())
                .into_iter()
                .find_map(|widget| {
                    let list = widget.downcast::<gtk::ListView>().ok()?;
                    let selection = list.model().and_downcast::<gtk::MultiSelection>()?;
                    (selection.n_items() == 2).then_some(selection)
                })
        };
        until(
            || listing().is_some() && browser.title().as_deref() == Some(title.as_str()),
            "native browser committed the volume fixture",
        );
        listing().unwrap().select_all();
        gtk::prelude::WidgetExt::activate_action(&browser, "win.move-to-home-trash", None).unwrap();
        let dialog = |title: &str| {
            gtk::Window::list_toplevels()
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Dialog>().ok())
                .find(|dialog| dialog.is_visible() && dialog.title().as_deref() == Some(title))
        };
        until(
            || dialog(trash_move_ui::TITLE).is_some(),
            "volume trash confirmation",
        );
        dialog(trash_move_ui::TITLE)
            .unwrap()
            .response(gtk::ResponseType::Accept);
        let shared = shared.join(&uid);
        until(
            || {
                !file.exists()
                    && !folder.exists()
                    && fs::read_dir(shared.join("info")).is_ok_and(|entries| entries.count() == 2)
            },
            "both items moved into the sticky volume trash",
        );
        assert!(!data.join("Trash").exists());
        let raw_original = fs::read_dir(shared.join("info"))
            .unwrap()
            .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
            .any(|sidecar| {
                sidecar
                    .lines()
                    .any(|line| line == "Path=source/draft%20%25%80.txt")
            });
        assert!(
            raw_original,
            "volume sidecar holds exact escaped relative path"
        );
        until(
            || {
                descendants(browser.upcast_ref()).into_iter().any(|widget| {
                    widget
                        .downcast::<gtk::Label>()
                        .is_ok_and(|label| label.text() == "0 项")
                })
            },
            "source listing refresh after the volume move",
        );
        let raw_sidecar = fs::read_dir(shared.join("info"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                fs::read_to_string(path)
                    .unwrap()
                    .lines()
                    .any(|line| line == "Path=source/draft%20%25%80.txt")
            })
            .unwrap();
        let raw_metadata = fs::read(&raw_sidecar).unwrap();
        let raw_payload = shared.join("files").join(raw_sidecar.file_stem().unwrap());
        let operation_status = descendants(browser.upcast_ref())
            .into_iter()
            .find_map(|widget| {
                let label = widget.downcast::<gtk::Label>().ok()?;
                (label.widget_name() == "jwm-files-operation-status").then_some(label)
            })
            .unwrap();
        fs::write(&file, b"occupied original path").unwrap();
        let sentinel_inode = fs::metadata(&file).unwrap().ino();
        let navigate = |path: &Path| {
            gtk::prelude::WidgetExt::activate_action(&browser, "win.location", None).unwrap();
            let address = descendants(browser.upcast_ref())
                .into_iter()
                .find_map(|widget| widget.downcast::<gtk::Entry>().ok())
                .unwrap();
            address.set_text(&native_path::path_text(path).0);
            address.emit_activate();
            let expected = crate::browser_title(path.as_os_str());
            until(
                || browser.title().as_deref() == Some(expected.as_str()),
                "the native window committed the requested Undo test location",
            );
        };
        let away_title = crate::browser_title(fixture.as_os_str());
        navigate(&fixture);
        gtk::prelude::WidgetExt::activate_action(&browser, "win.undo-trash", None).unwrap();
        until(
            || {
                let status = operation_status.text();
                folder.is_dir()
                    && fs::read_dir(shared.join("info")).unwrap().count() == 1
                    && status.starts_with("批量恢复")
                    && status.contains("同名跳过 1")
            },
            "Undo restored the unoccupied folder while retaining the raw-file conflict",
        );
        let restored_folder = fs::symlink_metadata(&folder).unwrap();
        let restored_link = fs::symlink_metadata(folder.join("link")).unwrap();
        assert_eq!(
            (restored_folder.dev(), restored_folder.ino()),
            (original_folder.dev(), original_folder.ino())
        );
        assert_eq!(
            (restored_link.dev(), restored_link.ino()),
            (original_link.dev(), original_link.ino())
        );
        assert_eq!(
            fs::read_link(folder.join("link")).unwrap(),
            Path::new("../draft absent")
        );
        assert_eq!(fs::read(&file).unwrap(), b"occupied original path");
        assert_eq!(fs::metadata(&file).unwrap().ino(), sentinel_inode);
        assert_eq!(fs::read(&raw_payload).unwrap(), b"exact volume data");
        assert_eq!(fs::metadata(&raw_payload).unwrap().ino(), original_inode);
        assert_eq!(fs::read(&raw_sidecar).unwrap(), raw_metadata);
        assert_eq!(
            fs::read(private.join("files/older")).unwrap(),
            b"private trash entry"
        );
        assert_eq!(browser.title().as_deref(), Some(away_title.as_str()));
        assert!(!fixture.join("a folder").exists() && !fixture.join(name).exists());

        let sentinel = volume.join("occupied-sentinel");
        fs::rename(&file, &sentinel).unwrap();
        gtk::prelude::WidgetExt::activate_action(&browser, "win.undo-trash", None).unwrap();
        until(
            || {
                let status = operation_status.text();
                file.exists()
                    && !raw_payload.exists()
                    && !raw_sidecar.exists()
                    && status.starts_with("批量恢复")
                    && status.contains("同名跳过 0")
            },
            "a second Undo restored only the retained raw-file receipt",
        );
        assert_eq!(fs::read(&file).unwrap(), b"exact volume data");
        assert_eq!(fs::metadata(&file).unwrap().ino(), original_inode);
        assert_eq!(fs::read(&sentinel).unwrap(), b"occupied original path");
        assert_eq!(fs::metadata(&sentinel).unwrap().ino(), sentinel_inode);
        assert_eq!(fs::read_dir(shared.join("files")).unwrap().count(), 0);
        assert_eq!(fs::read_dir(shared.join("info")).unwrap().count(), 0);
        gtk::prelude::WidgetExt::activate_action(&browser, "win.undo-trash", None).unwrap();
        until(
            || operation_status.text().starts_with("当前窗口没有"),
            "a consumed Undo batch was unavailable for replay",
        );
        assert_eq!(fs::metadata(&file).unwrap().ino(), original_inode);
        assert_eq!(
            fs::symlink_metadata(&folder).unwrap().ino(),
            original_folder.ino()
        );
        assert_eq!(
            fs::read(private.join("files/older")).unwrap(),
            b"private trash entry"
        );
        println!(
            "GTK4 volume Undo: navigation retained the source scope, conflicts stayed intact and an explicit retry restored the exact raw inode"
        );

        // Reuse the restored originals for the independent volume Trash viewer
        // checks below, including its existing sticky/private scope switch.
        navigate(&source);
        until(
            || listing().is_some(),
            "restored volume items appeared before re-trashing",
        );
        listing().unwrap().select_all();
        gtk::prelude::WidgetExt::activate_action(&browser, "win.move-to-home-trash", None).unwrap();
        until(
            || dialog(trash_move_ui::TITLE).is_some(),
            "re-trash volume confirmation",
        );
        dialog(trash_move_ui::TITLE)
            .unwrap()
            .response(gtk::ResponseType::Accept);
        until(
            || {
                !file.exists()
                    && !folder.exists()
                    && fs::read_dir(shared.join("info")).unwrap().count() == 2
            },
            "the same original batch returned to the source-volume Trash",
        );
        until(
            || {
                descendants(browser.upcast_ref()).into_iter().any(|widget| {
                    widget
                        .downcast::<gtk::Label>()
                        .is_ok_and(|label| label.text() == "0 项")
                })
            },
            "source listing refreshed before opening the volume Trash viewer",
        );
        gtk::prelude::WidgetExt::activate_action(&browser, "win.volume-trash", None).unwrap();
        let viewer = || {
            app.windows().into_iter().find(|window| {
                window.is_visible() && window.title().as_deref() == Some(trash_ui::VOLUME_TITLE)
            })
        };
        until(|| viewer().is_some(), "volume trash panel");
        let viewer = viewer().unwrap();
        let storage = descendants(viewer.upcast_ref())
            .into_iter()
            .find_map(|widget| {
                let dropdown = widget.downcast::<gtk::DropDown>().ok()?;
                (dropdown.widget_name() == "jwm-files-trash-storage").then_some(dropdown)
            })
            .expect("the panel offers both storage directories");
        assert_eq!(storage.model().unwrap().n_items(), 2);
        let (selection, rows) = descendants(viewer.upcast_ref())
            .into_iter()
            .find_map(|widget| {
                let view = widget.downcast::<gtk::ListView>().ok()?;
                let model = view.model().and_downcast::<gtk::SingleSelection>()?;
                let rows = model.model().and_downcast::<gtk::StringList>()?;
                Some((model, rows))
            })
            .unwrap();
        let row_with = |text: &str| {
            (0..rows.n_items())
                .find(|&row| rows.string(row).is_some_and(|line| line.contains(text)))
        };
        let restore = descendants(viewer.upcast_ref())
            .into_iter()
            .find_map(|widget| {
                let button = widget.downcast::<gtk::Button>().ok()?;
                (button.label().as_deref() == Some("恢复原件")).then_some(button)
            })
            .unwrap();
        let restore_row = |text: &str| {
            until(
                || row_with(text).is_some(),
                "exact trash row exists in the selected storage",
            );
            selection.set_selected(row_with(text).unwrap());
            assert!(restore.is_sensitive());
            restore.emit_clicked();
            until(
                || dialog(trash_ui::RESTORE_TITLE).is_some(),
                "volume restore confirmation",
            );
            dialog(trash_ui::RESTORE_TITLE)
                .unwrap()
                .response(gtk::ResponseType::Accept);
        };
        let display = std::env::var_os("JWM_FILE_VOLUME_TRASH_PRIVATE_DISPLAY").unwrap();
        assert_eq!(std::env::var_os("DISPLAY"), Some(display));
        assert_eq!(std::env::var("GDK_BACKEND").as_deref(), Ok("x11"));
        let xdo = |args: &[&str]| {
            let result = std::process::Command::new("timeout")
                .args(["5s", "xdotool"])
                .args(args)
                .output()
                .unwrap();
            assert!(result.status.success(), "{args:?}: {:?}", result.stderr);
            String::from_utf8(result.stdout).unwrap().trim().to_owned()
        };
        let pid = std::process::id().to_string();
        let xid = xdo(&[
            "search",
            "--all",
            "--onlyvisible",
            "--pid",
            &pid,
            "--name",
            "^JWM Files · Volume Trash$",
        ]);
        assert!(xid.parse::<u64>().is_ok());
        assert_eq!(xdo(&["getwindowpid", &xid]), pid);
        xdo(&["windowfocus", "--sync", &xid]);
        assert_eq!(xdo(&["getwindowfocus"]), xid);
        let marker = "external-refresh-marker.txt";
        for (selected, selected_root, other_root, original_row) in [
            (0, &shared, &private, trash_ui::display_path(name)),
            (1, &private, &shared, "older.txt".into()),
        ] {
            storage.set_selected(selected);
            until(
                || storage.is_sensitive() && row_with(&original_row).is_some(),
                "the selected Trash directory is listed before refresh",
            );
            let payload = selected_root.join("files").join(marker);
            let metadata = selected_root
                .join("info")
                .join(format!("{marker}.trashinfo"));
            fs::write(&payload, b"external volume Trash entry").unwrap();
            fs::write(
                &metadata,
                b"[Trash Info]\nPath=source/external-refresh-marker.txt\nDeletionDate=2026-01-01T00:00:00\n",
            )
            .unwrap();
            assert!(row_with(marker).is_none());
            xdo(&["key", "--clearmodifiers", "F5"]);
            until(
                || storage.is_sensitive() && row_with(marker).is_some(),
                "native F5 finds the externally added entry only in the selected volume Trash",
            );
            assert_eq!(storage.selected(), selected);
            assert!(row_with(&original_row).is_some());
            assert_eq!(fs::read(&payload).unwrap(), b"external volume Trash entry");
            assert!(!source.join(marker).exists());
            assert!(!other_root.join("files").join(marker).exists());
            fs::remove_file(metadata).unwrap();
            fs::remove_file(payload).unwrap();
        }
        storage.set_selected(0);
        until(
            || storage.is_sensitive() && row_with(&trash_ui::display_path(name)).is_some(),
            "sticky scope returns before the normal restore checks",
        );
        println!("files-volume-trash-refresh-x11-v1 native_f5=true sticky_and_private=true");

        restore_row(&trash_ui::display_path(name));
        until(|| file.exists(), "sticky trash item restored");
        assert_eq!(fs::read(&file).unwrap(), b"exact volume data");
        assert_eq!(fs::metadata(&file).unwrap().ino(), original_inode);
        until(|| storage.is_sensitive(), "scope can be switched again");
        storage.set_selected(1);
        restore_row("older.txt");
        let older = source.join("older.txt");
        until(|| older.exists(), "private trash item restored");
        assert_eq!(fs::read(&older).unwrap(), b"private trash entry");
        assert!(
            fs::read_dir(shared.join("files"))
                .unwrap()
                .any(|entry| { entry.unwrap().path().join("link").is_symlink() })
        );
        assert!(!private.join("files/older").exists());
        assert!(!data.join("Trash").exists());
        viewer.close();
        browser.close();
    }

    fn run_native_drag_copy(wayland: bool) {
        use std::{ffi::OsStr, os::unix::fs::MetadataExt, process::Command};

        fn command_output(command: &mut Command) -> String {
            let out = command.output().unwrap();
            assert!(
                out.status.success(),
                "{command:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        }

        fn pump_for(ms: u64) {
            let end = Instant::now() + Duration::from_millis(ms);
            until(|| Instant::now() >= end, "settled native pointer events");
        }

        fn control(window: &gtk::Window, text: &str) -> gtk::Label {
            descendants(window.upcast_ref())
                .into_iter()
                .find_map(|widget| {
                    widget
                        .downcast::<gtk::Label>()
                        .ok()
                        .filter(|label| label.label() == text)
                })
                .expect("drag control")
        }

        fn hit_center(window: &gtk::Window, label: &gtk::Label) -> Option<(i32, i32)> {
            let bounds = label.compute_bounds(window)?;
            if bounds.width() <= 10.0 || bounds.height() <= 5.0 {
                return None;
            }
            let x = f64::from(bounds.x() + bounds.width() / 2.0);
            let y = f64::from(bounds.y() + bounds.height() / 2.0);
            if window.pick(x, y, gtk::PickFlags::DEFAULT).as_ref()
                != Some(label.upcast_ref::<gtk::Widget>())
            {
                return None;
            }
            let (tx, ty) = window.surface_transform();
            Some(((x - tx).round() as i32, (y - ty).round() as i32))
        }

        fn widget_center(window: &gtk::Window, label: &gtk::Label) -> (i32, i32) {
            hit_center(window, label).unwrap_or_else(|| {
                panic!(
                    "pointer cannot hit drag control {:?} in {:?}: mapped={}, bounds={:?}",
                    label.label(),
                    window.title(),
                    label.is_mapped(),
                    label.compute_bounds(window),
                )
            })
        }

        let backend = if wayland { "wayland" } else { "x11" };
        assert_eq!(std::env::var("GDK_BACKEND").as_deref(), Ok(backend));
        let display_key = if wayland {
            "JWM_FILE_DND_X11_HOST_DISPLAY"
        } else {
            "JWM_FILE_DND_PRIVATE_DISPLAY"
        };
        let display_name = std::env::var(display_key).unwrap();
        assert!(display_name.starts_with(':'));
        let xd = |args: &[&str]| {
            command_output(
                Command::new("xdotool")
                    .args(args)
                    .env("DISPLAY", &display_name),
            )
        };
        if wayland {
            assert!(std::env::var_os("DISPLAY").is_none());
            assert_eq!(xd(&["getdisplaygeometry"]), "1920 1000");
        } else {
            assert_eq!(
                std::env::var("DISPLAY").as_deref(),
                Ok(display_name.as_str())
            );
            assert_eq!(xd(&["getdisplaygeometry"]), "2400 1000");
        }
        gtk::init().unwrap();
        let display = gtk::gdk::Display::default().unwrap();
        let native_name = if wayland {
            "GdkWaylandDisplay"
        } else {
            "GdkX11Display"
        };
        assert_eq!(display.type_().name(), native_name);
        let backend_label = if wayland { "Wayland" } else { "X11" };

        let root = PathBuf::from(std::env::var_os("JWM_FILE_DND_FIXTURE").unwrap());
        let source = root.join("files-dnd-source");
        let target = root.join("files-dnd-target");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&target).unwrap();
        let raw = OsStr::from_bytes(b"notes %\x80.txt");
        let input = source.join(raw);
        let output = target.join(raw);
        let lookalike = target.join("notes %�.txt");
        fs::write(&input, b"exact raw source").unwrap();
        fs::write(&lookalike, b"different native leaf").unwrap();
        let source_id = |path: &Path| {
            let meta = fs::symlink_metadata(path).unwrap();
            (meta.dev(), meta.ino())
        };
        let original = source_id(&input);
        let clipboard = display.clipboard();
        clipboard.set_text("unchanged independent clipboard");

        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.X11DropSmoke")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(None::<&gio::Cancellable>).unwrap();
        let buffer = copy_ui::CopyBuffer::default();
        open_window(&app, &source, &root, &[], &buffer);
        let from = app.active_window().unwrap();
        if wayland {
            from.set_decorated(false);
        }
        open_window(&app, &target, &root, &[], &buffer);
        let to = app
            .windows()
            .into_iter()
            .find(|window| window != &from)
            .expect("the second Files window");
        if wayland {
            to.set_decorated(false);
        }
        let get_model = |window: &gtk::Window| {
            descendants(window.upcast_ref())
                .into_iter()
                .find_map(|widget| {
                    let list = widget.downcast::<gtk::ListView>().ok()?;
                    let selection = list.model()?.downcast::<gtk::MultiSelection>().ok()?;
                    let model = selection
                        .model()?
                        .downcast::<row_model::FileRowModel>()
                        .ok()?;
                    Some((selection, model))
                })
                .expect("primary pane model")
        };
        let (selection, from_model) = get_model(&from);
        let (_, to_model) = get_model(&to);
        let to_list = descendants(to.upcast_ref())
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::ListView>().ok())
            .find(|list| {
                list.model()
                    .and_downcast::<gtk::MultiSelection>()
                    .and_then(|selection| selection.model())
                    .as_ref()
                    == Some(to_model.upcast_ref::<gio::ListModel>())
            })
            .expect("target primary list");
        until(
            || {
                from.is_mapped()
                    && to.is_mapped()
                    && from_model.n_items() == 1
                    && to_model.n_items() == 1
            },
            "two populated native Files windows",
        );
        selection.set_selected(0);

        let x11 = if wayland {
            None
        } else {
            let xid = |pattern| {
                let matches = xd(&["search", "--onlyvisible", "--name", pattern]);
                assert_eq!(matches.lines().count(), 1);
                assert_eq!(
                    xd(&["getwindowpid", &matches]),
                    std::process::id().to_string()
                );
                matches
            };
            let sid = xid("^JWM Files · .*/files-dnd-source$");
            let tid = xid("^JWM Files · .*/files-dnd-target$");
            assert_ne!(sid, tid);
            xd(&["windowmove", &sid, "30", "45"]);
            xd(&["windowmove", &tid, "1240", "45"]);
            Some((sid, tid))
        };
        let move_in = |role: &str, x: i32, y: i32| {
            let (x, y) = (x.to_string(), y.to_string());
            if let Some((sid, tid)) = &x11 {
                let id = if role == "source" { sid } else { tid };
                xd(&["mousemove", "--window", id, &x, &y]);
            } else {
                let driver = std::env::var_os("JWM_FILE_DND_POINTER_DRIVER").unwrap();
                command_output(Command::new("/usr/bin/python3").arg(driver).args([
                    "--fixture-pointer",
                    role,
                    &x,
                    &y,
                ]));
            }
        };
        pump_for(300);

        let status = |predicate: &dyn Fn(&str) -> bool| {
            descendants(to.upcast_ref()).into_iter().any(|widget| {
                widget
                    .downcast::<gtk::Label>()
                    .is_ok_and(|label| label.is_visible() && predicate(label.label().as_str()))
            })
        };
        let handle = control(&from, drop_copy_ui::SOURCE);
        let drop_label = control(&to, drop_copy_ui::TARGET);
        let drag_controller = |label: &gtk::Label| {
            let source = label
                .ancestor(gtk::ListView::static_type())
                .or_else(|| label.ancestor(gtk::GridView::static_type()))
                .unwrap_or_else(|| label.clone().upcast());
            let controllers = source.observe_controllers();
            (0..controllers.n_items())
                .find_map(|i| controllers.item(i)?.downcast::<gtk::DragSource>().ok())
        };
        let drag_source = drag_controller(&handle).expect("native drag source on the handle");
        let start_drag = |label: &gtk::Label, drag_source: &gtk::DragSource| {
            let (sx, sy) = widget_center(&from, label);
            move_in("source", sx, sy);
            pump_for(60);
            xd(&["mousedown", "1"]);
            // GTK 4.14 requires 100 ms after press before threshold motion starts a drag.
            pump_for(180);
            move_in("source", sx + 32, sy);
            until(|| drag_source.drag().is_some(), "XTEST started a GTK drag");
        };
        let finish_hover_at =
            |destination: &gtk::Label, highlight: &gtk::Widget, drag_source: &gtk::DragSource| {
                let (tx, ty) = widget_center(&to, destination);
                move_in("target", tx, ty);
                pump_for(160);
                move_in("target", tx + 4, ty);
                until(
                    || {
                        highlight
                            .state_flags()
                            .contains(gtk::StateFlags::DROP_ACTIVE)
                            && drag_source.drag().is_some_and(|drag| {
                                drag.selected_action() == gtk::gdk::DragAction::COPY
                            })
                    },
                    "the other Files window negotiated COPY with the live drag",
                );
                if wayland {
                    // GTK may negotiate a local drag before the compositor
                    // has consumed the target's accept/actions requests.
                    // Finish that round trip before releasing the real button.
                    display.sync();
                }
            };

        let hover_to =
            |label: &gtk::Label, drag_source: &gtk::DragSource, destination: &gtk::Label| {
                start_drag(label, drag_source);
                finish_hover_at(destination, destination.upcast_ref(), drag_source);
            };
        let hover_from = |label: &gtk::Label, drag_source: &gtk::DragSource| {
            hover_to(label, drag_source, &drop_label);
        };
        let hover = || hover_from(&handle, &drag_source);

        hover();
        assert!(!output.exists(), "hover must not publish a file");
        if wayland {
            let (sx, sy) = widget_center(&from, &handle);
            move_in("source", sx, sy - 75);
        } else {
            xd(&["mousemove", "1150", "950"]);
        }
        pump_for(120);
        xd(&["mouseup", "1"]);
        until(
            || drag_source.drag().is_none(),
            "outside release ended the drag",
        );
        assert!(!output.exists(), "release outside must not publish");
        assert_eq!(source_id(&input), original);

        fs::write(&output, b"occupied exact leaf").unwrap();
        let occupied = source_id(&output);
        until(
            || to_model.n_items() == 2,
            "target watcher settled with the conflict",
        );
        hover();
        xd(&["mouseup", "1"]);
        until(
            || status(&|message| message == "目标已有同名项目，未覆盖。"),
            "terminal conflict after physical drop",
        );
        assert_eq!(source_id(&output), occupied);
        assert_eq!(fs::read(&output).unwrap(), b"occupied exact leaf");
        assert_eq!(source_id(&input), original);
        assert_eq!(text_clipboard(&display), "unchanged independent clipboard");
        println!(
            "GTK4 {backend_label} drag copy: hover and outside release wrote nothing; conflict retained exact target"
        );

        fs::remove_file(&output).unwrap();
        until(
            || to_model.n_items() == 1,
            "target watcher settled without the conflict",
        );
        hover();
        xd(&["mouseup", "1"]);
        until(
            || {
                status(&|message| {
                    message.starts_with("已复制：")
                        && message.contains("files-dnd-target")
                        && message.contains(r"\x80")
                })
            },
            "terminal captured-path receipt after physical drop",
        );
        assert_eq!(fs::read(&output).unwrap(), b"exact raw source");
        assert_ne!(source_id(&output), original);
        assert_eq!(source_id(&input), original);
        assert_eq!(fs::read(&input).unwrap(), b"exact raw source");
        assert_eq!(fs::read(&lookalike).unwrap(), b"different native leaf");
        assert_eq!(text_clipboard(&display), "unchanged independent clipboard");
        println!(
            "GTK4 {backend_label} drag copy: real inter-window pointer copied exact native bytes and kept source and clipboard"
        );

        let folder_name = "00-folder";
        let incoming = source.join(folder_name);
        let outgoing = target.join(folder_name);
        fs::create_dir(&incoming).unwrap();
        fs::create_dir(incoming.join("nested")).unwrap();
        fs::write(incoming.join("nested").join(raw), b"exact nested bytes").unwrap();
        fs::create_dir(&outgoing).unwrap();
        fs::write(outgoing.join("existing"), b"keep destination").unwrap();
        let folder_identity = source_id(&incoming);
        let conflict_identity = source_id(&outgoing);
        let folder_row = || {
            (0..from_model.n_items()).find(|&position| {
                from_model
                    .item(position)
                    .and_downcast::<glib::BoxedAnyObject>()
                    .is_some_and(|item| {
                        let row = item.borrow::<row_model::RowPresentation>();
                        row.kind == FileKind::Directory && row.name == folder_name
                    })
            })
        };
        until(
            || from_model.n_items() == 2 && to_model.n_items() == 3 && folder_row().is_some(),
            "folder drag source and occupied target settled",
        );
        selection.set_selected(folder_row().expect("committed directory row"));
        hover();
        assert!(!outgoing.join("nested").exists());
        xd(&["mouseup", "1"]);
        until(
            || status(&|message| message.contains("同名")),
            "folder drop reported the occupied destination",
        );
        assert_eq!(source_id(&outgoing), conflict_identity);
        assert_eq!(
            fs::read(outgoing.join("existing")).unwrap(),
            b"keep destination"
        );
        assert!(!outgoing.join("nested").exists());
        fs::remove_file(outgoing.join("existing")).unwrap();
        fs::remove_dir(&outgoing).unwrap();
        until(|| to_model.n_items() == 2, "folder drop target refreshed");

        hover();
        assert!(!outgoing.exists(), "hover must not create a directory");
        xd(&["mouseup", "1"]);
        until(
            || status(&|message| message.starts_with("已复制文件夹：")),
            "folder copy completed after physical drop",
        );
        assert_eq!(
            fs::read(outgoing.join("nested").join(raw)).unwrap(),
            b"exact nested bytes"
        );
        assert_eq!(source_id(&incoming), folder_identity);
        assert_ne!(source_id(&outgoing), folder_identity);
        assert_eq!(
            fs::read(incoming.join("nested").join(raw)).unwrap(),
            b"exact nested bytes"
        );
        assert_eq!(text_clipboard(&display), "unchanged independent clipboard");
        println!(
            "GTK4 {backend_label} drag folder copy: physical drop kept existing tree, then copied exact nested bytes without moving source"
        );

        let first = OsStr::from_bytes(b"row-%\x80");
        let second = OsStr::from_bytes(b"row-%\x81");
        fs::write(source.join(first), b"unrelated visible twin").unwrap();
        fs::write(source.join(second), b"the clicked native leaf").unwrap();
        let second_identity = source_id(&source.join(second));
        let model_position = |name: &OsStr| {
            (0..from_model.n_items())
                .find(|&index| from_model.native_name_at(index).as_deref() == Some(name))
        };
        let row_label = |name: &OsStr| {
            let display_name = jwm_file_core::display_native_name(name);
            descendants(from.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
                .find(|label| {
                    label.is_mapped()
                        && label.label().as_str() == display_name
                        && drag_controller(label).is_some()
                        && hit_center(&from, label).is_some()
                })
        };
        until(
            || model_position(first).is_some() && model_position(second).is_some(),
            "both distinguishable native rows are committed",
        );
        selection.set_selected(model_position(first).unwrap());
        until(
            || row_label(second).is_some(),
            "source twin has an allocated, hittable drag control after selection",
        );
        let stale_index = model_position(second).unwrap();
        let stale_object = from_model.item(stale_index).unwrap();
        let stale_label = row_label(second).unwrap();
        let stale_drag = drag_controller(&stale_label).unwrap();
        hover_from(&stale_label, &stale_drag);
        fs::write(
            source.join("00-rebind.txt"),
            b"force a new directory snapshot",
        )
        .unwrap();
        until(
            || {
                model_position(OsStr::new("00-rebind.txt")).is_some()
                    && model_position(second)
                        .and_then(|index| from_model.item(index))
                        .is_some_and(|item| item != stale_object)
            },
            "source committed a new model while the row gesture was held",
        );
        xd(&["mouseup", "1"]);
        until(|| stale_drag.drag().is_none(), "stale row drag ended");
        pump_for(200);
        assert!(!target.join(first).exists());
        assert!(!target.join(second).exists());

        selection.set_selected(model_position(first).unwrap());
        until(
            || row_label(second).is_some(),
            "rebound source twin has an allocated, hittable drag control",
        );
        let fresh_label = row_label(second).unwrap();
        let fresh_drag = drag_controller(&fresh_label).unwrap();
        hover_from(&fresh_label, &fresh_drag);
        xd(&["mouseup", "1"]);
        until(
            || status(&|message| message.starts_with("已复制：") && message.contains(r"\x81")),
            "rebound row copied the exact clicked native leaf",
        );
        assert_eq!(
            fs::read(target.join(second)).unwrap(),
            b"the clicked native leaf"
        );
        assert!(!target.join(first).exists());
        assert_eq!(source_id(&source.join(second)), second_identity);
        assert_eq!(text_clipboard(&display), "unchanged independent clipboard");
        println!(
            "GTK4 {backend_label} row drag copy: rebound native-name twin copied exactly; stale row drop wrote nothing"
        );

        let existing_tree = source_id(&outgoing);
        let folder_model_row = |name: &str| {
            (0..to_model.n_items())
                .find(|&row| to_model.native_name_at(row).as_deref() == Some(OsStr::new(name)))
        };
        fs::remove_file(&output).unwrap();
        until(
            || {
                (0..to_model.n_items())
                    .all(|row| to_model.native_name_at(row).as_deref() != Some(raw))
            },
            "parent leaf removed before the folder target tests",
        );
        let to_grid = descendants(to.upcast_ref())
            .into_iter()
            .find_map(|widget| widget.downcast::<gtk::GridView>().ok())
            .expect("target primary grid");
        for (kind, icons, view) in [
            ("row", false, to_list.upcast_ref::<gtk::Widget>()),
            ("icon", true, to_grid.upcast_ref()),
        ] {
            if icons {
                gtk::prelude::WidgetExt::activate_action(&to, "win.show-grid", None).unwrap();
                until(|| view.is_mapped(), "target switched to icon view");
            }
            let old_leaf = format!("01-{kind}-destination-a");
            let new_leaf = format!("01-{kind}-destination-b");
            let old_dest = target.join(&old_leaf);
            let new_dest = target.join(&new_leaf);
            let moved_dest = root.join(format!("held-{kind}-destination"));
            let prepared_dest = root.join(format!("prepared-{kind}-destination"));
            fs::create_dir(&old_dest).unwrap();
            fs::create_dir(&prepared_dest).unwrap();
            let old_identity = source_id(&old_dest);
            let new_identity = source_id(&prepared_dest);
            let visible_label = |marker: &str| {
                descendants(view)
                    .into_iter()
                    .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
                    .find(|label| {
                        label.is_mapped()
                            && label.label().as_str() == marker
                            && hit_center(&to, label).is_some()
                    })
            };
            let folder_label = |name: &str| {
                if icons {
                    visible_label(name)
                } else {
                    visible_label(&format!("▸ {name}"))
                }
            };
            let highlight = |label: &gtk::Label| {
                label
                    .parent()
                    .expect("the label is inside its registered row or tile")
            };
            let hover_folder = |label: &gtk::Label| {
                start_drag(&handle, &drag_source);
                finish_hover_at(label, &highlight(label), &drag_source);
            };
            until(
                || folder_model_row(&old_leaf).is_some() && folder_label(&old_leaf).is_some(),
                "old target folder is committed and visible",
            );
            let old_pos = folder_model_row(&old_leaf).unwrap();
            let old_label = folder_label(&old_leaf).unwrap();
            let old_point = widget_center(&to, &old_label);
            selection.set_selected(model_position(raw).unwrap());
            hover_folder(&old_label);
            assert!(!old_dest.join(raw).exists(), "hover does not write a file");
            fs::rename(&old_dest, &moved_dest).unwrap();
            fs::rename(&prepared_dest, &new_dest).unwrap();
            until(
                || {
                    let new_point =
                        folder_label(&new_leaf).and_then(|label| hit_center(&to, &label));
                    folder_model_row(&old_leaf).is_none()
                        && folder_model_row(&new_leaf) == Some(old_pos)
                        && new_point == Some(old_point)
                },
                "destination-only refresh rebound the item under the stationary pointer",
            );
            until(
                || {
                    folder_label(&new_leaf).is_some_and(|label| {
                        !highlight(&label)
                            .state_flags()
                            .contains(gtk::StateFlags::DROP_ACTIVE)
                    }) && !view.state_flags().contains(gtk::StateFlags::DROP_ACTIVE)
                },
                "rebound destination and view clear acceptance before release",
            );
            xd(&["mouseup", "1"]);
            until(
                || drag_source.drag().is_none(),
                "old folder-target drag ended",
            );
            pump_for(200);
            assert!(!moved_dest.join(raw).exists());
            assert!(!new_dest.join(raw).exists());
            assert!(!output.exists());
            assert_eq!(source_id(&moved_dest), old_identity);

            let new_label = folder_label(&new_leaf).unwrap();
            let plain_label = visible_label("notes %�.txt").expect("visible ordinary file");
            start_drag(&handle, &drag_source);
            let (px, py) = widget_center(&to, &plain_label);
            move_in("target", px, py);
            pump_for(160);
            move_in("target", px + 4, py);
            pump_for(160);
            if wayland {
                display.sync();
            }
            assert!(
                !highlight(&plain_label)
                    .state_flags()
                    .contains(gtk::StateFlags::DROP_ACTIVE)
            );
            assert!(!view.state_flags().contains(gtk::StateFlags::DROP_ACTIVE));
            assert!(drag_source.drag().is_some());
            xd(&["mouseup", "1"]);
            until(
                || drag_source.drag().is_none(),
                "releasing over an ordinary file ended the rejected drag",
            );
            pump_for(200);
            assert!(!output.exists());
            assert!(!new_dest.join(raw).exists());
            assert_eq!(source_id(&input), original);
            assert_eq!(fs::read(&lookalike).unwrap(), b"different native leaf");
            start_drag(&handle, &drag_source);
            finish_hover_at(&new_label, &highlight(&new_label), &drag_source);
            xd(&["mouseup", "1"]);
            until(
                || {
                    status(&|message| {
                        message.starts_with("已复制：") && message.contains(&new_leaf)
                    })
                },
                "fresh regular drop completed inside the new target folder",
            );
            assert_eq!(fs::read(new_dest.join(raw)).unwrap(), b"exact raw source");
            assert!(!output.exists());
            assert_eq!(source_id(&input), original);

            selection.set_selected(folder_row().unwrap());
            hover_folder(&new_label);
            xd(&["mouseup", "1"]);
            until(
                || {
                    status(&|message| {
                        message.starts_with("已复制文件夹：") && message.contains(&new_leaf)
                    })
                },
                "fresh tree drop completed inside the new target folder",
            );
            assert_eq!(
                fs::read(new_dest.join(folder_name).join("nested").join(raw)).unwrap(),
                b"exact nested bytes"
            );
            assert_eq!(source_id(&incoming), folder_identity);
            assert_eq!(source_id(&new_dest), new_identity);
            assert_eq!(source_id(&outgoing), existing_tree);
            assert_eq!(text_clipboard(&display), "unchanged independent clipboard");
            println!(
                "GTK4 {backend_label} folder {kind} target: stationary rebound drop wrote nothing; fresh file and folder copies stayed inside the chosen directory"
            );
            if icons {
                let reflow_source = OsStr::new("reflow-source.txt");
                fs::write(source.join(reflow_source), b"geometry witness").unwrap();
                for name in [
                    "00a-reflow",
                    "00b-reflow",
                    "00c-reflow",
                    "00d-reflow",
                    "00e-reflow",
                ] {
                    fs::create_dir(target.join(name)).unwrap();
                }
                let bound_at = |position| {
                    let name = to_model.native_name_at(position)?;
                    let label = folder_label(name.to_str()?)?;
                    Some((name, label, to_model.item(position)?))
                };
                // Overlap the actual painted tiles after reflow. With two
                // columns the old label center lands in the new gutter.
                let (a_pos, b_pos) = (3, 4);
                to_grid.set_max_columns(a_pos);
                to_grid.set_min_columns(a_pos);
                until(
                    || {
                        model_position(reflow_source).is_some()
                            && folder_label("00e-reflow").is_some()
                            && bound_at(a_pos).is_some()
                            && bound_at(b_pos).is_some()
                    },
                    "the three-column grid realizes both reflow folders",
                );
                let (a, a_label, a_object) = bound_at(a_pos).unwrap();
                let (b, b_label, b_object) = bound_at(b_pos).unwrap();
                let a_tile = highlight(&a_label);
                let b_tile = highlight(&b_label);
                let (x, y) = widget_center(&to, &a_label);
                let selects_b = || {
                    let (tx, ty) = to.surface_transform();
                    let mut hit = to.pick(
                        f64::from(x + 4) + tx,
                        f64::from(y) + ty,
                        gtk::PickFlags::DEFAULT,
                    );
                    while let Some(widget) = hit {
                        if widget == b_tile {
                            return true;
                        }
                        hit = widget.parent();
                    }
                    false
                };
                selection.set_selected(model_position(reflow_source).unwrap());
                hover_folder(&a_label);
                assert!(!selects_b());
                to_grid.set_max_columns(b_pos);
                to_grid.set_min_columns(b_pos);
                until(
                    || {
                        to_model.item(a_pos).as_ref() == Some(&a_object)
                            && to_model.item(b_pos).as_ref() == Some(&b_object)
                            && a_label.parent().as_ref() == Some(&a_tile)
                            && b_label.parent().as_ref() == Some(&b_tile)
                            && selects_b()
                    },
                    "the same bound tiles reflow and place B under the stationary pointer",
                );
                until(
                    || {
                        [&a_tile, &b_tile, view].into_iter().all(|widget| {
                            !widget.state_flags().contains(gtk::StateFlags::DROP_ACTIVE)
                        })
                    },
                    "the stale tile and grid clear acceptance before release",
                );
                xd(&["mouseup", "1"]);
                until(
                    || drag_source.drag().is_none(),
                    "geometry-invalidated drag ended",
                );
                pump_for(200);
                let in_a = target.join(&a).join(reflow_source);
                let in_b = target.join(&b).join(reflow_source);
                let in_parent = target.join(reflow_source);
                assert!(!in_a.exists());
                assert!(!in_b.exists());
                assert!(!in_parent.exists());

                hover_folder(&b_label);
                xd(&["mouseup", "1"]);
                until(
                    || {
                        status(&|message| {
                            message.starts_with("已复制：")
                                && message.contains(b.to_str().unwrap())
                                && message.contains("reflow-source.txt")
                        })
                    },
                    "a fresh drop into the reflowed tile reported completion",
                );
                assert_eq!(fs::read(&in_b).unwrap(), b"geometry witness");
                assert!(!in_a.exists());
                assert!(!in_parent.exists());
                assert_eq!(
                    fs::read(source.join(reflow_source)).unwrap(),
                    b"geometry witness"
                );
                assert_eq!(text_clipboard(&display), "unchanged independent clipboard");
                println!(
                    "GTK4 {backend_label} folder icon target: reflow of live tiles cleared acceptance, stale release wrote nothing"
                );
            }
        }

        // Start from the file itself, including the quick second press that
        // GTK would otherwise activate before a drag can cross the threshold.
        for icons in [true, false] {
            let action = if icons {
                "win.show-grid"
            } else {
                "win.show-list"
            };
            gtk::prelude::WidgetExt::activate_action(&from, action, None).unwrap();
            let view = if icons {
                "jwm-files-grid"
            } else {
                "jwm-files-list"
            };
            let visible = |text: &str| {
                descendants(from.upcast_ref())
                    .into_iter()
                    .find(|w| w.widget_name() == view && w.is_mapped())
                    .and_then(|w| {
                        descendants(&w)
                            .into_iter()
                            .filter_map(|w| w.downcast::<gtk::Label>().ok())
                            .find(|label| {
                                label.text() == text && hit_center(&from, label).is_some()
                            })
                    })
            };
            let name = jwm_file_core::display_native_name(raw);
            let folder = if icons {
                folder_name.to_string()
            } else {
                format!("▸ {folder_name}")
            };
            until(
                || visible(&name).is_some() && visible(&folder).is_some(),
                "source view ready",
            );
            let file = visible(&name).unwrap();
            let folder = visible(&folder).unwrap();
            let controller = drag_controller(&file).unwrap();
            let (fx, fy) = widget_center(&from, &folder);
            let click_then_drag = |x, y| {
                move_in("source", x, y);
                pump_for(40);
                xd(&["mousedown", "1"]);
                pump_for(30);
                xd(&["mouseup", "1"]);
                pump_for(45);
                xd(&["mousedown", "1"]);
                pump_for(130);
                move_in("source", x + 28, y);
                until(
                    || controller.drag().is_some(),
                    "quick second press started a drag",
                );
            };
            click_then_drag(fx, fy);
            move_in("source", fx, fy);
            pump_for(120);
            assert!(
                !folder
                    .parent()
                    .unwrap()
                    .state_flags()
                    .contains(gtk::StateFlags::DROP_ACTIVE)
            );
            xd(&["mouseup", "1"]);
            until(|| controller.drag().is_none(), "self-drop ended");
            assert!(!incoming.join(folder_name).exists());
            assert_eq!(
                from.title().as_deref(),
                Some(crate::browser_title(source.as_os_str()).as_str())
            );

            let (sx, sy) = if icons {
                let icon = file.parent().unwrap().first_child().unwrap();
                let bounds = icon.compute_bounds(&from).unwrap();
                let (tx, ty) = from.surface_transform();
                (
                    ((bounds.x() + bounds.width() / 2.) as f64 - tx).round() as i32,
                    ((bounds.y() + bounds.height() / 2.) as f64 - ty).round() as i32,
                )
            } else {
                widget_center(&from, &file)
            };
            click_then_drag(sx, sy);
            assert_eq!(selection.selected(), model_position(raw).unwrap());
            move_in("source", fx, fy);
            pump_for(120);
            move_in("source", fx + 4, fy);
            until(
                || {
                    folder
                        .parent()
                        .unwrap()
                        .state_flags()
                        .contains(gtk::StateFlags::DROP_ACTIVE)
                },
                "same-window destination highlighted",
            );
            let copied = incoming.join(raw);
            assert!(!copied.exists());
            display.sync();
            xd(&["mouseup", "1"]);
            until(
                || controller.drag().is_none() && copied.exists(),
                "same-window drop copied file",
            );
            assert_eq!(fs::read(&copied).unwrap(), b"exact raw source");
            assert_eq!(source_id(&input), original);
            assert_eq!(text_clipboard(&display), "unchanged independent clipboard");
            fs::remove_file(copied).unwrap();
            println!(
                "GTK4 {backend_label} {view}: click then drag copied into sibling folder, self-drop rejected"
            );
            if icons {
                gtk::prelude::WidgetExt::activate_action(&to, "win.show-list", None).unwrap();
                let background = || {
                    let x = f64::from(to_list.width()) / 2.;
                    let y = f64::from(to_list.height()) - 40.;
                    if !to_list.is_mapped()
                        || to_list.pick(x, y, gtk::PickFlags::DEFAULT).as_ref()
                            != Some(to_list.upcast_ref())
                    {
                        return None;
                    }
                    let point = to_list
                        .compute_point(&to, &gtk::graphene::Point::new(x as f32, y as f32))?;
                    let (tx, ty) = to.surface_transform();
                    Some((
                        (f64::from(point.x()) - tx).round() as i32,
                        (f64::from(point.y()) - ty).round() as i32,
                    ))
                };
                until(|| background().is_some(), "target list exposes blank space");
                start_drag(&file, &controller);
                let (x, y) = background().unwrap();
                move_in("target", x, y);
                pump_for(120);
                move_in("target", x + 4, y);
                until(
                    || {
                        // The local source can report COPY before the target
                        // has seen the motion or accepted the Wayland offer.
                        to_list.state_flags().contains(gtk::StateFlags::DROP_ACTIVE)
                            && controller.drag().is_some_and(|drag| {
                                drag.selected_action() == gtk::gdk::DragAction::COPY
                            })
                    },
                    "background accepts an exact inter-window copy",
                );
                assert!(!output.exists());
                display.sync();
                xd(&["mouseup", "1"]);
                until(
                    || controller.drag().is_none() && output.exists(),
                    "background copy completed",
                );
                assert_eq!(fs::read(&output).unwrap(), b"exact raw source");
                assert_eq!(source_id(&input), original);
                assert_eq!(text_clipboard(&display), "unchanged independent clipboard");
                println!(
                    "GTK4 {backend_label} grid file copied to another window's blank list area"
                );
            }
        }

        let markdown = OsStr::new("keyboard-preview.md");
        fs::write(source.join(markdown), b"# keyboard preview\n").unwrap();
        until(
            || model_position(markdown).is_some(),
            "the Markdown keyboard fixture is listed",
        );
        selection.set_selected(model_position(markdown).unwrap());
        let focus_preview = |popup: &gtk::Window, heading: &gtk::Label| {
            if wayland {
                popup.set_decorated(false);
                until(
                    || hit_center(popup, heading).is_some(),
                    "mapped native preview heading",
                );
                pump_for(150);
                let (x, y) = widget_center(popup, heading);
                move_in("preview", x, y);
                xd(&["click", "1"]);
            } else {
                let title = xd(&["search", "--onlyvisible", "--name", "^JWM Files · Preview$"]);
                assert_eq!(title.lines().count(), 1);
                assert_eq!(
                    xd(&["getwindowpid", &title]),
                    std::process::id().to_string()
                );
                xd(&["windowfocus", "--sync", &title]);
            }
            until(|| popup.is_active(), "native preview owns keyboard focus");
        };
        let key = |key: &str| {
            xd(&["key", "--clearmodifiers", key]);
        };
        verify_preview_keyboard(&app, &from, &focus_preview, &key);
        println!(
            "GTK4 {backend_label} preview keyboard: Space toggled focused Markdown source; Escape and ordinary Space closed"
        );
        let image_fixtures = include_str!("../tests/fixtures/preview-zoom.hex")
            .lines()
            .filter(|line| !line.starts_with('#'));
        for (name, hex) in ["small-zoom.png", "large-zoom.png"]
            .into_iter()
            .zip(image_fixtures)
        {
            let pixels: Vec<_> = (0..hex.len())
                .step_by(2)
                .map(|index| u8::from_str_radix(&hex[index..index + 2], 16).unwrap())
                .collect();
            fs::write(source.join(name), pixels).unwrap();
        }
        let show_preview = |name: &str| {
            let name = OsStr::new(name);
            until(
                || model_position(name).is_some(),
                "preview file in the source model",
            );
            selection.set_selected(model_position(name).unwrap());
            gtk::prelude::WidgetExt::activate_action(&from, "win.quick-preview", None).unwrap();
        };
        verify_image_zoom(&app, &show_preview, &focus_preview, &key);
        println!(
            "GTK4 {backend_label} image zoom: small fit stayed native; large fit upgraded to full size, scrolled both axes, and reset on the next file"
        );

        let a = "zz-preview-a.txt";
        let link = "zz-preview-b.link";
        let c = "zz-preview-c.txt";
        fs::write(source.join(a), b"first neighbor\n").unwrap();
        fs::write(source.join(c), b"old third neighbor\n").unwrap();
        std::os::unix::fs::symlink(source.join(a), source.join(link)).unwrap();
        let rank = |name: &str| model_position(OsStr::new(name));
        until(
            || [a, link, c].into_iter().all(|name| rank(name).is_some()),
            "regular and symlink siblings committed",
        );
        assert!(rank(a).unwrap() < rank(link).unwrap());
        assert!(rank(link).unwrap() < rank(c).unwrap());
        show_preview(a);
        let popup = app
            .windows()
            .into_iter()
            .find(|window| window.title().as_deref() == Some("JWM Files · Preview"))
            .expect("preview reused for adjacent files");
        let heading = || {
            descendants(popup.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
                .find(|label| label.label().starts_with(source.to_str().unwrap()))
        };
        let at = |name: &str, expected: &str| {
            let matches = || {
                popup.is_mapped()
                    && heading().is_some_and(|label| label.label().ends_with(name))
                    && descendants(popup.upcast_ref()).into_iter().any(|widget| {
                        widget.downcast::<gtk::TextView>().is_ok_and(|view| {
                            let text = view.buffer();
                            view.is_mapped()
                                && text
                                    .text(&text.start_iter(), &text.end_iter(), false)
                                    .as_str()
                                    == expected
                        })
                    })
            };
            let description = format!("the same preview shows {name} with exact text");
            until(matches, &description);
        };
        at(a, "first neighbor\n");
        focus_preview(&popup, &heading().unwrap());
        let nav_button = |name: &str| {
            descendants(popup.upcast_ref())
                .into_iter()
                .find(|widget| widget.widget_name().as_str() == name)
                .and_downcast::<gtk::Button>()
                .unwrap()
        };
        let next_file = nav_button("jwm-files-preview-next");
        let previous_file = nav_button("jwm-files-preview-previous");
        let mut hit = None;
        until(
            || {
                let Some(bounds) = next_file.compute_bounds(&popup) else {
                    return false;
                };
                if !next_file.is_mapped()
                    || !next_file.is_sensitive()
                    || bounds.width() <= 0.0
                    || bounds.height() <= 0.0
                {
                    return false;
                }
                let x = f64::from(bounds.x() + bounds.width() / 2.0);
                let y = f64::from(bounds.y() + bounds.height() / 2.0);
                let picked = popup.pick(x, y, gtk::PickFlags::DEFAULT);
                let hits_next = picked.is_some_and(|widget| {
                    let next: &gtk::Widget = next_file.upcast_ref();
                    &widget == next || widget.is_ancestor(next)
                });
                if hits_next {
                    hit = Some((x, y));
                }
                hit.is_some()
            },
            "the mapped preview Next button has a native hit point",
        );
        let (x, y) = hit.unwrap();
        let (tx, ty) = popup.surface_transform();
        let (x, y) = ((x - tx).round() as i32, (y - ty).round() as i32);
        if wayland {
            move_in("preview", x, y);
        } else {
            let title = xd(&["search", "--onlyvisible", "--name", "^JWM Files · Preview$"]);
            assert_eq!(title.lines().count(), 1);
            assert_eq!(
                xd(&["getwindowpid", &title]),
                std::process::id().to_string()
            );
            xd(&[
                "mousemove",
                "--window",
                &title,
                &x.to_string(),
                &y.to_string(),
            ]);
        }
        xd(&["click", "1"]);
        at(c, "old third neighbor\n");
        assert_eq!(selection.selected(), rank(c).unwrap());
        assert!(!next_file.is_sensitive());
        assert!(previous_file.is_sensitive());
        assert!(heading().unwrap().grab_focus());
        tab_to(
            &popup,
            previous_file.upcast_ref(),
            &key,
            "native Tab reached the previous-file button",
        );
        key("space");
        at(a, "first neighbor\n");
        assert_eq!(selection.selected(), rank(a).unwrap());
        assert!(popup.is_mapped());
        key("ctrl+Page_Down");
        at(c, "old third neighbor\n");
        assert_eq!(selection.selected(), rank(c).unwrap());
        key("ctrl+Page_Down");
        pump_for(300);
        assert_eq!(selection.selected(), rank(c).unwrap());
        at(c, "old third neighbor\n");
        key("ctrl+Page_Up");
        at(a, "first neighbor\n");
        assert_eq!(selection.selected(), rank(a).unwrap());
        key("ctrl+Page_Down");
        at(c, "old third neighbor\n");

        let old_model = from_model.item(rank(c).unwrap()).unwrap();
        let replacement = root.join("replaced-neighbor.txt");
        fs::write(&replacement, b"new third neighbor\n").unwrap();
        fs::rename(&replacement, source.join(c)).unwrap();
        until(
            || {
                rank(c)
                    .and_then(|position| from_model.item(position))
                    .is_some_and(|item| item != old_model)
            },
            "watcher committed a replacement at the same native leaf",
        );
        let saved = selection.selected();
        key("ctrl+Page_Up");
        pump_for(300);
        at(c, "old third neighbor\n");
        assert_eq!(selection.selected(), saved);

        show_preview(c);
        at(c, "new third neighbor\n");
        key("ctrl+Page_Up");
        at(a, "first neighbor\n");
        let old_model = from_model.item(rank(a).unwrap()).unwrap();
        gtk::prelude::WidgetExt::activate_action(&from, "win.new-tab", None).unwrap();
        until(
            || {
                rank(a)
                    .and_then(|position| from_model.item(position))
                    .is_some_and(|item| item != old_model)
            },
            "a different tab committed the same directory",
        );
        until(
            || !popup.is_mapped(),
            "switching tabs closes the previous tab's preview",
        );
        println!(
            "GTK4 {backend_label} preview siblings: real Ctrl+Page keys skipped a symlink, stayed at the boundary, and rejected a replaced entry; switching tabs closed the old preview"
        );
        show_preview(c);
        let current_preview = || {
            app.windows().into_iter().find(|window| {
                window.is_mapped() && window.title().as_deref() == Some("JWM Files · Preview")
            })
        };
        until(
            || current_preview().is_some(),
            "new tab can open its own preview",
        );
        let current = current_preview().unwrap();
        assert_ne!(current, popup);
        until(
            || {
                descendants(current.upcast_ref()).into_iter().any(|widget| {
                    widget
                        .downcast_ref::<gtk::TextView>()
                        .filter(|text| text.is_mapped())
                        .is_some_and(|text| {
                            let buffer = text.buffer();
                            buffer.text(&buffer.start_iter(), &buffer.end_iter(), true)
                                == "new third neighbor\n"
                        })
                })
            },
            "new tab displays the correct current file content",
        );
        let current_heading = descendants(current.upcast_ref())
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
            .find(|label| label.label().ends_with(c))
            .unwrap();
        focus_preview(&current, &current_heading);
        key("Escape");
        until(
            || !current.is_mapped(),
            "Escape closes the preview after navigation",
        );
        println!(
            "GTK4 {backend_label} preview controls: pointer Next and Tab/Space Previous selected exact files; Escape closed"
        );

        let near = "zzzz-reveal-a.txt";
        let far = "zzzz-reveal-c.txt";
        fs::write(source.join(near), b"nearby preview\n").unwrap();
        for index in 0..160 {
            std::os::unix::fs::symlink(
                source.join(near),
                source.join(format!("zzzz-reveal-b-{index:03}.link")),
            )
            .unwrap();
        }
        fs::write(source.join(far), b"far-away preview\n").unwrap();
        until(
            || {
                rank(near)
                    .zip(rank(far))
                    .is_some_and(|(near, far)| far - near == 161)
            },
            "the two previewable files surround 160 skipped links",
        );

        let wheel_clicked = "zzzz-scroll-032.txt";
        let wheel_decoy = "zzzz-scroll-033.txt";
        let wheel_exact = "Native wheel target: 资料 % β\n";
        let wheel_other = "Adjacent row, never preview this body\n";
        if wayland {
            for index in 0..64 {
                let name = format!("zzzz-scroll-{index:03}.txt");
                let body = if name == wheel_clicked {
                    wheel_exact
                } else {
                    wheel_other
                };
                fs::write(source.join(&name), body).unwrap();
            }
            until(
                || rank("zzzz-scroll-063.txt").is_some(),
                "wheel target and decoy committed before scroll setup",
            );
        }

        let source_views = descendants(from.upcast_ref());
        let primary = |widget: &gtk::Widget| {
            widget
                .downcast_ref::<gtk::ListView>()
                .and_then(gtk::ListView::model)
                .or_else(|| {
                    widget
                        .downcast_ref::<gtk::GridView>()
                        .and_then(gtk::GridView::model)
                })
                .as_ref()
                == Some(selection.upcast_ref::<gtk::SelectionModel>())
        };
        for (action, icons) in [("win.show-list", false), ("win.show-grid", true)] {
            let view = source_views
                .iter()
                .find(|widget| {
                    primary(widget)
                        && if icons {
                            widget.is::<gtk::GridView>()
                        } else {
                            widget.is::<gtk::ListView>()
                        }
                })
                .unwrap();
            gtk::prelude::WidgetExt::activate_action(&from, action, None).unwrap();
            until(
                || view.is_mapped() && view.height() > 0,
                "primary view mapped",
            );
            let visible_item = |name: &str, selected: bool| {
                descendants(view).into_iter().any(|widget| {
                    let Some(label) = widget.downcast_ref::<gtk::Label>() else {
                        return false;
                    };
                    if label.label().as_str() != name || !label.is_mapped() {
                        return false;
                    }
                    let Some(bounds) = label.compute_bounds(view) else {
                        return false;
                    };
                    if bounds.y() < 0.0
                        || bounds.height() <= 0.0
                        || bounds.y() + bounds.height() > view.height() as f32
                        || hit_center(&from, label).is_none()
                    {
                        return false;
                    }
                    if !selected {
                        return true;
                    }
                    let mut parent = label.parent();
                    while let Some(widget) = parent {
                        if &widget == view {
                            break;
                        }
                        if widget.state_flags().contains(gtk::StateFlags::SELECTED) {
                            return true;
                        }
                        parent = widget.parent();
                    }
                    false
                })
            };
            gtk::prelude::WidgetExt::activate_action(
                view,
                "list.scroll-to-item",
                Some(&rank(near).unwrap().to_variant()),
            )
            .unwrap();
            until(
                || visible_item(near, false),
                "near item is actually visible",
            );
            selection.set_selected(rank(far).unwrap());
            pump_for(180);
            assert!(
                !visible_item(far, false),
                "selection alone left the far item offscreen"
            );

            show_preview(near);
            let owned = || {
                app.windows().into_iter().find(|window| {
                    window.is_mapped() && window.title().as_deref() == Some("JWM Files · Preview")
                })
            };
            until(|| owned().is_some(), "preview maps for the near file");
            let preview = owned().unwrap();
            let title_at = |name: &str| {
                descendants(preview.upcast_ref())
                    .into_iter()
                    .find_map(|widget| {
                        widget
                            .downcast::<gtk::Label>()
                            .ok()
                            .filter(|label| label.label().ends_with(name))
                    })
            };
            until(|| title_at(near).is_some(), "preview owns the near file");
            focus_preview(&preview, &title_at(near).unwrap());
            key("ctrl+Page_Down");
            until(
                || title_at(far).is_some() && selection.selected() == rank(far).unwrap(),
                "the preview advanced without closing and selected the far file",
            );
            assert!(
                preview.is_active(),
                "scroll must not focus the background pane"
            );
            key("Escape");
            until(
                || !preview.is_mapped(),
                "Escape still closes the same preview",
            );
            until(
                || visible_item(far, true),
                "the exact selected file is now visible in the parent viewport",
            );
            if wayland && !icons {
                assert!(
                    !visible_item(wheel_clicked, false),
                    "wheel target starts offscreen"
                );
                let selected = selection.selected();
                assert_eq!(
                    from_model.native_name_at(selected).as_deref(),
                    Some(OsStr::new(far))
                );
                let list = view.downcast_ref::<gtk::ListView>().unwrap();
                let adjustment = list.vadjustment().unwrap();
                let far_label = descendants(view)
                    .into_iter()
                    .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
                    .find(|label| label.label() == far && hit_center(&from, label).is_some())
                    .expect("hittable starting row");
                let (x, y) = widget_center(&from, &far_label);
                move_in("source", x, y);
                until(|| from.is_active(), "wheel input targets the Files browser");
                let mut detents = 0;
                while !visible_item(wheel_clicked, false) && detents < 32 {
                    let before = adjustment.value();
                    xd(&["click", "--delay", "0", "5"]);
                    until(
                        || adjustment.value() > before,
                        "physical host wheel moved the native GTK list",
                    );
                    detents += 1;
                }
                assert!(detents > 0 && visible_item(wheel_clicked, false));
                assert_eq!(
                    selection.selected(),
                    selected,
                    "wheel alone changed selection"
                );
                assert!(owned().is_none(), "wheel alone opened a preview");

                let label = descendants(view)
                    .into_iter()
                    .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
                    .find(|label| {
                        label.label() == wheel_clicked && hit_center(&from, label).is_some()
                    })
                    .expect("hittable exact file after scrolling");
                let (x, y) = widget_center(&from, &label);
                move_in("source", x, y);
                xd(&["click", "1"]);
                until(
                    || {
                        from_model.native_name_at(selection.selected()).as_deref()
                            == Some(OsStr::new(wheel_clicked))
                    },
                    "physical click selected the live row rather than a recycled row",
                );
                key("space");
                until(
                    || {
                        owned().is_some_and(|pane| {
                            let widgets = descendants(pane.upcast_ref());
                            widgets.iter().any(|widget| {
                                widget.downcast_ref::<gtk::Label>().is_some_and(|label| {
                                    label.label().ends_with(wheel_clicked) && label.is_mapped()
                                })
                            }) && widgets.iter().any(|widget| {
                                widget.downcast_ref::<gtk::TextView>().is_some_and(|view| {
                                    let body = view.buffer();
                                    view.is_mapped()
                                        && body
                                            .text(&body.start_iter(), &body.end_iter(), false)
                                            .as_str()
                                            == wheel_exact
                                })
                            })
                        })
                    },
                    "native Space showed the clicked file's exact body",
                );
                let wheel_preview = owned().unwrap();
                let heading = descendants(wheel_preview.upcast_ref())
                    .into_iter()
                    .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
                    .find(|label| label.is_mapped() && label.label().ends_with(wheel_clicked))
                    .expect("mapped heading for the exact file");
                focus_preview(&wheel_preview, &heading);
                key("Escape");
                until(
                    || !wheel_preview.is_mapped(),
                    "Escape closes the wheel preview",
                );
                assert_eq!(
                    fs::read(source.join(wheel_clicked)).unwrap(),
                    wheel_exact.as_bytes()
                );
                assert_eq!(
                    fs::read(source.join(wheel_decoy)).unwrap(),
                    wheel_other.as_bytes()
                );
                println!(
                    "GTK4 Wayland wheel preview: wheel alone kept selection, pointer and Space opened exact live row"
                );
            }
        }
        println!(
            "GTK4 {backend_label} preview reveal: selected offscreen row and icon came into view without stealing popup focus"
        );

        let cross_name = OsStr::new("cut-cross.txt");
        let moving = source.join(cross_name);
        fs::write(&moving, b"preserve original bytes").unwrap();
        let moving_id = source_id(&moving);
        let mount = PathBuf::from(command_output(
            Command::new("mktemp").args(["-d", "/dev/shm/jwm-files-cut-proof.XXXXXXXX"]),
        ));
        assert_eq!(mount.parent(), Some(Path::new("/dev/shm")));
        assert_ne!(
            source_id(&source).0,
            source_id(&mount).0,
            "fixture must exercise two different devices, not a mocked move error"
        );
        let blocked = mount.join(cross_name);
        let copied = mount.join("cut-cross (copy).txt");
        fs::write(&blocked, b"existing destination").unwrap();
        let blocked_id = source_id(&blocked);
        open_window(&app, &mount, &root, &[], &buffer);
        let cross_title = crate::browser_title(mount.as_os_str());
        let cross_window = || {
            app.windows().into_iter().find(|window| {
                window.is_mapped() && window.title().as_deref() == Some(cross_title.as_str())
            })
        };
        until(
            || cross_window().is_some(),
            "native Files window committed the other mount",
        );
        let cross = cross_window().unwrap();
        let (_, cross_model) = get_model(&cross);
        until(
            || {
                cross.is_mapped()
                    && cross_model.n_items() == 1
                    && model_position(cross_name).is_some()
            },
            "both exact cut and copy directories are committed",
        );
        let act = |window: &gtk::Window, action: &str| {
            gtk::prelude::WidgetExt::activate_action(window, action, None).unwrap();
        };
        let cross_status = |expected: &dyn Fn(&str) -> bool| {
            descendants(cross.upcast_ref()).into_iter().any(|widget| {
                widget
                    .downcast::<gtk::Label>()
                    .is_ok_and(|label| label.is_mapped() && expected(label.label().as_str()))
            })
        };
        let cut = || {
            selection.set_selected(model_position(cross_name).unwrap());
            act(&from, "win.cut-file");
            assert!(matches!(
                buffer.borrow().as_ref(),
                Some(copy_ui::StoredCopy::Cut(_, copy_ui::MoveKind::Regular))
            ));
        };
        cut();
        act(&cross, "win.paste-file");
        until(
            || cross_status(&|message| message.contains("已有同名") && message.contains("未移动")),
            "ordinary cross-mount paste refused to replace an existing item",
        );
        assert!(!copied.exists());
        assert_eq!(source_id(&moving), moving_id);
        assert_eq!(source_id(&blocked), blocked_id);

        cut();
        act(&cross, "win.paste-as-copy");
        until(
            || {
                cross_status(&|message| {
                    message.contains("cut-cross (copy).txt") && message.starts_with("已复制")
                })
            },
            "explicit paste-as-copy reported the actual alternate filename",
        );
        assert_eq!(fs::read(&copied).unwrap(), b"preserve original bytes");
        assert_eq!(source_id(&copied).0, blocked_id.0);
        assert_ne!(source_id(&copied), blocked_id);
        assert_eq!(source_id(&moving), moving_id);
        assert_eq!(fs::read(&moving).unwrap(), b"preserve original bytes");
        assert_eq!(source_id(&blocked), blocked_id);
        assert_eq!(fs::read(&blocked).unwrap(), b"existing destination");

        assert!(buffer.borrow().is_none());
        act(&to, "win.paste-file");
        until(
            || status(&|message| message == "请先复制或剪切要粘贴的项目。"),
            "ordinary paste has no latent cut after the explicit copy",
        );
        assert!(!target.join(cross_name).exists());
        assert_eq!(source_id(&moving), moving_id);
        assert!(!system_transfer::has_files(&display.clipboard()));
        fs::remove_file(&blocked).unwrap();
        // The previous copy and external removal can each refresh the
        // target. This action requires a committed directory, not a model
        // that still contains the removed blocker or a scan in progress.
        until(
            || {
                cross_model.n_items() == 1
                    && cross_model.native_name_at(0).as_deref()
                        == Some(OsStr::new("cut-cross (copy).txt"))
            },
            "other volume committed the clean target after removing its blocker",
        );
        cut();
        act(&cross, "win.paste-file");
        assert!(
            cross_status(&|message| message.starts_with("正在移动：")),
            "the final paste must dispatch a move from the current cut"
        );
        until(
            || cross_status(&|message| message.starts_with("已移动：")),
            "ordinary paste published the exact file on the other volume before retiring the source",
        );
        assert_eq!(fs::read(&blocked).unwrap(), b"preserve original bytes");
        assert!(!moving.exists());
        assert_eq!(source_id(&blocked).0, source_id(&mount).0);
        println!(
            "GTK4 {backend_label} cross-mount move: copied exact bytes and retired the source"
        );
        cross.close();
        fs::remove_file(&copied).unwrap();
        fs::remove_file(&blocked).unwrap();
        fs::remove_dir(&mount).unwrap();
        println!(
            "GTK4 {backend_label} cut as copy: explicit action copied across distinct devices, preserved source and conflict, and left no pending move"
        );
    }

    fn verify_image_zoom(
        app: &gtk::Application,
        show_image: &impl Fn(&str),
        focus_preview: &impl Fn(&gtk::Window, &gtk::Label),
        key: &impl Fn(&str),
    ) {
        let locate = |name: &str, dimensions: (i32, i32)| {
            let popup = app.windows().into_iter().find(|window| {
                window.is_mapped() && window.title().as_deref() == Some("JWM Files · Preview")
            })?;
            let widgets = descendants(popup.upcast_ref());
            let stack = widgets
                .iter()
                .filter_map(|widget| widget.downcast_ref::<gtk::Stack>())
                .find(|stack| stack.is_mapped() && stack.child_by_name("fit").is_some())?
                .clone();
            let fit = stack
                .child_by_name("fit")?
                .downcast::<gtk::Picture>()
                .ok()?;
            let scroll = stack
                .child_by_name("original")?
                .downcast::<gtk::ScrolledWindow>()
                .ok()?;
            let original = scroll
                .child()
                .and_downcast::<gtk::Viewport>()?
                .child()
                .and_downcast::<gtk::Picture>()?;
            let description = format!("PNG 图片 · {} × {}", dimensions.0, dimensions.1);
            if fit.paintable().is_none()
                || fit.alternative_text().as_deref() != Some(description.as_str())
            {
                return None;
            }
            let header = widgets
                .iter()
                .filter_map(|widget| widget.downcast_ref::<gtk::Label>())
                .find(|label| label.label().ends_with(name))?
                .clone();
            let toggle = widgets
                .iter()
                .filter_map(|widget| widget.downcast_ref::<gtk::ToggleButton>())
                .find(|button| {
                    button.is_mapped() && button.label().as_deref() == Some("原始尺寸（100%）")
                })?
                .clone();
            Some((popup, header, stack, fit, scroll, original, toggle))
        };
        let open = |name: &str, dimensions| {
            show_image(name);
            until(
                || locate(name, dimensions).is_some(),
                "correct image received a native preview",
            );
            locate(name, dimensions).unwrap()
        };
        let (popup, _, stack, fit, _, _, toggle) = open("small-zoom.png", (32, 17));
        until(
            || fit.width() == 32 && fit.height() == 17,
            "Fit does not enlarge a small image",
        );
        assert_eq!(stack.visible_child_name().as_deref(), Some("fit"));
        assert!(!toggle.is_active());

        let (same_popup, heading, stack, fit, scroll, original, toggle) =
            open("large-zoom.png", (1500, 1100));
        assert_eq!(same_popup, popup);
        until(
            || fit.is_mapped() && fit.width() > 0 && fit.width() < 1500 && fit.height() < 1100,
            "large Fit occupies only the preview viewport",
        );
        let fit_texture = fit.paintable().unwrap();
        assert!(fit_texture.intrinsic_width() < 1500);
        assert!(fit_texture.intrinsic_height() < 1100);
        assert!(original.paintable().is_none());
        focus_preview(&popup, &heading);
        assert!(heading.grab_focus());
        until(|| heading.has_focus(), "the image path owns GTK focus");
        // A Wayland focus click can still be en route to the path label.
        // Follow it with real Tab instead of racing it with a direct focus grab.
        tab_to(
            &popup,
            toggle.upcast_ref(),
            key,
            "native Tab reached the image size toggle",
        );
        let viewport_size = (popup.width(), popup.height());
        key("space");
        until(
            || toggle.is_active() || !popup.is_mapped(),
            "native Space activated the image size toggle",
        );
        assert!(popup.is_mapped(), "Space dismissed the image preview");
        let axes = [scroll.hadjustment(), scroll.vadjustment()];
        let has_range = |axis: &gtk::Adjustment| {
            axis.page_size() > 0.0 && axis.upper() - axis.page_size() > axis.lower()
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        until(
            || {
                if original.is_mapped()
                    && original.paintable().is_some_and(|texture| {
                        texture.intrinsic_width() == 1500 && texture.intrinsic_height() == 1100
                    })
                    && original.width() == 1500
                    && original.height() == 1100
                    && axes.iter().all(has_range)
                {
                    return true;
                }
                assert!(
                    Instant::now() < deadline,
                    "100% layout: mapped={}, image={}x{}, viewport={}x{}, scroll={:?}",
                    original.is_mapped(),
                    original.width(),
                    original.height(),
                    scroll.width(),
                    scroll.height(),
                    axes.each_ref()
                        .map(|axis| (axis.lower(), axis.upper(), axis.page_size())),
                );
                false
            },
            "100% matches the decoded logical size and can pan in both directions",
        );
        assert_eq!(stack.visible_child_name().as_deref(), Some("original"));
        assert_eq!((popup.width(), popup.height()), viewport_size);
        assert!(!fit.is_mapped());
        let full_texture = original.paintable().unwrap();
        assert_eq!(full_texture.intrinsic_width(), 1500);
        assert_eq!(full_texture.intrinsic_height(), 1100);
        let viewport = scroll.child().and_downcast::<gtk::Viewport>().unwrap();
        let initial = original.compute_bounds(&viewport).unwrap();
        let start = axes.each_ref().map(|axis| axis.value());
        for axis in &axes {
            assert_eq!(axis.value(), axis.lower());
            axis.set_value(axis.upper() - axis.page_size());
            assert!((axis.value() + axis.page_size() - axis.upper()).abs() < 1.0);
            assert!(axis.value() > axis.lower());
        }
        let [dx, dy] = std::array::from_fn(|axis| axes[axis].value() - start[axis]);
        until(
            || {
                original.compute_bounds(&viewport).is_some_and(|bounds| {
                    (f64::from(initial.x() - bounds.x()) - dx).abs() <= 1.0
                        && (f64::from(initial.y() - bounds.y()) - dy).abs() <= 1.0
                        && (f64::from(bounds.x() + bounds.width()) - axes[0].page_size()).abs()
                            <= 1.0
                        && (f64::from(bounds.y() + bounds.height()) - axes[1].page_size()).abs()
                            <= 1.0
                })
            },
            "both far image edges reached the live viewport after panning",
        );
        let (same_popup, _, stack, fit, _, _, toggle) = open("small-zoom.png", (32, 17));
        assert_eq!(same_popup, popup);
        assert_eq!(stack.visible_child_name().as_deref(), Some("fit"));
        assert!(!toggle.is_active());
        assert!(axes.iter().all(|axis| axis.value() == axis.lower()));
        until(
            || fit.width() == 32 && fit.height() == 17,
            "the next file returns to Fit and clean scroll positions",
        );
    }

    fn verify_preview_keyboard(
        app: &gtk::Application,
        parent: &gtk::Window,
        focus_preview: &impl Fn(&gtk::Window, &gtk::Label),
        key: &impl Fn(&str),
    ) {
        let preview_widgets = || {
            let popup = app.windows().into_iter().find(|window| {
                window.is_mapped() && window.title().as_deref() == Some("JWM Files · Preview")
            })?;
            let widgets = descendants(popup.upcast_ref());
            let source = widgets
                .iter()
                .filter_map(|widget| widget.downcast_ref::<gtk::ToggleButton>())
                .find(|button| button.is_mapped() && button.label().as_deref() == Some("查看源码"))?
                .clone();
            let heading = widgets
                .iter()
                .filter_map(|widget| widget.downcast_ref::<gtk::Label>())
                .find(|label| label.label().ends_with("/keyboard-preview.md"))?
                .clone();
            let buffer = widgets
                .iter()
                .find_map(|widget| widget.downcast_ref::<gtk::TextView>())?
                .buffer();
            (buffer
                .text(&buffer.start_iter(), &buffer.end_iter(), false)
                .trim()
                == "keyboard preview")
                .then_some((popup, heading, source, buffer))
        };
        let open = || {
            gtk::prelude::WidgetExt::activate_action(parent, "win.quick-preview", None).unwrap();
            until(
                || preview_widgets().is_some(),
                "native Markdown preview rendered",
            );
            preview_widgets().unwrap()
        };
        let (popup, heading, toggle, text) = open();
        focus_preview(&popup, &heading);
        assert!(heading.grab_focus());
        until(|| heading.has_focus(), "the preview path owns GTK focus");
        tab_to(
            &popup,
            toggle.upcast_ref(),
            key,
            "native Tab reached the Markdown source button",
        );
        let body = || text.text(&text.start_iter(), &text.end_iter(), false);
        assert!(!toggle.is_active());
        key("space");
        until(
            || toggle.is_active() && body().as_str() == "# keyboard preview\n",
            "native Space showed exact Markdown source without dismissing",
        );
        assert!(popup.is_mapped() && toggle.has_focus());
        key("space");
        until(
            || !toggle.is_active() && body().trim() == "keyboard preview",
            "second native Space restored rendered Markdown",
        );
        assert!(popup.is_mapped() && toggle.has_focus());
        key("Escape");
        until(
            || !popup.is_mapped(),
            "Escape still closes on the focused button",
        );

        let (popup, heading, toggle, _) = open();
        focus_preview(&popup, &heading);
        assert!(heading.grab_focus());
        until(
            || heading.has_focus(),
            "the reopened preview path owns GTK focus",
        );
        assert!(!toggle.has_focus());
        key("space");
        until(|| !popup.is_mapped(), "Space on non-button content closes");
    }

    #[test]
    #[ignore = "requires private X11 and real file-manager-created GTK bookmarks"]
    fn native_installed_gtk_bookmark_handoff() {
        gtk::init().unwrap();
        let display = gtk::gdk::Display::default().unwrap();
        assert_eq!(display.type_().name(), "GdkX11Display");
        let root = PathBuf::from(std::env::var_os("JWM_FILE_BOOKMARK_PILOT_ROOT").unwrap());
        let config = glib::user_config_dir();
        assert_eq!(config, root.join("xdg_config_home"));
        let bookmarks_file = config.join("gtk-3.0/bookmarks");
        let original = fs::read(&bookmarks_file).unwrap();
        let start = root.join("start");
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.InstalledBookmarkPilot")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(None::<&gio::Cancellable>).unwrap();
        open_window(&app, &start, &root, &[], &copy_ui::CopyBuffer::default());
        let window = app.active_window().unwrap();
        let model = descendants(window.upcast_ref())
            .into_iter()
            .find_map(|widget| {
                let list = widget.downcast::<gtk::ListView>().ok()?;
                let selection = list.model()?.downcast::<gtk::MultiSelection>().ok()?;
                selection
                    .model()?
                    .downcast::<row_model::FileRowModel>()
                    .ok()
            })
            .unwrap();
        let at = |path: &Path, name: &str| {
            let title = crate::browser_title(path.as_os_str());
            window.is_mapped()
                && window.title().as_deref() == Some(title.as_str())
                && first_label(&model).as_deref() == Some(name)
        };
        until(|| at(&start, "neutral.txt"), "neutral JWM Files listing");
        let bookmarks = descendants(window.upcast_ref())
            .into_iter()
            .find(|widget| widget.widget_name() == "jwm-files-gtk-bookmarks")
            .and_downcast::<gtk::Expander>()
            .unwrap();
        bookmarks.set_expanded(true);
        let rows = || {
            descendants(bookmarks.upcast_ref())
                .into_iter()
                .filter(|widget| widget.widget_name() == "jwm-files-gtk-bookmark-row")
                .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
                .collect::<Vec<_>>()
        };
        until(|| rows().len() == 2, "two real GTK bookmarks");
        let rows = rows();
        for (ancestor, marker) in [
            ("JWM 素材", "from-jwm.txt"),
            ("Doggy 素材", "from-doggy.txt"),
        ] {
            let location = root.join(ancestor).join("Assets");
            let expected = location.display().to_string();
            let matching = rows
                .iter()
                .filter(|row| row.tooltip_text().as_deref() == Some(expected.as_str()))
                .collect::<Vec<_>>();
            assert_eq!(matching.len(), 1);
            let row = matching[0];
            assert!(row.is_mapped());
            assert!(descendants(row.upcast_ref()).into_iter().any(|widget| {
                widget
                    .downcast::<gtk::Label>()
                    .is_ok_and(|label| label.text().as_str() == "Assets")
            }));
            row.emit_clicked();
            until(|| at(&location, marker), "exact GTK bookmark destination");
            gtk::prelude::WidgetExt::activate_action(&window, "win.back", None).unwrap();
            until(
                || at(&start, "neutral.txt"),
                "Back after reading a GTK bookmark",
            );
        }
        assert_eq!(fs::read(&bookmarks_file).unwrap(), original);
        window.close();
        println!("GTK4 X11 bookmark migration: two exact marker rows opened and both returned");

        let watch_config = root.join("live-bookmark-config");
        fs::create_dir(&watch_config).unwrap();
        let opened = Rc::new(RefCell::new(Vec::new()));
        let pane = gtk_bookmarks::install(watch_config.clone(), {
            let opened = opened.clone();
            move |path| opened.borrow_mut().push(path)
        });
        let live = gtk::Window::builder()
            .title("JWM Files live bookmark keyboard fixture")
            .child(&pane)
            .build();
        live.present();
        let empty = || {
            descendants(pane.upcast_ref()).into_iter().any(|widget| {
                widget
                    .downcast::<gtk::Label>()
                    .is_ok_and(|label| label.text().as_str() == "没有可用的 GTK 书签。")
            })
        };
        let row_for = |path: &Path| {
            let expected = path.to_str().unwrap();
            descendants(pane.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
                .find(|button| button.tooltip_text().as_deref() == Some(expected))
        };
        pane.set_expanded(true);
        until(empty, "empty GTK bookmark list without a gtk-3.0 directory");

        let left = root.join("JWM 素材/Assets");
        let right = root.join("Doggy 素材/Assets");
        let encode = |path: &Path| format!("{}\n", gio::File::for_path(path).uri());
        let staged = watch_config.join("staged");
        let directory = watch_config.join("gtk-3.0");
        fs::create_dir(&staged).unwrap();
        fs::write(staged.join("bookmarks"), encode(&left)).unwrap();
        fs::rename(&staged, &directory).unwrap();
        until(
            || row_for(&left).is_some(),
            "bookmarks appeared after gtk-3.0 atomic creation",
        );
        let moved = directory.join("replacement");
        let source = directory.join("bookmarks");
        fs::write(&moved, encode(&right)).unwrap();
        fs::rename(&moved, &source).unwrap();
        until(
            || row_for(&left).is_none() && row_for(&right).is_some(),
            "bookmarks refreshed after atomic replacement",
        );
        row_for(&right).unwrap().emit_clicked();
        assert_eq!(opened.borrow().as_slice(), std::slice::from_ref(&right));
        assert_eq!(fs::read(&source).unwrap(), encode(&right).as_bytes());

        pane.set_expanded(false);
        fs::remove_file(&source).unwrap();
        pane.set_expanded(true);
        until(
            || empty() && row_for(&right).is_none(),
            "reopening did not reuse stale rows",
        );
        println!(
            "GTK4 X11 live bookmarks: first creation, atomic replacement and reopen kept exact paths read-only"
        );

        // Scope real XTEST keyboard input to the PID-owned test window.
        let display = std::env::var_os("DISPLAY").unwrap();
        assert_eq!(
            std::env::var_os("JWM_FILE_BOOKMARK_PRIVATE_DISPLAY"),
            Some(display)
        );
        let xdo = |args: &[&str]| {
            let result = std::process::Command::new("timeout")
                .args(["5s", "xdotool"])
                .args(args)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "xdotool failed for {:?}: {}",
                args,
                String::from_utf8_lossy(&result.stderr)
            );
            String::from_utf8(result.stdout).unwrap().trim().to_owned()
        };
        let pid = std::process::id().to_string();
        let owned = xdo(&[
            "search",
            "--onlyvisible",
            "--all",
            "--pid",
            &pid,
            "--name",
            "^JWM Files live bookmark keyboard fixture$",
        ]);
        assert_eq!(xdo(&["getwindowpid", &owned]), pid);
        xdo(&["windowfocus", "--sync", &owned]);
        assert_eq!(xdo(&["getwindowfocus"]), owned);

        let sibling = root.join("New sibling/Assets");
        fs::create_dir_all(&sibling).unwrap();
        let write_bookmarks = |paths: &[&Path]| {
            let data: String = paths.iter().map(|path| encode(path)).collect();
            fs::write(&moved, data).unwrap();
            fs::rename(&moved, &source).unwrap();
        };
        write_bookmarks(&[&left, &right]);
        until(
            || row_for(&left).is_some() && row_for(&right).is_some(),
            "two same-name bookmarks are available for a keyboard selection",
        );
        let focused = row_for(&left).unwrap();
        assert!(focused.grab_focus());
        assert!(focused.is_focus());

        // Replace and reorder the same-name sibling, but keep the focus path.
        write_bookmarks(&[&sibling, &left]);
        until(
            || row_for(&right).is_none() && row_for(&sibling).is_some(),
            "atomic same-name sibling replacement appeared",
        );
        assert_eq!(row_for(&left).unwrap(), focused);
        assert!(focused.is_focus());
        assert_eq!(
            focused.prev_sibling().and_downcast::<gtk::Button>(),
            row_for(&sibling)
        );
        let released = Rc::new(Cell::new(None));
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        keys.connect_key_released({
            let released = released.clone();
            move |_, key, _, _| released.set(Some(key))
        });
        live.add_controller(keys);
        for (name, key) in [
            ("space", gtk::gdk::Key::space),
            ("Return", gtk::gdk::Key::Return),
        ] {
            opened.borrow_mut().clear();
            released.set(None);
            xdo(&["key", "--clearmodifiers", name]);
            until(
                || released.get() == Some(key) && !opened.borrow().is_empty(),
                "key release and bookmark activation",
            );
            assert_eq!(
                opened.borrow().as_slice(),
                std::slice::from_ref(&left),
                "{name}"
            );
        }
        println!("GTK4 X11 live bookmarks: Return opened the reordered focused path exactly once");

        // Removing the focused row moves focus to the expander, not another
        // same-name folder. Space must not navigate to the surviving sibling.
        opened.borrow_mut().clear();
        write_bookmarks(&[&sibling]);
        until(
            || row_for(&left).is_none() && pane.is_focus(),
            "deleted bookmark focus safely returned to the expander",
        );
        xdo(&["key", "--clearmodifiers", "space"]);
        until(
            || !pane.is_expanded(),
            "Space acts on the expander after deletion",
        );
        assert!(opened.borrow().is_empty());
        assert_eq!(fs::read(&source).unwrap(), encode(&sibling).as_bytes());

        // Split a real XTEST stroke across deletion. The earlier checks press
        // Space only after the refreshed widgets and their focus have settled.
        write_bookmarks(&[&left, &sibling]);
        pane.set_expanded(true);
        until(|| row_for(&left).is_some(), "reopened held-key fixture");
        let held = row_for(&left).unwrap();
        assert!(held.grab_focus());
        let armed = Rc::new(Cell::new(false));
        held.connect_activate({
            let armed = armed.clone();
            move |button| armed.set(button.has_css_class("keyboard-activating"))
        });
        let invalid_click = Rc::new(Cell::new(false));
        held.connect_clicked({
            let invalid_click = invalid_click.clone();
            move |button| {
                if button.parent().is_none() {
                    invalid_click.set(true);
                }
            }
        });
        row_for(&sibling).unwrap().connect_clicked({
            let invalid_click = invalid_click.clone();
            move |_| invalid_click.set(true)
        });
        released.set(None);
        xdo(&["keydown", "space"]);
        until(|| armed.get(), "real Space down reached the focused button");
        write_bookmarks(&[&sibling]);
        until(
            || held.parent().is_none() && pane.is_focus(),
            "focused row removed with Space still down",
        );
        // GTK can complete a long press before the watcher delivers removal.
        // The original target was valid then. Start the release assertion at
        // detachment; the signal observers also catch any earlier wrong click.
        assert!(
            opened.borrow().is_empty() || opened.borrow().as_slice() == std::slice::from_ref(&left)
        );
        opened.borrow_mut().clear();
        xdo(&["keyup", "space"]);
        until(
            || released.get() == Some(gtk::gdk::Key::space),
            "Space release reached the window",
        );
        assert!(opened.borrow().is_empty());
        assert!(!invalid_click.get());

        live.close();
        println!(
            "GTK4 X11 live bookmarks keyboard: Space preserved exact same-name focus and never opened a sibling after deletion"
        );
    }

    #[test]
    #[ignore = "requires a private native Wayland compositor"]
    fn native_wayland_window_maps_and_navigates() {
        gtk::init().unwrap();
        let display = gtk::gdk::Display::default().unwrap();
        assert_eq!(display.type_().name(), "GdkWaylandDisplay");
        let root = PathBuf::from(std::env::var_os("JWM_FILE_SMOKE_FIXTURE").unwrap());
        let start = root.join("start");
        let next = root.join("next");
        fs::create_dir(&start).unwrap();
        fs::create_dir(&next).unwrap();
        fs::write(start.join("before.txt"), b"old").unwrap();
        fs::write(next.join("after.txt"), b"new").unwrap();
        let config = glib::user_config_dir();
        assert_eq!(config, root.parent().unwrap().join("config"));
        let gtk_config = config.join("gtk-3.0");
        fs::create_dir(&gtk_config).unwrap();
        let bookmark_file = gtk_config.join("bookmarks");
        let disambiguation = root.with_file_name("第二个目录").join("next");
        fs::create_dir_all(&disambiguation).unwrap();
        fs::write(disambiguation.join("other-bookmark.txt"), b"other").unwrap();
        let marked = format!(
            "{} 测试书签\n{} 测试书签\n{} 唯一书签\nsmb://invalid.example/share 未列出的远程项\n",
            gio::File::for_path(&next).uri(),
            gio::File::for_path(&disambiguation).uri(),
            gio::File::for_path(&start).uri()
        );
        fs::write(&bookmark_file, &marked).unwrap();
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.WaylandSmoke")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(None::<&gio::Cancellable>).unwrap();
        open_window(&app, &start, &root, &[], &copy_ui::CopyBuffer::default());
        let window = app.active_window().unwrap();
        let (source_list, source_selection, main_model) = descendants(window.upcast_ref())
            .into_iter()
            .find_map(|widget| {
                let list = widget.downcast::<gtk::ListView>().ok()?;
                let selection = list.model()?.downcast::<gtk::MultiSelection>().ok()?;
                let model = selection
                    .model()?
                    .downcast::<row_model::FileRowModel>()
                    .ok()?;
                Some((list, selection, model))
            })
            .expect("file-pane selection, not the sidebar tree");
        let first_title = crate::browser_title(start.as_os_str());
        until(
            || {
                window.is_mapped()
                    && window.surface().is_some_and(|surface| surface.is_mapped())
                    && window.title().as_deref() == Some(&first_title)
                    && first_label(&main_model).as_deref() == Some("before.txt")
            },
            "first directory",
        );
        let drew = Rc::new(Cell::new(false));
        window.add_tick_callback({
            let drew = drew.clone();
            move |_, _| {
                drew.set(true);
                glib::ControlFlow::Break
            }
        });
        until(|| drew.get(), "native frame clock");
        assert!(source_list.grab_focus());
        assert!(!comparison::has_focus(&window));
        source_selection.set_selected(0);
        gtk::prelude::WidgetExt::activate_action(&window, "win.copy-item-path", None).unwrap();
        let original_path = start.join("before.txt");
        assert_eq!(text_clipboard(&display), original_path.to_str().unwrap());
        source_selection.set_selected(gtk::INVALID_LIST_POSITION);

        let mounts = descendants(window.upcast_ref())
            .into_iter()
            .find_map(|widget| {
                let expander = widget.downcast::<gtk::Expander>().ok()?;
                (expander.label().as_deref() == Some("设备")).then_some(expander)
            })
            .unwrap();
        assert!(!mounts.is_expanded());
        mounts.set_expanded(true);
        let mount_list = descendants(mounts.upcast_ref())
            .into_iter()
            .find(|widget| widget.widget_name() == "jwm-files-mounted-list")
            .and_downcast::<gtk::Box>()
            .unwrap();
        until(
            || mount_list.is_mapped() && mount_list.first_child().is_some(),
            "GIO mount sidebar rendered a list or an explicit empty state",
        );
        assert_eq!(window.title().as_deref(), Some(first_title.as_str()));
        mounts.set_expanded(false);
        println!(
            "GTK4 Wayland mounts: lazy native locations panel opened without changing the folder"
        );

        let bookmarks = descendants(window.upcast_ref())
            .into_iter()
            .find(|widget| widget.widget_name() == "jwm-files-gtk-bookmarks")
            .and_downcast::<gtk::Expander>()
            .unwrap();
        assert!(!bookmarks.is_expanded());
        let buttons = || {
            descendants(bookmarks.upcast_ref())
                .into_iter()
                .filter(|widget| widget.widget_name() == "jwm-files-gtk-bookmark-row")
                .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
                .collect::<Vec<_>>()
        };
        assert!(buttons().is_empty());
        bookmarks.set_expanded(true);
        until(|| buttons().len() == 3, "three local GTK bookmarks shown");
        let rows = buttons();
        let labels = |button: &gtk::Button| {
            descendants(&button.child().expect("the bookmark label is attached"))
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
                .map(|label| label.text().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(labels(&rows[2]), ["唯一书签"]);
        gtk_bookmarks::assert_accessible(&rows[2], "唯一书签", &start.display().to_string());
        assert_eq!(window.title().as_deref(), Some(first_title.as_str()));
        for (button, target, leaf) in [
            (&rows[0], &next, "after.txt"),
            (&rows[1], &disambiguation, "other-bookmark.txt"),
        ] {
            assert_eq!(
                labels(button),
                ["测试书签".to_string(), target.display().to_string()]
            );
            gtk_bookmarks::assert_accessible(button, "测试书签", &target.display().to_string());
            button.emit_clicked();
            let title = crate::browser_title(target.as_os_str());
            until(
                || {
                    window.title().as_deref() == Some(title.as_str())
                        && first_label(&main_model).as_deref() == Some(leaf)
                },
                "GTK bookmark opened the exact directory",
            );
            gtk::prelude::WidgetExt::activate_action(&window, "win.back", None).unwrap();
            until(
                || {
                    window.title().as_deref() == Some(first_title.as_str())
                        && first_label(&main_model).as_deref() == Some("before.txt")
                },
                "history returned from the tested GTK bookmark",
            );
        }
        assert_eq!(fs::read_to_string(bookmark_file).unwrap(), marked);
        bookmarks.set_expanded(false);
        println!(
            "GTK4 Wayland bookmarks: explicit native bookmark navigation preserved GTK configuration"
        );
        println!(
            "GTK4 Wayland bookmark labels: duplicate labels exposed distinct paths and opened exact folders"
        );
        println!(
            "GTK4 Wayland bookmark accessibility: all labels and complete target descriptions match"
        );

        assert_eq!(app.accels_for_action("win.comparison-pane").len(), 1);
        gtk::prelude::WidgetExt::activate_action(&window, "win.comparison-pane", None).unwrap();
        let comparison = descendants(window.upcast_ref())
            .into_iter()
            .find(|widget| widget.has_css_class(comparison::FOCUS_CLASS))
            .unwrap();
        let right = descendants(&comparison)
            .into_iter()
            .find_map(|widget| widget.downcast::<gtk::ListView>().ok())
            .unwrap();
        let right_selection = right.model().and_downcast::<gtk::MultiSelection>().unwrap();
        let right_model = right_selection
            .model()
            .and_downcast::<row_model::FileRowModel>()
            .unwrap();
        assert_ne!(main_model, right_model);
        until(
            || right.is_mapped() && first_label(&right_model).as_deref() == Some("before.txt"),
            "comparison pane mapped with its own file model",
        );
        let button = |title| {
            descendants(&comparison)
                .into_iter()
                .find_map(|widget| {
                    let button = widget.downcast::<gtk::Button>().ok()?;
                    (button.label().as_deref() == Some(title)).then_some(button)
                })
                .unwrap()
        };
        button("上一级").emit_clicked();
        until(
            || right_model.n_items() == 2,
            "comparison pane opened the parent",
        );
        right.emit_by_name::<()>("activate", &[&0u32]);
        until(
            || first_label(&right_model).as_deref() == Some("after.txt"),
            "comparison pane opened the exact first directory",
        );
        assert_eq!(first_label(&main_model).as_deref(), Some("before.txt"));
        assert_eq!(window.title().as_deref(), Some(first_title.as_str()));

        right_selection.set_selected(0);
        assert!(right.grab_focus());
        assert!(comparison::has_focus(&window));
        source_selection.set_selected(0);
        gtk::prelude::WidgetExt::activate_action(&window, "win.rename", None).unwrap();
        assert!(
            !gtk::Window::list_toplevels().iter().any(|candidate| {
                candidate
                    .downcast_ref::<gtk::Window>()
                    .is_some_and(|pane| pane.title().as_deref() == Some("JWM Files · Rename"))
            }),
            "F2 must not target the left selection when the right pane has focus"
        );
        gtk::prelude::WidgetExt::activate_action(&window, "win.copy-file", None).unwrap();
        let paste_right = button("粘贴副本到此");
        let destination = next.join("before.txt");
        fs::write(&destination, b"new").unwrap();
        until(
            || right_model.n_items() == 2 && paste_right.is_sensitive(),
            "right watcher saw conflict",
        );
        let compare = button("比较文件内容");
        let compare_result = descendants(&comparison)
            .into_iter()
            .find(|widget| widget.widget_name() == "jwm-files-content-comparison")
            .and_downcast::<gtk::Label>()
            .unwrap();
        let before_row = || {
            (0..right_model.n_items())
                .find(|&position| {
                    right_model.native_name_at(position).as_deref()
                        == Some(std::ffi::OsStr::new("before.txt"))
                })
                .unwrap()
        };
        right_selection.set_selected(before_row());
        compare.emit_clicked();
        until(
            || compare_result.text().starts_with("内容不同"),
            "same-name same-size comparison reports different bytes",
        );
        assert!(
            compare_result
                .text()
                .contains(&start.join("before.txt").display().to_string())
        );
        assert!(
            compare_result
                .text()
                .contains(&destination.display().to_string())
        );
        paste_right.emit_clicked();
        let copy_noticed = |needle: &str| {
            descendants(window.upcast_ref()).iter().any(|widget| {
                widget.downcast_ref::<gtk::Label>().is_some_and(|label| {
                    label.widget_name() != "jwm-files-transfer-recent-result"
                        && label.text().contains(needle)
                })
            })
        };
        until(
            || copy_noticed("目标已有同名项目，未覆盖"),
            "right copy reports conflict",
        );
        assert_eq!(fs::read(&destination).unwrap(), b"new");
        fs::remove_file(&destination).unwrap();
        until(
            || right_model.n_items() == 1 && paste_right.is_sensitive(),
            "right watcher saw clearance",
        );
        paste_right.emit_clicked();
        until(
            || {
                fs::read(&destination).is_ok_and(|bytes| bytes == b"old")
                    && right_model.n_items() == 2
                    && copy_noticed("已复制：")
            },
            "explicit right copy committed and refreshed only the destination",
        );
        assert_eq!(fs::read(start.join("before.txt")).unwrap(), b"old");
        assert_eq!(first_label(&main_model).as_deref(), Some("before.txt"));
        right_selection.set_selected(before_row());
        compare.emit_clicked();
        until(
            || compare_result.text().starts_with("内容一致"),
            "comparison reports identical bytes",
        );
        println!("GTK4 Wayland content check: matching and different same-name bytes verified");
        compare.emit_clicked();
        assert!(!compare.is_sensitive());
        button("刷新").emit_clicked();
        until(
            || compare.is_sensitive() && paste_right.is_sensitive(),
            "pending comparison returned after the right pane refreshed",
        );
        assert_eq!(compare_result.text().as_str(), "在两栏各选一个普通文件");
        assert_eq!(fs::read(&destination).unwrap(), b"old");
        println!("GTK4 Wayland content check: right refresh discarded pending comparison");
        fs::remove_file(&destination).unwrap();
        until(
            || right_model.n_items() == 1 && paste_right.is_sensitive(),
            "right fixture cleanup",
        );
        println!(
            "GTK4 Wayland comparison: explicit right-pane copy refused overwrite and refreshed exact bytes"
        );
        let removed_child = next.join("removed-comparison-child");
        fs::create_dir(&removed_child).unwrap();
        until(
            || right_model.n_items() == 2,
            "comparison watcher observed the directory before its removal",
        );
        let removed_row = (0..right_model.n_items())
            .find(|&row| right_model.native_name_at(row).as_deref() == removed_child.file_name())
            .unwrap();
        fs::remove_dir(&removed_child).unwrap();
        right.emit_by_name::<()>("activate", &[&removed_row]);
        assert!(!paste_right.is_sensitive());
        until(
            || right_model.n_items() == 1 && paste_right.is_sensitive(),
            "failed comparison navigation kept the committed watcher and scope",
        );
        assert_eq!(first_label(&right_model).as_deref(), Some("after.txt"));
        let live_after_failure = next.join("watched-after-failure.txt");
        fs::write(&live_after_failure, b"the comparison watcher stayed live").unwrap();
        until(
            || right_model.n_items() == 2 && paste_right.is_sensitive(),
            "the comparison watcher observed a later mutation after failed navigation",
        );
        fs::remove_file(&live_after_failure).unwrap();
        until(
            || right_model.n_items() == 1 && paste_right.is_sensitive(),
            "the post-failure comparison fixture was removed",
        );

        let refresh_parent = next.join("comparison-refresh-parent");
        let refresh_child = refresh_parent.join("watched-child");
        fs::create_dir_all(&refresh_child).unwrap();
        fs::write(refresh_child.join("original.txt"), b"original comparison").unwrap();
        let open_right_child = |name: &str| {
            let row = (0..right_model.n_items())
                .find(|&row| {
                    right_model.native_name_at(row).as_deref() == Some(std::ffi::OsStr::new(name))
                })
                .unwrap();
            right.emit_by_name::<()>("activate", &[&row]);
        };
        until(
            || right_model.n_items() == 2 && paste_right.is_sensitive(),
            "comparison watcher saw the ancestor fixture",
        );
        open_right_child("comparison-refresh-parent");
        until(
            || {
                right_model.n_items() == 1
                    && first_label(&right_model).as_deref() == Some("▸ watched-child")
            },
            "comparison pane entered the watched child's parent",
        );
        open_right_child("watched-child");
        until(
            || {
                first_label(&right_model).as_deref() == Some("original.txt")
                    && paste_right.is_sensitive()
            },
            "comparison pane committed the original watched child",
        );
        right_selection.set_selected(0);
        let held_parent = root.join("held-comparison-refresh-parent");
        fs::rename(&refresh_parent, &held_parent).unwrap();
        fs::create_dir_all(&refresh_child).unwrap();
        fs::write(
            refresh_child.join("replacement.txt"),
            b"replacement comparison",
        )
        .unwrap();
        fs::write(
            held_parent.join("watched-child/dirty"),
            b"old directory event",
        )
        .unwrap();
        until(
            || !paste_right.is_sensitive() && copy_noticed("对照目录已变化，请刷新后再粘贴"),
            "comparison automatic refresh refused an ancestor replacement",
        );
        assert_eq!(right_selection.selected(), gtk::INVALID_LIST_POSITION);
        assert_eq!(first_label(&right_model).as_deref(), Some("original.txt"));
        button("刷新").emit_clicked();
        until(
            || {
                first_label(&right_model).as_deref() == Some("replacement.txt")
                    && paste_right.is_sensitive()
            },
            "explicit comparison refresh opened the replacement",
        );
        println!(
            "GTK4 Wayland comparison: automatic refresh refused ancestor replacement until explicit refresh"
        );
        button("后退").emit_clicked();
        until(
            || {
                first_label(&right_model).as_deref() == Some("▸ watched-child")
                    && paste_right.is_sensitive()
            },
            "comparison pane returned to the replacement parent",
        );
        button("后退").emit_clicked();
        until(
            || right_model.n_items() == 2 && paste_right.is_sensitive(),
            "comparison pane returned to the original test directory",
        );
        fs::remove_dir_all(&refresh_parent).unwrap();
        fs::remove_dir_all(&held_parent).unwrap();
        until(
            || {
                first_label(&right_model).as_deref() == Some("after.txt")
                    && paste_right.is_sensitive()
            },
            "the comparison ancestor fixtures were removed",
        );
        let moved_directory = root.join("moved-right");
        fs::rename(&next, &moved_directory).unwrap();
        fs::create_dir(&next).unwrap();
        fs::write(next.join("sentinel.txt"), b"new directory").unwrap();
        until(
            || !paste_right.is_sensitive() && copy_noticed("对照目录已变化，请刷新后再粘贴"),
            "replaced right directory disables paste until refresh",
        );
        paste_right.emit_clicked();
        assert!(!next.join("before.txt").exists());
        assert!(!moved_directory.join("before.txt").exists());
        fs::remove_file(next.join("sentinel.txt")).unwrap();
        fs::remove_dir(&next).unwrap();
        fs::rename(&moved_directory, &next).unwrap();
        button("刷新").emit_clicked();
        until(
            || paste_right.is_sensitive(),
            "right destination deliberately refreshed",
        );
        println!("GTK4 Wayland comparison: replaced right directory required an explicit refresh");
        button("后退").emit_clicked();
        until(
            || right_model.n_items() == 2,
            "comparison history returned to parent",
        );
        gtk::prelude::WidgetExt::activate_action(&window, "win.comparison-pane", None).unwrap();
        assert!(!right.is_mapped());
        println!(
            "GTK4 Wayland comparison: independent navigation and read-only shortcut focus verified"
        );

        assert_eq!(app.accels_for_action("win.new-window").len(), 1);
        gtk::prelude::WidgetExt::activate_action(&window, "win.new-window", None).unwrap();
        let sibling = app
            .windows()
            .into_iter()
            .find(|candidate| candidate != &window)
            .expect("Ctrl+N creates a distinct top-level browser window");
        let sibling_model = descendants(sibling.upcast_ref())
            .into_iter()
            .find_map(|widget| {
                widget
                    .downcast::<gtk::ListView>()
                    .ok()?
                    .model()?
                    .downcast::<gtk::MultiSelection>()
                    .ok()?
                    .model()?
                    .downcast::<row_model::FileRowModel>()
                    .ok()
            })
            .unwrap();
        assert_ne!(main_model, sibling_model);
        source_selection.set_selected(0);
        gtk::prelude::WidgetExt::activate_action(&window, "win.copy-file", None).unwrap();
        assert!(system_transfer::has_files(&display.clipboard()));
        let label_text = |root: &gtk::Window| {
            descendants(root.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
                .map(|label| label.text().to_string())
                .collect::<Vec<_>>()
        };
        let labels = label_text(&window);
        let expected = format!("已选定复制：{}", start.join("before.txt").display());
        assert!(
            labels.contains(&expected),
            "copy source was not staged: {labels:?}"
        );
        until(
            || {
                sibling.surface().is_some_and(|surface| surface.is_mapped())
                    && sibling.title().as_deref() == Some(&first_title)
                    && first_label(&sibling_model).as_deref() == Some("before.txt")
            },
            "independent window opened at the committed directory",
        );
        gtk::prelude::WidgetExt::activate_action(&sibling, "win.location", None).unwrap();
        let sibling_address = descendants(sibling.upcast_ref())
            .into_iter()
            .find_map(|widget| widget.downcast::<gtk::Entry>().ok())
            .unwrap();
        sibling_address.set_text(next.to_str().unwrap());
        sibling_address.emit_activate();
        until(
            || first_label(&sibling_model).as_deref() == Some("after.txt"),
            "secondary window completed its own navigation",
        );
        assert_eq!(window.title().as_deref(), Some(first_title.as_str()));
        assert_eq!(first_label(&main_model).as_deref(), Some("before.txt"));
        let copied = next.join("before.txt");
        fs::write(&copied, b"destination must stay").unwrap();
        until(|| sibling_model.n_items() == 2, "the conflict was listed");
        let sibling_status = |needle: &str| {
            label_text(&sibling)
                .iter()
                .any(|label| label.contains(needle))
        };
        let paste_in_sibling =
            || gtk::prelude::WidgetExt::activate_action(&sibling, "win.paste-file", None).unwrap();
        paste_in_sibling();
        until(
            || sibling_status("目标已有同名项目，未覆盖"),
            "cross-window paste delivered an explicit conflict",
        );
        assert_eq!(fs::read(&copied).unwrap(), b"destination must stay");
        fs::remove_file(&copied).unwrap();
        until(|| sibling_model.n_items() == 1, "the conflict was cleared");
        paste_in_sibling();
        until(
            || sibling_status("已复制：") && fs::read(&copied).is_ok_and(|bytes| bytes == b"old"),
            "cross-window paste published the exact source bytes",
        );
        assert_eq!(fs::read(start.join("before.txt")).unwrap(), b"old");
        fs::remove_file(&copied).unwrap();
        println!(
            "GTK4 Wayland windows: cross-window copy preserved conflicts and published exact bytes"
        );
        sibling.close();
        until(
            || !app.windows().contains(&sibling),
            "secondary window closed",
        );
        window.present();
        println!("GTK4 Wayland windows: secondary navigation left the original browser unchanged");

        gtk::prelude::WidgetExt::activate_action(&window, "win.location", None).unwrap();
        let address = descendants(window.upcast_ref())
            .into_iter()
            .find_map(|widget| widget.downcast::<gtk::Entry>().ok())
            .unwrap();
        address.set_text(next.to_str().unwrap());
        address.emit_activate();
        let second_title = crate::browser_title(next.as_os_str());
        until(
            || {
                window.is_mapped()
                    && window.title().as_deref() == Some(&second_title)
                    && main_model.n_items() == 1
                    && first_label(&main_model).as_deref() == Some("after.txt")
            },
            "replacement directory",
        );

        let grid = descendants(window.upcast_ref())
            .into_iter()
            .find_map(|widget| widget.downcast::<gtk::GridView>().ok())
            .unwrap();
        let grid_selection = grid.model().and_downcast::<gtk::MultiSelection>().unwrap();
        grid_selection.set_selected(0);
        gtk::prelude::WidgetExt::activate_action(&window, "win.show-grid", None).unwrap();
        until(|| grid.is_mapped(), "icon view mapping");
        assert_eq!(grid_selection.selected(), 0);
        gtk::prelude::WidgetExt::activate_action(&window, "win.show-list", None).unwrap();
        until(|| !grid.is_mapped(), "return to list view");
        assert_eq!(grid_selection.selected(), 0);
        println!("GTK4 Wayland grid: list and icon modes kept the same selection");
        gtk::prelude::WidgetExt::activate_action(&window, "win.quick-preview", None).unwrap();
        let mut shown = None;
        until(
            || {
                shown = app
                    .windows()
                    .into_iter()
                    .find(|pane| pane.title().as_deref() == Some("JWM Files · Preview"));
                shown.is_some()
            },
            "preview window",
        );
        let preview_window = shown.unwrap();
        until(
            || {
                descendants(preview_window.upcast_ref())
                    .iter()
                    .any(|widget| {
                        widget.downcast_ref::<gtk::TextView>().is_some_and(|text| {
                            let buffer = text.buffer();
                            buffer
                                .text(&buffer.start_iter(), &buffer.end_iter(), false)
                                .as_str()
                                == "new"
                        })
                    })
            },
            "exact preview text",
        );
        preview_window.close();
        println!("GTK4 Wayland preview: selected file text shown in the quick preview");

        // An unchanged destination alone cannot distinguish a no-op or a
        // still-running copy from an actual no-replace decision.
        let conflict = root.join("conflict");
        let target = root.join("copy-target");
        fs::create_dir(&conflict).unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(conflict.join("after.txt"), b"existing").unwrap();
        let action = |name| {
            gtk::prelude::WidgetExt::activate_action(&window, name, None).unwrap();
        };
        let navigate = |path: &Path| {
            action("win.location");
            address.set_text(path.to_str().unwrap());
            address.emit_activate();
            let title = crate::browser_title(path.as_os_str());
            until(
                || window.title().as_deref() == Some(title.as_str()),
                "copy fixture directory",
            );
        };
        let status_matches = |check: &dyn Fn(&str) -> bool| {
            descendants(window.upcast_ref()).iter().any(|widget| {
                widget.downcast_ref::<gtk::Label>().is_some_and(|label| {
                    label.is_visible()
                        && label.widget_name() != "jwm-files-transfer-recent-result"
                        && check(label.text().as_str())
                })
            })
        };
        action("win.copy-file");
        assert!(status_matches(&|text| text.starts_with("已选定复制：")));
        navigate(&conflict);
        action("win.paste-file");
        until(
            || status_matches(&|text| text == "目标已有同名项目，未覆盖。"),
            "copy rejected a named conflict",
        );
        assert_eq!(fs::read(conflict.join("after.txt")).unwrap(), b"existing");
        std::os::unix::fs::symlink("absent", conflict.join("after (copy).txt")).unwrap();
        action("win.paste-as-copy");
        until(
            || status_matches(&|text| text.starts_with("已复制为副本：")),
            "copy-as published an alternate name",
        );
        assert_eq!(
            fs::read(conflict.join("after (copy 2).txt")).unwrap(),
            b"new"
        );
        assert_eq!(fs::read(conflict.join("after.txt")).unwrap(), b"existing");
        assert_eq!(
            fs::read_link(conflict.join("after (copy).txt")).unwrap(),
            Path::new("absent")
        );
        println!("GTK4 Wayland copy: keep-both preserved the original and dangling link");
        // Keep the subsequent tab-order fixture's one-row baseline independent.
        fs::remove_file(conflict.join("after (copy 2).txt")).unwrap();
        fs::remove_file(conflict.join("after (copy).txt")).unwrap();
        navigate(&target);
        action("win.paste-file");
        until(
            || status_matches(&|text| text.starts_with("已复制：")),
            "copy confirmed after conflict",
        );
        assert_eq!(fs::read(target.join("after.txt")).unwrap(), b"new");
        assert_eq!(fs::read(next.join("after.txt")).unwrap(), b"new");
        assert_eq!(fs::read(conflict.join("after.txt")).unwrap(), b"existing");
        println!("GTK4 Wayland copy: delivered conflict status before a successful paste");
        navigate(&next);
        assert_eq!(first_label(&main_model).as_deref(), Some("after.txt"));
        grid_selection.set_selected(0);

        // The scanner can publish while a mutation dialog is open. The
        // pending invalidation must survive until GTK handles Cancel.
        gtk::prelude::WidgetExt::activate_action(&window, "win.new-folder", None).unwrap();
        let dialog = gtk::Window::list_toplevels()
            .into_iter()
            .find_map(|pane| {
                let pane = pane.downcast::<gtk::Dialog>().ok()?;
                (pane.title().as_deref() == Some("JWM Files · New Folder")
                    && pane.transient_for().as_ref() == Some(&window))
                .then_some(pane)
            })
            .unwrap();
        fs::rename(&next, root.join("moved")).unwrap();
        let allow_watch_signal = Instant::now() + Duration::from_millis(420);
        until(
            || Instant::now() >= allow_watch_signal,
            "watch while dialog is open",
        );
        assert_eq!(grid_selection.selected(), 0);
        dialog.response(gtk::ResponseType::Cancel);
        until(
            || {
                grid_selection.selected() == gtk::INVALID_LIST_POSITION
                    && descendants(window.upcast_ref()).iter().any(|widget| {
                        widget.downcast_ref::<gtk::Label>().is_some_and(|label| {
                            label.text().as_str() == "目录已移动或不可用，请刷新或重新打开。"
                        })
                    })
            },
            "active directory invalidation",
        );
        println!("GTK4 Wayland grid: moving the active directory cleared stale selection");
        println!("GTK4 Wayland wake: cancelling a dialog delivered deferred invalidation");
        println!("GTK4 Wayland smoke: native window mapped and navigation replaced the listing");

        // Two tabs must not share history or accept a late scan for the
        // directory that was requested in a tab we have left.
        navigate(&conflict);
        navigate(&start);
        action("win.new-tab");
        let at = |path: &Path, expected: &str| {
            let title = crate::browser_title(path.as_os_str());
            until(
                || {
                    window.title().as_deref() == Some(title.as_str())
                        && first_label(&main_model).as_deref() == Some(expected)
                },
                "confirmed tab path and first row",
            );
        };
        at(&start, "before.txt");
        action("win.location");
        address.set_text(target.to_str().unwrap());
        address.emit_activate();
        action("win.previous-tab");
        assert_eq!(grid_selection.selected(), gtk::INVALID_LIST_POSITION);
        at(&start, "before.txt");
        action("win.next-tab");
        at(&start, "before.txt");
        navigate(&target);
        at(&target, "after.txt");
        action("win.previous-tab");
        at(&start, "before.txt");
        action("win.back");
        at(&conflict, "after.txt");
        action("win.next-tab");
        at(&target, "after.txt");
        action("win.back");
        at(&start, "before.txt");
        let conflict_tab = descendants(window.upcast_ref())
            .into_iter()
            .find_map(|widget| {
                let button = widget.downcast::<gtk::Button>().ok()?;
                let content = button.child()?;
                let label = descendants(&content)
                    .into_iter()
                    .find_map(|child| child.downcast::<gtk::Label>().ok())?;
                (button.is_mapped()
                    && button.action_name().as_deref() == Some("win.activate-tab")
                    && label.text().as_str() == "conflict")
                    .then_some(button)
            })
            .unwrap();
        conflict_tab.emit_clicked();
        at(&conflict, "after.txt");
        action("win.close-tab");
        at(&start, "before.txt");
        action("win.close-tab");
        assert!(window.is_mapped());
        println!("GTK4 Wayland tabs: separate history, cancelled scans and tab buttons verified");
        action("win.reopen-tab");
        at(&conflict, "after.txt");
        action("win.forward");
        at(&start, "before.txt");
        action("win.back");
        at(&conflict, "after.txt");
        action("win.close-tab");
        at(&start, "before.txt");
        println!("GTK4 Wayland tabs: reopening restored the closed tab and its forward history");

        let jwm_source = root.join("jwm/src");
        let companion_source = root.join("companion/src");
        fs::create_dir_all(&jwm_source).unwrap();
        fs::create_dir_all(&companion_source).unwrap();
        fs::write(jwm_source.join("jwm.txt"), b"first").unwrap();
        fs::write(companion_source.join("companion.txt"), b"second").unwrap();
        navigate(&jwm_source);
        action("win.new-tab");
        at(&jwm_source, "jwm.txt");
        navigate(&companion_source);
        at(&companion_source, "companion.txt");
        let tab_button = |name: &str| {
            descendants(window.upcast_ref())
                .into_iter()
                .find_map(|widget| {
                    let button = widget.downcast::<gtk::Button>().ok()?;
                    let content = button.child()?;
                    let label = descendants(&content)
                        .into_iter()
                        .find_map(|child| child.downcast::<gtk::Label>().ok())?;
                    (button.is_mapped()
                        && button.action_name().as_deref() == Some("win.activate-tab")
                        && label.text().as_str() == name)
                        .then_some(button)
                })
                .unwrap()
        };
        tab_strip::assert_selected(&tab_button("jwm/src"), false);
        tab_strip::assert_selected(&tab_button("companion/src"), true);
        tab_button("jwm/src").emit_clicked();
        at(&jwm_source, "jwm.txt");
        tab_strip::assert_selected(&tab_button("jwm/src"), true);
        tab_strip::assert_selected(&tab_button("companion/src"), false);
        println!(
            "GTK4 Wayland tabs: matching folder names disambiguated and accessible selection changed"
        );
        let project_a = root.join("project-a");
        let project_b = root.join("project-b");
        fs::create_dir(&project_a).unwrap();
        fs::create_dir(&project_b).unwrap();
        fs::write(project_a.join("README.md"), b"# project A preview").unwrap();
        fs::write(project_b.join("README.md"), b"# project B preview").unwrap();
        navigate(&project_a);
        at(&project_a, "README.md");
        grid_selection.set_selected(0);
        action("win.quick-preview");
        let popup_for = || {
            app.windows()
                .into_iter()
                .find(|w| w.title().as_deref() == Some("JWM Files · Preview"))
        };
        let mut popup = None;
        until(
            || {
                popup = popup_for();
                popup.is_some()
            },
            "same-name preview popup",
        );
        let popup = popup.unwrap();
        let preview_at = |popup: &gtk::Window, path: &Path, expected: &str| {
            let full = path.join("README.md");
            until(
                || {
                    let widgets = descendants(popup.upcast_ref());
                    widgets.iter().any(|w| {
                        w.downcast_ref::<gtk::Label>().is_some_and(|label| {
                            label.text().as_str()
                                == jwm_file_core::display_native_name(full.as_os_str())
                        })
                    }) && widgets.iter().any(|w| {
                        w.downcast_ref::<gtk::TextView>().is_some_and(|text| {
                            let buffer = text.buffer();
                            buffer
                                .text(&buffer.start_iter(), &buffer.end_iter(), false)
                                .trim()
                                == expected
                        })
                    })
                },
                "current preview body and source path",
            );
        };
        preview_at(&popup, &project_a, "project A preview");
        action("win.next-tab");
        at(&companion_source, "companion.txt");
        until(
            || !popup.is_mapped() && popup_for().is_none(),
            "switching tabs closes the old same-name preview",
        );
        navigate(&project_b);
        at(&project_b, "README.md");
        grid_selection.set_selected(0);
        action("win.quick-preview");
        until(
            || popup_for().is_some(),
            "new tab opened a separate preview",
        );
        let new_popup = popup_for().unwrap();
        assert_ne!(new_popup, popup);
        let popup = new_popup;
        preview_at(&popup, &project_b, "project B preview");
        println!("GTK4 Wayland preview: switching tabs retired the old same-name preview");
        let markdown_widgets = descendants(popup.upcast_ref());
        let buffer = markdown_widgets
            .iter()
            .find_map(|widget| {
                widget
                    .downcast_ref::<gtk::TextView>()
                    .map(|view| view.buffer())
            })
            .unwrap();
        assert!(
            buffer
                .start_iter()
                .tags()
                .iter()
                .any(|tag| tag.weight() >= 700)
        );
        let source_mode = markdown_widgets
            .iter()
            .find_map(|widget| {
                let toggle = widget.clone().downcast::<gtk::ToggleButton>().ok()?;
                (toggle.is_visible() && toggle.label().as_deref() == Some("查看源码"))
                    .then_some(toggle)
            })
            .unwrap();
        source_mode.set_active(true);
        assert_eq!(
            buffer
                .text(&buffer.start_iter(), &buffer.end_iter(), false)
                .as_str(),
            "# project B preview"
        );
        source_mode.set_active(false);
        preview_at(&popup, &project_b, "project B preview");
        println!("GTK4 Wayland Markdown: native heading style and exact source toggle verified");

        let images = root.join("png-fixture");
        fs::create_dir(&images).unwrap();
        fs::write(images.join("sample.PNG"), b"\x89\x50\x4E\x47\x0D\x0A\x1A\x0A\x00\x00\x00\x0D\x49\x48\x44\x52\x00\x00\x00\x02\x00\x00\x00\x01\x08\x02\x00\x00\x00\x7B\x40\xE8\xDD\x00\x00\x00\x0D\x49\x44\x41\x54\x78\x9C\x63\xF8\xCF\x00\x04\xFF\x01\x07\x00\x01\xFF\xE2\x23\x9E\x59\x00\x00\x00\x00\x49\x45\x4E\x44\xAE\x42\x60\x82").unwrap();
        navigate(&images);
        at(&images, "sample.PNG");
        grid_selection.set_selected(0);
        action("win.quick-preview");
        assert_eq!(popup_for().as_ref(), Some(&popup));
        let picture = descendants(popup.upcast_ref())
            .into_iter()
            .find_map(|widget| widget.downcast::<gtk::Picture>().ok())
            .unwrap();
        until(
            || picture.is_mapped() && picture.paintable().is_some(),
            "PNG preview mapped a native picture",
        );
        let texture = picture
            .paintable()
            .and_downcast::<gtk::gdk::Texture>()
            .unwrap();
        assert_eq!((texture.width(), texture.height()), (2, 1));
        assert_eq!(
            picture.alternative_text().as_deref(),
            Some("PNG 图片 · 2 × 1")
        );
        assert!(!source_mode.is_visible());
        assert_eq!(buffer.char_count(), 0);
        navigate(&project_b);
        at(&project_b, "README.md");
        grid_selection.set_selected(0);
        action("win.quick-preview");
        preview_at(&popup, &project_b, "project B preview");
        assert!(!picture.is_visible());
        assert!(picture.paintable().is_none());
        assert!(source_mode.is_visible());
        println!(
            "GTK4 Wayland PNG: native texture appeared and cleared when returning to Markdown"
        );

        let photos = root.join("jpeg-fixture");
        fs::create_dir(&photos).unwrap();
        fs::write(photos.join("upright.JPEG"), b"\xFF\xD8\xFF\xE0\x00\x10\x4A\x46\x49\x46\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00\xFF\xE1\x00\x22\x45\x78\x69\x66\x00\x00\x4D\x4D\x00\x2A\x00\x00\x00\x08\x00\x01\x01\x12\x00\x03\x00\x00\x00\x01\x00\x06\x00\x00\x00\x00\x00\x00\xFF\xDB\x00\x43\x00\x03\x02\x02\x03\x02\x02\x03\x03\x02\x03\x03\x03\x03\x03\x04\x07\x05\x04\x04\x04\x04\x09\x06\x07\x05\x07\x0A\x09\x0B\x0B\x0A\x09\x0A\x0A\x0C\x0D\x11\x0E\x0C\x0C\x10\x0C\x0A\x0A\x0E\x14\x0F\x10\x11\x12\x13\x13\x13\x0B\x0E\x14\x16\x14\x12\x16\x11\x12\x13\x12\xFF\xC2\x00\x0B\x08\x00\x02\x00\x03\x01\x01\x11\x00\xFF\xC4\x00\x14\x00\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x07\xFF\xDA\x00\x08\x01\x01\x00\x00\x00\x01\x14\xFF\xC4\x00\x14\x10\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\xFF\xDA\x00\x08\x01\x01\x00\x01\x05\x02\x7F\xFF\xC4\x00\x14\x10\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\xFF\xDA\x00\x08\x01\x01\x00\x06\x3F\x02\x7F\xFF\xC4\x00\x14\x10\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\xFF\xDA\x00\x08\x01\x01\x00\x01\x3F\x21\x7F\xFF\xDA\x00\x08\x01\x01\x00\x00\x00\x10\xFF\x00\xFF\xC4\x00\x14\x10\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\xFF\xDA\x00\x08\x01\x01\x00\x01\x3F\x10\x7F\xFF\xD9").unwrap();
        navigate(&photos);
        at(&photos, "upright.JPEG");
        grid_selection.set_selected(0);
        action("win.quick-preview");
        assert_eq!(popup_for().as_ref(), Some(&popup));
        until(
            || {
                picture.is_mapped()
                    && picture.alternative_text().as_deref() == Some("JPEG 图片 · 2 × 3")
            },
            "JPEG preview mapped in its EXIF orientation",
        );
        let texture = picture
            .paintable()
            .and_downcast::<gtk::gdk::Texture>()
            .unwrap();
        assert_eq!((texture.width(), texture.height()), (2, 3));
        assert!(!source_mode.is_visible());
        assert_eq!(buffer.char_count(), 0);
        println!("GTK4 Wayland JPEG: native texture honored the selected photo orientation");

        let wavs = root.join("wav-fixture");
        fs::create_dir(&wavs).unwrap();
        let mut wave = b"RIFF\xa4\x3e\0\0WAVEfmt \x10\0\0\0".to_vec();
        wave.extend_from_slice(b"\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0");
        wave.extend_from_slice(b"data\x80\x3e\0\0");
        for n in 0..8000 {
            let sample: i16 = if n < 4000 { i16::MIN } else { 4096 };
            wave.extend_from_slice(&sample.to_le_bytes());
        }
        fs::write(wavs.join("01-tone.WAV"), &wave).unwrap();
        fs::write(
            wavs.join("02-ffmpeg.wav"),
            include_bytes!("../../jwm_file_core/tests/fixtures/wav-ffmpeg-96000-16frames.wav"),
        )
        .unwrap();
        fs::write(
            wavs.join("03-ffmpeg-24.wav"),
            include_bytes!("../../jwm_file_core/tests/fixtures/wav-ffmpeg-48000-s24-16frames.wav"),
        )
        .unwrap();
        fs::write(wavs.join("04-broken.wav"), b"RIFF\0\0\0\0WAVE").unwrap();
        navigate(&wavs);
        at(&wavs, "01-tone.WAV");
        grid_selection.set_selected(0);
        action("win.quick-preview");
        assert_eq!(popup_for().as_ref(), Some(&popup));
        let label = |text: &str| {
            descendants(popup.upcast_ref()).iter().any(|widget| {
                widget
                    .downcast_ref::<gtk::Label>()
                    .is_some_and(|label| label.is_mapped() && label.text().as_str() == text)
            })
        };
        let preview_text = || buffer.text(&buffer.start_iter(), &buffer.end_iter(), false);
        let exact = format!(
            "峰值波形（从左到右）\n{}{}\n\n此预览不播放声音。",
            "█".repeat(32),
            "▁".repeat(32)
        );
        until(
            || {
                label("WAV · 1.00 秒 · 8000 Hz · 1 声道 · 16 位 PCM")
                    && preview_text().as_str() == exact
            },
            "exact bounded native PCM envelope and metadata",
        );
        assert!(!source_mode.is_visible());
        assert!(picture.paintable().is_none());

        grid_selection.set_selected(1);
        action("win.quick-preview");
        let quiet = format!(
            "峰值波形（从左到右）\n{}\n\n此预览不播放声音。",
            "·".repeat(16)
        );
        until(
            || {
                label("WAV · 0.00 秒 · 96000 Hz · 2 声道 · 16 位 PCM")
                    && preview_text().as_str() == quiet
            },
            "valid high-rate FFmpeg extensible PCM preview",
        );
        println!(
            "GTK4 Wayland WAV preview: FFmpeg extensible PCM mapped at 96000 Hz without playback"
        );
        grid_selection.set_selected(2);
        action("win.quick-preview");
        until(
            || {
                label("WAV · 0.00 秒 · 48000 Hz · 2 声道 · 24 位 PCM")
                    && preview_text().as_str()
                        == "峰值波形（从左到右）\n██▁▁▁···▄▁▁▁█▁▁▁\n\n此预览不播放声音。"
            },
            "valid packed FFmpeg 24-bit PCM waveform and metadata",
        );
        println!(
            "GTK4 Wayland WAV preview: FFmpeg 24-bit stereo PCM showed exact normalized peaks"
        );
        grid_selection.set_selected(3);
        action("win.quick-preview");
        until(
            || {
                label("只支持 16 或 24 位单声道或双声道 PCM WAV 预览。")
                    && preview_text().is_empty()
            },
            "malformed WAV hidden, no previous waveform",
        );
        println!(
            "GTK4 Wayland WAV preview: exact PCM peaks shown, malformed file refused and old waveform cleared"
        );
        popup.close();

        let undo_folder = root.join("undo-fixture");
        fs::create_dir(&undo_folder).unwrap();
        let original = undo_folder.join("initial.txt");
        let renamed = undo_folder.join("renamed.txt");
        fs::write(&original, b"exact original").unwrap();
        navigate(&undo_folder);
        at(&undo_folder, "initial.txt");
        grid_selection.set_selected(0);
        action("win.rename");
        let dialog = gtk::Window::list_toplevels()
            .into_iter()
            .find_map(|pane| {
                let pane = pane.downcast::<gtk::Dialog>().ok()?;
                (pane.title().as_deref() == Some("JWM Files · Rename")
                    && pane.transient_for().as_ref() == Some(&window))
                .then_some(pane)
            })
            .unwrap();
        let rename_input = descendants(dialog.upcast_ref())
            .into_iter()
            .find_map(|widget| widget.downcast::<gtk::Entry>().ok())
            .unwrap();
        rename_input.set_text("renamed.txt");
        dialog.response(gtk::ResponseType::Accept);
        at(&undo_folder, "renamed.txt");

        navigate(&project_b);
        at(&project_b, "README.md");
        action("win.undo-rename");
        assert!(status_matches(
            &|text| text == "请回到执行重命名的目录再撤销。"
        ));
        assert_eq!(fs::read(&renamed).unwrap(), b"exact original");
        navigate(&undo_folder);
        at(&undo_folder, "renamed.txt");
        fs::write(&original, b"keep conflict").unwrap();
        action("win.undo-rename");
        until(
            || status_matches(&|text| text.contains("原名称已被占用，未覆盖任何文件。")),
            "undo conflict result",
        );
        assert_eq!(fs::read(&original).unwrap(), b"keep conflict");
        assert_eq!(fs::read(&renamed).unwrap(), b"exact original");
        fs::remove_file(&original).unwrap();
        action("win.undo-rename");
        until(
            || {
                fs::read(&original).is_ok_and(|bytes| bytes == b"exact original")
                    && !renamed.exists()
                    && first_label(&main_model).as_deref() == Some("initial.txt")
                    && status_matches(&|text| text == "1 项")
            },
            "successful undo and completed directory refresh",
        );
        action("win.undo-rename");
        assert!(status_matches(&|text| text == "没有可撤销的重命名。"));
        println!("GTK4 Wayland undo: directory-bound rename conflicts were non-destructive");

        let local_move_root = undo_folder.join(".jwm-files-move-v1");
        let move_panel = || {
            app.windows().into_iter().find(|window| {
                window.is_visible() && window.title().as_deref() == Some(move_intent_ui::TITLE)
            })
        };
        let move_text = |needles: &[&str]| {
            move_panel().is_some_and(|panel| {
                panel.is_mapped()
                    && needles.iter().all(|needle| {
                        descendants(panel.upcast_ref()).into_iter().any(|widget| {
                            widget
                                .downcast::<gtk::Label>()
                                .is_ok_and(|label| label.text().contains(needle))
                        })
                    })
            })
        };
        action("win.move-intent-inventory");
        until(
            || move_text(&["已占用 0/32", "本目录暂无移动记录。"]),
            "empty move records panel",
        );
        assert!(!local_move_root.exists());
        move_panel().unwrap().close();

        let target_folder = root.join("move-inventory-target");
        fs::create_dir(&target_folder).unwrap();
        let target_file = target_folder.join("offline-copy.txt");
        fs::write(&target_file, b"retained target").unwrap();
        let source_handle = DirectoryHandle::open(&undo_folder).unwrap();
        let target_handle = DirectoryHandle::open(&target_folder).unwrap();
        let file_id = |path: &Path| {
            use std::os::unix::fs::MetadataExt as _;
            let meta = fs::metadata(path).unwrap();
            FileIdentity {
                device: meta.dev(),
                inode: meta.ino(),
            }
        };
        let record = jwm_file_core::MoveIntent {
            source_parent: source_handle.identity(),
            source_file: file_id(&original),
            source_name: "initial.txt".into(),
            destination_parent: target_handle.identity(),
            destination_file: file_id(&target_file),
            destination_path: target_folder.clone(),
            destination_name: "offline-copy.txt".into(),
        };
        assert_eq!(
            jwm_file_core::prepare_move_intent(&source_handle, &undo_folder, &record).unwrap(),
            0
        );
        assert_eq!(
            jwm_file_core::prepare_move_intent(&source_handle, &undo_folder, &record).unwrap(),
            1
        );
        let mut unverified = record.clone();
        unverified.source_parent.device ^= 1;
        unverified.source_file.device ^= 1;
        unverified.destination_name = "must-not-appear.txt".into();
        unverified.destination_path = root.join("must-not-appear-directory");
        let unverified_path = local_move_root.join("01/intent");
        let unverified_bytes = unverified.encode().unwrap();
        fs::write(&unverified_path, &unverified_bytes).unwrap();
        let saved_target = root.join("move-inventory-offline");
        fs::rename(&target_folder, &saved_target).unwrap();

        action("win.move-intent-inventory");
        until(
            || {
                move_text(&[
                    "已占用 2/32",
                    "历史记录：initial.txt → offline-copy.txt",
                    "源目录身份不匹配，未验证",
                    "不检查目标",
                ])
            },
            "mixed source-local records with offline destination",
        );
        assert!(!move_text(&["must-not-appear.txt"]));
        assert!(!target_folder.exists());
        assert_eq!(fs::read(&unverified_path).unwrap(), unverified_bytes);
        assert_eq!(fs::read(&original).unwrap(), b"exact original");
        assert_eq!(
            fs::read(saved_target.join("offline-copy.txt")).unwrap(),
            b"retained target"
        );
        move_panel().unwrap().close();
        println!(
            "GTK4 Wayland move inventory: empty read created nothing; offline target and unverified parent remained read-only"
        );

        action("win.move-intent-inventory");
        until(
            || move_text(&["已占用 2/32", "不检查目标"]),
            "review panel initially read only",
        );
        let review_button = || {
            let buttons: Vec<_> = descendants(move_panel().unwrap().upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
                .filter(|button| button.label().as_deref() == Some("比较此记录的文件内容"))
                .collect();
            assert_eq!(buttons.len(), 1, "only the verified record is reviewable");
            buttons.into_iter().next().unwrap()
        };
        let verified_path = local_move_root.join("00/intent");
        let verified_bytes = fs::read(&verified_path).unwrap();
        review_button().emit_clicked();
        until(
            || move_text(&["无法安全比较"]),
            "explicit comparison with detached destination",
        );
        assert!(!target_folder.exists());

        fs::rename(&saved_target, &target_folder).unwrap();
        fs::write(&target_file, b"other original").unwrap();
        review_button().emit_clicked();
        until(
            || move_text(&["本次检查内容不同"]),
            "explicit comparison of unequal retained files",
        );
        assert_eq!(fs::read(&target_file).unwrap(), b"other original");

        fs::write(&target_file, b"exact original").unwrap();
        review_button().emit_clicked();
        until(
            || move_text(&["本次检查内容一致，不代表可以删除或恢复"]),
            "explicit comparison of equal retained files",
        );
        assert_eq!(fs::read(&original).unwrap(), b"exact original");
        assert_eq!(fs::read(&target_file).unwrap(), b"exact original");
        assert_eq!(fs::read(&verified_path).unwrap(), verified_bytes);
        assert_eq!(fs::read(&unverified_path).unwrap(), unverified_bytes);
        assert!(!move_text(&["must-not-appear.txt"]));
        move_panel().unwrap().close();
        println!(
            "GTK4 Wayland move review: explicit offline, different, and equal checks left files and records unchanged"
        );

        let second_folder = root.join(std::ffi::OsString::from_vec(b"move-backup-\xff".to_vec()));
        fs::create_dir(&second_folder).unwrap();
        let second_file = second_folder.join("offline-copy.txt");
        fs::write(&second_file, b"other original").unwrap();
        let second_handle = DirectoryHandle::open(&second_folder).unwrap();
        let second_record = jwm_file_core::MoveIntent {
            destination_parent: second_handle.identity(),
            destination_file: file_id(&second_file),
            destination_path: second_folder.clone(),
            ..record
        };
        assert_eq!(
            jwm_file_core::prepare_move_intent(&source_handle, &undo_folder, &second_record)
                .unwrap(),
            2
        );
        let second_path = local_move_root.join("02/intent");
        let second_bytes = fs::read(&second_path).unwrap();
        let first_saved = trash_ui::display_path(target_folder.as_os_str());
        let second_saved = trash_ui::display_path(second_folder.as_os_str());
        assert!(second_saved.ends_with(r"move-backup-\xFF"));
        let offline_second = root.join("move-second-offline");
        fs::rename(&second_folder, &offline_second).unwrap();
        action("win.move-intent-inventory");
        until(
            || move_text(&["已占用 3/32", &first_saved, &second_saved]),
            "two same-name records remain distinguishable while one target is offline",
        );
        assert!(!second_folder.exists());
        let row_has_text = |row: &gtk::Box, text: &str| {
            descendants(row.upcast_ref()).into_iter().any(|widget| {
                widget
                    .downcast::<gtk::Label>()
                    .is_ok_and(|label| label.text().contains(text))
            })
        };
        let backup_buttons = move_panel()
            .map(|panel| descendants(panel.upcast_ref()))
            .unwrap()
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
            .filter(|button| button.label().as_deref() == Some("比较此记录的文件内容"))
            .collect::<Vec<_>>();
        assert_eq!(backup_buttons.len(), 2, "the unverified row has no action");
        let find_backup = |directory: &str| {
            backup_buttons
                .iter()
                .find_map(|button| {
                    let row = button.parent()?.downcast::<gtk::Box>().ok()?;
                    row_has_text(&row, &format!("记录中的目标目录：{directory}"))
                        .then(|| (row, button.clone()))
                })
                .unwrap()
        };
        let (first_row, first_button) = find_backup(&first_saved);
        let (second_row, second_button) = find_backup(&second_saved);
        assert!(row_has_text(
            &first_row,
            "历史记录：initial.txt → offline-copy.txt"
        ));
        assert!(row_has_text(
            &second_row,
            "历史记录：initial.txt → offline-copy.txt"
        ));
        fs::rename(&offline_second, &second_folder).unwrap();
        first_button.emit_clicked();
        until(
            || row_has_text(&first_row, "本次检查内容一致"),
            "same-name first destination matches",
        );
        assert!(!row_has_text(&second_row, "本次检查内容一致"));
        second_button.emit_clicked();
        until(
            || row_has_text(&second_row, "本次检查内容不同"),
            "same-name second destination differs",
        );
        assert!(!row_has_text(&first_row, "本次检查内容不同"));
        assert!(!move_text(&["must-not-appear.txt"]));
        assert!(!move_text(&["must-not-appear-directory"]));
        assert_eq!(fs::read(&original).unwrap(), b"exact original");
        assert_eq!(fs::read(&target_file).unwrap(), b"exact original");
        assert_eq!(fs::read(&second_file).unwrap(), b"other original");
        assert_eq!(fs::read(&verified_path).unwrap(), verified_bytes);
        assert_eq!(fs::read(&unverified_path).unwrap(), unverified_bytes);
        assert_eq!(fs::read(&second_path).unwrap(), second_bytes);
        move_panel().unwrap().close();
        println!(
            "GTK4 Wayland move destinations: saved paths distinguish same-name files and dispatch exact comparisons"
        );

        action("win.move-intent-inventory");
        until(
            || move_text(&["已占用 3/32", &first_saved, &second_saved]),
            "saved records are ready before the slow comparison",
        );
        let current_button = |text: &str| {
            move_panel().and_then(|panel| {
                descendants(panel.upcast_ref())
                    .into_iter()
                    .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
                    .find(|button| {
                        if button.label().as_deref() != Some(text) {
                            return false;
                        }
                        text != "比较此记录的文件内容"
                            || button
                                .parent()
                                .and_downcast::<gtk::Box>()
                                .is_some_and(|row| row_has_text(&row, &first_saved))
                    })
            })
        };
        let compare_text = "比较此记录的文件内容";
        let pending_text = "上一项比较尚未结束";
        let (started, release) = move_intent_ui::pause_next_review();
        current_button(compare_text).unwrap().emit_clicked();
        until(
            || started.try_recv().is_ok(),
            "comparison owns the destination worker before completion",
        );
        let old_panel = move_panel().unwrap();
        old_panel.close();
        action("win.move-intent-inventory");
        until(
            || {
                move_panel().is_some_and(|panel| panel != old_panel)
                    && move_text(&["已占用 3/32", &first_saved, &second_saved])
                    && current_button(compare_text).is_some()
            },
            "reopened panel lists saved source records during old comparison",
        );
        assert!(move_text(&[pending_text]));
        let first_compare = current_button(compare_text).unwrap();
        assert!(!first_compare.is_sensitive());
        let refresh = current_button("刷新移动记录").unwrap();
        assert!(refresh.is_sensitive());
        refresh.emit_clicked();
        until(
            || {
                current_button(compare_text).is_some_and(|button| button != first_compare)
                    && move_text(&["已占用 3/32", &first_saved, &second_saved])
            },
            "refresh reloads source rows independently of comparison",
        );
        let reopened_compare = current_button(compare_text).unwrap();
        assert!(!reopened_compare.is_sensitive());
        let (next_started, next_release) = move_intent_ui::pause_next_review();
        reopened_compare.emit_clicked();
        assert!(matches!(
            next_started.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
        release.send(()).unwrap();
        until(
            || reopened_compare.is_sensitive(),
            "old worker completed and re-enabled explicit comparison",
        );
        assert!(!move_text(&["已取消比较。"]));
        assert!(!move_text(&["本次检查内容"]));
        reopened_compare.emit_clicked();
        until(
            || next_started.try_recv().is_ok(),
            "a new comparison starts only after the previous worker exits",
        );
        next_release.send(()).unwrap();
        until(
            || move_text(&["本次检查内容一致"]),
            "reopened panel accepts its own fresh comparison result",
        );
        assert_eq!(fs::read(&verified_path).unwrap(), verified_bytes);
        assert_eq!(fs::read(&second_path).unwrap(), second_bytes);
        move_panel().unwrap().close();
        println!(
            "GTK4 Wayland move responsiveness: blocked comparison did not stall reopened source inventory or refresh"
        );

        use std::os::unix::ffi::OsStringExt as _;
        let journal_state = root.parent().unwrap().join("state");
        let journal_root = journal_state.join("jwm-files-copy-journal-v1");
        let managed_root = journal_state.join("jwm-files-copy-journal-v2");
        let journal_panel = || {
            app.windows().into_iter().find(|window| {
                window.is_visible() && window.title().as_deref() == Some(copy_journal_ui::TITLE)
            })
        };
        let journal_text = |needles: &[&str]| {
            journal_panel().is_some_and(|panel| {
                if !panel.is_mapped() {
                    return false;
                }
                let labels: Vec<_> = descendants(panel.upcast_ref())
                    .into_iter()
                    .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
                    .map(|label| label.text())
                    .collect();
                needles
                    .iter()
                    .all(|needle| labels.iter().any(|label| label.contains(needle)))
            })
        };
        action("win.copy-journal");
        until(
            || journal_text(&["已占用 0/64", "尚无复制记录"]),
            "fresh native journal panel",
        );
        assert!(!journal_root.exists());
        assert!(!managed_root.exists());
        journal_panel().unwrap().close();

        let state_root = DirectoryHandle::open(&journal_state).unwrap();
        let detached = root.join("offline-destination-do-not-probe");
        let mut record = jwm_file_core::CopyJournalRecord {
            destination_parent: detached.clone(),
            parent: FileIdentity {
                device: 7,
                inode: 9,
            },
            name: OsString::from_vec(b"not-current-\x80.txt".to_vec()),
            state: jwm_file_core::CopyJournalState::Prepared,
        };
        let prepared = jwm_file_core::prepare_copy_journal(&state_root, record.clone()).unwrap();
        assert_eq!(prepared.slot(), 0);
        record.name = "previous.txt".into();
        let observed = jwm_file_core::prepare_copy_journal(&state_root, record.clone()).unwrap();
        assert_eq!(observed.slot(), 1);
        record.state = jwm_file_core::CopyJournalState::Published(jwm_file_core::CopyObservation {
            file: FileIdentity {
                device: 7,
                inode: 10,
            },
            size: 15,
            mtime_seconds: 1,
            mtime_nanos: 0,
            ctime_seconds: 2,
            ctime_nanos: 0,
        });
        observed.record_publication(&record).unwrap();
        use std::os::unix::fs::DirBuilderExt as _;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(journal_root.join("02"))
            .unwrap();
        fs::write(journal_root.join("03"), b"not a slot directory").unwrap();

        let mut managed_record = record.clone();
        managed_record.name = "retired-not-a-live-row.txt".into();
        managed_record.state = jwm_file_core::CopyJournalState::Prepared;
        let managed =
            jwm_file_core::prepare_managed_copy_journal(&state_root, managed_record.clone())
                .unwrap();
        let selected =
            jwm_file_core::select_managed_copy_journal(&state_root, managed.slot()).unwrap();
        drop(managed);
        assert!(matches!(
            jwm_file_core::retire_managed_copy_journal(&state_root, selected).unwrap(),
            jwm_file_core::ManagedJournalRetirement::Retired
        ));
        managed_record.name = "managed-new-visible.txt".into();
        let replacement =
            jwm_file_core::prepare_managed_copy_journal(&state_root, managed_record).unwrap();
        assert_eq!(replacement.slot(), 0);
        drop(replacement);
        let retired_frame = managed_root.join(".retired/intent");
        let untouched = fs::read(&retired_frame).unwrap();

        let (check_reached, resume_check) = copy_journal_ui::check_test_gate::arm(
            detached.clone(),
            OsString::from_vec(b"not-current-\x80.txt".to_vec()),
        );
        action("win.copy-journal");
        until(
            || {
                journal_text(&[
                    "已占用 4/64",
                    "01 · 只有开始记录，复制结果未知",
                    "not-current-\\x80.txt",
                    "02 · 有保存的写入记录",
                    "03 · 记录未写完",
                    "04 · 记录无法读取",
                    "按记录编号排列，不自动检查当前目标文件",
                ])
            },
            "native record types and capacity without looking at destinations",
        );
        assert!(!detached.exists());
        assert_eq!(
            fs::read(journal_root.join("03")).unwrap(),
            b"not a slot directory"
        );
        assert!(matches!(
            check_reached.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        assert!(journal_text(&[
            "托管记录 · 已占用 1/64",
            "旧版记录（只读） · 已占用 4/64",
            "有已移出的托管记录待清理，不占用复制记录编号。",
            "managed-new-visible.txt",
        ]));
        assert!(!journal_text(&["retired-not-a-live-row.txt"]));
        assert_eq!(fs::read(&retired_frame).unwrap(), untouched);
        println!(
            "GTK4 Wayland managed journal: new numbered record and pending retired cleanup shown separately"
        );
        let controls = || {
            descendants(journal_panel().unwrap().upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
                .collect::<Vec<_>>()
        };
        let row_check = || {
            controls()
                .into_iter()
                .find(|button| {
                    button.label().as_deref() == Some("检查当前目标")
                        && button.parent().is_some_and(|row| {
                            row.first_child()
                                .and_downcast::<gtk::Label>()
                                .is_some_and(|label| label.text().contains("not-current-"))
                        })
                })
                .unwrap()
        };
        let previous = row_check();
        let previous_text = previous
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .last_child()
            .and_downcast::<gtk::Label>()
            .unwrap();
        previous.emit_clicked();
        until(
            || check_reached.try_recv().is_ok(),
            "explicit destination check reached private worker barrier",
        );
        assert!(!previous.is_sensitive());
        let refresh = controls()
            .into_iter()
            .find(|b| b.label().as_deref() == Some("刷新复制记录"))
            .unwrap();
        refresh.emit_clicked();
        until(
            || refresh.is_sensitive() && row_check() != previous,
            "journal refreshed independently of blocked destination probe",
        );
        let current = row_check();
        resume_check.send(()).unwrap();
        until(
            || {
                if journal_text(&["当前无法打开记录中的目标目录。"]) {
                    return true;
                }
                if current.is_sensitive() {
                    current.emit_clicked();
                }
                false
            },
            "fresh row received explicit check result",
        );
        assert_eq!(previous_text.text(), "正在检查当前目标…");
        assert!(!detached.exists());
        let payload = root.join("copied-data-keep.txt");
        fs::write(&payload, b"journal cleanup never touches data").unwrap();
        let live_frame = fs::read(managed_root.join("00/intent")).unwrap();
        let clean = controls()
            .into_iter()
            .find(|button| button.label().as_deref() == Some("清理已移出的日志"))
            .unwrap();
        assert!(clean.is_visible());
        let clean_dialog = || {
            app.windows().into_iter().find_map(|window| {
                let dialog = window.downcast::<gtk::Dialog>().ok()?;
                (dialog.is_mapped()
                    && dialog.title().as_deref() == Some("JWM Files · 清理复制日志"))
                .then_some(dialog)
            })
        };
        clean.emit_clicked();
        until(
            || clean_dialog().is_some(),
            "retired cleanup confirmation shown",
        );
        let def = clean_dialog()
            .unwrap()
            .default_widget()
            .and_downcast::<gtk::Button>()
            .unwrap();
        assert_eq!(def.label().as_deref(), Some("取消"));
        def.emit_clicked();
        until(
            || journal_text(&["已取消，日志未改变。"]),
            "default cancel did not change logs",
        );
        assert_eq!(fs::read(&retired_frame).unwrap(), untouched);
        clean.emit_clicked();
        until(
            || clean_dialog().is_some(),
            "stale cleanup confirmation shown",
        );
        let retired_dir = managed_root.join(".retired");
        let old_retired = managed_root.join("private-stale-prepare");
        fs::rename(&retired_dir, &old_retired).unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&retired_dir)
            .unwrap();
        fs::copy(old_retired.join("intent"), &retired_frame).unwrap();
        clean_dialog().unwrap().response(gtk::ResponseType::Accept);
        until(
            || journal_text(&["旧日志已变化或无法安全清理，未启动清理。"]),
            "cleanup refused a differently pinned retired directory",
        );
        assert_eq!(fs::read(&retired_frame).unwrap(), untouched);
        assert_eq!(fs::read(old_retired.join("intent")).unwrap(), untouched);
        fs::rename(&retired_dir, managed_root.join("private-confirm-decoy")).unwrap();
        fs::rename(&old_retired, &retired_dir).unwrap();
        let reload = controls()
            .into_iter()
            .find(|button| button.label().as_deref() == Some("刷新复制记录"))
            .unwrap();
        until(
            || reload.is_sensitive(),
            "failed cleanup finished its status refresh",
        );
        reload.emit_clicked();
        until(|| clean.is_visible(), "current pending cleanup shown again");
        clean.emit_clicked();
        until(
            || clean_dialog().is_some(),
            "new cleanup confirmation shown",
        );
        let (cleanup_reached, resume_cleanup) = copy_journal_ui::refresh_test_gate::arm_cleanup();
        clean_dialog().unwrap().response(gtk::ResponseType::Accept);
        until(
            || cleanup_reached.try_recv().is_ok(),
            "confirmed cleanup has not run the provider yet",
        );
        let (read_reached, resume_read) = copy_journal_ui::refresh_test_gate::arm_read();
        reload.emit_clicked();
        until(
            || read_reached.try_recv().is_ok(),
            "manual refresh captured the old pending state before cleanup",
        );
        resume_cleanup.send(()).unwrap();
        until(
            || journal_text(&["已清理旧日志，复制的文件未改变。"]),
            "cleanup finished while the old read is held",
        );
        assert!(!reload.is_sensitive());
        assert!(!retired_frame.exists());
        resume_read.send(()).unwrap();
        until(
            || journal_text(&["已清理旧日志，复制的文件未改变。", "没有待清理的托管记录。"]),
            "confirmed retired cleanup and coherent snapshot refresh",
        );
        assert!(!clean.is_visible());
        assert!(!retired_frame.exists());
        assert_eq!(
            fs::read(managed_root.join("00/intent")).unwrap(),
            live_frame
        );
        assert_eq!(
            fs::read(&payload).unwrap(),
            b"journal cleanup never touches data"
        );
        println!(
            "GTK4 Wayland managed journal cleanup: overlapping refresh did not restore stale pending state"
        );
        println!(
            "GTK4 Wayland managed journal cleanup: cancel preserved evidence; confirm removed only retired metadata"
        );
        let retire_button = || {
            controls()
                .into_iter()
                .find(|button| button.is_visible() && button.label().as_deref() == Some("移出记录"))
        };
        let retire_dialog = || {
            app.windows().into_iter().find_map(|window| {
                let dialog = window.downcast::<gtk::Dialog>().ok()?;
                (dialog.is_mapped()
                    && dialog.title().as_deref() == Some("JWM Files · 移出复制记录"))
                .then_some(dialog)
            })
        };
        retire_button().unwrap().emit_clicked();
        until(|| retire_dialog().is_some(), "live retirement confirmation");
        let cancel = retire_dialog()
            .unwrap()
            .default_widget()
            .and_downcast::<gtk::Button>()
            .unwrap();
        assert_eq!(cancel.label().as_deref(), Some("取消"));
        assert!(
            descendants(retire_dialog().unwrap().upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
                .any(|label| label.text().contains("managed-new-visible.txt"))
        );
        cancel.emit_clicked();
        until(
            || journal_text(&["已取消，日志未改变。"]),
            "retirement cancellation leaves live record",
        );
        let live_dir = managed_root.join("00");
        assert_eq!(fs::read(live_dir.join("intent")).unwrap(), live_frame);
        retire_button().unwrap().emit_clicked();
        until(
            || retire_dialog().is_some(),
            "stale live retirement confirmation",
        );
        let detached_live = managed_root.join("private-detached-live");
        fs::rename(&live_dir, &detached_live).unwrap();
        let mut next_record = record;
        next_record.name = "retirement-latest-visible.txt".into();
        next_record.state = jwm_file_core::CopyJournalState::Prepared;
        let next = jwm_file_core::prepare_managed_copy_journal(&state_root, next_record).unwrap();
        assert_eq!(next.slot(), 0);
        drop(next);
        let latest_frame = fs::read(live_dir.join("intent")).unwrap();
        retire_dialog().unwrap().response(gtk::ResponseType::Accept);
        until(
            || {
                journal_text(&[
                    "记录已变化或有旧日志待清理，未移出记录。",
                    "retirement-latest-visible.txt",
                ])
            },
            "refused to retire a replacement and refreshed the panel",
        );
        assert_eq!(fs::read(detached_live.join("intent")).unwrap(), live_frame);
        assert_eq!(fs::read(live_dir.join("intent")).unwrap(), latest_frame);
        assert!(!retired_frame.exists());
        retire_button().unwrap().emit_clicked();
        until(
            || retire_dialog().is_some(),
            "fresh live retirement confirmation",
        );
        retire_dialog().unwrap().response(gtk::ResponseType::Accept);
        until(
            || {
                journal_text(&[
                    "已移出记录，复制的文件未改变。",
                    "托管记录 · 已占用 0/64",
                    "有已移出的托管记录待清理",
                    "旧版记录（只读） · 已占用 4/64",
                ])
            },
            "only the confirmed live record moved into pending cleanup",
        );
        assert!(!live_dir.exists());
        assert!(retire_button().is_none());
        assert_eq!(fs::read(&retired_frame).unwrap(), latest_frame);
        assert_eq!(
            fs::read(&payload).unwrap(),
            b"journal cleanup never touches data"
        );
        println!(
            "GTK4 Wayland managed journal retirement: cancel, stale selection and exact live metadata move"
        );
        journal_panel().unwrap().close();
        println!(
            "GTK4 Wayland copy journal: fresh state left untouched; saved, incomplete and unreadable records shown without destination check"
        );
        println!(
            "GTK4 Wayland copy journal check: explicit probe only; refresh dismissed the delayed result"
        );

        let managed_source = root.parent().unwrap().join("managed-copy-source");
        let plain_target = root.parent().unwrap().join("managed-copy-plain-target");
        let managed_target = root.parent().unwrap().join("managed-copy-explicit-target");
        for folder in [&managed_source, &plain_target, &managed_target] {
            fs::create_dir(folder).unwrap();
        }
        let chosen = "带记录 文件.txt";
        fs::write(managed_source.join(chosen), b"one explicit copy").unwrap();
        navigate(&managed_source);
        at(&managed_source, chosen);
        source_selection.set_selected(0);
        action("win.copy-file");
        assert!(copy_noticed("已选定复制："));
        navigate(&plain_target);
        action("win.paste-file");
        until(
            || copy_noticed("已复制："),
            "ordinary paste completed without recording",
        );
        at(&plain_target, chosen);
        assert!(!managed_root.join("00").exists());
        assert_eq!(
            fs::read(plain_target.join(chosen)).unwrap(),
            b"one explicit copy"
        );

        navigate(&managed_target);
        action("win.paste-with-record");
        until(
            || copy_noticed("已复制并保存记录 01。"),
            "explicit tracked paste recorded its evidence",
        );
        at(&managed_target, chosen);
        assert_eq!(
            fs::read(managed_target.join(chosen)).unwrap(),
            b"one explicit copy"
        );
        action("win.copy-journal");
        until(
            || journal_text(&["托管记录 · 已占用 1/64", "01 · 有保存的写入记录", chosen]),
            "managed paste appears in existing journal panel",
        );
        journal_panel().unwrap().close();
        action("win.paste-with-record");
        until(
            || copy_noticed("已留下开始记录 02"),
            "explicit tracked copy refused to overwrite the same name",
        );
        assert_eq!(
            fs::read(managed_target.join(chosen)).unwrap(),
            b"one explicit copy"
        );
        assert_eq!(
            fs::read(managed_source.join(chosen)).unwrap(),
            b"one explicit copy"
        );
        assert!(!managed_root.join("01/published").exists());
        assert_eq!(fs::read(&retired_frame).unwrap(), latest_frame);
        println!(
            "GTK4 Wayland managed copy: only explicit paste recorded; same-name target never replaced"
        );

        let xdg = glib::user_data_dir();
        assert_eq!(xdg, root.parent().unwrap().join("data"));
        let trash = xdg.join("Trash");
        assert!(!trash.exists());
        let home_trash_panel = || {
            app.windows().into_iter().find(|window| {
                window.is_visible() && window.title().as_deref() == Some("JWM Files · Home Trash")
            })
        };
        action("win.home-trash");
        until(
            || {
                home_trash_panel().is_some_and(|panel| {
                    descendants(panel.upcast_ref()).iter().any(|widget| {
                        widget
                            .downcast_ref::<gtk::Label>()
                            .is_some_and(|label| label.text().contains("第 1 批 · 0 项"))
                    })
                })
            },
            "read-only fresh home Trash panel finished loading",
        );
        assert!(!trash.exists());
        home_trash_panel().unwrap().close();

        let explicit_trash_source = root.join("explicit-trash");
        fs::create_dir(&explicit_trash_source).unwrap();
        let ordinary = std::ffi::OsStr::from_bytes(b"z-trash%\x80");
        let saved = explicit_trash_source.join(ordinary);
        fs::write(explicit_trash_source.join("a-keep"), b"sentinel").unwrap();
        fs::write(&saved, b"exact trashed data").unwrap();
        navigate(&explicit_trash_source);
        at(&explicit_trash_source, "a-keep");
        let prompt_trash = || {
            source_selection.set_selected(1);
            action("win.move-to-home-trash");
            let confirm = gtk::Window::list_toplevels()
                .into_iter()
                .find_map(|window| {
                    let dialog = window.downcast::<gtk::Dialog>().ok()?;
                    (dialog.title().as_deref() == Some(trash_move_ui::TITLE)).then_some(dialog)
                })
                .unwrap();
            let labels = descendants(confirm.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
                .map(|label| label.text())
                .collect::<Vec<_>>();
            assert!(labels.iter().any(|label| label.contains(r"z-trash%\x80")));
            assert!(
                labels
                    .iter()
                    .any(|label| label.contains("来源所在卷的回收站"))
            );
            until(|| confirm.is_mapped(), "native move to Trash confirmation");
            confirm
        };
        let cancelled = prompt_trash();
        let default_cancel = cancelled
            .default_widget()
            .and_downcast::<gtk::Button>()
            .expect("confirmation has an explicit default button");
        assert_eq!(default_cancel.label().as_deref(), Some("取消"));
        // Exercise GTK's Enter action, not a direct Cancel response.
        cancelled.emit_by_name::<()>("activate-default", &[]);
        until(
            || !cancelled.is_mapped(),
            "default action cancelled the move",
        );
        assert!(!trash.exists());
        assert_eq!(fs::read(&saved).unwrap(), b"exact trashed data");
        println!("GTK4 Wayland move to Trash: default Enter action cancelled without any write");
        prompt_trash().response(gtk::ResponseType::Accept);
        until(
            || status_matches(&|text| text.starts_with("已移到回收站：")),
            "explicit fresh Trash move result",
        );
        assert!(!saved.exists());
        assert_eq!(
            fs::read(explicit_trash_source.join("a-keep")).unwrap(),
            b"sentinel"
        );
        let snapshot =
            jwm_file_core::list_home_trash(&xdg, &jwm_file_core::Cancellation::default()).unwrap();
        assert_eq!(snapshot.entries.len(), 1);
        let row = &snapshot.entries[0];
        assert_eq!(row.info.as_ref().unwrap().original, saved);
        assert_eq!(
            fs::read(trash.join("files").join(&row.name)).unwrap(),
            b"exact trashed data"
        );
        action("win.home-trash");
        until(
            || {
                home_trash_panel().is_some_and(|panel| {
                    descendants(panel.upcast_ref()).iter().any(|widget| {
                        widget.downcast_ref::<gtk::Label>().is_some_and(|label| {
                            label.text().contains(r"explicit-trash/z-trash%\x80")
                        })
                    })
                })
            },
            "freshly trashed exact filename shown in browser",
        );
        {
            use std::os::unix::fs::MetadataExt as _;

            let panel = home_trash_panel().unwrap();
            let button = |label: &str| {
                descendants(panel.upcast_ref())
                    .into_iter()
                    .find_map(|widget| {
                        let button = widget.downcast::<gtk::Button>().ok()?;
                        (button.label().as_deref() == Some(label)).then_some(button)
                    })
                    .unwrap()
            };
            let payload = trash.join("files").join(&row.name);
            let mut metadata_name = row.name.clone();
            metadata_name.push(".trashinfo");
            let sidecar = trash.join("info").join(metadata_name);
            let metadata = fs::read(&sidecar).unwrap();
            let inode = fs::metadata(&payload).unwrap().ino();
            let neighbor = trash.join("files/restore-fixture-neighbor");
            let neighbor_info = trash.join("info/restore-fixture-neighbor.trashinfo");
            fs::write(&neighbor, b"keep older revision").unwrap();
            fs::write(&neighbor_info, &metadata).unwrap();
            button("刷新").emit_clicked();
            let (selection, rows) = descendants(panel.upcast_ref())
                .into_iter()
                .find_map(|widget| {
                    let selection = widget
                        .downcast::<gtk::ListView>()
                        .ok()?
                        .model()?
                        .downcast::<gtk::SingleSelection>()
                        .ok()?;
                    let rows = selection.model()?.downcast::<gtk::StringList>().ok()?;
                    Some((selection, rows))
                })
                .unwrap();
            until(
                || rows.n_items() == 2,
                "two exact original revisions in Trash",
            );
            let selected = (0..rows.n_items())
                .find(|&index| {
                    rows.string(index).is_some_and(|row| {
                        row.contains(r"explicit-trash/z-trash%\x80")
                            && !row.ends_with("restore-fixture-neighbor")
                    })
                })
                .unwrap();
            selection.set_selected(selected);
            let restore = button("恢复原件");
            let recipient_dialog = || {
                gtk::Window::list_toplevels()
                    .into_iter()
                    .find_map(|window| {
                        let dialog = window.downcast::<gtk::Dialog>().ok()?;
                        (dialog.is_mapped()
                            && dialog.title().as_deref() == Some(trash_ui::RESTORE_TITLE)
                            && dialog.transient_for().as_ref() == Some(&panel))
                        .then_some(dialog)
                    })
            };
            let launch = || {
                assert!(restore.is_sensitive());
                restore.emit_clicked();
                until(
                    || recipient_dialog().is_some(),
                    "restore original confirmation prepared off main thread",
                );
                let dialog = recipient_dialog().unwrap();
                assert!(descendants(dialog.upcast_ref()).iter().any(|widget| {
                    widget.downcast_ref::<gtk::Label>().is_some_and(|label| {
                        label.text().contains(r"explicit-trash/z-trash%\x80")
                            && label.text().contains("原件将移出回收站")
                    })
                }));
                dialog
            };
            let recover = button("恢复副本");
            assert!(recover.is_sensitive());
            recover.emit_clicked();
            let copy_dialog = gtk::Window::list_toplevels()
                .into_iter()
                .find_map(|window| {
                    let dialog = window.downcast::<gtk::Dialog>().ok()?;
                    (dialog.title().as_deref() == Some("JWM Files · Recover Copy")
                        && dialog.transient_for().as_ref() == Some(&panel))
                    .then_some(dialog)
                })
                .unwrap();
            let disposed = Rc::new(std::cell::Cell::new(false));
            copy_dialog.connect_destroy({
                let disposed = disposed.clone();
                move |_| disposed.set(true)
            });
            copy_dialog.response(gtk::ResponseType::Cancel);
            assert!(
                !disposed.get(),
                "fixture must keep the old Copy dialog alive"
            );
            let cancelled = launch();
            drop(copy_dialog);
            until(
                || disposed.get(),
                "previous Copy dialog disposed during Restore",
            );
            assert!(!restore.is_sensitive() && !recover.is_sensitive());
            button("刷新").emit_clicked();
            assert_eq!(selection.selected(), selected);
            assert_eq!(rows.n_items(), 2);
            println!("GTK4 Wayland Trash confirmation: stale Copy disposal kept Restore guarded");
            assert_eq!(
                cancelled
                    .default_widget()
                    .and_downcast::<gtk::Button>()
                    .unwrap()
                    .label()
                    .as_deref(),
                Some("取消")
            );
            cancelled.emit_by_name::<()>("activate-default", &[]);
            until(
                || !cancelled.is_mapped() && restore.is_sensitive(),
                "default Return cancels restore and allows a new independent request",
            );
            assert!(!saved.exists());
            assert_eq!(fs::read(&payload).unwrap(), b"exact trashed data");
            assert_eq!(fs::read(&sidecar).unwrap(), metadata);
            println!(
                "GTK4 Wayland restore original: default Enter cancelled with payload and sidecar unchanged"
            );

            launch().response(gtk::ResponseType::Accept);
            until(
                || {
                    descendants(panel.upcast_ref()).iter().any(|widget| {
                        widget
                            .downcast_ref::<gtk::Label>()
                            .is_some_and(|label| label.text().starts_with("已恢复原件到原位置。"))
                    })
                },
                "verified restore receipt",
            );
            assert!(!restore.is_sensitive() && !button("恢复副本").is_sensitive());
            assert_eq!(fs::metadata(&saved).unwrap().ino(), inode);
            assert_eq!(fs::read(&saved).unwrap(), b"exact trashed data");
            assert!(!payload.exists() && !sidecar.exists());
            assert_eq!(fs::read(neighbor).unwrap(), b"keep older revision");
            assert_eq!(fs::read(neighbor_info).unwrap(), metadata);
            button("刷新").emit_clicked();
            until(
                || {
                    rows.n_items() == 1
                        && rows
                            .string(0)
                            .is_some_and(|row| row.ends_with("restore-fixture-neighbor"))
                },
                "only the matching independent revision remains",
            );
            println!(
                "GTK4 Wayland restore original: exact inode restored and sibling revision retained"
            );
        }
        home_trash_panel().unwrap().close();
        // Keep the independent historical read/recovery fixture at its own baseline.
        fs::rename(&trash, xdg.join("Trash-write-fixture-hold")).unwrap();
        println!(
            "GTK4 Wayland move to Trash: read and cancel unchanged, fresh write and exact readback"
        );

        fs::create_dir_all(trash.join("files")).unwrap();
        fs::create_dir_all(trash.join("info")).unwrap();
        let metadata = b"[Trash Info]\nPath=tests/note%25%80.txt\nDeletionDate=2026-11-26T12:26:00";
        for (slot, content) in [("slot-A", b"old"), ("slot-B", b"new")] {
            fs::write(trash.join("files").join(slot), content).unwrap();
            fs::write(
                trash.join("info").join(format!("{slot}.trashinfo")),
                metadata,
            )
            .unwrap();
        }
        fs::write(trash.join("files/orphan"), b"stay").unwrap();
        action("win.home-trash");
        let mut panel = None;
        until(
            || {
                panel = app
                    .windows()
                    .into_iter()
                    .find(|window| window.title().as_deref() == Some("JWM Files · Home Trash"));
                panel.is_some()
            },
            "read-only home Trash panel",
        );
        let panel = panel.unwrap();
        let (trash_selection, model) = descendants(panel.upcast_ref())
            .into_iter()
            .find_map(|widget| {
                let selection = widget
                    .downcast::<gtk::ListView>()
                    .ok()?
                    .model()?
                    .downcast::<gtk::SingleSelection>()
                    .ok()?;
                let rows = selection.model()?.downcast::<gtk::StringList>().ok()?;
                Some((selection, rows))
            })
            .unwrap();
        until(|| model.n_items() == 3, "home Trash snapshot published");
        for (i, slot) in ["slot-A", "slot-B"].into_iter().enumerate() {
            let actual = model.string(i as u32).unwrap();
            assert!(actual.contains(r"note%\x80.txt"));
            assert!(actual.contains("2026-11-26T12:26:00"));
            assert!(actual.ends_with(slot));
        }
        assert!(model.string(2).unwrap().starts_with("原路径未知"));
        assert_eq!(fs::read(trash.join("files/slot-A")).unwrap(), b"old");
        assert_eq!(fs::read(trash.join("files/slot-B")).unwrap(), b"new");
        println!("GTK4 Wayland Trash: same-path entries remained distinct in the home view");

        let original_folder = glib::user_data_dir().join("tests");
        fs::create_dir(&original_folder).unwrap();
        let original = original_folder.join(std::ffi::OsStr::from_bytes(b"note%\x80.txt"));
        fs::write(&original, b"occupied").unwrap();
        let recover = descendants(panel.upcast_ref())
            .into_iter()
            .find_map(|widget| {
                let button = widget.downcast::<gtk::Button>().ok()?;
                (button.label().as_deref() == Some("恢复副本")).then_some(button)
            })
            .unwrap();
        trash_selection.set_selected(2);
        assert!(!recover.is_sensitive(), "orphan must not offer recovery");
        trash_selection.set_selected(1);
        assert!(recover.is_sensitive());
        let confirm = |response| {
            recover.emit_clicked();
            let dialog = gtk::Window::list_toplevels()
                .into_iter()
                .find_map(|widget| {
                    let dialog = widget.downcast::<gtk::Dialog>().ok()?;
                    (dialog.title().as_deref() == Some("JWM Files · Recover Copy")
                        && dialog.transient_for().as_ref() == Some(&panel))
                    .then_some(dialog)
                })
                .unwrap();
            assert!(descendants(dialog.upcast_ref()).iter().any(|widget| {
                widget.downcast_ref::<gtk::Label>().is_some_and(|label| {
                    label.text().contains("项目：slot-B")
                        && label.text().contains(r"note%\x80.txt")
                        && label.text().contains("保留回收站原件")
                })
            }));
            dialog.response(response);
        };
        let say = |expected| {
            descendants(panel.upcast_ref()).iter().any(|widget| {
                widget
                    .downcast_ref::<gtk::Label>()
                    .is_some_and(|label| label.text().as_str() == expected)
            })
        };
        confirm(gtk::ResponseType::Cancel);
        assert_eq!(fs::read(&original).unwrap(), b"occupied");
        confirm(gtk::ResponseType::Accept);
        until(
            || say("原位置已有同名项目，未覆盖。回收站原件保留。"),
            "occupied restore destination accurately reported",
        );
        assert_eq!(fs::read(&original).unwrap(), b"occupied");
        fs::remove_file(&original).unwrap();
        confirm(gtk::ResponseType::Accept);
        until(
            || say("已恢复副本，回收站原件保留。"),
            "confirmed recovery copy",
        );
        assert_eq!(fs::read(&original).unwrap(), b"new");
        assert_eq!(fs::read(trash.join("files/slot-A")).unwrap(), b"old");
        assert_eq!(fs::read(trash.join("files/slot-B")).unwrap(), b"new");
        assert_eq!(model.n_items(), 3);
        println!(
            "GTK4 Wayland Trash: selected the exact revision and kept both entries on recovery"
        );

        let limit = jwm_file_core::HOME_TRASH_INSPECT_LIMIT;
        for index in 3..=limit {
            fs::File::create_new(trash.join("files").join(format!("extra-{index:05}"))).unwrap();
        }
        let mut scan = jwm_file_core::HomeTrashCursor::open(
            &glib::user_data_dir(),
            &jwm_file_core::Cancellation::default(),
        )
        .unwrap()
        .unwrap();
        let first = scan
            .next_page(&jwm_file_core::Cancellation::default())
            .unwrap();
        assert!(first.incomplete);
        let last = scan
            .next_page(&jwm_file_core::Cancellation::default())
            .unwrap();
        assert_eq!(last.entries.len(), 1);
        let omitted = &last.entries[0].name;
        let mut info_name = omitted.clone();
        info_name.push(".trashinfo");
        fs::write(
            trash.join("info").join(info_name),
            b"[Trash Info]\nPath=tests/only-newest.txt\nDeletionDate=2026-11-26T13:30:00",
        )
        .unwrap();
        let button = |label: &str| {
            descendants(panel.upcast_ref())
                .into_iter()
                .find_map(|widget| {
                    let button = widget.downcast::<gtk::Button>().ok()?;
                    (button.label().as_deref() == Some(label)).then_some(button)
                })
                .unwrap()
        };
        let next_page = button("下一批");
        button("刷新").emit_clicked();
        until(
            || model.n_items() as usize == limit && next_page.is_sensitive(),
            "bounded first Trash page",
        );
        assert_eq!(trash_selection.selected(), gtk::INVALID_LIST_POSITION);
        assert!(
            (0..model.n_items()).all(|i| !model.string(i).unwrap().contains("only-newest.txt"))
        );
        next_page.emit_clicked();
        until(
            || {
                model.n_items() == 1
                    && model
                        .string(0)
                        .unwrap_or_default()
                        .contains("only-newest.txt")
            },
            "newest item outside the first Trash page",
        );
        assert!(!next_page.is_sensitive());
        assert_eq!(trash_selection.selected(), gtk::INVALID_LIST_POSITION);
        println!("GTK4 Wayland Trash pages: next page reached the exact omitted newest entry");
        panel.close();
        let reveal_source = root.join("reveal-fixture");
        fs::create_dir(&reveal_source).unwrap();
        for index in 0..150 {
            fs::write(reveal_source.join(format!("a-{index:03}.txt")), b"decoy").unwrap();
        }
        let reveal_name = std::ffi::OsStr::from_bytes(b"z wanted%\x80.txt");
        fs::write(reveal_source.join(reveal_name), b"exact native reveal").unwrap();
        let reveal_reply = Rc::new(RefCell::new(None));
        open_window_with_reveal(
            &app,
            &reveal_source,
            &root,
            &[],
            &copy_ui::CopyBuffer::default(),
            Some(RevealRequest {
                names: vec![reveal_name.into()],
                indexed: None,
                expires: None,
                expected_selection: None,
                complete: Some(Box::new({
                    let reveal_reply = reveal_reply.clone();
                    move |result| {
                        reveal_reply.replace(Some(result));
                    }
                })),
            }),
        );
        let reveal_window = app
            .windows()
            .into_iter()
            .find(|candidate| candidate != &window)
            .unwrap();
        let (reveal_list, reveal_selection) = descendants(reveal_window.upcast_ref())
            .into_iter()
            .find_map(|widget| {
                let list = widget.downcast::<gtk::ListView>().ok()?;
                let selection = list.model().and_downcast::<gtk::MultiSelection>()?;
                selection
                    .model()
                    .and_downcast::<row_model::FileRowModel>()?;
                Some((list, selection))
            })
            .unwrap();
        until(
            || {
                reveal_selection.selected() == 150
                    && reveal_list
                        .vadjustment()
                        .is_some_and(|adjustment| adjustment.value() > 0.0)
                    && reveal_reply.borrow().as_ref().is_some_and(Result::is_ok)
                    && descendants(reveal_list.upcast_ref()).iter().any(|widget| {
                        widget.downcast_ref::<gtk::Label>().is_some_and(|label| {
                            label.text().starts_with("z wanted%")
                                && visible_in_file_view(widget, &reveal_list)
                        })
                    })
            },
            "ShowItems initial selection scrolled to the off-screen exact item",
        );
        let row = reveal_selection
            .selected_item()
            .and_downcast::<glib::BoxedAnyObject>()
            .unwrap();
        assert!(
            row.borrow::<row_model::RowPresentation>()
                .name
                .starts_with("z wanted%")
        );
        assert!(reveal_list.grab_focus());
        assert!(!comparison::has_focus(&reveal_window));
        assert_eq!(reveal_selection.selected(), 150);
        gtk::prelude::WidgetExt::activate_action(&reveal_window, "win.copy-item-path", None)
            .unwrap();
        let clipboard = text_clipboard(&display);
        assert!(clipboard.contains("%80"));
        assert_eq!(
            gio::File::for_uri(&clipboard).path().unwrap(),
            reveal_source.join(reveal_name)
        );
        println!("GTK4 Wayland clipboard: raw filename bytes round-tripped through a file URI");
        reveal_window.close();
        println!("GTK4 Wayland reveal: exact native item selected and scrolled into view");
        let dangling = root.join(std::ffi::OsStr::from_bytes(b"properties-%\x80"));
        std::os::unix::fs::symlink("missing-properties-target", &dangling).unwrap();
        assert!(properties_ui::show(
            &app,
            Some(&window),
            &dangling,
            None,
            Arc::new(copy_operations::Client::for_profile(&root, None)),
        ));
        let property_panel = app
            .windows()
            .into_iter()
            .find(|candidate| candidate.title().as_deref() == Some("JWM Files · Properties"))
            .unwrap();
        until(
            || {
                property_panel.is_mapped()
                    && descendants(property_panel.upcast_ref())
                        .iter()
                        .any(|widget| {
                            widget.downcast_ref::<gtk::Label>().is_some_and(|label| {
                                label.text().contains("类型：符号链接")
                                    && label.text().contains("链接指向：missing-properties-target")
                            })
                        })
            },
            "dangling link metadata was visible without opening the target",
        );
        assert!(
            descendants(property_panel.upcast_ref())
                .iter()
                .any(|widget| {
                    widget
                        .downcast_ref::<gtk::Label>()
                        .is_some_and(|label| label.text().contains(r"properties-%\x80"))
                })
        );
        property_panel.close();
        println!(
            "GTK4 Wayland properties: dangling link metadata and exact raw path shown without follow"
        );

        let raw_location = root.join(std::ffi::OsStr::from_bytes(b"location-%20-\x80"));
        let lookalike = root.join("location-%20-\u{fffd}");
        fs::create_dir(&raw_location).unwrap();
        fs::create_dir(&lookalike).unwrap();
        fs::write(raw_location.join("exact.txt"), b"exact").unwrap();
        fs::write(lookalike.join("not-exact.txt"), b"decoy").unwrap();
        let (uri, is_uri) = native_path::path_text(&raw_location);
        assert!(is_uri && uri.contains("%2520") && uri.contains("%80"));
        action("win.location");
        address.set_text(&uri);
        address.emit_activate();
        at(&raw_location, "exact.txt");
        assert_eq!(address.text().as_str(), uri);
        action("win.location");
        address.set_text("file://outside.invalid/tmp/never");
        address.emit_activate();
        let rejected = || copy_noticed("仅支持有效的本地文件 URI。");
        until(rejected, "rejected remote file URI");
        at(&raw_location, "exact.txt");
        println!("GTK4 Wayland location: raw bytes round-tripped through the editable URI");

        let search_root = root.join("scoped-index-native");
        let outside_index = root.join("scoped-index-outside");
        fs::create_dir_all(search_root.join("sub")).unwrap();
        fs::create_dir(&outside_index).unwrap();
        fs::write(search_root.join("sub/合同三版.txt"), b"inside").unwrap();
        let raw_hit = search_root
            .join("sub")
            .join(std::ffi::OsStr::from_bytes(b"nonutf-path%\x80.txt"));
        fs::write(&raw_hit, b"raw").unwrap();
        fs::write(search_root.join("sub/.合同隐藏.txt"), b"hidden").unwrap();
        fs::write(outside_index.join("合同外部.txt"), b"outside").unwrap();
        for i in 0..51 {
            let duplicate_dir = search_root.join("sub").join(format!("proj-{i:03}"));
            fs::create_dir(&duplicate_dir).unwrap();
            fs::write(duplicate_dir.join("巡检报告.txt"), b"duplicate").unwrap();
        }
        std::os::unix::fs::symlink(&outside_index, search_root.join("z-external-link")).unwrap();
        navigate(&search_root);
        at(&search_root, "▸ sub");
        action("win.search-subdirectories");
        action("win.search-subdirectories");
        let panels = app
            .windows()
            .into_iter()
            .filter(|w| w.title().as_deref() == Some("JWM Files · 查找子目录文件名"))
            .collect::<Vec<_>>();
        assert_eq!(panels.len(), 1);
        let panel = &panels[0];
        let field = |name: &str| {
            descendants(panel.upcast_ref())
                .into_iter()
                .find(|widget| widget.widget_name().as_str() == name)
                .unwrap()
        };
        let query = field("jwm-files-index-query")
            .downcast::<gtk::Entry>()
            .unwrap();
        let index_status = field("jwm-files-index-status")
            .downcast::<gtk::Label>()
            .unwrap();
        let index_results = field("jwm-files-index-results")
            .downcast::<gtk::ListBox>()
            .unwrap();
        let index_copy = field("jwm-files-index-copy-path")
            .downcast::<gtk::Button>()
            .unwrap();
        assert!(index_status.text().starts_with("正在读取"));
        query.set_text("合同");
        query.emit_activate();
        assert!(index_status.text().starts_with("已记住"));
        until(|| panel.is_mapped(), "native scoped search panel");
        let displayed = || {
            index_results
                .row_at_index(0)
                .and_then(|row| row.child())
                .and_downcast::<gtk::Label>()
                .map(|label| label.text())
        };
        until(
            || displayed().as_deref() == Some("sub/合同三版.txt"),
            "exact recursive Unicode result",
        );
        assert!(index_results.row_at_index(1).is_none());
        let copy_first = || {
            let row = index_results.row_at_index(0).unwrap();
            index_results.select_row(Some(&row));
            assert!(index_copy.is_sensitive());
            index_copy.emit_clicked();
            text_clipboard(&display)
        };
        assert_eq!(
            copy_first(),
            search_root.join("sub/合同三版.txt").to_str().unwrap()
        );
        query.emit_activate();
        assert!(index_status.text().starts_with("正在查找"));
        query.set_text("合同外部");
        assert!(displayed().is_none());
        assert!(!index_copy.is_sensitive());
        gtk::prelude::WidgetExt::display(&index_copy)
            .clipboard()
            .set_text("stale-copy-guard");
        index_copy.emit_clicked();
        assert_eq!(text_clipboard(&display), "stale-copy-guard");
        query.emit_activate();
        until(
            || index_status.text() == "没有匹配的文件名。",
            "out-of-scope names omitted",
        );
        assert!(displayed().is_none());
        query.set_text("nonutf-path");
        query.emit_activate();
        until(|| displayed().is_some(), "raw recursive result");
        assert!(index_results.row_at_index(1).is_none());
        let raw_uri = copy_first();
        assert!(raw_uri.starts_with("file://"));
        assert_eq!(gio::File::for_uri(&raw_uri).path().as_ref(), Some(&raw_hit));
        println!("GTK4 Wayland scoped search copy: Unicode and exact raw URI, stale rows rejected");
        let next_page = field("jwm-files-index-next-page")
            .downcast::<gtk::Button>()
            .unwrap();
        let previous = field("jwm-files-index-previous-page")
            .downcast::<gtk::Button>()
            .unwrap();
        for literal in ["报告", "巡检报告"] {
            query.set_text(literal);
            assert!(!next_page.is_sensitive());
            query.emit_activate();
            until(
                || next_page.is_sensitive(),
                "duplicate filenames offer next page",
            );
            assert_eq!(displayed().as_deref(), Some("sub/proj-000/巡检报告.txt"));
            assert!(index_results.row_at_index(49).is_some());
            assert!(index_results.row_at_index(50).is_none());
            assert!(!previous.is_sensitive());
            index_results.select_row(index_results.row_at_index(37).as_ref());
            next_page.emit_clicked();
            assert!(!index_copy.is_sensitive());
            assert!(!next_page.is_sensitive());
            until(
                || displayed().as_deref() == Some("sub/proj-050/巡检报告.txt"),
                "exact 51st duplicate filename reached",
            );
            assert!(index_results.row_at_index(1).is_none());
            assert_eq!(
                copy_first(),
                search_root
                    .join("sub/proj-050/巡检报告.txt")
                    .to_str()
                    .unwrap()
            );
            assert!(previous.is_sensitive());
            previous.emit_clicked();
            until(
                || next_page.is_sensitive() && !previous.is_sensitive(),
                "previous page restored",
            );
            assert_eq!(index_results.selected_row().unwrap().index(), 37);
            index_copy.emit_clicked();
            assert_eq!(
                text_clipboard(&display),
                search_root
                    .join("sub/proj-037/巡检报告.txt")
                    .to_str()
                    .unwrap()
            );
            next_page.emit_clicked();
            until(|| previous.is_sensitive(), "second page reached again");
            query.emit_activate();
            until(
                || next_page.is_sensitive() && !previous.is_sensitive(),
                "same query returned to first page",
            );
            next_page.emit_clicked();
            query.set_text("合同外部");
            query.emit_activate();
            until(
                || index_status.text() == "没有匹配的文件名。",
                "old page did not repaint a new query",
            );
            assert!(displayed().is_none());
            assert!(!next_page.is_sensitive());
        }
        println!(
            "GTK4 Wayland scoped search pages: exact 51st duplicate reached without stale rows"
        );
        panel.close();
        until(|| !panel.is_mapped(), "scoped search panel close");
        at(&search_root, "▸ sub");
        println!(
            "GTK4 Wayland scoped filename search: local Unicode result, no external or hidden results"
        );

        let reveal_scope = root.join("search-reveal-scope");
        let alpha = reveal_scope.join("alpha");
        let beta = reveal_scope.join("beta");
        fs::create_dir_all(&alpha).unwrap();
        fs::create_dir_all(&beta).unwrap();
        let duplicate = "交接.txt";
        fs::write(alpha.join(duplicate), b"alpha").unwrap();
        fs::write(beta.join(duplicate), b"beta").unwrap();
        fs::write(alpha.join("rank-extra"), b"prefix").unwrap();
        fs::write(beta.join("rank"), b"exact").unwrap();
        navigate(&reveal_scope);
        at(&reveal_scope, "▸ alpha");
        let panel_title = "JWM Files · 查找子目录文件名";
        let lookup = || {
            action("win.search-subdirectories");
            let panel = app
                .windows()
                .into_iter()
                .find(|window| {
                    window.is_visible() && window.title().as_deref() == Some(panel_title)
                })
                .unwrap();
            let field = |name: &str| {
                descendants(panel.upcast_ref())
                    .into_iter()
                    .find(|widget| widget.widget_name().as_str() == name)
                    .unwrap()
            };
            let query = field("jwm-files-index-query")
                .downcast::<gtk::Entry>()
                .unwrap();
            let results = field("jwm-files-index-results")
                .downcast::<gtk::ListBox>()
                .unwrap();
            let reveal = field("jwm-files-index-reveal")
                .downcast::<gtk::Button>()
                .unwrap();
            let info = field("jwm-files-index-status")
                .downcast::<gtk::Label>()
                .unwrap();
            query.set_text("交接");
            query.emit_activate();
            until(
                || results.row_at_index(1).is_some(),
                "two exact search reveal rows",
            );
            assert!(results.row_at_index(2).is_none());
            for (index, expected) in ["alpha/交接.txt", "beta/交接.txt"].into_iter().enumerate()
            {
                let row = results.row_at_index(index as i32).unwrap();
                let actual = row.child().and_downcast::<gtk::Label>().unwrap();
                assert_eq!(actual.text().as_str(), expected);
            }
            let sort = field("jwm-files-index-relevance")
                .downcast::<gtk::CheckButton>()
                .unwrap();
            let refresh = field("jwm-files-index-refresh")
                .downcast::<gtk::Button>()
                .unwrap();
            (panel, results, reveal, info, query, sort, refresh)
        };
        let (stale_panel, stale_rows, stale_reveal, stale_info, field, sort, refresh) = lookup();
        let first_hit = || {
            stale_rows
                .row_at_index(0)?
                .child()?
                .downcast::<gtk::Label>()
                .ok()
                .map(|label| label.text())
        };
        field.set_text("rank");
        field.emit_activate();
        until(
            || first_hit().as_deref() == Some("alpha/rank-extra"),
            "bytewise path order",
        );
        sort.set_active(true);
        until(
            || first_hit().as_deref() == Some("beta/rank"),
            "exact basename ranks first",
        );
        field.set_text("交接");
        field.emit_activate();
        until(
            || stale_rows.row_at_index(1).is_some(),
            "duplicate rows restored after sort",
        );

        stale_rows.select_row(stale_rows.row_at_index(1).as_ref());
        let tab_count = || {
            descendants(window.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
                .filter(|button| button.action_name().as_deref() == Some("win.activate-tab"))
                .count()
        };
        let old_tab_count = tab_count();
        fs::rename(beta.join(duplicate), root.join("old-reveal-beta.txt")).unwrap();
        fs::write(beta.join(duplicate), b"new beta").unwrap();
        let old_window_count = app.windows().len();
        stale_reveal.emit_clicked();
        until(
            || {
                !stale_reveal.is_sensitive()
                    && matches!(
                        stale_info.text().as_str(),
                        crate::index_search_ui::CHANGED_ITEM
                            | "目录已更新。按 Enter 或点击「查找」重新查找。"
                    )
            },
            "stale search reveal rejected",
        );
        assert_eq!(app.windows().len(), old_window_count);
        assert_eq!(tab_count(), old_tab_count);
        assert!(stale_panel.is_mapped());
        assert!(refresh.is_sensitive());
        refresh.emit_clicked();
        assert!(!stale_reveal.is_sensitive());
        until(
            || refresh.is_sensitive() && stale_rows.row_at_index(1).is_some(),
            "updated directory searched in place",
        );
        assert_eq!(field.text().as_str(), "交接");
        assert!(
            stale_rows.selected_row().is_none(),
            "replacement was not implicitly reselected"
        );
        stale_rows.select_row(stale_rows.row_at_index(1).as_ref());
        stale_reveal.emit_clicked();
        until(|| !stale_panel.is_mapped(), "fresh indexed item selected");
        let beta_title = crate::browser_title(beta.as_os_str());
        let exact_selected = |window: &gtk::Window| {
            descendants(window.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::ListView>().ok())
                .any(|list| {
                    list.model()
                        .and_downcast::<gtk::MultiSelection>()
                        .and_then(|selection| selection.selected_item())
                        .and_downcast::<glib::BoxedAnyObject>()
                        .is_some_and(|item| {
                            item.borrow::<row_model::RowPresentation>().name == duplicate
                                && descendants(list.upcast_ref()).iter().any(|widget| {
                                    widget.downcast_ref::<gtk::Label>().is_some_and(|label| {
                                        label.text().as_str() == duplicate
                                            && visible_in_file_view(widget, &list)
                                    })
                                })
                        })
                })
        };
        until(
            || window.title().as_deref() == Some(beta_title.as_str()) && exact_selected(&window),
            "fresh duplicate selected and visible in its containing folder",
        );
        assert_eq!(app.windows().len(), old_window_count);
        assert_eq!(tab_count(), old_tab_count + 1);
        action("win.search-subdirectories");
        until(
            || stale_panel.is_mapped(),
            "the original search panel returned",
        );
        assert_eq!(field.text().as_str(), "交接");
        assert_eq!(stale_rows.selected_row(), stale_rows.row_at_index(1));
        stale_panel.close();
        until(
            || !stale_panel.is_mapped(),
            "the retained search panel closed",
        );
        assert_eq!(fs::read(beta.join(duplicate)).unwrap(), b"new beta");
        assert_eq!(fs::read(alpha.join(duplicate)).unwrap(), b"alpha");
        println!(
            "GTK4 Wayland scoped search reveal: replaced item refused; rebuilt exact sibling revealed"
        );

        let batch_source = root.join("batch-source");
        let batch_target = root.join("batch-target");
        fs::create_dir_all(batch_source.join("not-a-file")).unwrap();
        fs::create_dir(&batch_target).unwrap();
        let raw_batch = std::ffi::OsStr::from_bytes(b"z-raw%\x80");
        let alternate_raw = std::ffi::OsStr::from_bytes(b"z-raw%\x81");
        fs::write(batch_source.join("a-合同.txt"), b"first").unwrap();
        fs::write(batch_source.join("b-clash.txt"), b"source").unwrap();
        fs::write(batch_source.join(raw_batch), b"raw").unwrap();
        fs::write(batch_source.join(alternate_raw), b"alternate").unwrap();
        fs::write(batch_target.join("b-clash.txt"), b"original").unwrap();
        navigate(&batch_source);
        at(&batch_source, "▸ not-a-file");
        display.clipboard().set_text("batch-clipboard-guard");
        action("win.pick-batch-copy");
        let picker = app
            .windows()
            .into_iter()
            .find(|w| w.title().as_deref() == Some("JWM Files · 选择多个文件复制"))
            .unwrap();
        until(|| picker.is_mapped(), "native multi-file copy picker");
        let pick_widget = |name: &str| {
            descendants(picker.upcast_ref())
                .into_iter()
                .find(|widget| widget.widget_name().as_str() == name)
                .unwrap()
        };
        let pick_list = pick_widget("jwm-files-batch-selection")
            .downcast::<gtk::ListView>()
            .unwrap();
        let multi = pick_list
            .model()
            .and_downcast::<gtk::MultiSelection>()
            .unwrap();
        let confirm = pick_widget("jwm-files-batch-confirm")
            .downcast::<gtk::Button>()
            .unwrap();
        assert!(!confirm.is_sensitive());
        let distinct_labels = || {
            let labels = descendants(pick_list.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
                .map(|label| label.text())
                .collect::<Vec<_>>();
            labels.iter().any(|label| label.as_str() == "z-raw%\\x80")
                && labels.iter().any(|label| label.as_str() == "z-raw%\\x81")
        };
        until(distinct_labels, "distinct rendered raw filename labels");
        assert!(multi.select_item(0, true));
        assert!(!confirm.is_sensitive());
        assert!(multi.select_item(1, true));
        assert!(multi.select_item(2, false));
        assert!(multi.select_item(3, false));
        assert!(confirm.is_sensitive());
        confirm.emit_clicked();
        until(|| !picker.is_mapped(), "multi-file selection accepted");
        assert!(system_transfer::has_files(&display.clipboard()));
        navigate(&batch_target);
        at(&batch_target, "b-clash.txt");
        action("win.paste-file");
        until(
            || copy_noticed("已复制 2，同名跳过 1，已取消 0，失败 0，未开始 0"),
            "per-file result summary",
        );
        assert_eq!(fs::read(batch_target.join("a-合同.txt")).unwrap(), b"first");
        assert_eq!(
            fs::read(batch_target.join("b-clash.txt")).unwrap(),
            b"original"
        );
        assert_eq!(fs::read(batch_target.join(raw_batch)).unwrap(), b"raw");
        assert!(!batch_target.join(alternate_raw).exists());
        assert_eq!(
            fs::read(batch_source.join(alternate_raw)).unwrap(),
            b"alternate"
        );
        assert_eq!(fs::read(batch_source.join("a-合同.txt")).unwrap(), b"first");
        assert_eq!(
            fs::read(batch_source.join("b-clash.txt")).unwrap(),
            b"source"
        );
        assert_eq!(fs::read(batch_source.join(raw_batch)).unwrap(), b"raw");
        action("win.batch-copy-result");
        let report = app
            .windows()
            .into_iter()
            .find(|w| w.title().as_deref() == Some(batch_copy_result::TITLE))
            .unwrap();
        until(|| report.is_mapped(), "native per-file copy results");
        let details = descendants(report.upcast_ref())
            .into_iter()
            .find(|widget| widget.widget_name().as_str() == "jwm-files-batch-report")
            .and_downcast::<gtk::TextView>()
            .unwrap();
        assert!(!details.is_editable());
        let detail_buffer = details.buffer();
        let detail_text =
            detail_buffer.text(&detail_buffer.start_iter(), &detail_buffer.end_iter(), true);
        assert!(detail_text.contains("a-合同.txt：已复制"));
        assert!(detail_text.contains("b-clash.txt：目标同名，未覆盖"));
        assert!(detail_text.contains("z-raw%\\x80：已复制"));
        let second_target = root.join("batch-target-two");
        fs::create_dir(&second_target).unwrap();
        fs::write(second_target.join("a-合同.txt"), b"second original").unwrap();
        navigate(&second_target);
        at(&second_target, "a-合同.txt");
        assert!(report.is_mapped());
        action("win.paste-file");
        until(
            || {
                copy_noticed("已复制 2，同名跳过 1，已取消 0，失败 0，未开始 0")
                    && second_target.join(raw_batch).exists()
            },
            "second batch completed while first report remains open",
        );
        action("win.batch-copy-result");
        let latest = app
            .windows()
            .into_iter()
            .find(|w| w.is_visible() && w.title().as_deref() == Some(batch_copy_result::TITLE))
            .unwrap();
        until(
            || latest.is_mapped() && !report.is_mapped(),
            "latest batch report replaced the old panel",
        );
        let target_label = descendants(latest.upcast_ref())
            .into_iter()
            .find(|w| w.widget_name().as_str() == "jwm-files-batch-target")
            .and_downcast::<gtk::Label>()
            .unwrap();
        assert!(target_label.text().ends_with("/batch-target-two"));
        let details = descendants(latest.upcast_ref())
            .into_iter()
            .find(|w| w.widget_name().as_str() == "jwm-files-batch-report")
            .and_downcast::<gtk::TextView>()
            .unwrap()
            .buffer();
        let body = details.text(&details.start_iter(), &details.end_iter(), true);
        assert!(body.contains("a-合同.txt：目标同名，未覆盖"));
        assert!(body.contains("b-clash.txt：已复制"));
        assert!(!second_target.join(alternate_raw).exists());
        latest.close();
        println!(
            "GTK4 Wayland batch copy: native picker, exact path bytes, conflict kept, per-file result"
        );

        let tree_source = root.join("recursive-source");
        let tree_target = root.join("recursive-target");
        let picked = tree_source.join("目录副本");
        let nested = picked.join("sub");
        fs::create_dir_all(nested.join("empty")).unwrap();
        fs::create_dir(&tree_target).unwrap();
        fs::write(tree_target.join("keep.txt"), b"another file").unwrap();
        let raw_leaf = std::ffi::OsStr::from_bytes(b".raw%\x80");
        fs::write(nested.join(raw_leaf), b"tree file").unwrap();
        display.clipboard().set_text("folder-copy-clipboard-guard");
        navigate(&tree_source);
        at(&tree_source, "▸ 目录副本");
        source_selection.set_selected(0);
        action("win.copy-file");
        assert!(copy_noticed("已选定复制文件夹："));
        navigate(&nested);
        at(&nested, "▸ empty");
        action("win.paste-file");
        until(
            || copy_noticed("不能将文件夹复制到自身或子目录。"),
            "tree copy rejected its own descendant target",
        );
        assert!(!nested.join("目录副本").exists());
        let shared_target = root.join("recursive-shared");
        fs::create_dir(&shared_target).unwrap();
        fs::set_permissions(
            &shared_target,
            <fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o775),
        )
        .unwrap();
        fs::write(shared_target.join("unchanged.txt"), b"leave this").unwrap();
        navigate(&shared_target);
        at(&shared_target, "unchanged.txt");
        action("win.paste-file");
        let shared_copy = shared_target.join("目录副本/sub");
        until(
            || {
                shared_copy.join("empty").is_dir()
                    && copy_noticed("已复制文件夹：1 个文件，3 个目录。")
            },
            "native folder copy published in the owner-controlled group-writable target",
        );
        assert_eq!(fs::read(shared_copy.join(raw_leaf)).unwrap(), b"tree file");
        assert_eq!(fs::read(nested.join(raw_leaf)).unwrap(), b"tree file");
        assert_eq!(fs::read_dir(&shared_target).unwrap().count(), 2);
        assert_eq!(
            fs::read(shared_target.join("unchanged.txt")).unwrap(),
            b"leave this"
        );
        at(&shared_target, "▸ 目录副本");
        fs::write(shared_copy.join(raw_leaf), b"keep the group target").unwrap();
        action("win.paste-file");
        until(
            || copy_noticed("目标已有同名项目，未覆盖。"),
            "native folder copy did not overwrite a group-writable target",
        );
        assert_eq!(
            fs::read(shared_copy.join(raw_leaf)).unwrap(),
            b"keep the group target"
        );
        assert_eq!(fs::read_dir(&shared_target).unwrap().count(), 2);

        let unsafe_target = root.join("recursive-world-writable");
        fs::create_dir(&unsafe_target).unwrap();
        fs::set_permissions(
            &unsafe_target,
            <fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o777),
        )
        .unwrap();
        fs::write(unsafe_target.join("unchanged.txt"), b"do not touch").unwrap();
        navigate(&unsafe_target);
        at(&unsafe_target, "unchanged.txt");
        action("win.paste-file");
        until(
            || copy_noticed("请选择可安全暂存的目标："),
            "native folder copy explained the non-sticky world-writable target refusal",
        );
        assert_eq!(fs::read_dir(&unsafe_target).unwrap().count(), 1);
        assert_eq!(
            fs::read(unsafe_target.join("unchanged.txt")).unwrap(),
            b"do not touch"
        );
        println!(
            "GTK4 Wayland folder copy: group-writable publish and no-overwrite, non-sticky world-writable refusal"
        );
        navigate(&tree_target);
        at(&tree_target, "keep.txt");
        let other_tree_target = root.join("recursive-elsewhere");
        fs::create_dir(&other_tree_target).unwrap();
        fs::write(other_tree_target.join("not-target.txt"), b"stay here").unwrap();
        let transfer_bar = || {
            descendants(window.upcast_ref())
                .into_iter()
                .find_map(|widget| {
                    let bar = widget.downcast::<gtk::ProgressBar>().ok()?;
                    (bar.widget_name() == "jwm-files-transfer-progress" && bar.is_mapped())
                        .then_some(bar)
                })
        };
        let pause = copy_ui::TREE_COPY_TEST_GATE.lock().unwrap();
        action("win.paste-file");
        until(
            || transfer_bar().is_some_and(|bar| bar.text().as_deref() == Some("正在准备…")),
            "transfer progress appears while the worker is waiting",
        );
        navigate(&other_tree_target);
        at(&other_tree_target, "not-target.txt");
        assert!(transfer_bar().is_some());
        assert!(!tree_target.join("目录副本").exists());
        drop(pause);
        let shown_target = trash_ui::display_path(tree_target.as_os_str());
        let expected_target = format!("目标：{shown_target}");
        until(
            || {
                transfer_bar().is_none()
                    && status_matches(&|text| {
                        text.starts_with("已复制文件夹：1 个文件，3 个目录。")
                            && text.ends_with(&expected_target)
                    })
            },
            "native folder copy showed the held target after navigating away",
        );
        assert!(!other_tree_target.join("目录副本").exists());
        let copied = tree_target.join("目录副本/sub");
        assert_eq!(fs::read(copied.join(raw_leaf)).unwrap(), b"tree file");
        assert!(copied.join("empty").is_dir());
        assert_eq!(fs::read(nested.join(raw_leaf)).unwrap(), b"tree file");
        navigate(&tree_target);
        at(&tree_target, "▸ 目录副本");
        fs::write(copied.join(raw_leaf), b"keep my target").unwrap();
        action("win.paste-file");
        until(
            || copy_noticed("目标已有同名项目，未覆盖。"),
            "native folder copy did not overwrite",
        );
        assert_eq!(fs::read(copied.join(raw_leaf)).unwrap(), b"keep my target");
        assert_eq!(fs::read(nested.join(raw_leaf)).unwrap(), b"tree file");
        assert!(system_transfer::has_files(&display.clipboard()));
        assert_eq!(fs::read_dir(&tree_target).unwrap().count(), 2);
        println!(
            "GTK4 Wayland folder copy: raw leaf and empty directory, descendant and conflict refused"
        );

        use std::os::unix::fs::MetadataExt;
        let move_source = root.join("move-source");
        let move_target = root.join("move-target");
        let move_other = root.join("move-elsewhere");
        for dir in [&move_source, &move_target, &move_other] {
            fs::create_dir(dir).unwrap();
            fs::write(dir.join("a-guard.txt"), b"guard").unwrap();
        }
        let raw_move = std::ffi::OsStr::from_bytes(b"z-move%\x81");
        let origin = move_source.join(raw_move);
        let destination = move_target.join(raw_move);
        fs::write(&origin, b"exact moved data").unwrap();
        fs::write(&destination, b"keep existing").unwrap();
        let observed = fs::metadata(&origin).unwrap();
        let cut = || {
            navigate(&move_source);
            at(&move_source, "a-guard.txt");
            until(
                || source_selection.model().unwrap().n_items() == 2,
                "move source listing",
            );
            source_selection.set_selected(1);
            action("win.cut-file");
            assert!(copy_noticed("粘贴后才会移动"));
            assert_eq!(fs::metadata(&origin).unwrap().ino(), observed.ino());
        };

        display.clipboard().set_text("cut-clipboard-guard");
        let controllers = window.observe_controllers();
        let file_keys = (0..controllers.n_items())
            .filter_map(|index| {
                controllers
                    .item(index)
                    .and_downcast::<gtk::EventControllerKey>()
            })
            .find(|keys| {
                keys.property::<Option<glib::GString>>("name").as_deref()
                    == Some("jwm-files-file-shortcuts")
            })
            .unwrap();
        let file_key = |key: gtk::gdk::Key| {
            use glib::translate::IntoGlib;
            file_keys.emit_by_name::<bool>(
                "key-pressed",
                &[
                    &key.into_glib(),
                    &0u32,
                    &gtk::gdk::ModifierType::CONTROL_MASK,
                ],
            )
        };
        navigate(&move_source);
        at(&move_source, "a-guard.txt");
        source_selection.set_selected(1);
        mounts.set_focusable(true);
        assert!(mounts.grab_focus());
        assert!(!file_key(gtk::gdk::Key::x));
        assert!(!copy_noticed("粘贴后才会移动"));
        assert!(source_list.grab_focus());
        assert!(file_key(gtk::gdk::Key::x));
        assert!(copy_noticed("粘贴后才会移动"));
        assert!(origin.exists());
        navigate(&move_target);
        at(&move_target, "a-guard.txt");
        assert!(mounts.grab_focus());
        assert!(!file_key(gtk::gdk::Key::v));
        assert_eq!(fs::read(&origin).unwrap(), b"exact moved data");
        assert_eq!(fs::read(&destination).unwrap(), b"keep existing");
        assert!(source_list.grab_focus());
        action("win.paste-with-record");
        assert!(copy_noticed("不会执行剪切"));
        assert_eq!(fs::read(&origin).unwrap(), b"exact moved data");
        assert!(file_key(gtk::gdk::Key::v));
        until(
            || copy_noticed("未覆盖，源文件未移动"),
            "native move conflict",
        );
        println!("GTK4 Wayland cut focus: a focused sidebar could neither arm nor consume a cut");
        assert_eq!(fs::read(&origin).unwrap(), b"exact moved data");
        assert_eq!(fs::read(&destination).unwrap(), b"keep existing");
        fs::remove_file(&destination).unwrap();

        cut();
        navigate(&move_target);
        at(&move_target, "a-guard.txt");
        let pause = copy_ui::MOVE_TEST_GATE.lock().unwrap();
        action("win.paste-file");
        until(
            || transfer_bar().is_some(),
            "move exposes its progress controls",
        );
        let button = descendants(window.upcast_ref())
            .into_iter()
            .find_map(|widget| {
                let button = widget.downcast::<gtk::Button>().ok()?;
                (button.widget_name() == "jwm-files-transfer-cancel").then_some(button)
            })
            .unwrap();
        assert!(button.is_mapped() && button.is_sensitive());
        button.emit_clicked();
        until(
            || {
                !button.is_sensitive()
                    && transfer_bar().is_some_and(|bar| bar.text().as_deref() == Some("正在取消…"))
            },
            "visible cancel control updates while the worker remains active",
        );
        drop(pause);
        until(
            || transfer_bar().is_none() && copy_noticed("已取消，源文件未移动"),
            "native pre-rename cancellation",
        );
        assert_eq!(fs::read(&origin).unwrap(), b"exact moved data");
        assert!(!destination.exists());
        println!(
            "GTK4 Wayland transfer progress: visible across navigation and cancellable before publication"
        );

        cut();
        navigate(&move_target);
        at(&move_target, "a-guard.txt");
        let pause = copy_ui::MOVE_TEST_GATE.lock().unwrap();
        action("win.paste-file");
        navigate(&move_other);
        at(&move_other, "a-guard.txt");
        assert!(origin.exists());
        assert!(!destination.exists());
        drop(pause);
        let held_target = trash_ui::display_path(destination.as_os_str());
        until(
            || status_matches(&|text| text.starts_with("已移动：") && text.ends_with(&held_target)),
            "native move completion named the held destination",
        );
        assert!(!origin.exists());
        assert!(!move_other.join(raw_move).exists());
        let published = fs::metadata(&destination).unwrap();
        assert_eq!(
            (published.dev(), published.ino()),
            (observed.dev(), observed.ino())
        );
        assert_eq!(fs::read(&destination).unwrap(), b"exact moved data");
        action("win.paste-file");
        assert!(copy_noticed("请先复制或剪切"));
        assert!(!move_other.join(raw_move).exists());
        assert!(!system_transfer::has_files(&display.clipboard()));
        println!(
            "GTK4 Wayland cut and paste: native identity retained, no overwrite, cancel, no replay"
        );

        let from_folder = root.join("folder-move-source");
        let to_folder = root.join("folder-move-target");
        let away_folder = root.join("folder-move-elsewhere");
        for dir in [&from_folder, &to_folder, &away_folder] {
            fs::create_dir(dir).unwrap();
        }
        let folder = from_folder.join("目录移动");
        let moved = to_folder.join("目录移动");
        let raw = std::ffi::OsStr::from_bytes(b".folder-move-raw%\x80");
        fs::create_dir_all(folder.join("empty")).unwrap();
        fs::write(folder.join(raw), b"folder inode and bytes").unwrap();
        fs::create_dir(&moved).unwrap();
        fs::write(moved.join("sentinel"), b"unchanged target").unwrap();
        fs::write(to_folder.join("a-keep.txt"), b"settled destination").unwrap();
        fs::write(away_folder.join("a-away.txt"), b"other destination").unwrap();
        let expected = fs::metadata(&folder).unwrap();
        display
            .clipboard()
            .set_text("folder-move-text-clipboard-guard");
        let cut_folder = || {
            navigate(&from_folder);
            at(&from_folder, "▸ 目录移动");
            source_selection.set_selected(0);
            action("win.cut-file");
            assert!(copy_noticed("粘贴后才会移动"));
            assert_eq!(fs::metadata(&folder).unwrap().ino(), expected.ino());
        };

        cut_folder();
        navigate(&folder);
        at(&folder, "▸ empty");
        action("win.paste-file");
        until(
            || copy_noticed("不能将文件夹移动到自身或子目录。"),
            "folder cut refused destination inside source",
        );
        assert!(!folder.join("目录移动").exists());
        cut_folder();
        navigate(&to_folder);
        at(&to_folder, "▸ 目录移动");
        action("win.paste-file");
        until(
            || copy_noticed("未覆盖，源文件夹未移动。"),
            "folder cut reported the conflict without replacing it",
        );
        assert_eq!(
            fs::read(moved.join("sentinel")).unwrap(),
            b"unchanged target"
        );
        fs::remove_file(moved.join("sentinel")).unwrap();
        fs::remove_dir(&moved).unwrap();

        cut_folder();
        navigate(&to_folder);
        at(&to_folder, "a-keep.txt");
        let pause = copy_ui::MOVE_TEST_GATE.lock().unwrap();
        action("win.paste-file");
        navigate(&away_folder);
        at(&away_folder, "a-away.txt");
        assert!(folder.exists());
        assert!(!moved.exists());
        drop(pause);
        let shown_moved = trash_ui::display_path(moved.as_os_str());
        until(
            || status_matches(&|text| text.starts_with("已移动：") && text.ends_with(&shown_moved)),
            "folder cut receipt names the captured destination",
        );
        let found = fs::metadata(&moved).unwrap();
        assert_eq!((found.dev(), found.ino()), (expected.dev(), expected.ino()));
        assert_eq!(
            fs::read(moved.join(raw)).unwrap(),
            b"folder inode and bytes"
        );
        assert!(moved.join("empty").is_dir());
        assert!(!folder.exists());
        assert!(!away_folder.join("目录移动").exists());
        action("win.paste-file");
        assert!(copy_noticed("请先复制或剪切"));
        assert!(!system_transfer::has_files(&display.clipboard()));
        println!(
            "GTK4 Wayland folder cut: descendant and conflict refused, held destination got the exact folder once"
        );

        let mixed_source = root.join("mixed-source");
        let mixed_copy = root.join("mixed-copy");
        let mixed_move = root.join("mixed-move");
        for directory in [&mixed_source, &mixed_copy, &mixed_move] {
            fs::create_dir(directory).unwrap();
        }
        fs::create_dir(mixed_source.join("folder")).unwrap();
        fs::write(mixed_source.join("folder/payload"), b"nested").unwrap();
        fs::write(mixed_source.join("file.txt"), b"file").unwrap();
        std::os::unix::fs::symlink("folder/payload", mixed_source.join("link")).unwrap();
        fs::write(mixed_copy.join("guard"), b"keep").unwrap();
        fs::write(mixed_move.join("file.txt"), b"keep conflict").unwrap();
        navigate(&mixed_source);
        at(&mixed_source, "▸ folder");
        assert!(source_list.grab_focus());
        assert!(source_selection.select_item(0, true));
        assert!(source_selection.select_range(1, 2, false));
        assert_eq!(source_selection.selection().size(), 3);
        assert!(file_key(gtk::gdk::Key::c));
        assert!(system_transfer::owns(&display.clipboard()));
        navigate(&mixed_copy);
        at(&mixed_copy, "guard");
        assert!(source_list.grab_focus());
        assert!(file_key(gtk::gdk::Key::v));
        until(
            || copy_noticed("批量复制：已复制 3"),
            "main selection copied three different kinds",
        );
        assert_eq!(fs::read(mixed_copy.join("file.txt")).unwrap(), b"file");
        assert_eq!(
            fs::read(mixed_copy.join("folder/payload")).unwrap(),
            b"nested"
        );
        assert_eq!(
            fs::read_link(mixed_copy.join("link")).unwrap(),
            Path::new("folder/payload")
        );

        navigate(&mixed_source);
        at(&mixed_source, "▸ folder");
        assert!(source_list.grab_focus());
        assert!(source_selection.select_all());
        assert!(file_key(gtk::gdk::Key::x));
        navigate(&mixed_move);
        at(&mixed_move, "file.txt");
        assert!(source_list.grab_focus());
        assert!(file_key(gtk::gdk::Key::v));
        until(
            || copy_noticed("批量移动：已移动 2，同名跳过 1"),
            "mixed cut consumed once",
        );
        assert!(!mixed_source.join("folder").exists());
        assert!(fs::symlink_metadata(mixed_source.join("link")).is_err());
        assert_eq!(fs::read(mixed_source.join("file.txt")).unwrap(), b"file");
        assert_eq!(
            fs::read(mixed_move.join("file.txt")).unwrap(),
            b"keep conflict"
        );

        at(&mixed_move, "▸ folder");
        assert!(source_list.grab_focus());
        assert!(source_selection.select_all());
        let before_trash = ["folder", "file.txt", "link"].map(|name| {
            let info = fs::symlink_metadata(mixed_move.join(name)).unwrap();
            (name, info.dev(), info.ino())
        });
        {
            use glib::translate::IntoGlib;
            assert!(file_keys.emit_by_name::<bool>(
                "key-pressed",
                &[
                    &gtk::gdk::Key::Delete.into_glib(),
                    &0u32,
                    &gtk::gdk::ModifierType::empty()
                ],
            ));
        }
        let trash_dialog = gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|window| window.downcast::<gtk::Dialog>().ok())
            .find(|dialog| dialog.title().as_deref() == Some(trash_move_ui::TITLE))
            .unwrap();
        trash_dialog.response(gtk::ResponseType::Accept);
        until(
            || copy_noticed("批量移到回收站：已移到回收站 3"),
            "Delete moved exact selected items to Trash",
        );
        assert_eq!(fs::read_dir(&mixed_move).unwrap().count(), 0);
        let trash =
            jwm_file_core::list_home_trash(&glib::user_data_dir(), &Default::default()).unwrap();
        for name in ["folder", "file.txt", "link"] {
            assert!(trash.entries.iter().any(|entry| {
                entry
                    .info
                    .as_ref()
                    .is_some_and(|info| info.original == mixed_move.join(name))
            }));
        }
        println!("GTK4 Wayland multi-selection: copied, cut and trashed the exact mixed selection");
        action("win.undo-trash");
        until(
            || copy_noticed("批量恢复原件：已恢复原件 3"),
            "undo restored the whole mixed Trash selection",
        );
        for (name, device, inode) in before_trash {
            let info = fs::symlink_metadata(mixed_move.join(name)).unwrap();
            assert_eq!((info.dev(), info.ino()), (device, inode));
        }
        assert_eq!(
            fs::read_link(mixed_move.join("link")).unwrap(),
            Path::new("folder/payload")
        );
        action("win.undo-trash");
        assert!(copy_noticed("当前窗口没有可撤销的回收站操作。"));
        println!("GTK4 Wayland Trash undo: exact files, folder and symlink restored once");

        let external_source = root.join("external-clipboard");
        fs::create_dir(&external_source).unwrap();
        let external_file = external_source.join(std::ffi::OsStr::from_bytes(b"external raw%\x80"));
        fs::write(&external_file, b"external contents").unwrap();
        let uri = gio::File::for_path(&external_file).uri();
        display
            .clipboard()
            .set_content(Some(&gtk::gdk::ContentProvider::new_union(&[
                gtk::gdk::ContentProvider::for_bytes(
                    "text/uri-list",
                    &glib::Bytes::from_owned(format!("{uri}\r\n").into_bytes()),
                ),
                gtk::gdk::ContentProvider::for_bytes(
                    "application/x-kde-cutselection",
                    &glib::Bytes::from_static(b"1"),
                ),
            ])))
            .unwrap();
        assert!(!system_transfer::owns(&display.clipboard()));
        navigate(&mixed_copy);
        at(&mixed_copy, "▸ folder");
        assert!(source_list.grab_focus());
        assert!(file_key(gtk::gdk::Key::v));
        let transfer_target = mixed_copy.join(external_file.file_name().unwrap());
        until(
            || copy_noticed("批量移动：已移动 1"),
            "external KDE cut arrived via clipboard MIME",
        );
        assert_eq!(fs::read(transfer_target).unwrap(), b"external contents");
        assert!(!external_file.exists());
        println!("GTK4 Wayland clipboard: external KDE cut moved the exact raw filename");

        let ordered = root.join("listing-order");
        fs::create_dir_all(ordered.join("folder")).unwrap();
        let large = ordered.join("a-large");
        let small = ordered.join("b-small");
        let raw = std::ffi::OsStr::from_bytes(b"c-native-\x80");
        for (path, bytes, age) in [
            (large.clone(), vec![b'L'; 2048], 30),
            (small.clone(), vec![b'S'; 10], 60),
            (ordered.join(raw), vec![b'R'; 512], 90),
        ] {
            fs::write(&path, bytes).unwrap();
            let modified = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + age);
            fs::File::open(path)
                .unwrap()
                .set_modified(modified)
                .unwrap();
        }
        navigate(&ordered);
        at(&ordered, "▸ folder");
        let order_names = || {
            (0..main_model.n_items())
                .map(|i| main_model.native_name_at(i).unwrap())
                .collect::<Vec<_>>()
        };
        let names =
            |second: &std::ffi::OsStr, third: &std::ffi::OsStr, fourth: &std::ffi::OsStr| {
                [std::ffi::OsStr::new("folder"), second, third, fourth]
                    .map(std::ffi::OsStr::to_os_string)
            };
        let set_order = |key: &str| {
            gtk::prelude::WidgetExt::activate_action(
                &window,
                "win.listing-order",
                Some(&key.to_variant()),
            )
            .unwrap();
        };
        let large_name = std::ffi::OsStr::new("a-large");
        let small_name = std::ffi::OsStr::new("b-small");
        assert_eq!(order_names(), names(large_name, small_name, raw));
        assert!(source_selection.select_item(1, true));
        assert!(source_selection.select_item(3, false));
        let selected_names = || {
            selection::positions(&source_selection.selection())
                .map(|position| main_model.native_name_at(position).unwrap())
                .collect::<Vec<_>>()
        };
        set_order("size-asc");
        until(
            || order_names() == names(small_name, raw, large_name),
            "smallest first",
        );
        assert_eq!(selected_names(), [raw.to_owned(), large_name.to_owned()]);
        set_order("size-desc");
        set_order("modified-desc");
        until(
            || order_names() == names(raw, small_name, large_name),
            "latest order remains current",
        );
        // Move the selected large file to the front of the files by changing its
        // contents in place. The watcher refresh must retain the same rows.
        fs::write(&large, vec![b'U'; 2048]).unwrap();
        until(
            || order_names() == names(large_name, raw, small_name),
            "sorted watch refresh",
        );
        assert_eq!(selected_names(), [large_name.to_owned(), raw.to_owned()]);
        action("win.listing-details");
        let displayed_size =
            gtk::glib::format_size_full(2048, gtk::glib::FormatSizeFlags::IEC_UNITS);
        let displayed_date = glib::DateTime::from_unix_local(1_700_000_060)
            .unwrap()
            .format("%Y-%m-%d %H:%M")
            .unwrap();
        until(
            || {
                let labels = descendants(window.upcast_ref())
                    .into_iter()
                    .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
                    .filter(|label| label.is_mapped())
                    .map(|label| label.text())
                    .collect::<Vec<_>>();
                labels.iter().any(|label| label == "修改时间")
                    && labels.iter().any(|label| label == &displayed_size)
                    && labels.iter().any(|label| label == &displayed_date)
            },
            "optional headings and file size paint in the details list",
        );
        assert_eq!(selected_names(), [large_name.to_owned(), raw.to_owned()]);
        action("win.listing-details");
        set_order("name-asc");
        until(
            || order_names() == names(large_name, small_name, raw),
            "return to the native name order",
        );
        println!(
            "GTK4 Wayland listing order: sizes and dates, rapid changes and exact selected paths after refresh"
        );

        let find_path = root.join("finder-native");
        let other_path = root.join("finder-unrelated");
        fs::create_dir(&find_path).unwrap();
        fs::create_dir(&other_path).unwrap();
        for i in 0..120 {
            fs::write(find_path.join(format!("a-{i:03}.txt")), b"decoy").unwrap();
        }
        fs::write(find_path.join("z target.txt"), b"the intended row").unwrap();
        fs::write(other_path.join("other.txt"), b"unrelated").unwrap();
        navigate(&find_path);
        at(&find_path, "a-000.txt");
        action("win.find-in-folder");
        let finder = descendants(window.upcast_ref())
            .into_iter()
            .find(|widget| widget.widget_name() == "jwm-files-folder-find-input")
            .unwrap()
            .downcast::<gtk::SearchEntry>()
            .unwrap();
        until(|| finder.is_mapped(), "native folder search field");
        let debounced = Rc::new(Cell::new(false));
        finder.connect_search_changed({
            let debounced = debounced.clone();
            move |entry| {
                if entry.text().as_str() == "TARGET" {
                    debounced.set(true);
                }
            }
        });
        finder.set_text("a-");
        finder.set_text("TARGET");
        let (release, _done) = find_in_folder::pause_next_query();
        finder.emit_activate(); // One explicit request, before debounce.
        assert_eq!(source_selection.selected(), gtk::INVALID_LIST_POSITION);
        until(|| debounced.get(), "deferred GTK search signal");
        assert_eq!(source_selection.selected(), gtk::INVALID_LIST_POSITION);
        release.send(()).unwrap();
        until(
            || source_selection.selected() == 120,
            "one early Enter selected the exact result after release",
        );
        let current_title = crate::browser_title(find_path.as_os_str());
        assert_eq!(window.title().as_deref(), Some(current_title.as_str()));
        let selected = source_selection
            .selected_item()
            .and_downcast::<glib::BoxedAnyObject>()
            .unwrap();
        let selected = selected.borrow::<row_model::RowPresentation>();
        assert_eq!(selected.name, "z target.txt");
        drop(selected);

        source_selection.set_selected(gtk::INVALID_LIST_POSITION);
        finder.set_text("a-");
        let (release, done) = find_in_folder::pause_next_query();
        finder.emit_previous_match();
        finder.set_text("no such fixture");
        release.send(()).unwrap();
        until(
            || done.try_recv().is_ok(),
            "superseded search worker completed",
        );
        until(
            || copy_noticed("0 个匹配项"),
            "new search finished without a carried-over step",
        );
        assert_eq!(source_selection.selected(), gtk::INVALID_LIST_POSITION);
        println!(
            "GTK4 Wayland find: one early Enter applied once and an edited query discarded it"
        );

        navigate(&other_path);
        at(&other_path, "other.txt");
        finder.emit_activate();
        until(
            || copy_noticed("0 个匹配项"),
            "old name-search result was not applied after navigation",
        );
        assert_eq!(source_selection.selected(), gtk::INVALID_LIST_POSITION);
        finder.emit_stop_search();
        println!("GTK4 Wayland find: exact selected row and stale snapshot rejection verified");

        let unavailable = root.join("session-original");
        let remaining = root.join("session-available");
        fs::create_dir(&unavailable).unwrap();
        fs::create_dir(&remaining).unwrap();
        fs::write(remaining.join("still-available.txt"), b"visible").unwrap();
        let encoded = saved_session::SavedTabs {
            paths: vec![remaining.clone(), unavailable.clone()],
            active: 1,
            pinned: 0,
        }
        .encode()
        .unwrap();
        fs::rename(&unavailable, root.join("session-moved")).unwrap();
        let restored_tabs = Tabs::from_saved(saved_session::SavedTabs::decode(&encoded).unwrap())
            .expect("saved tabs decode");
        let existing = app.windows();
        open_window_with_tabs(
            &app,
            restored_tabs,
            &root,
            &[],
            &copy_ui::CopyBuffer::default(),
            None,
        );
        let restored = app
            .windows()
            .into_iter()
            .find(|window| !existing.contains(window))
            .expect("new restored Files window");
        let restored_model = descendants(restored.upcast_ref())
            .into_iter()
            .find_map(|widget| {
                let list = widget.downcast::<gtk::ListView>().ok()?;
                let selection = list.model()?.downcast::<gtk::MultiSelection>().ok()?;
                selection
                    .model()?
                    .downcast::<row_model::FileRowModel>()
                    .ok()
            })
            .expect("restored file pane");
        let unavailable_title = crate::browser_title(unavailable.as_os_str());
        let remaining_title = crate::browser_title(remaining.as_os_str());
        let unavailable_view = || {
            restored.title().as_deref() == Some(unavailable_title.as_str())
                && restored_model.n_items() == 0
                && descendants(restored.upcast_ref()).iter().any(|widget| {
                    widget.downcast_ref::<gtk::Label>().is_some_and(|label| {
                        label.is_mapped() && label.text().starts_with("无法读取目录：")
                    })
                })
        };
        until(
            unavailable_view,
            "restored missing tab reports a visible error",
        );
        gtk::prelude::WidgetExt::activate_action(&restored, "win.previous-tab", None).unwrap();
        until(
            || {
                restored.title().as_deref() == Some(remaining_title.as_str())
                    && first_label(&restored_model).as_deref() == Some("still-available.txt")
            },
            "available sibling of a missing saved tab",
        );
        gtk::prelude::WidgetExt::activate_action(&restored, "win.next-tab", None).unwrap();
        until(
            unavailable_view,
            "revisited missing tab clears its sibling rows",
        );
        restored.close();
        println!("GTK4 Wayland session: missing tab remained with an error and no stale rows");
        window.close();
    }
}
