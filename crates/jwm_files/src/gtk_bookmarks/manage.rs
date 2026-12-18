//! Bookmark actions run filesystem work outside GTK's event loop.
use super::{BookmarkTarget, edit};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_content_ui::forms::{self, Action, Form};
use std::{path::PathBuf, rc::Rc};

fn show_result(parent: &gtk::Window, message: &str) {
    let dialog = gtk::Dialog::builder()
        .title("GTK 书签")
        .transient_for(parent)
        .modal(true)
        .build();
    dialog.set_default_width(400);
    let form = Form::in_dialog(&dialog, "dialog-warning-symbolic", "书签操作未完成", "");
    form.details(message);
    dialog.add_button("关闭", gtk::ResponseType::Close);
    dialog.connect_response(|dialog, _| dialog.destroy());
    dialog.present();
}

pub(super) fn install_row(button: &gtk::Button, config: PathBuf, target: BookmarkTarget) {
    use jwm_content_ui::menu::{self, Item};
    let weak_button = button.downgrade();
    menu::attach(
        button,
        [
            Item {
                action: true,
                label: "重命名书签…",
                icon: "document-edit-symbolic",
                widget_name: "jwm-files-bookmark-rename",
                destructive: false,
            },
            Item {
                action: false,
                label: "移除书签…",
                icon: "user-trash-symbolic",
                widget_name: "jwm-files-bookmark-remove",
                destructive: true,
            },
        ],
        move |rename| {
            let Some(parent) = weak_button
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
        },
    );
}

fn confirm(
    parent: &gtk::Window,
    config: PathBuf,
    target: BookmarkTarget,
    line: Vec<u8>,
    rename: bool,
) {
    let (title, icon, action, role, description) = if rename {
        (
            "重命名书签",
            "document-edit-symbolic",
            "保存",
            Action::Confirm,
            "仅修改书签显示的名称。",
        )
    } else {
        (
            "移除书签",
            "user-trash-symbolic",
            "移除书签",
            Action::Destructive,
            "仅移除侧栏中的书签，文件夹和内容均会保留。",
        )
    };
    let dialog = forms::dialog(parent, title, 420, "取消", action, role);
    let form = Form::in_dialog(&dialog, icon, title, description);
    let address = match &target {
        BookmarkTarget::Native(path) => crate::native_path::path_text(path).0,
        BookmarkTarget::Remote(location) => location.uri(),
    };
    form.details(&address);
    let entry = gtk::Entry::new();
    entry.set_widget_name("jwm-files-bookmark-name");
    if rename {
        let source = std::str::from_utf8(&line).unwrap_or_default();
        let label = source
            .split_once(' ')
            .map_or("", |(_, label)| label.trim_end_matches('\r'));
        entry.set_text(label);
        entry.set_max_length(super::LABEL_LIMIT as i32);
        form.field("书签名称", &entry);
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
        entry.select_region(0, -1);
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
