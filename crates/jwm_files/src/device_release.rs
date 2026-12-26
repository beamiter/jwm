//! Release this process's idle handles before handing a mount back to GIO.
use crate::{
    Browser, Shared, checksum_ui, comparison, copy_ui, grid_thumbnails, index_search_ui,
    knowledge_ui, permissions_ui, preview_ui, row_model::FileRowModel, trash_ui, wake::Completion,
};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::Cancellation;
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(20);
pub(super) const PREPARING: &str = "此设备正在卸载或弹出，请稍后再打开。";

thread_local! {
    static WINDOWS: RefCell<Vec<Weak<Registered>>> = const { RefCell::new(Vec::new()) };
    static DETACHING: RefCell<HashMap<PathBuf, HashSet<PathBuf>>> = RefCell::new(HashMap::new());
    static ACTIVE_READS: RefCell<Vec<Weak<ActiveRead>>> = const { RefCell::new(Vec::new()) };
    static ACTIVE_TRANSFERS: RefCell<Vec<Weak<[PathBuf]>>> = const { RefCell::new(Vec::new()) };
}

/// Shared registration for local read-only workers. Keep this alive
/// until the worker has dropped its descriptors, even if its window closed.
pub(super) struct ActiveRead {
    path: PathBuf,
    pub(super) cancel: Cancellation,
    completion: Completion,
}

impl ActiveRead {
    pub(super) fn track(path: &Path, cancel: Cancellation) -> Rc<Self> {
        let work = Rc::new(Self {
            path: path.to_owned(),
            cancel,
            completion: Completion::default(),
        });
        ACTIVE_READS.with_borrow_mut(|active| {
            active.retain(|work| work.strong_count() > 0);
            active.push(Rc::downgrade(&work));
        });
        work
    }

    pub(super) fn finish(&self) {
        self.completion.finish();
    }
}

fn read_paths() -> Vec<PathBuf> {
    ACTIVE_READS.with_borrow(|active| {
        active
            .iter()
            .filter_map(Weak::upgrade)
            .map(|work| work.path.clone())
            .collect()
    })
}

pub(super) fn release_reads(under: &dyn Fn(&Path) -> bool) -> Vec<mpsc::Receiver<()>> {
    ACTIVE_READS.with_borrow(|active| {
        active
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|work| under(&work.path))
            .map(|work| {
                work.cancel.cancel();
                work.completion.wait()
            })
            .collect()
    })
}

pub(super) struct TransferGuard {
    _paths: Rc<[PathBuf]>,
}

pub(super) fn hold_transfer(paths: &[&Path]) -> Result<TransferGuard, &'static str> {
    if paths.iter().any(|path| is_preparing(path)) {
        return Err(PREPARING);
    }
    let paths: Rc<[PathBuf]> = paths.iter().map(|path| path.to_path_buf()).collect();
    ACTIVE_TRANSFERS.with_borrow_mut(|active| {
        active.retain(|entry| entry.strong_count() > 0);
        active.push(Rc::downgrade(&paths));
    });
    Ok(TransferGuard { _paths: paths })
}

fn transfer_paths() -> Vec<PathBuf> {
    ACTIVE_TRANSFERS.with_borrow(|active| {
        active
            .iter()
            .filter_map(Weak::upgrade)
            .flat_map(|paths| paths.to_vec())
            .collect()
    })
}

pub(super) struct View<'a> {
    pub(super) home: &'a Path,
    pub(super) address: &'a gtk::Entry,
    pub(super) status: &'a gtk::Label,
    pub(super) model: &'a FileRowModel,
    pub(super) selection: &'a gtk::MultiSelection,
    pub(super) comparison: comparison::Controller,
    pub(super) copy_buffer: &'a copy_ui::CopyBuffer,
    pub(super) knowledge: &'a Rc<knowledge_ui::View>,
}

struct Registered {
    window: glib::WeakRef<gtk::ApplicationWindow>,
    state: Weak<RefCell<Browser>>,
    home: PathBuf,
    address: glib::WeakRef<gtk::Entry>,
    status: glib::WeakRef<gtk::Label>,
    model: glib::WeakRef<FileRowModel>,
    selection: glib::WeakRef<gtk::MultiSelection>,
    comparison: comparison::Controller,
    copy_buffer: Weak<copy_ui::ClipboardState>,
    knowledge: Weak<knowledge_ui::View>,
    closed: Cell<bool>,
}

pub(super) fn register(window: &gtk::ApplicationWindow, state: &Shared, view: View<'_>) {
    let registration = Rc::new(Registered {
        window: window.downgrade(),
        state: Rc::downgrade(state),
        home: view.home.to_path_buf(),
        address: view.address.downgrade(),
        status: view.status.downgrade(),
        model: view.model.downgrade(),
        selection: view.selection.downgrade(),
        comparison: view.comparison,
        copy_buffer: Rc::downgrade(view.copy_buffer),
        knowledge: Rc::downgrade(view.knowledge),
        closed: Cell::new(false),
    });
    WINDOWS.with_borrow_mut(|windows| {
        windows.retain(|window| window.strong_count() > 0);
        windows.push(Rc::downgrade(&registration));
    });
    window.connect_destroy(move |_| registration.closed.set(true));
}

fn windows() -> Vec<Rc<Registered>> {
    WINDOWS.with_borrow(|windows| {
        windows
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|window| !window.closed.get())
            .collect()
    })
}

impl Registered {
    fn paths(&self) -> Vec<PathBuf> {
        let mut paths = vec![self.home.clone()];
        if let Some(state) = self.state.upgrade() {
            let browser = state.borrow();
            paths.push(browser.path().clone());
            paths.push(browser.requested_path().to_path_buf());
            if let Some(active) = &browser.activation {
                paths.push(active.path.clone());
            }
            if let Some(undo) = &browser.rename_undo {
                paths.push(undo.path().to_path_buf());
            }
            if let Some(undo) = &browser.trash_undo {
                paths.push(undo.path().to_path_buf());
            }
        }
        if let Some(buffer) = self.copy_buffer.upgrade() {
            paths.extend(copy_ui::clipboard_source_paths(&buffer));
        }
        paths.extend(self.comparison.paths());
        if let Some(knowledge) = self.knowledge.upgrade() {
            paths.extend(knowledge.preview_media_paths());
        }
        if let Some(window) = self.window.upgrade() {
            paths.extend(grid_thumbnails::paths(&window));
            paths.extend(preview_ui::paths(&window));
        }
        paths
    }

    fn preflight(&self, under: &dyn Fn(&Path) -> bool) -> Result<(), String> {
        let Some(state) = self.state.upgrade() else {
            return Ok(());
        };
        let browser = state.borrow();
        // A transfer's captured source can be in a different window or on a
        // different mount than the destination shown by its queue.
        if browser.mutation.is_some() || browser.transfer_queue.has_work() {
            return Err("请等文件操作和传输队列完成后再试。".into());
        }
        if browser.dialog_open
            && (under(browser.path())
                || under(browser.requested_path())
                || browser
                    .activation
                    .as_ref()
                    .is_some_and(|active| under(&active.path)))
        {
            return Err("请先完成或关闭此设备上的文件操作对话框。".into());
        }
        Ok(())
    }

    fn release(&self, scope: &Scope, releases: &mut Vec<mpsc::Receiver<()>>) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let under = |path: &Path| scope.contains(path);
        if let Some(buffer) = self.copy_buffer.upgrade() {
            copy_ui::release_clipboard_on_mount(&buffer, &window.clipboard(), &under);
        }
        releases.extend(self.comparison.release_on_mount(&under));
        releases.extend(grid_thumbnails::release_for_mount(&window, &under));
        releases.extend(preview_ui::release_for_mount(&window, &under));
        if let Some(knowledge) = self.knowledge.upgrade() {
            knowledge.release_media_preview(&under);
        }

        let (Some(state), Some(address), Some(status), Some(model), Some(selection)) = (
            self.state.upgrade(),
            self.address.upgrade(),
            self.status.upgrade(),
            self.model.upgrade(),
            self.selection.upgrade(),
        ) else {
            return;
        };
        let (fallback, preview) = {
            let mut browser = state.borrow_mut();
            if browser
                .rename_undo
                .as_ref()
                .is_some_and(|undo| under(undo.path()))
            {
                browser.rename_undo = None;
            }
            let leave = under(browser.path());
            let moving = leave || under(browser.requested_path());
            if (moving
                || browser
                    .activation
                    .as_ref()
                    .is_some_and(|active| under(&active.path)))
                && let Some(active) = browser.activation.take()
            {
                active.cancel.cancel();
            }
            if !moving {
                return;
            }
            let fallback = if !leave {
                browser.path().clone()
            } else if scope.resolved.get(&self.home).is_some_and(Option::is_some)
                && !is_preparing(&self.home)
            {
                self.home.clone()
            } else {
                PathBuf::from("/")
            };
            browser.parent = None;
            browser.entries = Arc::default();
            browser.pending = None;
            browser.active_scan = None;
            browser.automatic_scan = None;
            browser.reload_due = None;
            browser.comparison_scan_epoch = browser.comparison_scan_epoch.wrapping_add(1);
            releases.push(browser.worker.release_directory());
            (fallback, browser.listing_preview.clone())
        };
        preview.restore();
        selection.unselect_all();
        model.replace(Arc::default());
        crate::start_scan(&state, fallback, &address, &status);
    }
}

pub(super) struct Lease(PathBuf);

impl Lease {
    fn begin(root: PathBuf) -> Result<Self, String> {
        DETACHING.with_borrow_mut(|detaching| {
            if detaching
                .keys()
                .any(|other| root.starts_with(other) || other.starts_with(&root))
            {
                return Err("此设备已在卸载或弹出。".into());
            }
            detaching.insert(root.clone(), HashSet::new());
            Ok(Self(root))
        })
    }

    fn include_aliases(&self, scope: &Scope) {
        DETACHING.with_borrow_mut(|detaching| {
            if let Some(aliases) = detaching.get_mut(&self.0) {
                aliases.insert(scope.canonical.clone());
                aliases.extend(
                    scope
                        .resolved
                        .keys()
                        .filter(|path| scope.contains(path))
                        .cloned(),
                );
            }
        });
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        DETACHING.with_borrow_mut(|detaching| detaching.remove(&self.0));
    }
}

pub(super) fn is_preparing(path: &Path) -> bool {
    DETACHING.with_borrow(|detaching| {
        detaching.iter().any(|(root, aliases)| {
            path.starts_with(root) || aliases.iter().any(|alias| path.starts_with(alias))
        })
    })
}

struct Scope {
    root: PathBuf,
    canonical: PathBuf,
    resolved: HashMap<PathBuf, Option<PathBuf>>,
}

impl Scope {
    fn contains(&self, path: &Path) -> bool {
        path.starts_with(&self.root)
            || path.starts_with(&self.canonical)
            || self
                .resolved
                .get(path)
                .and_then(Option::as_ref)
                .is_some_and(|resolved| resolved.starts_with(&self.canonical))
    }
}

fn paths(windows: &[Rc<Registered>]) -> HashSet<PathBuf> {
    windows
        .iter()
        .flat_map(|window| window.paths())
        .chain(trash_ui::device_paths())
        .chain(index_search_ui::device_paths())
        .chain(read_paths())
        .chain(checksum_ui::device_paths())
        .chain(permissions_ui::device_paths())
        .chain(transfer_paths())
        .collect()
}

async fn wait_step(cancel: &gio::Cancellable, deadline: Instant) -> Result<(), String> {
    if cancel.is_cancelled() {
        return Err("已取消设备操作。".into());
    }
    if Instant::now() >= deadline {
        return Err("仍有位置在读取，请稍后重试。".into());
    }
    glib::timeout_future(POLL).await;
    Ok(())
}

async fn resolve<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
    cancel: &gio::Cancellable,
    deadline: Instant,
) -> Result<T, String> {
    let (send, receive) = mpsc::sync_channel(1);
    gio::spawn_blocking(move || {
        let _ = send.send(work());
    });
    loop {
        match receive.try_recv() {
            Ok(resolved) => return Ok(resolved),
            Err(mpsc::TryRecvError::Empty) => wait_step(cancel, deadline).await?,
            Err(mpsc::TryRecvError::Disconnected) => return Err("无法核对已打开的位置。".into()),
        }
    }
}

fn canonical_paths(paths: Vec<PathBuf>) -> HashMap<PathBuf, Option<PathBuf>> {
    paths
        .into_iter()
        .map(|path| {
            let resolved = std::fs::canonicalize(&path).ok();
            (path, resolved)
        })
        .collect()
}

pub(super) async fn prepare(root: PathBuf, cancel: gio::Cancellable) -> Result<Lease, String> {
    if !root.is_absolute() || root == Path::new("/") {
        return Err("无法确认本地设备挂载点。".into());
    }
    if cancel.is_cancelled() {
        return Err("已取消设备操作。".into());
    }
    let lease = Lease::begin(root.clone())?;
    let deadline = Instant::now() + TIMEOUT;
    let initial = paths(&windows()).into_iter().collect();
    let mut scope = resolve(
        move || {
            std::fs::canonicalize(&root).map(|canonical| Scope {
                root,
                canonical,
                resolved: canonical_paths(initial),
            })
        },
        &cancel,
        deadline,
    )
    .await?
    .ok()
    .filter(|scope| scope.canonical != Path::new("/"))
    .ok_or_else(|| "无法确认本地设备挂载点。".to_owned())?;
    // Navigation can finish while the worker resolves paths. Check any newly
    // opened locations too before touching the current GTK snapshots.
    let browsers = loop {
        let browsers = windows();
        let missing = paths(&browsers)
            .into_iter()
            .filter(|path| !scope.resolved.contains_key(path))
            .collect::<Vec<_>>();
        if missing.is_empty() {
            break browsers;
        }
        scope
            .resolved
            .extend(resolve(move || canonical_paths(missing), &cancel, deadline).await?);
    };
    if cancel.is_cancelled() {
        return Err("已取消设备操作。".into());
    }
    let under = |path: &Path| scope.contains(path);
    if transfer_paths().iter().any(|path| under(path)) {
        return Err("请等此设备上的文件传输完成后再试。".into());
    }
    for browser in &browsers {
        browser.preflight(&under)?;
    }
    trash_ui::device_preflight()?;
    index_search_ui::device_preflight(&under)?;
    lease.include_aliases(&scope);
    trash_ui::release_on_mount(&under);
    index_search_ui::release_on_mount(&under);
    let mut releases = release_reads(&under);
    releases.extend(checksum_ui::release_on_mount(&under));
    releases.extend(permissions_ui::release_on_mount(&under));
    for browser in browsers {
        browser.release(&scope, &mut releases);
    }
    while !releases.is_empty() {
        // A stopped scanner drops the acknowledgement sender on exit, after
        // its directory/watch locals have been dropped.
        releases.retain(|released| matches!(released.try_recv(), Err(mpsc::TryRecvError::Empty)));
        if !releases.is_empty() {
            wait_step(&cancel, deadline).await?;
        }
    }
    if cancel.is_cancelled() {
        return Err("已取消设备操作。".into());
    }
    Ok(lease)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_resume_registers_both_paths_and_respects_a_preparing_mount() {
        let source = Path::new("/mnt/source/file");
        let target = Path::new("/mnt/target/file");
        let guard = hold_transfer(&[source, target]).unwrap();
        assert_eq!(
            transfer_paths(),
            [source.to_path_buf(), target.to_path_buf()]
        );
        drop(guard);
        assert!(transfer_paths().is_empty());

        let detaching = Lease::begin(PathBuf::from("/mnt/target")).unwrap();
        assert!(matches!(hold_transfer(&[source, target]), Err(PREPARING)));
        assert!(transfer_paths().is_empty());
        drop(detaching);
        assert!(hold_transfer(&[source, target]).is_ok());
    }
}
