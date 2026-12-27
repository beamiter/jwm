//! Compatibility with GTK's shared folder bookmarks.
mod edit;
mod manage;
pub(crate) use manage::install_actions;
use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    fs,
    io::{self, Read},
    os::unix::{fs::MetadataExt, net::UnixStream},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use jwm_file_core::{
    Cancellation, DirectoryChange, DirectoryHandle, DirectoryWatch, FileIdentity, PreviewError,
    PreviewVersion,
};

use crate::{remote_location::RemoteLocation, wake::Wake};

const VISIBLE_LIMIT: usize = 64;
const URI_LIMIT: usize = 4096;
const LABEL_LIMIT: usize = 128;
const IDENTITY_CHECK_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Bookmark {
    pub(super) target: BookmarkTarget,
    pub(super) label: String,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) enum BookmarkTarget {
    Native(PathBuf),
    Remote(RemoteLocation),
}

impl BookmarkTarget {
    fn parse(uri: &str) -> Option<Self> {
        if uri.len() > URI_LIMIT {
            return None;
        }
        if let Some(remote) = RemoteLocation::parse(uri) {
            return remote.ok().map(Self::Remote);
        }
        crate::native_path::local_file_uri(uri, URI_LIMIT)
            .ok()
            .map(Self::Native)
    }

    fn label(&self) -> String {
        match self {
            Self::Native(path) => {
                jwm_file_core::display_native_name(path.file_name().unwrap_or(path.as_os_str()))
            }
            Self::Remote(location) => location.label(),
        }
    }

    pub(super) fn address(&self) -> String {
        match self {
            Self::Native(path) => crate::native_path::path_text(path)
                .0
                .escape_debug()
                .to_string(),
            Self::Remote(location) => location.uri(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BookmarkError {
    Changed,
    ReadFailed,
    Unavailable,
}

impl BookmarkError {
    fn after_metadata(error: io::Error) -> Self {
        if error.kind() == io::ErrorKind::NotFound {
            Self::Changed
        } else {
            Self::ReadFailed
        }
    }
}

type Snapshot = Result<Vec<Bookmark>, BookmarkError>;

fn leaf_version(metadata: &io::Result<fs::Metadata>) -> Result<PreviewVersion, io::ErrorKind> {
    metadata
        .as_ref()
        .map(PreviewVersion::from)
        .map_err(io::Error::kind)
}

fn load(parent: &Path, cancel: &Cancellation, metadata: io::Result<fs::Metadata>) -> Snapshot {
    let name = OsStr::new("bookmarks");
    let metadata = match metadata {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(BookmarkError::Unavailable),
    };
    if !metadata.is_file() {
        return Err(BookmarkError::Unavailable);
    }
    let expected = FileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    };
    let handle = DirectoryHandle::open(parent).map_err(BookmarkError::after_metadata)?;
    let data = handle
        .read_text_preview(parent, name, expected, cancel)
        .map_err(|error| match error {
            PreviewError::Changed | PreviewError::NotRegular => BookmarkError::Changed,
            PreviewError::Io(error) => BookmarkError::after_metadata(error),
            _ => BookmarkError::Unavailable,
        })?;
    if data.truncated {
        return Err(BookmarkError::Unavailable);
    }
    Ok(parse(&data.text))
}

/// A short-lived palette needs only the current snapshot, not a monitor.
/// Use the same native-name parser, bounds, and regular-file checks as the
/// sidebar. An unavailable bookmark file must not affect other commands.
pub(super) fn read_snapshot(config: &Path, cancel: &Cancellation) -> Vec<Bookmark> {
    if cancel.check().is_err() {
        return Vec::new();
    }
    let parent = config.join("gtk-3.0");
    let metadata = fs::symlink_metadata(parent.join("bookmarks"));
    load(&parent, cancel, metadata).unwrap_or_default()
}

fn parse(text: &str) -> Vec<Bookmark> {
    let mut seen = HashSet::new();
    let (mut native_count, mut remote_count) = (0, 0);
    text.lines()
        .filter_map(|line| {
            let (uri, label) = line.split_once(' ').unwrap_or((line, ""));
            let target = BookmarkTarget::parse(uri)?;
            let count = match &target {
                BookmarkTarget::Native(_) => &mut native_count,
                BookmarkTarget::Remote(_) => &mut remote_count,
            };
            if *count == VISIBLE_LIMIT || !seen.insert(target.clone()) {
                return None;
            }
            *count += 1;
            let label = label.trim();
            let label = if label.is_empty() {
                target.label()
            } else {
                label
                    .chars()
                    .take(LABEL_LIMIT)
                    .collect::<String>()
                    .escape_debug()
                    .to_string()
            };
            Some(Bookmark { target, label })
        })
        .collect()
}

struct Armed<'a> {
    watch: DirectoryWatch,
    identity: FileIdentity,
    child: &'a OsStr,
}

fn watch_target(mut parent: &Path) -> io::Result<(DirectoryHandle, &OsStr)> {
    let mut child = OsStr::new("bookmarks");
    loop {
        match DirectoryHandle::open(parent) {
            Ok(handle) => return Ok((handle, child)),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                let (Some(name), Some(ancestor)) = (parent.file_name(), parent.parent()) else {
                    return Err(error);
                };
                child = name;
                parent = ancestor;
            }
            Err(error) => return Err(error),
        }
    }
}

impl<'a> Armed<'a> {
    fn new(parent: &'a Path) -> io::Result<Self> {
        let (handle, child) = watch_target(parent)?;
        Ok(Self {
            watch: DirectoryWatch::new(&handle)?,
            identity: handle.identity(),
            child,
        })
    }

    fn is_current(&self, parent: &Path) -> bool {
        watch_target(parent)
            .is_ok_and(|(handle, child)| child == self.child && handle.identity() == self.identity)
    }
}

fn run_worker(
    config: &Path,
    stop: &UnixStream,
    cancel: &Cancellation,
    publish: impl FnMut(Snapshot),
) {
    run_worker_with_metadata(
        config,
        stop,
        cancel,
        IDENTITY_CHECK_INTERVAL,
        |path| fs::symlink_metadata(path),
        publish,
    );
}

fn run_worker_with_metadata(
    config: &Path,
    stop: &UnixStream,
    cancel: &Cancellation,
    interval: Duration,
    mut metadata: impl FnMut(&Path) -> io::Result<fs::Metadata>,
    mut publish: impl FnMut(Snapshot),
) {
    let parent = config.join("gtk-3.0");
    let file = parent.join("bookmarks");
    let mut previous = None;
    'reload: while cancel.check().is_ok() {
        let armed = Armed::new(&parent).ok();
        let before = metadata(&file);
        let version = leaf_version(&before);
        let data = load(&parent, cancel, before);
        // A pinned fd can still contain valid bytes after its name has been
        // replaced. Also verify empty/error observations before publishing.
        let current = data != Err(BookmarkError::Changed)
            && leaf_version(&metadata(&file)) == version
            && armed.as_ref().is_none_or(|watch| watch.is_current(&parent));
        if cancel.check().is_err() {
            return;
        }
        // Descriptor pressure and other read errors can clear without a
        // change to the directory or leaf version.
        let retry_read = data == Err(BookmarkError::ReadFailed);
        if current && previous.as_ref() != Some(&data) {
            previous = Some(data.clone());
            publish(data);
        }
        if let Some(armed) = armed {
            loop {
                let deadline = Instant::now() + interval;
                match armed
                    .watch
                    .wait_for_child_change_until(stop, armed.child, Some(deadline))
                {
                    // A write through an external hard link has no event for
                    // this parent. Compare metadata before rereading contents.
                    Ok(Some(DirectoryChange::Unchanged))
                        if current
                            && !retry_read
                            && armed.is_current(&parent)
                            && leaf_version(&fs::symlink_metadata(&file)) == version => {}
                    Ok(Some(_)) => continue 'reload,
                    Ok(None) => return,
                    Err(_) => break,
                }
            }
        }
        // Watch setup or polling failed. Let the same expanded subscription
        // recover without spinning, and let a collapse interrupt the delay.
        if !retry_after_watch_error(stop, interval) {
            return;
        }
    }
}

fn retry_after_watch_error(mut stop: &UnixStream, interval: Duration) -> bool {
    if stop.set_read_timeout(Some(interval)).is_err() {
        return false;
    }
    loop {
        match stop.read(&mut [0]) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                );
            }
            Ok(_) => return false,
        }
    }
}

struct Subscription {
    cancel: Cancellation,
    _stop: UnixStream,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

pub(super) type DropAttach = std::rc::Rc<dyn Fn(&gtk4::Button, PathBuf)>;

#[cfg(test)]
pub(super) fn install_with_remote(
    config: PathBuf,
    open_native: impl Fn(PathBuf) + 'static,
    open_remote: impl Fn(RemoteLocation) + 'static,
) -> gtk4::Expander {
    install_targets(
        config,
        move |target| match target {
            BookmarkTarget::Native(path) => open_native(path),
            BookmarkTarget::Remote(location) => open_remote(location),
        },
        None,
        || {},
    )
}

pub(super) fn install_with_remote_and_drop(
    config: PathBuf,
    open_native: impl Fn(PathBuf) + 'static,
    open_remote: impl Fn(RemoteLocation) + 'static,
    drop_attach: Option<DropAttach>,
) -> gtk4::Expander {
    install_targets(
        config,
        move |target| match target {
            BookmarkTarget::Native(path) => open_native(path),
            BookmarkTarget::Remote(location) => open_remote(location),
        },
        drop_attach,
        || {},
    )
}

#[cfg(test)]
pub(super) fn install(config: PathBuf, open: impl Fn(PathBuf) + 'static) -> gtk4::Expander {
    install_notifying(config, open, || {})
}

#[cfg(test)]
fn install_notifying(
    config: PathBuf,
    open: impl Fn(PathBuf) + 'static,
    published: impl Fn() + Clone + Send + 'static,
) -> gtk4::Expander {
    install_targets(
        config,
        move |target| {
            if let BookmarkTarget::Native(path) = target {
                open(path);
            }
        },
        None,
        published,
    )
}

fn install_targets(
    config: PathBuf,
    open: impl Fn(BookmarkTarget) + 'static,
    drop_attach: Option<DropAttach>,
    published: impl Fn() + Clone + Send + 'static,
) -> gtk4::Expander {
    use gtk4 as gtk;
    use gtk4::{glib, prelude::*};
    use std::{cell::RefCell, rc::Rc, thread};

    let expander = gtk::Expander::new(Some("GTK 书签"));
    expander.set_widget_name("jwm-files-gtk-bookmarks");
    expander.set_tooltip_text(Some(
        "本地及远程文件夹书签。右键管理本地书签，Ctrl+D 添加当前本地目录。",
    ));
    let list = gtk::Box::new(gtk::Orientation::Vertical, 2);
    let scroll = gtk::ScrolledWindow::builder()
        .min_content_height(72)
        .max_content_height(180)
        .propagate_natural_height(true)
        .child(&list)
        .build();
    expander.set_child(Some(&scroll));
    let list = list.downgrade();
    let open = Rc::new(open);
    let subscription = RefCell::new(None::<Subscription>);
    expander.connect_expanded_notify(move |expander| {
        subscription.take();
        if !expander.is_expanded() {
            return;
        }
        let Some(current) = list.upgrade() else {
            return;
        };
        while let Some(child) = current.first_child() {
            current.remove(&child);
        }
        let status = gtk::Label::new(Some("正在读取书签…"));
        current.append(&status);
        let Ok((stop, worker_stop)) = UnixStream::pair() else {
            status.set_text("无法启动书签读取。");
            return;
        };
        let (wake, mut events) = Wake::channel();
        let latest = Arc::new(Mutex::new(None));
        let cancel = Cancellation::default();
        let (path, worker_cancel, worker_latest) = (config.clone(), cancel.clone(), latest.clone());
        let published = published.clone();
        let started = thread::Builder::new()
            .name("jwm-files-bookmarks".into())
            .spawn(move || {
                run_worker(&path, &worker_stop, &worker_cancel, |data| {
                    *worker_latest.lock().expect("bookmark snapshot poisoned") = Some(data);
                    wake.signal();
                    published();
                });
            });
        if started.is_err() {
            status.set_text("无法启动书签读取。");
            return;
        }
        subscription.replace(Some(Subscription {
            cancel: cancel.clone(),
            _stop: stop,
        }));
        let (list, open, pane, config, drop_attach) = (
            list.clone(),
            open.clone(),
            expander.downgrade(),
            config.clone(),
            drop_attach.clone(),
        );
        glib::MainContext::default().spawn_local(async move {
            let mut rendered = None;
            let mut rows = HashMap::new();
            while events.recv().await.is_ok() {
                if cancel.check().is_err() {
                    break;
                }
                let Some(list) = list.upgrade() else {
                    break;
                };
                let data = latest.lock().expect("bookmark snapshot poisoned").take();
                if let Some(data) = data
                    && rendered.as_ref() != Some(&data)
                {
                    rendered = Some(data.clone());
                    let Some(pane) = pane.upgrade() else {
                        break;
                    };
                    render(
                        &pane,
                        &list,
                        &open,
                        drop_attach.as_ref(),
                        &mut rows,
                        data,
                        &config,
                    );
                }
            }
        });
    });
    expander
}

struct BookmarkRow {
    button: gtk4::Button,
    label: String,
    location: Option<String>,
}

// Shared trailing folders are poor labels: the sidebar ellipsizes the start,
// so two long locations can display exactly the same ending.
fn compact_local_locations(addresses: &[String]) -> Vec<String> {
    let mut prefixes: Vec<_> = addresses.iter().map(String::as_str).collect();
    let mut common_components = 0;
    while let Some((_, suffix)) = prefixes
        .first()
        .and_then(|address| address.rsplit_once('/'))
    {
        if suffix.is_empty()
            || !prefixes.iter().all(|address| {
                address
                    .rsplit_once('/')
                    .is_some_and(|(parent, name)| !parent.is_empty() && name == suffix)
            })
        {
            break;
        }
        for prefix in &mut prefixes {
            *prefix = prefix.rsplit_once('/').unwrap().0;
        }
        common_components += 1;
    }
    // Keep familiar full paths when only the final folder name matches.
    if common_components >= 2 {
        prefixes
            .into_iter()
            .map(|prefix| format!("{prefix}/…"))
            .collect()
    } else {
        addresses.to_vec()
    }
}

fn render(
    pane: &gtk4::Expander,
    list: &gtk4::Box,
    open: &std::rc::Rc<impl Fn(BookmarkTarget) + 'static>,
    drop_attach: Option<&DropAttach>,
    rows: &mut HashMap<BookmarkTarget, BookmarkRow>,
    result: Snapshot,
    config: &Path,
) {
    use gtk4 as gtk;
    use gtk4::prelude::*;

    let (bookmarks, status) = match result {
        Ok(bookmarks) if !bookmarks.is_empty() => (bookmarks, None),
        Ok(_) => (Vec::new(), Some("没有可用的 GTK 书签。")),
        Err(_) => (Vec::new(), Some("无法读取 GTK 书签。")),
    };
    let incoming: HashSet<_> = bookmarks.iter().map(|bookmark| &bookmark.target).collect();
    // A surviving target keeps its very same widget (and keyboard focus).
    // Never let GTK move the focus from a deleted row to an arbitrary sibling.
    if rows
        .iter()
        .any(|(target, row)| row.button.is_focus() && !incoming.contains(target))
    {
        pane.grab_focus();
    }
    if let Some(child) = list.first_child()
        && child.is::<gtk::Label>()
    {
        list.remove(&child);
    }

    drop(incoming);
    let mut groups = HashMap::<&str, Vec<&Bookmark>>::new();
    for bookmark in &bookmarks {
        groups.entry(&bookmark.label).or_default().push(bookmark);
    }
    let mut locations = HashMap::new();
    for group in groups.values().filter(|group| group.len() > 1) {
        let addresses: Vec<_> = group
            .iter()
            .map(|bookmark| bookmark.target.address())
            .collect();
        let visible = if group
            .iter()
            .all(|bookmark| matches!(&bookmark.target, BookmarkTarget::Native(_)))
        {
            compact_local_locations(&addresses)
        } else {
            addresses
        };
        locations.extend(
            group
                .iter()
                .zip(visible)
                .map(|(bookmark, address)| (bookmark.target.clone(), address)),
        );
    }
    let mut previous: Option<gtk::Button> = None;
    let mut next = HashMap::with_capacity(bookmarks.len());
    for Bookmark { target, label } in bookmarks {
        let location = locations.remove(&target);
        let row = if let Some(mut row) = rows.remove(&target) {
            if row.label != label || row.location != location {
                update_row(&row.button, &target, &label, location.as_deref());
                row.label = label;
                row.location = location;
            }
            list.reorder_child_after(&row.button, previous.as_ref());
            row
        } else {
            let button = gtk::Button::new();
            button.set_widget_name("jwm-files-gtk-bookmark-row");
            update_row(&button, &target, &label, location.as_deref());
            manage::install_row(&button, config.to_path_buf(), target.clone());
            let (open, destination) = (open.clone(), target.clone());
            let pane_weak = pane.downgrade();
            let pane_click = pane_weak.clone();
            button.connect_clicked(move |button| {
                if pane_click
                    .upgrade()
                    .is_some_and(|pane| pane.is_expanded() && button.is_ancestor(&pane))
                {
                    open(destination.clone());
                }
            });
            if let BookmarkTarget::Native(native_path) = &target {
                let middle = gtk::GestureClick::new();
                middle.set_button(gtk::gdk::BUTTON_MIDDLE);
                let path_mid = native_path.clone();
                let pane_mid = pane_weak;
                middle.connect_pressed(move |gesture, _, _, _| {
                    if let Some(button) = gesture.widget()
                        && pane_mid
                            .upgrade()
                            .is_some_and(|pane| pane.is_expanded() && button.is_ancestor(&pane))
                    {
                        gesture.set_state(gtk::EventSequenceState::Claimed);
                        let bytes = path_mid.as_os_str().as_encoded_bytes().to_vec();
                        let _ = WidgetExt::activate_action(
                            &button,
                            "win.open-path-in-tab",
                            Some(&bytes.to_variant()),
                        );
                    }
                });
                button.add_controller(middle);
                if let Some(attach) = drop_attach {
                    attach(&button, native_path.clone());
                }
            }
            list.insert_child_after(&button, previous.as_ref());
            BookmarkRow {
                button,
                label,
                location,
            }
        };
        previous = Some(row.button.clone());
        next.insert(target, row);
    }
    for (_, row) in rows.drain() {
        list.remove(&row.button);
    }
    *rows = next;
    if let Some(status) = status {
        list.append(&gtk::Label::new(Some(status)));
    }
}

fn update_row(button: &gtk4::Button, target: &BookmarkTarget, label: &str, location: Option<&str>) {
    use gtk4 as gtk;
    use gtk4::prelude::*;

    let text = gtk::Label::new(Some(label));
    text.set_xalign(0.0);
    text.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    let selected = target.address();
    if let Some(location) = location {
        let row = gtk::Box::new(gtk::Orientation::Vertical, 2);
        row.append(&text);
        let location = gtk::Label::new(Some(location));
        location.set_widget_name("jwm-files-gtk-bookmark-location");
        location.add_css_class("dim-label");
        location.set_xalign(0.0);
        location.set_ellipsize(gtk::pango::EllipsizeMode::Start);
        row.append(&location);
        button.set_child(Some(&row));
    } else {
        button.set_child(Some(&text));
    }
    button.set_tooltip_text(Some(&selected));
    crate::browser_chrome::accessible_text(button, label, Some(&selected));
}

#[cfg(test)]
pub(super) fn assert_accessible(button: &gtk4::Button, label: &str, location: &str) {
    use gtk4::{ffi, glib, prelude::*};
    use std::ffi::{CString, c_char};

    #[link(name = "gtk-4")]
    unsafe extern "C" {
        fn gtk_test_accessible_check_property(
            accessible: *mut ffi::GtkAccessible,
            property: ffi::GtkAccessibleProperty,
            ...
        ) -> *mut c_char;
    }

    for (property, value) in [
        (ffi::GTK_ACCESSIBLE_PROPERTY_LABEL, label),
        (ffi::GTK_ACCESSIBLE_PROPERTY_DESCRIPTION, location),
    ] {
        let value = CString::new(value).unwrap();
        // SAFETY: the button implements GtkAccessible, and both properties
        // expect a live NUL-terminated string. A non-null diagnostic is owned.
        let failure: Option<glib::GString> = unsafe {
            glib::translate::from_glib_full(gtk_test_accessible_check_property(
                button.as_ptr().cast(),
                property,
                value.as_ptr(),
            ))
        };
        assert!(
            failure.is_none(),
            "GTK bookmark accessibility property: {failure:?}"
        );
    }
}

#[cfg(test)]
mod native_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;

    #[test]
    fn raced_leaf_identity_never_publishes_an_error_for_a_surviving_bookmark() {
        use std::{
            sync::{
                atomic::{AtomicBool, Ordering},
                mpsc,
            },
            thread,
        };

        let config = std::env::temp_dir().join(format!("jwm-bookmark-save-{}", std::process::id()));
        let dir = config.join("gtk-3.0");
        fs::create_dir_all(&dir).unwrap();
        let source = dir.join("bookmarks");
        fs::write(&source, b"file:///keep Initial").unwrap();
        let first = config.join("first-save");
        let second = config.join("second-save");
        fs::write(&first, b"file:///keep First").unwrap();
        let first_inode = fs::symlink_metadata(&first).unwrap().ino();
        fs::write(&second, b"file:///keep Latest").unwrap();
        let (peer, stop) = UnixStream::pair().unwrap();
        let (tx, rx) = mpsc::channel();
        let worker_config = config.clone();
        let unlink = Arc::new(AtomicBool::new(false));
        let worker_unlink = unlink.clone();
        let worker = thread::spawn(move || {
            let mut replace = Some(second);
            let mut stale = None;
            run_worker_with_metadata(
                &worker_config,
                &stop,
                &Cancellation::default(),
                IDENTITY_CHECK_INTERVAL,
                |file| {
                    let metadata = fs::symlink_metadata(file)?;
                    if metadata.ino() == first_inode
                        && let Some(second) = replace.take()
                    {
                        // Real second atomic save between lstat and descriptor validation.
                        fs::rename(second, file)?;
                        stale = Some(metadata.clone());
                    } else if let Some(old) = stale.take() {
                        // Repeat the stale sample without a new event. The same
                        // directory must retry at its deadline too.
                        return Ok(old);
                    } else if worker_unlink.swap(false, Ordering::Relaxed) {
                        fs::remove_file(file)?;
                    }
                    Ok(metadata)
                },
                |data| tx.send(data).unwrap(),
            );
        });
        let receive = || rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(receive(), Ok(parse("file:///keep Initial")));
        fs::rename(first, &source).unwrap();
        assert_eq!(receive(), Ok(parse("file:///keep Latest")));
        // A persistent malformed source must still reach the UI.
        fs::write(&source, [0]).unwrap();
        assert_eq!(receive(), Err(BookmarkError::Unavailable));
        // ENOENT after a successful lstat retries. A fresh missing path is empty.
        unlink.store(true, Ordering::Relaxed);
        fs::write(source, b"file:///keep Final").unwrap();
        assert_eq!(receive(), Ok(Vec::new()));
        drop(peer);
        worker.join().unwrap();
        fs::remove_dir_all(config).unwrap();
    }

    #[test]
    fn live_worker_recovers_after_directory_and_ancestor_replacement() {
        use std::{os::unix::fs::symlink, sync::mpsc, thread};

        let root = std::env::temp_dir().join(format!("jwm-bookmark-rearm-{}", std::process::id()));
        let config = root.join("config");
        let gtk = config.join("gtk-3.0");
        fs::create_dir(&root).unwrap();
        fs::create_dir_all(&gtk).unwrap();
        fs::write(gtk.join("bookmarks"), b"file:///before").unwrap();
        let (peer, stop) = UnixStream::pair().unwrap();
        let (tx, rx) = mpsc::channel();
        let worker_config = config.clone();
        let worker = thread::spawn(move || {
            run_worker(&worker_config, &stop, &Cancellation::default(), |data| {
                tx.send(data).unwrap();
            });
        });
        // The first publication acknowledges that the real inotify fd is armed.
        let expect = |source: &str| {
            assert_eq!(
                rx.recv_timeout(Duration::from_secs(10)).unwrap().unwrap(),
                parse(source)
            );
        };
        expect("file:///before");
        fs::rename(&gtk, root.join("retired-gtk")).unwrap();
        expect("");
        let staged = root.join("staged-gtk");
        fs::create_dir(&staged).unwrap();
        fs::write(staged.join("bookmarks"), b"file:///direct").unwrap();
        fs::rename(staged, &gtk).unwrap();
        expect("file:///direct");

        // Moving an ancestor emits no MOVE_SELF on the watched gtk-3.0.
        // Leave the old tree untouched and wait through a missing-root gap.
        fs::rename(&config, root.join("retired-config")).unwrap();
        expect("");
        let staged = root.join("staged-config");
        fs::create_dir_all(staged.join("gtk-3.0")).unwrap();
        fs::write(staged.join("gtk-3.0/bookmarks"), b"file:///ancestor").unwrap();
        symlink(&staged, &config).unwrap();
        expect("file:///ancestor");

        // A symlink can be replaced without moving either target directory.
        let alternate = root.join("alternate-config");
        fs::create_dir_all(alternate.join("gtk-3.0")).unwrap();
        fs::write(alternate.join("gtk-3.0/bookmarks"), b"file:///retargeted").unwrap();
        let next = root.join("next-link");
        symlink(&alternate, &next).unwrap();
        fs::rename(next, &config).unwrap();
        expect("file:///retargeted");
        drop(peer);
        worker.join().unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn imports_native_bookmarks_in_order_without_invalid_locations_or_duplicates() {
        let bookmarks = parse(
            "file:///tmp/space%20name 中文 名称\r\n\
             smb://server/share Network\n\
             file://server/tmp/no Remote\n\
             file:///tmp/space%20name Duplicate\n\
             file://localhost/tmp/raw-%FF\n\
             file:///tmp/not-current?query Refuse\n\
             file:///tmp/%2E%2E/out Refuse\n",
        );
        assert_eq!(bookmarks.len(), 2);
        assert_eq!(
            bookmarks[0].target,
            BookmarkTarget::Native("/tmp/space name".into())
        );
        assert_eq!(bookmarks[0].label, "中文 名称");
        let BookmarkTarget::Native(path) = &bookmarks[1].target else {
            panic!("expected a native path");
        };
        assert_eq!(path.as_os_str().as_bytes(), b"/tmp/raw-\xff");
        assert_eq!(bookmarks[1].label, r"raw-\xFF");
    }

    #[test]
    fn imports_supported_remote_bookmarks_in_order_without_credentials_or_alias_duplicates() {
        let bookmarks = parse(
            "ssh://alice@host/work%20tree Workspace\n\
             file:///tmp/local Local\n\
             sftp://alice@host/work%20tree Alias\n\
             sftp://alice:secret@host/invalid Refuse\n\
             docker://devbox/path%FF\n\
             docker://invalid/path?query Refuse\n",
        );
        let rows: Vec<_> = bookmarks
            .iter()
            .map(|bookmark| (bookmark.target.address(), bookmark.label.as_str()))
            .collect();
        assert_eq!(
            rows,
            [
                ("sftp://alice@host/work%20tree".into(), "Workspace"),
                ("/tmp/local".into(), "Local"),
                ("docker://devbox/path%FF".into(), r"path\xFF · devbox"),
            ]
        );

        let mut input: String = (0..=VISIBLE_LIMIT)
            .map(|index| format!("docker://box{index}/\n"))
            .collect();
        input.push_str("file:///still-visible\n");
        let bookmarks = parse(&input);
        assert_eq!(bookmarks.len(), VISIBLE_LIMIT + 1);
        assert_eq!(bookmarks.last().unwrap().target.address(), "/still-visible");
    }
}

#[cfg(test)]
mod resource_tests;

#[cfg(test)]
mod snapshot_tests;
