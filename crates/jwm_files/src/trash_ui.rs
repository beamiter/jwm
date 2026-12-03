use futures_channel::oneshot;
use gtk::{gio, glib, prelude::*};
use gtk4 as gtk;
use jwm_file_core::{
    Cancellation, CopyError, FileKind, HomeTrashCursor, HomeTrashEntry, HomeTrashRestoreOutcome,
    HomeTrashRestorePlan, HomeTrashSnapshot, RecoverCopyError, TrashLocation, TrashRestoredItem,
    TrashUndoReceipt, recover_trash_copy_durable_at,
};
use std::{
    cell::{Cell, RefCell},
    io::{self, ErrorKind},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    thread,
};

const TITLE: &str = "JWM Files · Home Trash";
pub(super) const VOLUME_TITLE: &str = "JWM Files · Volume Trash";
pub(super) const RESTORE_TITLE: &str = "JWM Files · Restore Original";
const RESTORE_LABEL: &str = "恢复原件";

pub(super) use jwm_file_core::display_native_name as display_path;

#[cfg(test)]
thread_local! {
    static TEST_HOLD_READ: Cell<bool> = const { Cell::new(false) };
    static TEST_READ_WAITING: Cell<bool> = const { Cell::new(false) };
    static TEST_READS_STARTED: Cell<usize> = const { Cell::new(0) };
    static TEST_REFRESHES_QUEUED: Cell<usize> = const { Cell::new(0) };
}

#[cfg(test)]
pub(super) fn test_hold_read(hold: bool) {
    TEST_HOLD_READ.set(hold);
}

#[cfg(test)]
pub(super) fn test_read_waiting() -> bool {
    TEST_READ_WAITING.get()
}

#[cfg(test)]
pub(super) fn test_reads_started() -> usize {
    TEST_READS_STARTED.get()
}

#[cfg(test)]
pub(super) fn test_refreshes_queued() -> usize {
    TEST_REFRESHES_QUEUED.get()
}

struct Rows {
    labels: Vec<String>,
    entries: Vec<Arc<HomeTrashEntry>>,
    status: String,
}

fn present_rows(snapshot: HomeTrashSnapshot, page: usize, label: &str) -> Rows {
    let missing = snapshot
        .entries
        .iter()
        .filter(|row| row.info.is_none())
        .count();
    let mut status = format!("{label} · 第 {page} 批 · {} 项", snapshot.entries.len());
    if page > 1 || snapshot.incomplete {
        status.push_str(" · 仅按本批删除时间排序");
    }
    if missing > 0 {
        status.push_str(&format!(" · {missing} 项原路径未知"));
    }
    if snapshot.unreadable_entries > 0 {
        status.push_str(&format!(" · {} 项读取失败", snapshot.unreadable_entries));
    }
    if snapshot.incomplete {
        status.push_str(" · 还有未读取的项目");
    }
    let labels = snapshot
        .entries
        .iter()
        .map(|row| {
            let storage = display_path(&row.name);
            let kind = match row.kind {
                FileKind::Directory => "文件夹",
                FileKind::Regular => "文件",
                FileKind::Symlink => "符号链接",
                FileKind::Other => "其他",
            };
            if let Some(info) = &row.info {
                let original = display_path(info.original.as_os_str());
                format!("{} · {original} · {kind} · {storage}", info.deletion_date)
            } else {
                format!("原路径未知 · {kind} · {storage}")
            }
        })
        .collect();
    Rows {
        labels,
        entries: snapshot.entries.into_iter().map(Arc::new).collect(),
        status,
    }
}

struct View {
    rows: glib::WeakRef<gtk::StringList>,
    selection: glib::WeakRef<gtk::SingleSelection>,
    recover: glib::WeakRef<gtk::Button>,
    restore: glib::WeakRef<gtk::Button>,
    next: glib::WeakRef<gtk::Button>,
    cursor: RefCell<Option<HomeTrashCursor>>,
    page: Cell<usize>,
    status: glib::WeakRef<gtk::Label>,
    entries: RefCell<Vec<Arc<HomeTrashEntry>>>,
    confirming: Cell<bool>,
    needs_refresh: Cell<bool>,
    reading: Cell<bool>,
    refresh_queued: Cell<bool>,
    running: RefCell<Option<Cancellation>>,
    busy: Rc<Cell<bool>>,
    source: TrashSource,
    operations: Arc<crate::copy_operations::Client>,
    location: RefCell<Option<TrashLocation>>,
    storage: glib::WeakRef<gtk::DropDown>,
}

thread_local! {
    static DEVICE_VIEWS: RefCell<Vec<(glib::WeakRef<gtk::Window>, std::rc::Weak<View>)>> =
        const { RefCell::new(Vec::new()) };
    static DEVICE_LOOKUPS: Cell<usize> = const { Cell::new(0) };
}

pub(super) fn device_paths() -> Vec<PathBuf> {
    DEVICE_VIEWS.with_borrow(|views| {
        views
            .iter()
            .filter_map(|(_, view)| view.upgrade())
            .map(|view| view.storage_path())
            .collect()
    })
}

pub(super) fn device_preflight() -> Result<(), String> {
    let busy = DEVICE_LOOKUPS.get() != 0
        || DEVICE_VIEWS.with_borrow(|views| {
            views
                .iter()
                .filter_map(|(_, view)| view.upgrade())
                .any(|view| view.busy.get() || view.confirming.get())
        });
    if busy {
        return Err("请等回收站操作完成并关闭确认对话框后再试。".into());
    }
    Ok(())
}

pub(super) fn release_on_mount(under: &dyn Fn(&Path) -> bool) {
    let panels = DEVICE_VIEWS.with_borrow(|views| {
        views
            .iter()
            .filter_map(|(window, view)| Some((window.clone(), view.upgrade()?)))
            .filter(|(_, view)| under(&view.storage_path()))
            .collect::<Vec<_>>()
    });
    for (window, view) in panels {
        view.cursor.take();
        if let Some(window) = window.upgrade() {
            window.close();
        }
    }
}

#[derive(Clone)]
enum TrashSource {
    Home(PathBuf),
    Selected(TrashLocation),
}

impl TrashSource {
    fn resolve(&self, cancel: &Cancellation) -> std::io::Result<TrashLocation> {
        match self {
            Self::Home(data_home) => {
                cancel.check().map_err(|_| ErrorKind::Interrupted)?;
                TrashLocation::home(data_home)
            }
            Self::Selected(location) => {
                location.revalidate(cancel)?;
                Ok(location.clone())
            }
        }
    }

    fn label(location: &TrashLocation) -> &'static str {
        if location.is_home() {
            "主目录回收站"
        } else {
            "当前卷回收站"
        }
    }
}

impl View {
    fn storage_path(&self) -> PathBuf {
        if let Some(location) = self.location.borrow().as_ref() {
            return location.root().to_path_buf();
        }
        match &self.source {
            TrashSource::Home(data_home) => data_home.clone(),
            TrashSource::Selected(location) => location.root().to_path_buf(),
        }
    }

    fn selected(&self) -> Option<Arc<HomeTrashEntry>> {
        if self.needs_refresh.get() {
            return None;
        }
        let current = self.selection.upgrade()?.selected() as usize;
        self.entries
            .borrow()
            .get(current)
            .filter(|entry| entry.kind != FileKind::Other && entry.info.is_some())
            .cloned()
    }

    fn update_controls(&self) {
        let available = !self.busy.get() && !self.confirming.get();
        if let Some(storage) = self.storage.upgrade() {
            storage.set_sensitive(available);
        }
        if let Some(button) = self.recover.upgrade() {
            button.set_sensitive(
                available
                    && self
                        .selected()
                        .is_some_and(|entry| entry.kind == FileKind::Regular),
            );
        }
        if let Some(button) = self.restore.upgrade() {
            button.set_sensitive(available && self.selected().is_some());
        }
        if let Some(button) = self.next.upgrade() {
            button.set_sensitive(available && self.cursor.borrow().is_some());
        }
    }

    fn confirm_recover(self: &Rc<Self>, panel: &gtk::Window) {
        if self.busy.get() || self.confirming.get() {
            return;
        }
        let Some(entry) = self.selected() else {
            return;
        };
        if entry.kind != FileKind::Regular {
            return;
        }
        let Some(info) = &entry.info else {
            return;
        };
        let original = display_path(info.original.as_os_str());
        let slot = display_path(&entry.name);
        self.confirming.set(true);
        self.update_controls();
        let dialog = gtk::Dialog::builder()
            .title("JWM Files · Recover Copy")
            .transient_for(panel)
            .modal(true)
            .destroy_with_parent(true)
            .build();
        let cancel = dialog.add_button("取消", gtk::ResponseType::Cancel);
        dialog.add_button("恢复副本", gtk::ResponseType::Accept);
        dialog.set_default_response(gtk::ResponseType::Cancel);
        let label = gtk::Label::new(Some(&format!(
            "项目：{slot}\n恢复位置：{original}\n保留回收站原件，且不会覆盖现有文件。"
        )));
        label.set_margin_start(12);
        label.set_margin_end(12);
        label.set_margin_top(12);
        label.set_margin_bottom(12);
        label.set_wrap(true);
        label.set_selectable(true);
        dialog.content_area().append(&label);
        let released = Rc::new(Cell::new(false));
        dialog.connect_destroy({
            let (view, released) = (self.clone(), released.clone());
            move |_| {
                if !released.replace(true) {
                    view.confirming.set(false);
                    view.update_controls();
                }
            }
        });
        dialog.connect_response({
            let (view, panel) = (self.clone(), panel.downgrade());
            move |dialog, response| {
                if released.replace(true) {
                    return;
                }
                view.confirming.set(false);
                dialog.destroy();
                if response == gtk::ResponseType::Accept
                    && panel.upgrade().is_some_and(|panel| panel.is_visible())
                    && view
                        .selected()
                        .is_some_and(|current| Arc::ptr_eq(&entry, &current))
                {
                    view.recover_copy(entry.clone());
                }
                view.update_controls();
            }
        });
        dialog.present();
        cancel.grab_focus();
    }

    fn recover_copy(self: &Rc<Self>, entry: Arc<HomeTrashEntry>) {
        if self.busy.get() {
            return;
        }
        let Some(status) = self.status.upgrade() else {
            return;
        };
        let Some(location) = self.location.borrow().clone() else {
            return;
        };
        let cancel = Cancellation::default();
        let worker_cancel = cancel.clone();
        let operations = self.operations.clone();
        let (send, receive) = oneshot::channel();
        if let Err(error) = thread::Builder::new()
            .name("jwm-files-trash-recover".into())
            .spawn(move || {
                let _ = send.send(recover_recorded(
                    &operations,
                    &location,
                    &entry,
                    &worker_cancel,
                ));
            })
        {
            status.set_text(&format!("无法启动恢复副本：{error}"));
            return;
        }
        self.busy.set(true);
        self.running.replace(Some(cancel));
        self.update_controls();
        status.set_text("正在恢复副本…");
        let view = self.clone();
        glib::MainContext::default().spawn_local(async move {
            let result = receive.await;
            view.busy.set(false);
            if view
                .running
                .take()
                .is_none_or(|cancel| cancel.check().is_err())
            {
                return;
            }
            view.update_controls();
            let Some(status) = view.status.upgrade() else {
                return;
            };
            let (result, warning) = match result {
                Ok(Ok((result, warning))) => (Ok(result), warning),
                Ok(Err(error)) => {
                    status.set_text(&format!("未能恢复副本：{error}"));
                    return;
                }
                Err(error) => (Err(error), None),
            };
            let text = match result {
                Ok(Ok(receipt))
                    if matches!(
                        receipt.evidence,
                        jwm_file_core::DurableCopyEvidence::Synced(_)
                    ) =>
                {
                    "已恢复副本，回收站原件保留。".to_owned()
                }
                Ok(Ok(_)) => "恢复副本已执行，输出或目录持久化待核对，请查看操作记录，勿直接重试。"
                    .to_owned(),
                Ok(Err(RecoverCopyError::Copy(CopyError::DestinationExists))) => {
                    "原位置已有同名项目，未覆盖。回收站原件保留。".to_owned()
                }
                Ok(Err(error)) => format!("未能恢复副本：{error}"),
                Err(_) => "恢复副本未返回结果；请检查目标位置。".to_owned(),
            };
            status.set_text(&warning.map_or(text.clone(), |warning| format!("{text} {warning}")));
        });
    }

    fn prepare_restore(self: &Rc<Self>, panel: &gtk::Window) {
        if self.busy.get() || self.confirming.get() {
            return;
        }
        let (Some(entry), Some(status)) = (self.selected(), self.status.upgrade()) else {
            return;
        };
        let cancel = Cancellation::default();
        let worker_cancel = cancel.clone();
        let Some(location) = self.location.borrow().clone() else {
            return;
        };
        let worker_entry = entry.clone();
        let (send, receive) = oneshot::channel();
        if let Err(error) = thread::Builder::new()
            .name("jwm-trash-prepare-restore".into())
            .spawn(move || {
                let _ = send.send(HomeTrashRestorePlan::prepare_at(
                    &location,
                    &worker_entry,
                    &worker_cancel,
                ));
            })
        {
            status.set_text(&format!("无法核对恢复位置：{error}"));
            return;
        }
        self.busy.set(true);
        self.running.replace(Some(cancel));
        self.update_controls();
        status.set_text("正在核对回收站原件和原位置…");
        let (view, panel) = (self.clone(), panel.downgrade());
        glib::MainContext::default().spawn_local(async move {
            let result = receive.await;
            view.busy.set(false);
            let active = view
                .running
                .take()
                .is_some_and(|cancel| cancel.check().is_ok());
            view.update_controls();
            let Some(panel) = panel.upgrade().filter(|panel| panel.is_visible()) else {
                return;
            };
            let Some(status) = view.status.upgrade() else {
                return;
            };
            if !active {
                return;
            }
            if !view.selected().is_some_and(|row| Arc::ptr_eq(&row, &entry)) {
                status.set_text("选择已变化，未恢复。");
                return;
            }
            match result {
                Ok(Ok(plan)) => view.confirm_restore(&panel, entry, plan),
                Ok(Err(error)) => status.set_text(&restore_refusal(&error)),
                Err(_) => status.set_text("未能核对原件，未发起恢复。"),
            }
        });
    }

    fn confirm_restore(
        self: &Rc<Self>,
        panel: &gtk::Window,
        entry: Arc<HomeTrashEntry>,
        plan: HomeTrashRestorePlan,
    ) {
        let slot = display_path(plan.storage_key());
        let original = display_path(plan.original_path().as_os_str());
        let dialog = gtk::Dialog::builder()
            .title(RESTORE_TITLE)
            .transient_for(panel)
            .modal(true)
            .destroy_with_parent(true)
            .build();
        let cancel = dialog.add_button("取消", gtk::ResponseType::Cancel);
        dialog.add_button(RESTORE_LABEL, gtk::ResponseType::Accept);
        dialog.set_default_response(gtk::ResponseType::Cancel);
        let label = gtk::Label::new(Some(&format!(
            "项目：{slot}\n原位置：{original}\n原件将移出回收站，不会覆盖现有文件。"
        )));
        label.set_margin_start(12);
        label.set_margin_end(12);
        label.set_margin_top(12);
        label.set_margin_bottom(12);
        label.set_wrap(true);
        label.set_selectable(true);
        dialog.content_area().append(&label);
        let plan = Rc::new(RefCell::new(Some(plan)));
        self.confirming.set(true);
        self.update_controls();
        dialog.connect_destroy({
            let (view, plan) = (self.clone(), plan.clone());
            move |_| {
                if plan.take().is_some() {
                    view.confirming.set(false);
                    view.update_controls();
                }
            }
        });
        dialog.connect_response({
            let (view, panel) = (self.clone(), panel.downgrade());
            move |dialog, response| {
                let Some(plan) = plan.take() else {
                    return;
                };
                view.confirming.set(false);
                dialog.destroy();
                if response == gtk::ResponseType::Accept
                    && panel.upgrade().is_some_and(|panel| panel.is_visible())
                    && view.selected().is_some_and(|row| Arc::ptr_eq(&row, &entry))
                {
                    view.restore_original(plan);
                } else if let Some(status) = view.status.upgrade() {
                    status.set_text("未恢复，回收站原件未变。");
                }
                view.update_controls();
            }
        });
        dialog.present();
        cancel.grab_focus();
    }

    fn restore_original(self: &Rc<Self>, plan: HomeTrashRestorePlan) {
        let Some(status) = self.status.upgrade() else {
            return;
        };
        if self.busy.get() {
            status.set_text("另一个操作正在进行，未恢复。");
            return;
        }
        let cancel = Cancellation::default();
        let worker_cancel = cancel.clone();
        let operations = self.operations.clone();
        let (send, receive) = oneshot::channel();
        if let Err(error) = thread::Builder::new()
            .name("jwm-trash-restore-original".into())
            .spawn(move || {
                let _ = send.send(restore_recorded(&operations, plan, &worker_cancel, &|| {
                    jwm_file_ops::CancellationOrigin::System
                }));
            })
        {
            status.set_text(&format!("未能启动恢复原件：{error}"));
            return;
        }
        self.busy.set(true);
        self.running.replace(Some(cancel));
        self.update_controls();
        status.set_text("正在恢复原件…");
        let view = self.clone();
        glib::MainContext::default().spawn_local(async move {
            let (result, warning) = match receive.await {
                Ok(Ok((result, warning))) => (Ok(result.map(|(outcome, _)| outcome)), warning),
                Ok(Err(error)) => (Ok(Err(io::Error::other(error))), None),
                Err(error) => (Err(error), None),
            };
            let _ = view.running.take();
            view.busy.set(false);
            // The old listing cannot authorize a second action after a
            // completed or uncertain native rename. Preserve the receipt.
            if !matches!(&result, Ok(Err(_))) {
                view.needs_refresh.set(true);
                let _ = view.cursor.take();
            }
            view.update_controls();
            let Some(status) = view.status.upgrade() else {
                return;
            };
            let receipt = match result {
                Ok(Ok(HomeTrashRestoreOutcome::Restored)) => {
                    "已恢复原件到原位置。刷新可查看剩余项目。".into()
                }
                Ok(Ok(HomeTrashRestoreOutcome::RestoredWithMetadataRemnant)) => {
                    "原件已回到原位置，回收站记录或目录持久化待核对。请检查，不要重复恢复。".into()
                }
                Ok(Ok(HomeTrashRestoreOutcome::RenamedUnverified)) => {
                    "文件已移出，但无法确认原位置中的文件。请检查，不要重复恢复。".into()
                }
                Ok(Err(error)) => restore_refusal(&error),
                Err(_) => "恢复结果不明，请检查原位置和回收站，不要重复恢复。".into(),
            };
            let receipt = warning.map_or(receipt.clone(), |warning| format!("{receipt} {warning}"));
            status.set_text(&receipt);
        });
    }

    fn request_refresh(self: &Rc<Self>) {
        // Only this view's read can defer its own refresh. The shared busy
        // flag also covers writes, restore preparation, and sibling views.
        if self.reading.get()
            && !self.confirming.get()
            && !crate::device_release::is_preparing(&self.storage_path())
        {
            self.refresh_queued.set(true);
            #[cfg(test)]
            TEST_REFRESHES_QUEUED.set(TEST_REFRESHES_QUEUED.get() + 1);
            if let Some(status) = self.status.upgrade() {
                status.set_text("正在读取回收站… 完成后将从第一批刷新。");
            }
            return;
        }
        self.read_page(false);
    }

    fn read_page(self: &Rc<Self>, next: bool) {
        let Some(status) = self.status.upgrade() else {
            return;
        };
        if crate::device_release::is_preparing(&self.storage_path()) {
            status.set_text(crate::device_release::PREPARING);
            return;
        }
        if self.confirming.get() {
            return;
        }
        if self.busy.get() {
            if self.running.borrow().is_none() {
                status.set_text("上一项读取正在结束，请稍后刷新。");
            }
            return;
        }
        let source = self.source.clone();
        let selected_location = self.location.borrow().clone();
        let previous = self.cursor.take();
        if next && previous.is_none() {
            return;
        }
        let page = if next {
            self.page.get().saturating_add(1)
        } else {
            1
        };
        let cancel = Cancellation::default();
        let worker_cancel = cancel.clone();
        let (send, receive) = oneshot::channel();
        if let Err(error) = thread::Builder::new()
            .name("jwm-files-trash-read".into())
            .spawn(move || {
                let result = (|| {
                    let location = match selected_location {
                        Some(location) => {
                            location.revalidate(&worker_cancel)?;
                            location
                        }
                        None => source.resolve(&worker_cancel)?,
                    };
                    let mut cursor = if next {
                        previous
                    } else {
                        HomeTrashCursor::open_at(&location, &worker_cancel)?
                    };
                    let snapshot = cursor.as_mut().map_or_else(
                        || Ok(HomeTrashSnapshot::default()),
                        |scan| scan.next_page(&worker_cancel),
                    )?;
                    if !snapshot.incomplete {
                        cursor = None;
                    }
                    let rows = present_rows(snapshot, page, TrashSource::label(&location));
                    Ok::<_, std::io::Error>((rows, cursor, location))
                })();
                let _ = send.send(result);
            })
        {
            status.set_text(&format!("无法启动回收站读取：{error}"));
            self.update_controls();
            return;
        }
        self.busy.set(true);
        self.reading.set(true);
        self.needs_refresh.set(true);
        self.running.replace(Some(cancel));
        #[cfg(test)]
        TEST_READS_STARTED.set(TEST_READS_STARTED.get() + 1);
        self.update_controls();
        status.set_text("正在读取回收站…");
        let view = self.clone();
        glib::MainContext::default().spawn_local(async move {
            let result = receive.await;
            #[cfg(test)]
            if TEST_HOLD_READ.get() {
                TEST_READ_WAITING.set(true);
                while TEST_HOLD_READ.get()
                    && view
                        .running
                        .borrow()
                        .as_ref()
                        .is_some_and(|cancel| cancel.check().is_ok())
                {
                    glib::timeout_future(std::time::Duration::from_millis(4)).await;
                }
                TEST_READ_WAITING.set(false);
            }
            view.reading.set(false);
            let refresh_again = view.refresh_queued.replace(false) && matches!(&result, Ok(Ok(_)));
            view.busy.set(false);
            let active = view
                .running
                .take()
                .is_some_and(|cancel| cancel.check().is_ok());
            if !active {
                return;
            }
            let (Some(rows), Some(status)) = (view.rows.upgrade(), view.status.upgrade()) else {
                return;
            };
            match result {
                Ok(Ok((result, cursor, location))) => {
                    view.location.replace(Some(location));
                    view.cursor.replace(cursor);
                    view.page.set(page);
                    if let Some(selection) = view.selection.upgrade() {
                        selection.set_selected(gtk::INVALID_LIST_POSITION);
                    }
                    view.entries.replace(result.entries);
                    view.needs_refresh.set(false);
                    let refs: Vec<_> = result.labels.iter().map(String::as_str).collect();
                    rows.splice(0, rows.n_items(), &refs);
                    status.set_text(&result.status);
                }
                Ok(Err(error)) => status.set_text(&format!("无法继续读取，请刷新：{error}")),
                Err(_) => status.set_text("回收站读取未返回结果。"),
            }
            if refresh_again {
                view.read_page(false);
            }
            view.update_controls();
        });
    }
}

fn recover_recorded(
    operations: &crate::copy_operations::Client,
    location: &TrashLocation,
    entry: &HomeTrashEntry,
    cancel: &Cancellation,
) -> Result<
    (
        Result<jwm_file_core::DurableCopyReceipt, RecoverCopyError>,
        Option<String>,
    ),
    String,
> {
    use jwm_file_ops::{
        Destination, FileReference, MutationEffect, MutationExecution, OperationIntent,
        OperationKind, canonical_journal_parent,
    };
    let original = &entry.info.as_ref().ok_or("原位置未知")?.original;
    let source = jwm_file_core::DirectoryHandle::open(&location.root().join("files"))
        .map_err(|error| error.to_string())?;
    let target = jwm_file_core::DirectoryHandle::open(original.parent().ok_or("原位置缺少父目录")?)
        .map_err(|error| error.to_string())?;
    let intent = OperationIntent {
        kind: OperationKind::Restore,
        sources: vec![FileReference {
            path: canonical_journal_parent(&source)
                .map_err(|error| error.to_string())?
                .join(&entry.name),
            identity: entry.file,
        }],
        destination: Some(Destination {
            directory: FileReference {
                path: canonical_journal_parent(&target).map_err(|error| error.to_string())?,
                identity: target.identity(),
            },
            name: original.file_name().map(ToOwned::to_owned),
        }),
    };
    let recorded = operations.run_mutation_with_output(intent, || {
        let value = recover_trash_copy_durable_at(
            location,
            entry,
            cancel,
            source.identity(),
            target.identity(),
        );
        let effect = match &value {
            Ok(receipt)
                if matches!(
                    receipt.evidence,
                    jwm_file_core::DurableCopyEvidence::Synced(_)
                ) =>
            {
                MutationEffect::Completed
            }
            Ok(_) => MutationEffect::NeedsReview,
            Err(RecoverCopyError::Copy(CopyError::Cancelled)) => {
                MutationEffect::Cancelled(jwm_file_ops::CancellationOrigin::System)
            }
            Err(RecoverCopyError::Io(error)) if error.kind() == ErrorKind::Interrupted => {
                MutationEffect::Cancelled(jwm_file_ops::CancellationOrigin::System)
            }
            Err(RecoverCopyError::Io(_) | RecoverCopyError::Copy(CopyError::Io(_))) => {
                MutationEffect::NeedsReview
            }
            Err(_) => MutationEffect::Unchanged,
        };
        let detail = match &value {
            Ok(receipt)
                if matches!(
                    receipt.evidence,
                    jwm_file_core::DurableCopyEvidence::Synced(_)
                ) =>
            {
                "已恢复副本，回收站原件和元数据保留，输出和目录同步已确认。".into()
            }
            Ok(_) => "恢复副本已执行，输出或目录持久化待核对。".into(),
            Err(error) => format!("恢复副本未完成：{error}"),
        };
        let output = match &value {
            Ok(receipt)
                if matches!(
                    receipt.evidence,
                    jwm_file_core::DurableCopyEvidence::Synced(_)
                ) =>
            {
                Some(jwm_file_ops::NamespaceOutput {
                    name: original
                        .file_name()
                        .expect("validated original basename")
                        .to_owned(),
                    identity: receipt.identity,
                })
            }
            _ => None,
        };
        (
            MutationExecution {
                value,
                effect,
                detail,
            },
            output,
        )
    })?;
    let warning = journal_warning(recorded.id, recorded.record_error.as_ref());
    Ok((recorded.execution.value, warning))
}

pub(super) type RestoreResult = io::Result<(HomeTrashRestoreOutcome, Option<TrashRestoredItem>)>;

pub(super) fn journal_warning(
    id: jwm_file_ops::OperationId,
    error: Option<&jwm_file_ops::Error>,
) -> Option<String> {
    error.map(|error| {
        format!(
            "操作记录 #{} 未确认写入：{error}。请核对操作结果，勿直接重试。",
            id.0
        )
    })
}

pub(super) fn restore_recorded(
    operations: &crate::copy_operations::Client,
    plan: HomeTrashRestorePlan,
    cancel: &Cancellation,
    cancellation_origin: &dyn Fn() -> jwm_file_ops::CancellationOrigin,
) -> Result<(RestoreResult, Option<String>), String> {
    use jwm_file_ops::{
        Destination, FileReference, OperationIntent, OperationKind, canonical_journal_parent,
    };
    let source_parent =
        canonical_journal_parent(plan.source_parent()).map_err(|error| error.to_string())?;
    let destination_parent =
        canonical_journal_parent(plan.destination_parent()).map_err(|error| error.to_string())?;
    let intent = OperationIntent {
        kind: OperationKind::Restore,
        sources: vec![FileReference {
            path: source_parent.join(plan.storage_key()),
            identity: plan.source_identity(),
        }],
        destination: Some(Destination {
            directory: FileReference {
                path: destination_parent,
                identity: plan.destination_parent().identity(),
            },
            name: plan.original_path().file_name().map(ToOwned::to_owned),
        }),
    };
    run_restore_recorded(
        operations,
        intent,
        || plan.restore_observed(cancel),
        cancellation_origin,
    )
}

pub(super) fn undo_recorded(
    operations: &crate::copy_operations::Client,
    receipt: &TrashUndoReceipt,
    cancel: &Cancellation,
    cancellation_origin: &dyn Fn() -> jwm_file_ops::CancellationOrigin,
) -> Result<(RestoreResult, Option<String>), String> {
    use jwm_file_ops::{Destination, FileReference, OperationIntent, OperationKind};
    let original = receipt.original_path();
    let intent = OperationIntent {
        kind: OperationKind::Restore,
        sources: vec![FileReference {
            path: receipt.storage_path(),
            identity: receipt.source_identity(),
        }],
        destination: Some(Destination {
            directory: FileReference {
                path: original.parent().ok_or("原位置缺少父目录")?.to_owned(),
                identity: receipt.original_parent_identity(),
            },
            name: original.file_name().map(ToOwned::to_owned),
        }),
    };
    run_restore_recorded(
        operations,
        intent,
        || receipt.restore_with_receipt(cancel),
        cancellation_origin,
    )
}

fn run_restore_recorded(
    operations: &crate::copy_operations::Client,
    intent: jwm_file_ops::OperationIntent,
    run: impl FnOnce() -> RestoreResult,
    cancellation_origin: &dyn Fn() -> jwm_file_ops::CancellationOrigin,
) -> Result<(RestoreResult, Option<String>), String> {
    use jwm_file_ops::{MutationEffect, MutationExecution};
    let recorded = operations.run_mutation(intent, || {
        let value = run();
        let effect = match &value {
            Ok((HomeTrashRestoreOutcome::Restored, _)) => MutationEffect::Completed,
            Ok(_) => MutationEffect::NeedsReview,
            Err(error) if error.kind() == ErrorKind::Interrupted => {
                MutationEffect::Cancelled(cancellation_origin())
            }
            Err(_) => MutationEffect::Unchanged,
        };
        let detail = match &value {
            Ok((HomeTrashRestoreOutcome::Restored, _)) => "原件已恢复，原回收站记录已移除。".into(),
            Ok((HomeTrashRestoreOutcome::RestoredWithMetadataRemnant, _)) => {
                "原件已恢复，回收站记录或目录持久化待核对。".into()
            }
            Ok((HomeTrashRestoreOutcome::RenamedUnverified, _)) => {
                "恢复已执行，原位置身份待核对。".into()
            }
            Err(error) => restore_refusal(error),
        };
        MutationExecution {
            value,
            effect,
            detail,
        }
    })?;
    let warning = journal_warning(recorded.id, recorded.record_error.as_ref());
    Ok((recorded.execution.value, warning))
}

pub(super) fn restore_refusal(error: &std::io::Error) -> String {
    match error.kind() {
        ErrorKind::AlreadyExists => "原位置已有同名项目，未覆盖。".into(),
        ErrorKind::NotFound => "原目录或回收站记录已不存在，未恢复。请检查原位置并刷新。".into(),
        ErrorKind::InvalidData => "回收站记录不能唯一确定原位置，未恢复原件。".into(),
        ErrorKind::CrossesDevices => "原位置与回收站不在同一挂载点，未恢复原件。".into(),
        ErrorKind::Interrupted => "已取消，未恢复。".into(),
        _ => format!("未能恢复原件：{error}"),
    }
}

fn show_panel(
    parent: &gtk::ApplicationWindow,
    source: TrashSource,
    title: &str,
    busy: Rc<Cell<bool>>,
    locations: Vec<TrashLocation>,
    operations: Arc<crate::copy_operations::Client>,
) -> gtk::Window {
    let window = gtk::Window::builder()
        .title(title)
        .default_width(760)
        .default_height(440)
        .transient_for(parent)
        .destroy_with_parent(true)
        .build();
    window.set_application(parent.application().as_ref());
    let layout = gtk::Box::new(gtk::Orientation::Vertical, 6);
    let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    toolbar.set_margin_start(12);
    toolbar.set_margin_end(12);
    toolbar.set_margin_top(8);
    let status = gtk::Label::new(None);
    status.set_wrap(true);
    status.set_xalign(0.0);
    status.set_hexpand(true);
    toolbar.append(&status);
    let recover = gtk::Button::with_label("恢复副本");
    recover.set_sensitive(false);
    toolbar.append(&recover);
    let restore = gtk::Button::with_label(RESTORE_LABEL);
    restore.set_tooltip_text(Some("把回收站原件移回原位置，不覆盖现有文件"));
    restore.set_sensitive(false);
    toolbar.append(&restore);
    let next = gtk::Button::with_label("下一批");
    next.set_sensitive(false);
    toolbar.append(&next);
    let refresh = gtk::Button::with_label("刷新");
    refresh.set_tooltip_text(Some("从第一批重新读取（F5）"));
    toolbar.append(&refresh);
    layout.append(&toolbar);

    let rows = gtk::StringList::new(&[]);
    let model = gtk::SingleSelection::new(Some(rows.clone()));
    model.set_autoselect(false);
    model.set_can_unselect(true);
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, object| {
        let Some(item) = object.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let label = gtk::Label::new(None);
        label.set_xalign(0.0);
        label.set_margin_start(12);
        label.set_margin_end(12);
        label.set_margin_top(5);
        label.set_margin_bottom(5);
        label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        item.set_child(Some(&label));
    });
    factory.connect_bind(|_, object| {
        let Some(item) = object.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        if let (Some(row), Some(label)) = (
            item.item().and_downcast::<gtk::StringObject>(),
            item.child().and_downcast::<gtk::Label>(),
        ) {
            let line = row.string();
            label.set_text(&line);
            label.set_tooltip_text(Some(&line));
        }
    });
    let list = gtk::ListView::new(Some(model.clone()), Some(factory));
    let scroll = gtk::ScrolledWindow::builder()
        .hexpand(true)
        .vexpand(true)
        .child(&list)
        .build();
    layout.append(&scroll);
    let storage = gtk::DropDown::from_strings(
        &locations
            .iter()
            .map(|location| display_path(location.root().as_os_str()))
            .collect::<Vec<_>>()
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
    );
    storage.set_widget_name("jwm-files-trash-storage");
    if locations.len() > 1 {
        let choices = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        choices.set_margin_start(12);
        choices.set_margin_end(12);
        choices.append(&gtk::Label::new(Some("回收站位置")));
        storage.set_hexpand(true);
        choices.append(&storage);
        layout.prepend(&choices);
    } else if let TrashSource::Selected(location) = &source {
        let path = gtk::Label::new(Some(&format!(
            "回收站位置：{}",
            display_path(location.root().as_os_str())
        )));
        path.set_widget_name("jwm-files-trash-root");
        path.set_xalign(0.0);
        path.set_selectable(true);
        path.set_wrap(true);
        path.set_margin_start(12);
        path.set_margin_end(12);
        layout.prepend(&path);
    }
    window.set_child(Some(&layout));
    let view = Rc::new(View {
        rows: rows.downgrade(),
        selection: model.downgrade(),
        recover: recover.downgrade(),
        restore: restore.downgrade(),
        next: next.downgrade(),
        cursor: RefCell::new(None),
        page: Cell::new(0),
        status: status.downgrade(),
        entries: RefCell::new(Vec::new()),
        confirming: Cell::new(false),
        needs_refresh: Cell::new(false),
        reading: Cell::new(false),
        refresh_queued: Cell::new(false),
        running: RefCell::new(None),
        busy,
        source,
        operations,
        location: RefCell::new(None),
        storage: storage.downgrade(),
    });
    DEVICE_VIEWS.with_borrow_mut(|views| {
        views.retain(|(_, view)| view.strong_count() > 0);
        views.push((window.downgrade(), Rc::downgrade(&view)));
    });
    storage.connect_selected_notify({
        let view = view.clone();
        move |selected| {
            if view.busy.get() || view.confirming.get() {
                return;
            }
            if let Some(location) = locations.get(selected.selected() as usize) {
                view.cursor.take();
                view.location.replace(Some(location.clone()));
                view.entries.borrow_mut().clear();
                view.needs_refresh.set(true);
                if let Some(rows) = view.rows.upgrade() {
                    rows.splice(0, rows.n_items(), &[]);
                }
                if let Some(selection) = view.selection.upgrade() {
                    selection.set_selected(gtk::INVALID_LIST_POSITION);
                }
                view.read_page(false);
            }
        }
    });
    model.connect_selected_notify({
        let view = view.clone();
        move |_| view.update_controls()
    });
    recover.connect_clicked({
        let (view, panel) = (view.clone(), window.downgrade());
        move |_| {
            if let Some(panel) = panel.upgrade() {
                view.confirm_recover(&panel);
            }
        }
    });
    restore.connect_clicked({
        let (view, panel) = (view.clone(), window.downgrade());
        move |_| {
            if let Some(panel) = panel.upgrade() {
                view.prepare_restore(&panel);
            }
        }
    });
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_key_pressed({
        let view = view.clone();
        move |_, key, _, modifiers| {
            if key == gtk::gdk::Key::F5
                && (modifiers & gtk::accelerator_get_default_mod_mask()).is_empty()
            {
                view.request_refresh();
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        }
    });
    window.add_controller(keys);
    refresh.connect_clicked({
        let view = view.clone();
        move |_| view.request_refresh()
    });
    next.connect_clicked({
        let view = view.clone();
        move |_| view.read_page(true)
    });
    window.connect_close_request({
        let view = view.clone();
        move |_| {
            if let Some(cancel) = view.running.borrow().as_ref() {
                cancel.cancel();
            }
            glib::Propagation::Proceed
        }
    });
    window.connect_destroy({
        let view = view.clone();
        move |_| {
            if let Some(cancel) = view.running.borrow().as_ref() {
                cancel.cancel();
            }
        }
    });
    window.present();
    view.read_page(false);
    window
}

pub(super) fn install(
    parent: &gtk::ApplicationWindow,
    operations: &Arc<crate::copy_operations::Client>,
) {
    let action = gio::SimpleAction::new("home-trash", None);
    let weak = parent.downgrade();
    let popup = glib::WeakRef::<gtk::Window>::new();
    let busy = Rc::new(Cell::new(false));
    let operations = operations.clone();
    action.connect_activate(move |_, _| {
        let Some(parent) = weak.upgrade() else {
            return;
        };
        if let Some(existing) = popup.upgrade().filter(|window| window.is_visible()) {
            existing.present();
            return;
        }
        let window = show_panel(
            &parent,
            TrashSource::Home(glib::user_data_dir()),
            TITLE,
            busy.clone(),
            Vec::new(),
            operations.clone(),
        );
        popup.set(Some(&window));
    });
    parent.add_action(&action);
}

pub(super) fn install_current_volume(
    parent: &gtk::ApplicationWindow,
    state: &crate::Shared,
    status: &gtk::Label,
) {
    let action = gio::SimpleAction::new("volume-trash", None);
    let parent_window = parent.clone();
    let parent = parent.downgrade();
    let state = Rc::downgrade(state);
    let status = status.downgrade();
    let popup = glib::WeakRef::<gtk::Window>::new();
    let pending = Rc::new(Cell::new(false));
    action.connect_activate(move |_, _| {
        let (Some(parent), Some(state), Some(status)) =
            (parent.upgrade(), state.upgrade(), status.upgrade())
        else {
            return;
        };
        if pending.get() {
            status.set_text("正在定位当前卷的回收站…");
            return;
        }
        let (directory, path) = {
            let browser = state.borrow();
            let Some(directory) = browser.parent.clone().filter(|_| browser.pending.is_none())
            else {
                status.set_text("请等当前目录加载完成后查看回收站。");
                return;
            };
            (directory, browser.path().clone())
        };
        if crate::device_release::is_preparing(&path) {
            status.set_text(crate::device_release::PREPARING);
            return;
        }
        let data_home = glib::user_data_dir();
        let cancellation = Cancellation::default();
        let worker_cancel = cancellation.clone();
        let parent_gone = parent.connect_destroy(move |_| cancellation.cancel());
        let (send, receive) = oneshot::channel();
        let worker_path = path.clone();
        let worker_directory = directory.clone();
        if let Err(error) = thread::Builder::new()
            .name("jwm-files-trash-location".into())
            .spawn(move || {
                let result: std::io::Result<Vec<TrashLocation>> = (|| {
                    let available = TrashLocation::available_for_directory(
                        &data_home,
                        &worker_path,
                        &worker_directory,
                        &worker_cancel,
                    )?;
                    if available.is_empty() {
                        Ok(vec![TrashLocation::resolve_for_directory(
                            &data_home,
                            &worker_path,
                            &worker_directory,
                            &worker_cancel,
                        )?])
                    } else {
                        Ok(available)
                    }
                })();
                let _ = send.send(result);
            })
        {
            parent.disconnect(parent_gone);
            status.set_text(&format!("无法开始定位回收站：{error}"));
            return;
        }
        pending.set(true);
        DEVICE_LOOKUPS.set(DEVICE_LOOKUPS.get() + 1);
        status.set_text("正在定位当前卷的回收站…");
        let (pending, popup) = (pending.clone(), popup.clone());
        let (parent, state, status) = (
            parent.downgrade(),
            Rc::downgrade(&state),
            status.downgrade(),
        );
        glib::MainContext::default().spawn_local(async move {
            let result = receive.await;
            pending.set(false);
            DEVICE_LOOKUPS.set(DEVICE_LOOKUPS.get() - 1);
            let Some(parent) = parent.upgrade() else {
                return;
            };
            parent.disconnect(parent_gone);
            let (Some(state), Some(status)) = (state.upgrade(), status.upgrade()) else {
                return;
            };
            let current = {
                let browser = state.borrow();
                browser.pending.is_none()
                    && browser.path() == &path
                    && browser
                        .parent
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, &directory))
            };
            if !current || !parent.is_visible() {
                return;
            }
            match result {
                Ok(Ok(locations)) => {
                    let Some(location) = locations.first().cloned() else {
                        status.set_text("当前卷没有可用的回收站位置。");
                        return;
                    };
                    if let Some(old) = popup.upgrade() {
                        old.close();
                    }
                    let window = show_panel(
                        &parent,
                        TrashSource::Selected(location),
                        VOLUME_TITLE,
                        Rc::new(Cell::new(false)),
                        locations,
                        state.borrow().copy_operations.clone(),
                    );
                    popup.set(Some(&window));
                    status.set_text("已打开当前卷的回收站。");
                }
                Ok(Err(error)) => status.set_text(&format!("无法打开当前卷回收站：{error}")),
                Err(_) => status.set_text("回收站位置读取未返回结果。"),
            }
        });
    });
    parent_window.add_action(&action);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    #[test]
    fn trash_display_distinguishes_raw_bytes_replacement_and_literal_escape() {
        let show = |bytes| display_path(OsStr::from_bytes(bytes));
        assert_eq!(show(b"test\x80"), r"test\x80");
        assert_eq!(show(b"test\x81"), r"test\x81");
        assert_eq!(show("test�".as_bytes()), "test�");
        assert_eq!(show(br"test\x80"), r"test\\x80");
        assert_eq!(show("测试\n\u{202E}txt".as_bytes()), r"测试\n\u{202e}txt");
        assert_eq!(show(b"\xf0\x9fASCII\xff"), r"\xF0\x9FASCII\xFF");
    }
}
