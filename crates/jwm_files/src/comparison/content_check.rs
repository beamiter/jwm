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
    sync::{Arc, Mutex, Weak, mpsc},
};

pub(super) const HINT: &str = "在两栏各选一个普通文件";
pub(super) const BUSY: &str = "正在比较文件内容…";

#[derive(Default)]
struct Release {
    finished: bool,
    waiters: Vec<mpsc::Sender<()>>,
}

impl Release {
    fn wait(release: &Arc<Mutex<Self>>) -> mpsc::Receiver<()> {
        let (send, receive) = mpsc::channel();
        let mut state = release.lock().unwrap_or_else(|error| error.into_inner());
        if state.finished {
            let _ = send.send(());
        } else {
            state.waiters.push(send);
        }
        receive
    }
}

struct ComparisonWork {
    pair: Option<Pair>,
    release: Arc<Mutex<Release>>,
}

impl Drop for ComparisonWork {
    fn drop(&mut self) {
        self.pair.take();
        let mut release = self
            .release
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        release.finished = true;
        for waiter in release.waiters.drain(..) {
            let _ = waiter.send(());
        }
    }
}

struct Running {
    cancel: Cancellation,
    paths: [PathBuf; 2],
    release: Arc<Mutex<Release>>,
}

#[derive(Default)]
pub(super) struct Check {
    running: RefCell<Option<Running>>,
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
        if let Some(running) = self.running.borrow().as_ref() {
            running.cancel.cancel();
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

    pub(super) fn paths(&self) -> Vec<PathBuf> {
        self.running
            .borrow()
            .as_ref()
            .map_or_else(Vec::new, |running| running.paths.to_vec())
    }

    pub(super) fn release_on_mount(
        &self,
        under: &dyn Fn(&Path) -> bool,
    ) -> Option<mpsc::Receiver<()>> {
        let running = self.running.borrow();
        let running = running
            .as_ref()
            .filter(|running| running.paths.iter().any(|path| under(path)))?;
        running.cancel.cancel();
        Some(Release::wait(&running.release))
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
        let expected = PairWitness::of(&pair);
        let paths = [pair.left.path.clone(), pair.right.path.clone()];
        let release = Arc::new(Mutex::new(Release::default()));
        let started = ComparisonWork {
            pair: Some(pair),
            release: release.clone(),
        };
        let cancel = Cancellation::default();
        let background = cancel.clone();
        let spawn = std::thread::Builder::new()
            .name("jwm-files-compare".into())
            .spawn(move || {
                let pair = started
                    .pair
                    .as_ref()
                    .expect("the comparison owns its selection");
                let outcome = compare_regular_content(
                    pair.left.selection(),
                    pair.right.selection(),
                    &background,
                );
                drop(started);
                let _ = tx.send(outcome);
            });
        if spawn.is_err() {
            result.set_tooltip_text(None);
            result.set_text("无法启动内容比较");
            return;
        }
        self.running.replace(Some(Running {
            cancel: cancel.clone(),
            paths,
            release,
        }));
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
            if cancel.check().is_err() || !current().is_some_and(|now| expected.matches(&now)) {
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
            let left = expected.left.path.join(&expected.left.name);
            let right = expected.right.path.join(&expected.right.name);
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

struct PairWitness {
    left: SnapshotWitness,
    right: SnapshotWitness,
}

impl PairWitness {
    fn of(pair: &Pair) -> Self {
        Self {
            left: SnapshotWitness::of(&pair.left),
            right: SnapshotWitness::of(&pair.right),
        }
    }

    fn matches(&self, pair: &Pair) -> bool {
        self.left.matches(&pair.left) && self.right.matches(&pair.right)
    }
}

struct SnapshotWitness {
    parent: Weak<DirectoryHandle>,
    entries: Weak<Vec<FileEntry>>,
    path: PathBuf,
    name: OsString,
    identity: FileIdentity,
    row: u32,
    scan_epoch: u64,
    selection_epoch: u64,
}

impl SnapshotWitness {
    fn of(snapshot: &Snapshot) -> Self {
        Self {
            parent: Arc::downgrade(&snapshot.parent),
            entries: Arc::downgrade(&snapshot.entries),
            path: snapshot.path.clone(),
            name: snapshot.name.clone(),
            identity: snapshot.identity,
            row: snapshot.row,
            scan_epoch: snapshot.scan_epoch,
            selection_epoch: snapshot.selection_epoch,
        }
    }

    fn matches(&self, snapshot: &Snapshot) -> bool {
        self.parent.ptr_eq(&Arc::downgrade(&snapshot.parent))
            && self.entries.ptr_eq(&Arc::downgrade(&snapshot.entries))
            && self.path == snapshot.path
            && self.identity == snapshot.identity
            && self.name == snapshot.name
            && self.row == snapshot.row
            && self.scan_epoch == snapshot.scan_epoch
            && self.selection_epoch == snapshot.selection_epoch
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

    fn selection(&self) -> ContentSelection<'_> {
        ContentSelection {
            parent: &self.parent,
            displayed_parent: &self.path,
            name: &self.name,
            identity: self.identity,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::MetadataExt,
        sync::atomic::{AtomicU64, Ordering},
        time::Duration,
    };

    #[test]
    fn detach_ack_waits_for_worker_handles_without_waiting_for_a_gui_reply() {
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "jwm-compare-release-{}-{}",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&root).unwrap();
        let path = root.join("sample");
        fs::write(&path, b"held contents").unwrap();
        let metadata = fs::metadata(&path).unwrap();
        let parent = Arc::new(DirectoryHandle::open(&root).unwrap());
        let entries = Arc::new(vec![FileEntry {
            location: jwm_file_core::Location::Local(path.clone()),
            name: "sample".into(),
            kind: FileKind::Regular,
            identity: Some(FileIdentity {
                device: metadata.dev(),
                inode: metadata.ino(),
            }),
            bytes: Some(metadata.len()),
            modified: metadata.modified().ok(),
        }]);
        let selected = Snapshot::selected(&parent, &entries, &root, 0, (1, 1)).unwrap();
        let pair = Pair {
            left: selected.clone(),
            right: selected,
        };
        let witness = PairWitness::of(&pair);
        assert!(witness.matches(&pair));
        let parent_weak = Arc::downgrade(&parent);
        let entries_weak = Arc::downgrade(&entries);
        drop(parent);
        drop(entries);

        let release = Arc::new(Mutex::new(Release::default()));
        let work = ComparisonWork {
            pair: Some(pair),
            release: release.clone(),
        };
        let cancel = Cancellation::default();
        let check = Check::default();
        check.running.replace(Some(Running {
            cancel: cancel.clone(),
            paths: [root.clone(), root.clone()],
            release,
        }));
        let (allow, wait) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            wait.recv().unwrap();
            drop(work);
        });
        assert!(check.release_on_mount(&|_| false).is_none());
        let ack = check
            .release_on_mount(&|candidate| candidate == root)
            .unwrap();
        assert!(cancel.check().is_err());
        assert!(matches!(ack.try_recv(), Err(mpsc::TryRecvError::Empty)));
        assert!(parent_weak.upgrade().is_some());
        allow.send(()).unwrap();
        ack.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(parent_weak.upgrade().is_none());
        assert!(entries_weak.upgrade().is_none());
        // A GUI reply can remain queued. Another release still receives an
        // acknowledgement immediately, because the worker is already done.
        check
            .release_on_mount(&|_| true)
            .unwrap()
            .try_recv()
            .unwrap();
        assert!(witness.left.parent.upgrade().is_none());
        worker.join().unwrap();
        fs::remove_dir_all(root).unwrap();
    }
}
