//! Read-only source-local move records for the folder captured on opening.
use crate::{Shared, trash_ui::display_path};
use gtk::{gio, glib, prelude::*};
use gtk4 as gtk;
use jwm_file_core::{MOVE_INTENT_SLOTS, MoveIntentSlot, inventory_move_intents};
use std::{cell::Cell, rc::Rc};

pub(super) const TITLE: &str = "JWM Files · 本目录移动记录";

fn label(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.set_xalign(0.0);
    label.set_wrap(true);
    label
}

fn render(
    rows: &gtk::Box,
    status: &gtk::Label,
    slots: [MoveIntentSlot; MOVE_INTENT_SLOTS as usize],
) {
    let mut used = 0;
    for (number, slot) in slots.into_iter().enumerate() {
        let detail = match slot {
            MoveIntentSlot::Free => continue,
            MoveIntentSlot::Unpublished => "尚未写完，可能仍在写入".into(),
            MoveIntentSlot::Historical(record) => format!(
                "历史记录：{} → {}",
                display_path(&record.source_name),
                display_path(&record.destination_name),
            ),
            MoveIntentSlot::UnverifiedParent => "源目录身份不匹配，未验证".into(),
            MoveIntentSlot::Occupied => "无法读取或未知占用".into(),
        };
        used += 1;
        rows.append(&label(&format!("{:02}  {detail}", number + 1)));
    }
    status.set_text(&format!("已占用 {used}/{MOVE_INTENT_SLOTS}"));
    if used == 0 {
        rows.append(&label("本目录暂无移动记录。"));
    }
}

pub(super) fn install(parent: &gtk::ApplicationWindow, state: &Shared, notice: &gtk::Label) {
    let action = gio::SimpleAction::new("move-intent-inventory", None);
    let weak_parent = parent.downgrade();
    let weak_state = Rc::downgrade(state);
    let weak_notice = notice.downgrade();
    let popup = glib::WeakRef::<gtk::Window>::new();
    let busy = Rc::new(Cell::new(false));
    action.connect_activate(move |_, _| {
        let Some((parent, state)) = weak_parent.upgrade().zip(weak_state.upgrade()) else {
            return;
        };
        if let Some(window) = popup.upgrade().filter(|window| window.is_visible()) {
            window.present();
            return;
        }
        let captured = {
            let browser = state.borrow();
            if browser.pending.is_some() {
                None
            } else {
                browser
                    .parent
                    .clone()
                    .map(|directory| (directory, browser.path().clone()))
            }
        };
        let Some((directory, shown)) = captured else {
            if let Some(notice) = weak_notice.upgrade() {
                notice.set_text("请在本地目录加载完成后查看移动记录。");
            }
            return;
        };

        let window = gtk::Window::builder()
            .title(TITLE)
            .default_width(640)
            .default_height(360)
            .modal(true)
            .transient_for(&parent)
            .destroy_with_parent(true)
            .build();
        window.set_application(parent.application().as_ref());
        popup.set(Some(&window));

        let pane = gtk::Box::new(gtk::Orientation::Vertical, 10);
        pane.set_margin_top(12);
        pane.set_margin_bottom(12);
        pane.set_margin_start(12);
        pane.set_margin_end(12);
        pane.append(&label(&format!(
            "源目录：{}",
            display_path(shown.as_os_str())
        )));
        pane.append(&label("仅查看此目录，不检查目标，不恢复或删除文件。"));

        let status = label("");
        status.set_hexpand(true);
        let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let refresh = gtk::Button::with_label("刷新移动记录");
        let close = gtk::Button::with_label("关闭");
        toolbar.append(&status);
        toolbar.append(&refresh);
        toolbar.append(&close);
        pane.append(&toolbar);

        let rows = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let scroll = gtk::ScrolledWindow::builder()
            .hexpand(true)
            .vexpand(true)
            .child(&rows)
            .build();
        pane.append(&scroll);
        window.set_child(Some(&pane));

        let close_window = window.downgrade();
        close.connect_clicked(move |_| {
            if let Some(window) = close_window.upgrade() {
                window.close();
            }
        });
        let keys = gtk::EventControllerKey::new();
        let escape_window = window.downgrade();
        keys.connect_key_pressed(move |_, key, _, _| {
            if key == gtk::gdk::Key::Escape
                && let Some(window) = escape_window.upgrade()
            {
                window.close();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        window.add_controller(keys);

        let window_ref = window.downgrade();
        let rows_ref = rows.downgrade();
        let status_ref = status.downgrade();
        let busy = busy.clone();
        refresh.connect_clicked(move |refresh| {
            let Some((rows, status)) = rows_ref.upgrade().zip(status_ref.upgrade()) else {
                return;
            };
            if busy.replace(true) {
                status.set_text("已有一次读取正在进行，请稍后刷新。");
                return;
            }
            while let Some(row) = rows.first_child() {
                rows.remove(&row);
            }
            status.set_text("正在读取移动记录…");
            let (send, receive) = futures_channel::oneshot::channel();
            let (directory, shown) = (directory.clone(), shown.clone());
            let worker = std::thread::Builder::new()
                .name("jwm-files-move-inventory".into())
                .spawn(move || {
                    let _ = send.send(inventory_move_intents(&directory, &shown));
                });
            if worker.is_err() {
                busy.set(false);
                status.set_text("无法启动移动记录读取。");
                return;
            }
            refresh.set_sensitive(false);
            let (window, rows, status, refresh, busy) = (
                window_ref.clone(),
                rows.downgrade(),
                status.downgrade(),
                refresh.downgrade(),
                busy.clone(),
            );
            glib::spawn_future_local(async move {
                let result = receive.await;
                busy.set(false);
                if !window.upgrade().is_some_and(|window| window.is_visible()) {
                    return;
                }
                let (Some(rows), Some(status), Some(refresh)) =
                    (rows.upgrade(), status.upgrade(), refresh.upgrade())
                else {
                    return;
                };
                refresh.set_sensitive(true);
                match result {
                    Ok(Ok(slots)) => render(&rows, &status, slots),
                    _ => status.set_text("无法安全读取此目录的移动记录。"),
                }
            });
        });
        window.present();
        refresh.emit_clicked();
    });
    parent.add_action(&action);
}
