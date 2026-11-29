//! Read-only compatibility with GTK's local folder bookmarks.
use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use jwm_file_core::{Cancellation, DirectoryHandle, FileIdentity};

const VISIBLE_LIMIT: usize = 64;
const URI_LIMIT: usize = 4096;
const LABEL_LIMIT: usize = 128;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Bookmark {
    pub(super) path: PathBuf,
    pub(super) label: String,
}

pub(super) fn load(config: &Path) -> Result<Vec<Bookmark>, String> {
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
        .read_text_preview(&parent, name, expected, &Cancellation::default())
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

pub(super) fn install(config: PathBuf, open: impl Fn(PathBuf) + 'static) -> gtk4::Expander {
    use gtk4 as gtk;
    use gtk4::{glib, prelude::*};
    use std::{cell::Cell, rc::Rc, thread};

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
    let busy = Rc::new(Cell::new(false));
    expander.connect_expanded_notify(move |expander| {
        if !expander.is_expanded() || busy.replace(true) {
            return;
        }
        let Some(current) = list.upgrade() else {
            busy.set(false);
            return;
        };
        while let Some(child) = current.first_child() {
            current.remove(&child);
        }
        let status = gtk::Label::new(Some("正在读取书签…"));
        current.append(&status);
        let (send, receive) = futures_channel::oneshot::channel();
        let path = config.clone();
        let started = thread::Builder::new()
            .name("jwm-files-bookmarks".into())
            .spawn(move || {
                let _ = send.send(load(&path));
            });
        if started.is_err() {
            busy.set(false);
            status.set_text("无法启动书签读取。");
            return;
        }
        let (list, expander) = (list.clone(), expander.downgrade());
        let (busy, open) = (busy.clone(), open.clone());
        glib::MainContext::default().spawn_local(async move {
            let result = receive.await;
            busy.set(false);
            let Some(expander) = expander.upgrade() else {
                return;
            };
            if !expander.is_expanded() {
                return;
            }
            let Some(list) = list.upgrade() else {
                return;
            };
            while let Some(child) = list.first_child() {
                list.remove(&child);
            }
            match result {
                Ok(Ok(bookmarks)) if !bookmarks.is_empty() => {
                    let mut label_counts = HashMap::new();
                    for bookmark in &bookmarks {
                        *label_counts.entry(bookmark.label.clone()).or_insert(0) += 1;
                    }
                    for Bookmark { path, label } in bookmarks {
                        let text = gtk::Label::new(Some(&label));
                        text.set_xalign(0.0);
                        text.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
                        let button = gtk::Button::new();
                        button.set_widget_name("jwm-files-gtk-bookmark-row");
                        let selected = crate::native_path::path_text(&path)
                            .0
                            .escape_debug()
                            .to_string();
                        if label_counts.get(&label).copied().unwrap_or(0) > 1 {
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
                        set_accessible(&button, &label, &selected);
                        let open = open.clone();
                        button.connect_clicked(move |_| open(path.clone()));
                        list.append(&button);
                    }
                }
                Ok(Ok(_)) => list.append(&gtk::Label::new(Some("没有本地 GTK 书签。"))),
                Ok(Err(_)) | Err(_) => list.append(&gtk::Label::new(Some("无法读取 GTK 书签。"))),
            }
        });
    });
    expander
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
