//! Save an explicit OpenSSH command and its authorized directory.

use super::{Session, parse_root};
use crate::profile_route;
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_knowledge::{ssh_profile::Profile, store::Store};
use std::rc::Rc;

pub(super) fn button() -> gtk::Button {
    let button = gtk::Button::with_label("SSH 命令…");
    button.set_widget_name("jwm-knowledge-ssh-command");
    button
}

pub(super) fn present(session: &Rc<Session>) {
    let Some(parent) = session.window.upgrade() else {
        return;
    };
    let selected = session
        .saved
        .active_id()
        .map(String::from)
        .or_else(|| session.root.borrow().as_ref().map(|root| root.uri()));
    let profile = selected.and_then(|uri| session.ssh_profiles.borrow().get(&uri).cloned());
    let dialog = gtk::Dialog::builder()
        .title("SSH 知识来源")
        .transient_for(&parent)
        .destroy_with_parent(true)
        .modal(true)
        .default_width(600)
        .build();
    dialog.set_widget_name("jwm-knowledge-ssh-command-dialog");
    crate::browser_chrome::style(&dialog);
    let form = gtk::Box::new(gtk::Orientation::Vertical, 8);
    form.set_margin_start(12);
    form.set_margin_end(12);
    form.set_margin_top(12);
    form.set_margin_bottom(12);
    let command = gtk::Entry::builder()
        .placeholder_text("ssh -p 2222 -i ~/.ssh/key -J jump user@host")
        .max_length(8192)
        .build();
    command.set_widget_name("jwm-knowledge-ssh-command-input");
    let directory = gtk::Entry::builder()
        .placeholder_text("/absolute/source/directory")
        .max_length(4096)
        .build();
    directory.set_widget_name("jwm-knowledge-ssh-directory-input");
    let password = gtk::PasswordEntry::builder()
        .placeholder_text("可留空")
        .show_peek_icon(true)
        .build();
    password.set_widget_name("jwm-knowledge-ssh-session-password");
    for (title, widget) in [
        ("SSH 连接命令", command.upcast_ref::<gtk::Widget>()),
        ("远程来源目录", directory.upcast_ref::<gtk::Widget>()),
        ("会话密码", password.upcast_ref::<gtk::Widget>()),
    ] {
        let label = gtk::Label::new(Some(title));
        label.set_xalign(0.0);
        crate::browser_chrome::accessible_text(widget, title, None);
        form.append(&label);
        form.append(widget);
    }
    if let Some(profile) = profile {
        command.set_text(&profile.command());
        directory.set_text(profile.root());
    }
    let status = gtk::Label::builder().wrap(true).xalign(0.0).build();
    status.set_widget_name("jwm-knowledge-ssh-command-status");
    form.append(&status);
    dialog.content_area().append(&form);
    dialog.add_button("取消", gtk::ResponseType::Cancel);
    dialog.add_button("保存并扫描", gtk::ResponseType::Accept);
    dialog.set_default_response(gtk::ResponseType::Accept);
    let weak = Rc::downgrade(session);
    dialog.connect_response(move |dialog, response| {
        if response != gtk::ResponseType::Accept {
            password.set_text("");
            dialog.destroy();
            return;
        }
        let profile = match Profile::parse(command.text().as_str(), directory.text().as_str()) {
            Ok(profile) => profile,
            Err(error) => {
                status.set_text(&format!("无法读取 SSH 命令。{error}"));
                return;
            }
        };
        let secret = password.text();
        if secret.len() > 4096 || secret.contains(['\0', '\r', '\n']) {
            status.set_text("SSH 密码格式无效。");
            return;
        }
        let Some(session) = weak.upgrade() else {
            dialog.destroy();
            return;
        };
        password.set_text("");
        dialog.destroy();
        let alias = profile.alias();
        let space = session.space;
        let weak = Rc::downgrade(&session);
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || {
                Store::from_environment()?.add_ssh_profile(space, &profile)
            })
            .await;
            let Some(session) = weak.upgrade() else {
                return;
            };
            let uri = match result {
                Ok(Ok(uri)) => uri,
                Ok(Err(error)) => {
                    session
                        .status
                        .set_text(&format!("无法保存 SSH 来源。{error}"));
                    return;
                }
                Err(_) => {
                    session.status.set_text("无法保存 SSH 来源。");
                    return;
                }
            };
            if let Err(error) = profile_route::set_password(&alias, &secret) {
                session.status.set_text(&error);
                return;
            }
            session.load_saved(Some(uri.clone()));
            let Some(parent) = session.window.upgrade() else {
                return;
            };
            session.stop();
            let epoch = session.epoch.get();
            let cancel = gio::Cancellable::new();
            session.pending.replace(Some(cancel.clone()));
            session.cancel.set_sensitive(true);
            session.status.set_text("正在验证 SSH 连接…");
            let weak = Rc::downgrade(&session);
            drop(session);
            let connected = profile_route::confirm_connection(&uri, &parent, &cancel).await;
            let Some(session) = weak
                .upgrade()
                .filter(|session| session.epoch.get() == epoch)
            else {
                return;
            };
            session.pending.take();
            session.cancel.set_sensitive(false);
            if let Some(view) = session.view.upgrade() {
                view.remote_sources_changed(space);
            }
            match connected {
                Ok(()) => {
                    if let Ok(root) = parse_root(&uri) {
                        session.open_saved_root(root);
                    }
                }
                Err(error) => session
                    .status
                    .set_text(&format!("无法连接 SSH 来源。{error}")),
            }
        });
    });
    dialog.present();
}

#[cfg(test)]
mod tests;
