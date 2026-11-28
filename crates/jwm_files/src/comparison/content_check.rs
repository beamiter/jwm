//! One read-only comparison per window; stale selections never receive results.
use futures_channel::oneshot;
use gtk::prelude::*;
use gtk4 as gtk;
use gtk4::glib;
use jwm_file_core::{
    Cancellation, ContentMatch, ContentSelection, ContentVerifyError, DirectoryHandle, FileEntry,
    FileIdentity, FileKind, compare_regular_content,
};
use std::{
    cell::{Cell, RefCell},
    ffi::OsString,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

pub(super) const HINT: &str = "在两栏各选一个普通文件";
pub(super) const BUSY: &str = "正在比较文件内容…";

#[derive(Default)]
pub(super) struct Check {
    running: RefCell<Option<Cancellation>>,
    result: RefCell<Option<glib::WeakRef<gtk::Label>>>,
    pub(super) left_selection_epoch: Cell<u64>,
}

impl Check {
    pub(super) fn observe_left(&self) {
        self.left_selection_epoch
            .set(self.left_selection_epoch.get().wrapping_add(1));
        self.invalidate();
    }

    pub(super) fn invalidate(&self) {
        if let Some(cancel) = self.running.borrow().as_ref() {
            cancel.cancel();
        }
        if let Some(label) = self
            .result
            .borrow()
            .as_ref()
            .and_then(|label| label.upgrade())
        {
            label.set_text(HINT);
            label.set_tooltip_text(None);
        }
    }

    pub(super) fn attach(&self, label: &gtk::Label) {
        self.result.replace(Some(label.downgrade()));
    }

    pub(super) fn detach(&self) {
        self.invalidate();
        self.result.take();
    }

    pub(super) fn start(
        self: &Rc<Self>,
        button: &gtk::Button,
        result: &gtk::Label,
        current: impl Fn() -> Option<Pair> + 'static,
    ) {
        if self.running.borrow().is_some() {
            return;
        }
        let Some(pair) = current() else {
            result.set_tooltip_text(None);
            result.set_text(HINT);
            return;
        };
        let (tx, rx) = oneshot::channel();
        let started = pair.clone();
        let cancel = Cancellation::default();
        let background = cancel.clone();
        let spawn = std::thread::Builder::new()
            .name("jwm-files-compare".into())
            .spawn(move || {
                let outcome = compare_regular_content(
                    started.left.selection(),
                    started.right.selection(),
                    &background,
                );
                let _ = tx.send(outcome);
            });
        if spawn.is_err() {
            result.set_tooltip_text(None);
            result.set_text("无法启动内容比较");
            return;
        }
        self.running.replace(Some(cancel.clone()));
        button.set_sensitive(false);
        result.set_tooltip_text(None);
        result.set_text(BUSY);

        let check = self.clone();
        let label = result.downgrade();
        let button = button.downgrade();
        glib::MainContext::default().spawn_local(async move {
            let response = rx.await;
            check.running.take();
            if let Some(button) = button.upgrade() {
                button.set_sensitive(true);
            }
            let Some(label) = label.upgrade().filter(|widget| widget.is_mapped()) else {
                return;
            };
            if cancel.check().is_err() || !current().is_some_and(|now| pair.same(&now)) {
                label.set_text(HINT);
                label.set_tooltip_text(None);
                return;
            }
            let headline = match response {
                Ok(Ok(ContentMatch::Equal)) => "内容一致",
                Ok(Ok(ContentMatch::Different)) => "内容不同",
                Ok(Err(ContentVerifyError::Cancelled)) => "比较已取消",
                Ok(Err(ContentVerifyError::SelectionChanged)) => "文件已变化，无法确认",
                Ok(Err(_)) | Err(_) => "无法核对文件内容",
            };
            let left = pair.left.path.join(&pair.left.name);
            let right = pair.right.path.join(&pair.right.name);
            let text = format!(
                "{headline}\n左：{}\n右：{}",
                crate::trash_ui::display_path(left.as_os_str()),
                crate::trash_ui::display_path(right.as_os_str()),
            );
            label.set_tooltip_text(Some(&text));
            label.set_text(&text);
        });
    }
}

#[derive(Clone)]
pub(super) struct Pair {
    pub(super) left: Snapshot,
    pub(super) right: Snapshot,
}

impl Pair {
    fn same(&self, other: &Self) -> bool {
        self.left.same(&other.left) && self.right.same(&other.right)
    }
}

#[derive(Clone)]
pub(super) struct Snapshot {
    parent: Arc<DirectoryHandle>,
    entries: Arc<Vec<FileEntry>>,
    path: PathBuf,
    name: OsString,
    identity: FileIdentity,
    row: u32,
    scan_epoch: u64,
    selection_epoch: u64,
}

impl Snapshot {
    pub(super) fn selected(
        parent: &Arc<DirectoryHandle>,
        entries: &Arc<Vec<FileEntry>>,
        path: &Path,
        row: u32,
        epochs: (u64, u64),
    ) -> Option<Self> {
        let entry = entries.get(row as usize)?;
        if entry.kind != FileKind::Regular {
            return None;
        }
        Some(Self {
            parent: parent.clone(),
            entries: entries.clone(),
            path: path.into(),
            name: entry.name.clone(),
            identity: entry.identity?,
            row,
            scan_epoch: epochs.0,
            selection_epoch: epochs.1,
        })
    }

    fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.parent, &other.parent)
            && Arc::ptr_eq(&self.entries, &other.entries)
            && self.path == other.path
            && self.identity == other.identity
            && self.name == other.name
            && self.row == other.row
            && self.scan_epoch == other.scan_epoch
            && self.selection_epoch == other.selection_epoch
    }

    fn selection(&self) -> ContentSelection<'_> {
        ContentSelection {
            parent: &self.parent,
            displayed_parent: &self.path,
            name: &self.name,
            identity: self.identity,
        }
    }
}
