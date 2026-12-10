//! Marshal a verified OpenSSH host-key prompt onto the owning GTK window.

use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

pub(super) type Decision = Arc<dyn Fn(String) -> bool + Send + Sync>;

pub(super) fn confirmation(parent: &gtk::Window, cancel: &gio::Cancellable) -> Decision {
    let parent = glib::SendWeakRef::from(parent.downgrade());
    let cancel = cancel.clone();
    Arc::new(move |fingerprint| {
        if cancel.is_cancelled() {
            return false;
        }
        let parent = parent.clone();
        let cancelled = cancel.clone();
        let expires = Instant::now() + Duration::from_secs(75);
        let (reply, answer) = mpsc::sync_channel(1);
        glib::idle_add_once(move || {
            let Some(parent) = parent.upgrade().filter(|parent| parent.is_visible()) else {
                let _ = reply.try_send(false);
                return;
            };
            if cancelled.is_cancelled() || Instant::now() >= expires {
                let _ = reply.try_send(false);
                return;
            }
            let dialog = gtk::Dialog::builder()
                .title("核对 SSH 主机指纹")
                .transient_for(&parent)
                .destroy_with_parent(true)
                .modal(true)
                .default_width(560)
                .build();
            dialog.set_widget_name("jwm-knowledge-ssh-host-key-dialog");
            let fingerprint = gtk::Label::builder()
                .label(&fingerprint)
                .selectable(true)
                .wrap(true)
                .xalign(0.0)
                .margin_start(16)
                .margin_end(16)
                .margin_top(16)
                .margin_bottom(16)
                .build();
            dialog.content_area().append(&fingerprint);
            dialog.add_button("取消连接", gtk::ResponseType::Cancel);
            dialog.add_button("确认信任", gtk::ResponseType::Accept);
            dialog.set_default_response(gtk::ResponseType::Cancel);
            let cancel = cancelled.clone();
            dialog.connect_response(move |dialog, response| {
                let confirmed = response == gtk::ResponseType::Accept
                    && !cancel.is_cancelled()
                    && Instant::now() < expires;
                let _ = reply.try_send(confirmed);
                dialog.destroy();
            });
            let weak = dialog.downgrade();
            glib::timeout_add_local(Duration::from_millis(200), move || {
                let Some(dialog) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                if cancelled.is_cancelled() || Instant::now() >= expires {
                    dialog.response(gtk::ResponseType::Cancel);
                    glib::ControlFlow::Break
                } else {
                    glib::ControlFlow::Continue
                }
            });
            dialog.present();
        });
        while !cancel.is_cancelled() && Instant::now() < expires {
            match answer.recv_timeout(Duration::from_millis(100)) {
                Ok(confirmed) => return confirmed && !cancel.is_cancelled(),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
        false
    })
}
