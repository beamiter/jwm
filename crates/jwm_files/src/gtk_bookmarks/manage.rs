//! Bookmark actions run filesystem work outside GTK's event loop.
use super::{BookmarkTarget, edit};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{path::PathBuf, rc::Rc};

fn show_result(parent: &gtk::Window, message: &str) {
    let dialog = gtk::Dialog::builder()
        .title("GTK 书签")
        .transient_for(parent)
        .modal(true)
        .build();
    let text = gtk::Label::new(Some(message));
    text.set_wrap(true);
    text.set_margin_top(16);
    text.set_margin_bottom(16);
    text.set_margin_start(16);
    text.set_margin_end(16);
    dialog.content_area().append(&text);
    dialog.add_button("关闭", gtk::ResponseType::Close);
    dialog.connect_response(|dialog, _| dialog.destroy());
    dialog.present();
}

pub(super) fn install_row(button: &gtk::Button, config: PathBuf, target: BookmarkTarget) {
    let menu = gtk::Popover::new();
    menu.set_parent(button);
    let actions = gtk::Box::new(gtk::Orientation::Vertical, 3);
    for (label, rename) in [("重命名书签…", true), ("移除书签…", false)] {
        let action = gtk::Button::with_label(label);
        action.set_widget_name(if rename {
            "jwm-files-bookmark-rename"
        } else {
            "jwm-files-bookmark-remove"
        });
        let (config, target, button, menu) = (
            config.clone(),
            target.clone(),
            button.downgrade(),
            menu.downgrade(),
        );
        action.connect_clicked(move |_| {
            if let Some(menu) = menu.upgrade() {
                menu.popdown();
            }
            let Some(parent) = button
                .upgrade()
                .and_then(|button| button.root())
                .and_downcast::<gtk::Window>()
            else {
                return;
            };
            let (config, target, weak_parent) =
                (config.clone(), target.clone(), parent.downgrade());
            glib::spawn_future_local(async move {
                let lookup_config = config.clone();
                let lookup_target = target.clone();
                let snapshot =
                    gio::spawn_blocking(move || edit::selected(&lookup_config, &lookup_target))
                        .await;
                let Some(parent) = weak_parent.upgrade() else {
                    return;
                };
                match snapshot {
                    Ok(Ok(line)) => confirm(&parent, config, target, line, rename),
                    Ok(Err(error)) => show_result(&parent, &error.to_string()),
                    Err(_) => show_result(&parent, "无法读取书签，请重新操作。"),
                }
            });
        });
        actions.append(&action);
    }
    menu.set_child(Some(&actions));
    let right = gtk::GestureClick::new();
    right.set_button(3);
    let weak_menu = menu.downgrade();
    right.connect_pressed(move |_, _, _, _| {
        if let Some(menu) = weak_menu.upgrade() {
            menu.popup();
        }
    });
    button.add_controller(right);
    let keys = gtk::EventControllerKey::new();
    let weak_menu = menu.downgrade();
    keys.connect_key_pressed(move |_, key, _, modifiers| {
        if key == gtk::gdk::Key::Menu
            || (key == gtk::gdk::Key::F10 && modifiers.contains(gtk::gdk::ModifierType::SHIFT_MASK))
        {
            if let Some(menu) = weak_menu.upgrade() {
                menu.popup();
            }
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    button.add_controller(keys);
    button.connect_destroy(move |_| menu.unparent());
}

fn confirm(
    parent: &gtk::Window,
    config: PathBuf,
    target: BookmarkTarget,
    line: Vec<u8>,
    rename: bool,
) {
    let dialog = gtk::Dialog::builder()
        .title(if rename {
            "重命名书签"
        } else {
            "移除书签"
        })
        .transient_for(parent)
        .modal(true)
        .build();
    let cancel = dialog.add_button("取消", gtk::ResponseType::Cancel);
    dialog.add_button(
        if rename { "保存" } else { "移除书签" },
        gtk::ResponseType::Accept,
    );
    dialog.set_default_response(gtk::ResponseType::Cancel);
    let box_ = dialog.content_area();
    let address = match &target {
        BookmarkTarget::Native(path) => crate::native_path::path_text(path).0,
        BookmarkTarget::Remote(location) => location.uri(),
    };
    let label = gtk::Label::new(Some(&address));
    label.set_wrap(true);
    label.set_selectable(true);
    label.set_margin_top(12);
    label.set_margin_bottom(12);
    label.set_margin_start(16);
    label.set_margin_end(16);
    box_.append(&label);
    let entry = gtk::Entry::new();
    entry.set_widget_name("jwm-files-bookmark-name");
    if rename {
        let source = std::str::from_utf8(&line).unwrap_or_default();
        let label = source
            .split_once(' ')
            .map_or("", |(_, label)| label.trim_end_matches('\r'));
        entry.set_text(label);
        entry.set_max_length(super::LABEL_LIMIT as i32);
        entry.set_margin_start(16);
        entry.set_margin_end(16);
        entry.set_margin_bottom(12);
        box_.append(&entry);
    }
    let busy = Rc::new(std::cell::Cell::new(false));
    let response_entry = entry.clone();
    dialog.connect_response(move |dialog, response| {
        if busy.get() {
            return;
        }
        if response != gtk::ResponseType::Accept {
            dialog.destroy();
            return;
        }
        busy.set(true);
        dialog.set_sensitive(false);
        let (config, target, line, label, dialog) = (
            config.clone(),
            target.clone(),
            line.clone(),
            response_entry.text().to_string(),
            dialog.downgrade(),
        );
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || {
                let change = if rename {
                    edit::Change::Rename {
                        line: &line,
                        label: &label,
                    }
                } else {
                    edit::Change::Remove { line: &line }
                };
                edit::apply(&config, &target, change)
            })
            .await;
            if let Some(dialog) = dialog.upgrade() {
                let parent = dialog.transient_for();
                dialog.destroy();
                if let Some(parent) = parent.filter(|parent| parent.is_visible()) {
                    match result {
                        Ok(Ok(_)) => {}
                        Ok(Err(error)) => show_result(&parent, &error.to_string()),
                        Err(_) => show_result(&parent, "无法保存书签，请重新操作。"),
                    }
                }
            }
        });
    });
    dialog.present();
    if rename {
        entry.grab_focus();
    } else {
        cancel.grab_focus();
    }
}

pub(crate) fn install_actions(
    window: &gtk::ApplicationWindow,
    state: &crate::Shared,
    status: &gtk::Label,
) {
    let action = gio::SimpleAction::new("bookmark-current-folder", None);
    let (state, status) = (Rc::downgrade(state), status.downgrade());
    action.connect_activate(move |_, _| {
        let (Some(state), Some(status)) = (state.upgrade(), status.upgrade()) else {
            return;
        };
        let browser = state.borrow();
        if browser.in_knowledge() {
            return;
        }
        let parent = browser.parent.clone();
        let target = if let Some(remote) = &browser.tabs.active().remote {
            (browser.remote_pending.is_none() && browser.remote_view.has_listing())
                .then(|| BookmarkTarget::Remote(remote.location().clone()))
        } else {
            (parent.is_some() && browser.pending.is_none())
                .then(|| BookmarkTarget::Native(browser.path().clone()))
        };
        let Some(target) = target else {
            status.set_text("请等目录加载完成后再添加书签。");
            return;
        };
        let config = glib::user_config_dir();
        drop(browser);
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || {
                if let BookmarkTarget::Native(path) = &target
                    && !parent.is_some_and(|parent| {
                        jwm_file_core::DirectoryHandle::open(path)
                            .is_ok_and(|current| current.identity() == parent.identity())
                    })
                {
                    return Err(std::io::Error::other("目录已变化，请重新打开后添加书签。"));
                }
                edit::apply(&config, &target, edit::Change::Add)
            })
            .await;
            status.set_text(&match result {
                Ok(Ok(true)) => "已添加到 GTK 书签。".into(),
                Ok(Ok(false)) => "此目录已在 GTK 书签中。".into(),
                Ok(Err(error)) => format!("无法添加书签：{error}"),
                Err(_) => "无法添加书签，请重试。".into(),
            });
        });
    });
    window.add_action(&action);
    if let Some(app) = window.application() {
        app.set_accels_for_action("win.bookmark-current-folder", &["<Control>d"]);
    }
}
