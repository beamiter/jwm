//! Load one bounded GTK bookmark snapshot after presenting the commands.
//! A late snapshot can only update the original dialog.
use super::{BookmarkTarget, CommandEntry, CommandTarget, Language};
use crate::gtk_bookmarks::{self, Bookmark};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_content_ui::PaletteUpdates;
use jwm_file_core::Cancellation;
use std::{path::PathBuf, rc::Rc};

type Places = Vec<(&'static str, PathBuf)>;

fn bookmark_commands(
    bookmarks: Vec<Bookmark>,
    places: &Places,
    lang: Language,
) -> Vec<CommandEntry> {
    bookmarks
        .into_iter()
        .filter_map(|bookmark| {
            let target = bookmark.target;
            let (display, icon) = match &target {
                BookmarkTarget::Native(path) => {
                    if places.iter().any(|(_, standard)| standard == path) {
                        return None;
                    }
                    (
                        jwm_file_core::display_native_name(path.as_os_str()),
                        "user-bookmarks-symbolic",
                    )
                }
                BookmarkTarget::Remote(_) => (target.address(), "folder-remote-symbolic"),
            };
            let name = bookmark.label;
            Some(CommandEntry {
                title: match lang {
                    Language::Chinese => format!("书签：{name}"),
                    Language::English => format!("Bookmark {name}"),
                },
                subtitle: Some(display.clone()),
                category: "书签",
                icon,
                shortcut: None,
                keywords: format!("bookmark folder 书签 收藏 {name} {display}"),
                target: CommandTarget::Navigate(target),
            })
        })
        .collect()
}

pub(super) fn append_bookmarks(
    dialog: &gtk::Window,
    places: &Rc<Places>,
    updates: PaletteUpdates<'static, CommandEntry>,
    lang: Language,
) {
    let cancel = Cancellation::default();
    // GtkWindow::destroy unmaps a retained window without necessarily
    // emitting notify::visible. Revoke its read at that point.
    dialog.connect_unmap({
        let cancel = cancel.clone();
        move |window| {
            if !window.is_visible() {
                cancel.cancel();
            }
        }
    });
    let config = glib::user_config_dir();
    #[cfg(test)]
    let config = probe::ROOT
        .with_borrow(|root| root.clone())
        .unwrap_or(config);
    let places = Rc::downgrade(places);
    let read = gio::spawn_blocking({
        let cancel = cancel.clone();
        move || gtk_bookmarks::read_snapshot(&config, &cancel)
    });
    glib::spawn_future_local(async move {
        let Ok(bookmarks) = read.await else { return };
        #[cfg(test)]
        probe::wait(&cancel).await;
        if cancel.check().is_ok()
            && let Some(places) = places.upgrade()
        {
            updates.append(bookmark_commands(bookmarks, &places, lang));
        }
    });
}

#[cfg(test)]
pub(super) mod probe {
    use super::*;
    use std::{
        cell::{Cell, RefCell},
        time::Duration,
    };

    thread_local! {
        pub(in crate::command_palette) static ROOT: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
        pub(in crate::command_palette) static HOLD: Cell<bool> = const { Cell::new(false) };
        pub(in crate::command_palette) static HELD: Cell<u32> = const { Cell::new(0) };
    }

    pub(super) async fn wait(cancel: &Cancellation) {
        if HOLD.get() {
            HELD.set(HELD.get() + 1);
            while HOLD.get() && cancel.check().is_ok() {
                glib::timeout_future(Duration::from_millis(10)).await;
            }
            HELD.set(HELD.get() - 1);
        }
    }
}
