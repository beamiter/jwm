//! The shared native-app history opens through the ordinary desktop associations.
use crate::{Shared, device_release, safe_document, trash_ui};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_content_recent::{Entry, Kind, Snapshot, Store};
use std::{
    cell::{Cell, RefCell},
    os::unix::fs::MetadataExt,
    rc::Rc,
};

const OPEN: gtk::ResponseType = gtk::ResponseType::Accept;
const CHANGED: &str = "最近记录已清除、文件已变化或无法打开。请从所在文件夹重新选择。";

pub(super) fn install(window: &gtk::ApplicationWindow, state: &Shared) {
    let action = gio::SimpleAction::new("recent-content", None);
    let (window_ref, state) = (window.downgrade(), Rc::downgrade(state));
    action.connect_activate(move |_, _| {
        if let (Some(window), Some(state)) = (window_ref.upgrade(), state.upgrade()) {
            show(&window, &state);
        }
    });
    window.add_action(&action);
}

struct History {
    dialog: glib::WeakRef<gtk::Dialog>,
    entries: RefCell<Vec<Entry>>,
    rows: glib::WeakRef<gtk::ListBox>,
    enabled: glib::WeakRef<gtk::CheckButton>,
    clear: glib::WeakRef<gtk::Button>,
    status: glib::WeakRef<gtk::Label>,
    open: glib::WeakRef<gtk::Widget>,
    busy: Cell<bool>,
    recording: Cell<bool>,
    cancellable: gio::Cancellable,
}

impl History {
    fn say(&self, message: &str) {
        if let Some(status) = self.status.upgrade() {
            status.set_text(message);
        }
    }

    fn sync_controls(&self) {
        let idle = !self.busy.get();
        if let Some(enable) = self.enabled.upgrade() {
            enable.set_sensitive(idle);
        }
        if let Some(clear) = self.clear.upgrade() {
            clear.set_sensitive(idle && self.recording.get());
        }
        if let Some(open) = self.open.upgrade() {
            open.set_sensitive(idle && self.selected().is_some());
        }
    }

    fn selected(&self) -> Option<Entry> {
        let index = self.rows.upgrade()?.selected_row()?.index();
        self.entries
            .borrow()
            .get(usize::try_from(index).ok()?)
            .cloned()
    }

    fn populate(&self, snapshot: Snapshot) {
        let active = snapshot.enabled();
        self.recording.set(active);
        if let Some(enable) = self.enabled.upgrade() {
            // The worker still owns the busy flag, guarding toggled callbacks.
            enable.set_active(active);
        }
        let entries = snapshot.entries;
        let hint = match (active, entries.is_empty()) {
            (false, _) => "记录已关闭。开启后仅记录本机原生应用中打开的内容。",
            (true, true) => "暂无记录。使用图片、音乐、备忘录或视频应用打开内容后会显示在这里。",
            (true, false) => "选择一项以系统默认应用打开。",
        };
        if let Some(rows) = self.rows.upgrade() {
            while let Some(child) = rows.first_child() {
                rows.remove(&child);
            }
            for entry in &entries {
                rows.append(&row(entry));
            }
        }
        self.entries.replace(entries);
        self.say(hint);
    }

    fn refresh(
        self: &Rc<Self>,
        operation: impl FnOnce(Store) -> std::io::Result<Snapshot> + Send + 'static,
    ) {
        if self.busy.replace(true) {
            return;
        }
        self.sync_controls();
        self.say("正在读取最近打开记录…");
        let form = self.clone();
        glib::spawn_future_local(async move {
            let result =
                gio::spawn_blocking(move || Store::from_environment().and_then(operation)).await;
            if form.cancellable.is_cancelled() {
                return;
            }
            match result {
                Ok(Ok(snapshot)) => form.populate(snapshot),
                result => {
                    if let Some(enable) = form.enabled.upgrade() {
                        enable.set_active(form.recording.get());
                    }
                    match result {
                        Ok(Err(error)) => form.say(&format!("无法更新最近打开记录：{error}")),
                        _ => form.say("无法更新最近打开记录。"),
                    }
                }
            }
            form.busy.set(false);
            form.sync_controls();
        });
    }

    fn activate(self: &Rc<Self>) {
        let Some(entry) = self.selected() else { return };
        if device_release::is_preparing(entry.path()) {
            self.say(device_release::PREPARING);
            return;
        }
        if self.busy.replace(true) {
            return;
        }
        self.sync_controls();
        self.say("正在核对所选文件…");
        let form = self.clone();
        glib::spawn_future_local(async move {
            let cancel = form.cancellable.clone();
            let result = gio::spawn_blocking(move || open_verified(&entry, &cancel)).await;
            if form.cancellable.is_cancelled() {
                return;
            }
            form.busy.set(false);
            form.sync_controls();
            match result {
                Ok(Ok(())) => {
                    if let Some(dialog) = form.dialog.upgrade() {
                        dialog.destroy();
                    }
                }
                Ok(Err(error)) => form.say(&error),
                Err(_) => form.say(CHANGED),
            }
        });
    }
}

fn open_verified(entry: &Entry, cancel: &gio::Cancellable) -> Result<(), String> {
    let store = Store::from_environment().map_err(|_| CHANGED)?;
    let pin = store.confirm(entry).map_err(|_| CHANGED)?;
    launch_document(entry.path(), &pin, cancel, || store.confirm(entry).is_ok())
}

pub(super) fn launch_document(
    path: &std::path::Path,
    pin: &std::fs::File,
    cancel: &gio::Cancellable,
    confirm: impl FnOnce() -> bool,
) -> Result<(), String> {
    let file = gio::File::for_path(path);
    let metadata = pin.metadata().map_err(|_| CHANGED)?;
    let info = file
        .query_info(
            "standard::type,standard::content-type,access::can-execute,unix::device,unix::inode",
            gio::FileQueryInfoFlags::NONE,
            Some(cancel),
        )
        .map_err(|_| CHANGED)?;
    let content_type = info.content_type().ok_or(CHANGED)?;
    if info.file_type() != gio::FileType::Regular
        || !info.has_attribute("unix::device")
        || !info.has_attribute("unix::inode")
        || u64::from(info.attribute_uint32("unix::device")) != metadata.dev()
        || info.attribute_uint64("unix::inode") != metadata.ino()
        || !safe_document(
            path,
            Some(&content_type),
            info.boolean("access::can-execute"),
        )
    {
        return Err(CHANGED.into());
    }
    // Select the handler for the validated type before confirming the path again.
    let handler = gio::AppInfo::default_for_type(&content_type, false)
        .ok_or("没有可打开此类文件的默认应用。")?;
    if cancel.is_cancelled() || !confirm() || cancel.is_cancelled() {
        return Err(CHANGED.into());
    }
    handler
        .launch_uris(&[file.uri().as_str()], None::<&gio::AppLaunchContext>)
        .map_err(|error| format!("无法打开文件：{error}"))
}

fn row(entry: &Entry) -> gtk::ListBoxRow {
    let caption = match entry.kind() {
        Kind::Image => "图片",
        Kind::Music => "音乐",
        Kind::Note => "备忘录",
        Kind::Video => "视频",
    };
    let path = trash_ui::display_path(entry.path().as_os_str());
    let name = entry
        .path()
        .file_name()
        .map(trash_ui::display_path)
        .unwrap_or_default();
    let title = gtk::Label::builder()
        .label(&name)
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .build();
    let summary = gtk::Label::builder()
        .label(format!("{caption} · {path}"))
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::Middle)
        .build();
    summary.add_css_class("dim-label");
    let body = gtk::Box::new(gtk::Orientation::Vertical, 2);
    body.set_margin_start(10);
    body.set_margin_end(10);
    body.set_margin_top(5);
    body.set_margin_bottom(5);
    body.append(&title);
    body.append(&summary);
    let row = gtk::ListBoxRow::builder()
        .child(&body)
        .tooltip_text(&path)
        .build();
    row.set_widget_name("jwm-files-recent-content-row");
    row
}

fn show(parent: &gtk::ApplicationWindow, state: &Shared) {
    if state.borrow().dialog_open {
        return;
    }
    state.borrow_mut().dialog_open = true;
    let dialog = gtk::Dialog::builder()
        .title("JWM Files · 最近打开的内容")
        .transient_for(parent)
        .modal(true)
        .destroy_with_parent(true)
        .default_width(580)
        .default_height(420)
        .build();
    dialog.set_widget_name("jwm-files-recent-content");
    let content = dialog.content_area();
    content.set_spacing(8);
    content.set_margin_top(12);
    content.set_margin_start(12);
    content.set_margin_end(12);
    let controls = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let enabled = gtk::CheckButton::with_label("记录最近打开的内容");
    enabled.set_hexpand(true);
    let clear = gtk::Button::with_label("清除记录");
    controls.append(&enabled);
    controls.append(&clear);
    content.append(&controls);
    let status = gtk::Label::builder().wrap(true).xalign(0.0).build();
    content.append(&status);
    let rows = gtk::ListBox::new();
    rows.set_widget_name("jwm-files-recent-content-list");
    rows.set_selection_mode(gtk::SelectionMode::Single);
    rows.set_activate_on_single_click(false);
    let scroller = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .child(&rows)
        .build();
    content.append(&scroller);
    dialog.add_button("关闭", gtk::ResponseType::Close);
    let open = dialog.add_button("打开", OPEN);
    let form = Rc::new(History {
        dialog: dialog.downgrade(),
        entries: RefCell::default(),
        rows: rows.downgrade(),
        enabled: enabled.downgrade(),
        clear: clear.downgrade(),
        status: status.downgrade(),
        open: open.downgrade(),
        busy: Cell::new(false),
        recording: Cell::new(false),
        cancellable: gio::Cancellable::new(),
    });
    enabled.connect_toggled({
        let form = form.clone();
        move |toggle| {
            let active = toggle.is_active();
            form.refresh(move |store| store.set_enabled(active));
        }
    });
    clear.connect_clicked({
        let form = form.clone();
        move |_| form.refresh(|store| store.clear())
    });
    rows.connect_row_selected({
        let form = form.clone();
        move |_, _| form.sync_controls()
    });
    rows.connect_row_activated({
        let form = form.clone();
        move |_, _| form.activate()
    });
    dialog.connect_response({
        let form = form.clone();
        move |dialog, response| {
            if response == OPEN {
                form.activate();
            } else {
                dialog.destroy();
            }
        }
    });
    dialog.connect_destroy({
        let cancel = form.cancellable.clone();
        let state = Rc::downgrade(state);
        move |_| {
            cancel.cancel();
            if let Some(state) = state.upgrade() {
                let mut state = state.borrow_mut();
                state.dialog_open = false;
                state.wake.signal();
            }
        }
    });
    dialog.present();
    form.refresh(|store| store.snapshot());
}
