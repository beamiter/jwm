//! Read-only compatibility with GTK's local folder bookmarks.
use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    fs, io,
    os::unix::{fs::MetadataExt, net::UnixStream},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use jwm_file_core::{Cancellation, DirectoryHandle, DirectoryWatch, FileIdentity};

use crate::wake::Wake;

const VISIBLE_LIMIT: usize = 64;
const URI_LIMIT: usize = 4096;
const LABEL_LIMIT: usize = 128;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Bookmark {
    pub(super) path: PathBuf,
    pub(super) label: String,
}

type Snapshot = Result<Vec<Bookmark>, String>;

fn load(config: &Path, cancel: &Cancellation) -> Snapshot {
    let parent = config.join("gtk-3.0");
    let name = OsStr::new("bookmarks");
    let file = parent.join(name);
    let metadata = match fs::symlink_metadata(&file) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.to_string()),
    };
    if !metadata.is_file() {
        return Err("bookmark source is not a regular file".into());
    }
    let expected = FileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    };
    let handle = DirectoryHandle::open(&parent).map_err(|error| error.to_string())?;
    let data = handle
        .read_text_preview(&parent, name, expected, cancel)
        .map_err(|error| error.to_string())?;
    if data.truncated {
        return Err("bookmark source exceeds the supported size".into());
    }
    Ok(parse(&data.text))
}

fn parse(text: &str) -> Vec<Bookmark> {
    let mut seen = HashSet::new();
    text.lines()
        .filter_map(|line| {
            let (uri, label) = line.split_once(' ').unwrap_or((line, ""));
            let path = crate::native_path::local_file_uri(uri, URI_LIMIT).ok()?;
            if !seen.insert(path.clone()) {
                return None;
            }
            let label = label.trim();
            let label = if label.is_empty() {
                path.file_name()
                    .unwrap_or(path.as_os_str())
                    .to_string_lossy()
                    .chars()
                    .take(LABEL_LIMIT)
                    .collect::<String>()
            } else {
                label.chars().take(LABEL_LIMIT).collect::<String>()
            };
            let label = label.escape_debug().to_string();
            Some(Bookmark { path, label })
        })
        .take(VISIBLE_LIMIT)
        .collect()
}

struct Armed {
    watch: DirectoryWatch,
    identity: FileIdentity,
    child: &'static str,
}

fn watch_target(config: &Path, parent: &Path) -> io::Result<(DirectoryHandle, &'static str)> {
    match DirectoryHandle::open(parent) {
        Ok(handle) => Ok((handle, "bookmarks")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Ok((DirectoryHandle::open(config)?, "gtk-3.0"))
        }
        Err(error) => Err(error),
    }
}

fn snapshot(config: &Path, parent: &Path, cancel: &Cancellation) -> (Snapshot, Option<Armed>) {
    for _ in 0..4 {
        let Some(watched) = watch_target(config, parent)
            .and_then(|(handle, child)| {
                Ok(Armed {
                    watch: DirectoryWatch::new(&handle)?,
                    identity: handle.identity(),
                    child,
                })
            })
            .ok()
        else {
            return (load(config, cancel), None);
        };
        let data = load(config, cancel);
        if cancel.check().is_err() {
            return (data, None);
        }
        // Arm before reading and verify we watched the current generation
        // of the right directory. A queued inotify event covers later moves.
        if watch_target(config, parent).is_ok_and(|(handle, child)| {
            child == watched.child && handle.identity() == watched.identity
        }) {
            return (data, Some(watched));
        }
    }
    (Err("bookmark directory changed repeatedly".into()), None)
}

fn run_worker(
    config: &Path,
    stop: &UnixStream,
    cancel: &Cancellation,
    mut publish: impl FnMut(Snapshot),
) {
    let parent = config.join("gtk-3.0");
    let mut previous = None;
    while cancel.check().is_ok() {
        let (data, armed) = snapshot(config, &parent, cancel);
        if cancel.check().is_err() {
            return;
        }
        if previous.as_ref() != Some(&data) {
            previous = Some(data.clone());
            publish(data);
        }
        let Some(armed) = armed else {
            return;
        };
        if !matches!(
            armed
                .watch
                .wait_for_child_change(stop, OsStr::new(armed.child)),
            Ok(Some(_))
        ) {
            return;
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

pub(super) fn install(config: PathBuf, open: impl Fn(PathBuf) + 'static) -> gtk4::Expander {
    use gtk4 as gtk;
    use gtk4::{glib, prelude::*};
    use std::{cell::RefCell, rc::Rc, thread};

    let expander = gtk::Expander::new(Some("GTK 书签"));
    expander.set_widget_name("jwm-files-gtk-bookmarks");
    expander.set_tooltip_text(Some("只读本地文件夹书签，不会修改 GTK 设置"));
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
        let started = thread::Builder::new()
            .name("jwm-files-bookmarks".into())
            .spawn(move || {
                run_worker(&path, &worker_stop, &worker_cancel, |data| {
                    *worker_latest.lock().expect("bookmark snapshot poisoned") = Some(data);
                    wake.signal();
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
        let (list, open, pane) = (list.clone(), open.clone(), expander.downgrade());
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
                    render(&pane, &list, &open, &mut rows, data);
                }
            }
        });
    });
    expander
}

struct BookmarkRow {
    button: gtk4::Button,
    label: String,
    show_location: bool,
}

fn render(
    pane: &gtk4::Expander,
    list: &gtk4::Box,
    open: &std::rc::Rc<impl Fn(PathBuf) + 'static>,
    rows: &mut HashMap<PathBuf, BookmarkRow>,
    result: Snapshot,
) {
    use gtk4 as gtk;
    use gtk4::prelude::*;

    let (bookmarks, status) = match result {
        Ok(bookmarks) if !bookmarks.is_empty() => (bookmarks, None),
        Ok(_) => (Vec::new(), Some("没有本地 GTK 书签。")),
        Err(_) => (Vec::new(), Some("无法读取 GTK 书签。")),
    };
    let incoming: HashSet<_> = bookmarks
        .iter()
        .map(|bookmark| bookmark.path.as_path())
        .collect();
    // A surviving target keeps its very same widget (and keyboard focus).
    // Never let GTK move the focus from a deleted row to an arbitrary sibling.
    if rows
        .iter()
        .any(|(path, row)| row.button.is_focus() && !incoming.contains(path.as_path()))
    {
        pane.grab_focus();
    }
    if let Some(child) = list.first_child()
        && child.is::<gtk::Label>()
    {
        list.remove(&child);
    }

    drop(incoming);
    let mut counts = HashMap::new();
    for bookmark in &bookmarks {
        *counts.entry(bookmark.label.clone()).or_insert(0) += 1;
    }
    let mut previous: Option<gtk::Button> = None;
    let mut next = HashMap::with_capacity(bookmarks.len());
    for Bookmark { path, label } in bookmarks {
        let show_location = counts.get(&label).copied().unwrap_or(0) > 1;
        let row = if let Some(mut row) = rows.remove(&path) {
            if row.label != label || row.show_location != show_location {
                update_row(&row.button, &path, &label, show_location);
                row.label = label;
                row.show_location = show_location;
            }
            list.reorder_child_after(&row.button, previous.as_ref());
            row
        } else {
            let button = gtk::Button::new();
            button.set_widget_name("jwm-files-gtk-bookmark-row");
            update_row(&button, &path, &label, show_location);
            let (open, destination) = (open.clone(), path.clone());
            button.connect_clicked(move |_| open(destination.clone()));
            list.insert_child_after(&button, previous.as_ref());
            BookmarkRow {
                button,
                label,
                show_location,
            }
        };
        previous = Some(row.button.clone());
        next.insert(path, row);
    }
    for (_, row) in rows.drain() {
        list.remove(&row.button);
    }
    *rows = next;
    if let Some(status) = status {
        list.append(&gtk::Label::new(Some(status)));
    }
}

fn update_row(button: &gtk4::Button, path: &Path, label: &str, show_location: bool) {
    use gtk4 as gtk;
    use gtk4::prelude::*;

    let text = gtk::Label::new(Some(label));
    text.set_xalign(0.0);
    text.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    let selected = crate::native_path::path_text(path)
        .0
        .escape_debug()
        .to_string();
    if show_location {
        let row = gtk::Box::new(gtk::Orientation::Vertical, 2);
        row.append(&text);
        let location = gtk::Label::new(Some(&selected));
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
    set_accessible(button, label, &selected);
}

fn set_accessible(button: &gtk4::Button, label: &str, location: &str) {
    use glib::translate::ToGlibPtr;
    use gtk4::{ffi, glib, prelude::*};

    // The high-level gtk-rs helper requires newer features than our GTK 4.0 floor.
    #[link(name = "gtk-4")]
    unsafe extern "C" {
        fn gtk_accessible_update_property_value(
            accessible: *mut ffi::GtkAccessible,
            number: std::ffi::c_int,
            properties: *mut ffi::GtkAccessibleProperty,
            values: *const glib::gobject_ffi::GValue,
        );
    }

    for (mut property, text) in [
        (ffi::GTK_ACCESSIBLE_PROPERTY_LABEL, label),
        (ffi::GTK_ACCESSIBLE_PROPERTY_DESCRIPTION, location),
    ] {
        let value = text.to_value();
        // SAFETY: button implements GtkAccessible; GTK borrows exactly one
        // typed string GValue and the matching property for the call.
        unsafe {
            gtk_accessible_update_property_value(
                button.as_ptr().cast(),
                1,
                &mut property,
                value.to_glib_none().0,
            );
        }
    }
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
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;

    #[test]
    fn imports_native_bookmarks_in_order_without_remote_or_duplicates() {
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
        assert_eq!(bookmarks[0].path, Path::new("/tmp/space name"));
        assert_eq!(bookmarks[0].label, "中文 名称");
        assert_eq!(bookmarks[1].path.as_os_str().as_bytes(), b"/tmp/raw-\xff");
    }
}
