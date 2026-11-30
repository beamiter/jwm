//! Read-only source-local move records for the folder captured on opening.
use crate::{Shared, trash_ui::display_path};
use gtk::{gio, glib, prelude::*};
use gtk4 as gtk;
use jwm_file_core::{
    Cancellation, ContentMatch, ContentVerifyError, DirectoryHandle, MOVE_INTENT_SLOTS, MoveIntent,
    MoveIntentSlot, inventory_move_intents, review_move_intent_contents,
};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    sync::Arc,
};

pub(super) const TITLE: &str = "JWM Files · 本目录移动记录";

fn label(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.set_xalign(0.0);
    label.set_wrap(true);
    label
}

#[derive(Clone)]
struct Review {
    directory: Arc<DirectoryHandle>,
    shown: PathBuf,
    window: glib::WeakRef<gtk::Window>,
    generation: Rc<Cell<u64>>,
    gate: gio::SimpleAction,
    cancel: Rc<RefCell<Option<Cancellation>>>,
}

impl Review {
    fn row(&self, number: u8, record: MoveIntent, detail: &str) -> gtk::Box {
        let row = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let button = gtk::Button::with_label("比较此记录的文件内容");
        button.set_halign(gtk::Align::Start);
        self.gate
            .bind_property("enabled", &button, "sensitive")
            .sync_create()
            .build();
        let result = label("");
        row.append(&label(detail));
        row.append(&label(&format!(
            "记录中的目标目录：{}",
            display_path(record.destination_path.as_os_str())
        )));
        row.append(&button);
        row.append(&result);
        let controls = self.clone();
        let result = result.downgrade();
        button.connect_clicked(move |_| controls.start(number, record.clone(), &result));
        row
    }

    fn start(&self, slot: u8, record: MoveIntent, result: &glib::WeakRef<gtk::Label>) {
        let Some(label) = result.upgrade() else {
            return;
        };
        if !self.gate.is_enabled()
            || !self
                .window
                .upgrade()
                .is_some_and(|window| window.is_visible())
            || label.root().is_none()
        {
            return;
        }
        self.gate.set_enabled(false);
        let generation = self.generation.get();

        let token = Cancellation::default();
        let worker_token = token.clone();
        let (send, receive) = futures_channel::oneshot::channel();
        let (directory, shown) = (self.directory.clone(), self.shown.clone());
        #[cfg(test)]
        let barrier = NEXT_REVIEW_BARRIER.with(|next| next.borrow_mut().take());
        let worker = std::thread::Builder::new()
            .name("jwm-files-move-review".into())
            .spawn(move || {
                #[cfg(test)]
                if let Some((ready, release)) = barrier {
                    let _ = ready.send(());
                    let _ = release.recv_timeout(std::time::Duration::from_secs(20));
                }
                let _ = send.send(review_move_intent_contents(
                    &directory,
                    &shown,
                    slot,
                    &record,
                    &worker_token,
                ));
            });
        if worker.is_err() {
            self.gate.set_enabled(true);
            label.set_text("无法启动内容比较。");
            return;
        }

        *self.cancel.borrow_mut() = Some(token);
        label.set_text("正在比较文件内容…");
        let (controls, result) = (self.clone(), result.clone());
        glib::spawn_future_local(async move {
            let outcome = receive.await;
            let _ = controls.cancel.borrow_mut().take();
            controls.gate.set_enabled(true);
            if generation != controls.generation.get()
                || !controls
                    .window
                    .upgrade()
                    .is_some_and(|window| window.is_visible())
            {
                return;
            }
            if let Some(label) = result.upgrade() {
                label.set_text(match outcome {
                    Ok(Ok(ContentMatch::Equal)) => "本次检查内容一致，不代表可以删除或恢复。",
                    Ok(Ok(ContentMatch::Different)) => "本次检查内容不同。",
                    Ok(Err(ContentVerifyError::Cancelled)) => "已取消比较。",
                    _ => "无法安全比较：记录或文件已变化、离线或无法读取。",
                });
            }
        });
    }
}

fn render(
    rows: &gtk::Box,
    status: &gtk::Label,
    slots: [MoveIntentSlot; MOVE_INTENT_SLOTS as usize],
    review: &Review,
) {
    let mut used = 0;
    for (number, slot) in slots.into_iter().enumerate() {
        let heading = number + 1;
        let detail = match slot {
            MoveIntentSlot::Free => continue,
            MoveIntentSlot::Unpublished => "尚未写完，可能仍在写入",
            MoveIntentSlot::Historical(record) => {
                let detail = format!(
                    "{heading:02}  历史记录：{} → {}",
                    display_path(&record.source_name),
                    display_path(&record.destination_name),
                );
                rows.append(&review.row(number as u8, record, &detail));
                used += 1;
                continue;
            }
            MoveIntentSlot::UnverifiedParent => "源目录身份不匹配，未验证",
            MoveIntentSlot::Occupied => "无法读取或未知占用",
        };
        used += 1;
        rows.append(&label(&format!("{heading:02}  {detail}")));
    }
    status.set_text(&format!("已占用 {used}/{MOVE_INTENT_SLOTS}"));
    if used == 0 {
        rows.append(&label("本目录暂无移动记录。"));
    }
}

#[cfg(test)]
type ReviewBarrier = (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);

#[cfg(test)]
thread_local! {
    static NEXT_REVIEW_BARRIER: RefCell<Option<ReviewBarrier>> = const { RefCell::new(None) };
}

#[cfg(test)]
pub(super) fn pause_next_review() -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
    let (ready, started) = std::sync::mpsc::channel();
    let (release, proceed) = std::sync::mpsc::channel();
    NEXT_REVIEW_BARRIER.with(|next| {
        assert!(next.borrow_mut().replace((ready, proceed)).is_none());
    });
    (started, release)
}

pub(super) fn install(parent: &gtk::ApplicationWindow, state: &Shared, notice: &gtk::Label) {
    let action = gio::SimpleAction::new("move-intent-inventory", None);
    let weak_parent = parent.downgrade();
    let weak_state = Rc::downgrade(state);
    let weak_notice = notice.downgrade();
    let popup = glib::WeakRef::<gtk::Window>::new();
    let inventory_busy = Rc::new(Cell::new(false));
    let pending_refresh = Rc::new(RefCell::new(None::<glib::WeakRef<gtk::Button>>));
    let compare_gate = gio::SimpleAction::new("move-review-available", None);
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
            if browser
                .pending
                .as_ref()
                .is_some_and(|(id, _)| Some(*id) != browser.automatic_scan)
            {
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
        pane.append(&label(
            "刷新仅查看此目录，不检查目标。仅在主动比较时读取文件，不恢复或删除。",
        ));

        let busy_notice = label("上一项比较尚未结束。仍可查看和刷新记录。");
        compare_gate
            .bind_property("enabled", &busy_notice, "visible")
            .flags(glib::BindingFlags::SYNC_CREATE | glib::BindingFlags::INVERT_BOOLEAN)
            .build();
        pane.append(&busy_notice);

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
        let busy = inventory_busy.clone();
        let pending_refresh = pending_refresh.clone();
        let generation = Rc::new(Cell::new(0_u64));
        let cancel = Rc::new(RefCell::<Option<Cancellation>>::new(None));
        let cancel_on_hide = cancel.clone();
        window.connect_hide(move |_| {
            if let Some(token) = cancel_on_hide.borrow().as_ref() {
                token.cancel();
            }
        });
        let review = Review {
            directory: directory.clone(),
            shown: shown.clone(),
            window: window_ref.clone(),
            generation: generation.clone(),
            gate: compare_gate.clone(),
            cancel,
        };
        refresh.connect_clicked(move |refresh| {
            let Some((rows, status)) = rows_ref.upgrade().zip(status_ref.upgrade()) else {
                return;
            };
            if !refresh.is_sensitive()
                || !window_ref
                    .upgrade()
                    .is_some_and(|window| window.is_visible())
            {
                return;
            }
            if busy.replace(true) {
                status.set_text("等待上一次目录读取结束…");
                *pending_refresh.borrow_mut() = Some(refresh.downgrade());
                return;
            }
            generation.set(generation.get().wrapping_add(1));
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
            let review = review.clone();
            let pending_refresh = pending_refresh.clone();
            glib::spawn_future_local(async move {
                let result = receive.await;
                busy.set(false);
                let queued = pending_refresh.borrow_mut().take();
                if let Some(button) = queued.and_then(|button| button.upgrade()) {
                    button.emit_clicked();
                }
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
                    Ok(Ok(slots)) => render(&rows, &status, slots, &review),
                    _ => status.set_text("无法安全读取此目录的移动记录。"),
                }
            });
        });
        window.present();
        refresh.emit_clicked();
    });
    parent.add_action(&action);
}
