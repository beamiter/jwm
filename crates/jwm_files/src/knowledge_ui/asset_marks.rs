//! Favorites and review notes for files and project folders before collection.

use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_knowledge::{
    local_source,
    store::{AssetLabel, Root, SourceMark, SourceMarkPatch, SpaceId, Store},
};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
};

type Changed = Box<dyn Fn(SpaceId, &Root, &SourceMark)>;

#[derive(Clone, PartialEq, Eq)]
struct Target {
    space: SpaceId,
    root: Root,
    path: PathBuf,
}

pub(super) struct Pane {
    page: gtk::Box,
    star: gtk::ToggleButton,
    label: gtk::ComboBoxText,
    note: gtk::Button,
    status: gtk::Label,
    target: RefCell<Option<Target>>,
    value: RefCell<Option<SourceMark>>,
    rebuilding: Cell<bool>,
    busy: Cell<bool>,
    epoch: Cell<u64>,
    changed: RefCell<Vec<Changed>>,
}

impl Pane {
    pub(super) fn new() -> Rc<Self> {
        let page = gtk::Box::new(gtk::Orientation::Vertical, 4);
        page.set_widget_name("jwm-knowledge-asset-marks");
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let star = gtk::ToggleButton::with_label("☆ 收藏");
        star.set_widget_name("jwm-knowledge-asset-star");
        star.set_tooltip_text(Some("将当前文件或项目标记为收藏"));
        let label = gtk::ComboBoxText::new();
        label.set_widget_name("jwm-knowledge-asset-label");
        label.set_hexpand(true);
        crate::browser_chrome::accessible_text(&label, "资料跟进状态", None);
        for option in AssetLabel::ALL {
            label.append(Some(option.id()), option.label());
        }
        label.set_active_id(Some(""));
        let note = gtk::Button::with_label("备注");
        note.set_widget_name("jwm-knowledge-asset-note");
        row.append(&star);
        row.append(&label);
        row.append(&note);
        page.append(&row);
        let status = gtk::Label::builder().xalign(0.0).wrap(true).build();
        status.set_widget_name("jwm-knowledge-asset-mark-status");
        status.add_css_class("dim-label");
        status.set_visible(false);
        page.append(&status);
        let pane = Rc::new(Self {
            page,
            star,
            label,
            note,
            status,
            target: RefCell::default(),
            value: RefCell::default(),
            rebuilding: Cell::default(),
            busy: Cell::default(),
            epoch: Cell::default(),
            changed: RefCell::default(),
        });
        let weak = Rc::downgrade(&pane);
        pane.star.connect_toggled(move |button| {
            if let Some(pane) = weak.upgrade().filter(|pane| !pane.rebuilding.get()) {
                pane.save(SourceMarkPatch {
                    starred: Some(button.is_active()),
                    ..SourceMarkPatch::default()
                });
            }
        });
        let weak = Rc::downgrade(&pane);
        pane.label.connect_changed(move |combo| {
            if let Some(pane) = weak.upgrade().filter(|pane| !pane.rebuilding.get())
                && let Some(label) = AssetLabel::ALL
                    .into_iter()
                    .find(|label| combo.active_id().as_deref() == Some(label.id()))
            {
                pane.save(SourceMarkPatch {
                    label: Some(label),
                    ..SourceMarkPatch::default()
                });
            }
        });
        let weak = Rc::downgrade(&pane);
        pane.note.connect_clicked(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.edit_note();
            }
        });
        pane.clear();
        pane
    }

    pub(super) fn widget(&self) -> &gtk::Box {
        &self.page
    }

    pub(super) fn connect_changed(&self, changed: impl Fn(SpaceId, &Root, &SourceMark) + 'static) {
        self.changed.borrow_mut().push(Box::new(changed));
    }

    // A batch can finish while this preview is still loading its mark.
    // Supersede that read, but leave a newer edit in control of its widgets.
    pub(super) fn apply_saved(&self, space: SpaceId, mark: &SourceMark) {
        if self
            .target
            .borrow()
            .as_ref()
            .is_none_or(|target| target.space != space || target.path != mark.path)
        {
            return;
        }
        if self.busy.get() {
            if self.value.borrow().is_some() {
                return;
            }
            self.epoch.set(self.epoch.get().wrapping_add(1));
            self.busy.set(false);
        }
        self.render(Some(mark.clone()));
    }

    pub(super) fn clear(&self) {
        self.epoch.set(self.epoch.get().wrapping_add(1));
        self.target.take();
        self.value.take();
        self.busy.set(false);
        self.render(None);
        self.page.set_visible(false);
    }

    pub(super) fn select(self: &Rc<Self>, space: SpaceId, root: Root, path: PathBuf) {
        let target = Target { space, root, path };
        if self.target.borrow().as_ref() == Some(&target) {
            return;
        }
        self.clear();
        self.target.replace(Some(target.clone()));
        self.page.set_visible(true);
        self.busy.set(true);
        self.page.set_sensitive(false);
        let epoch = self.epoch.get();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || {
                let store = Store::from_environment().map_err(|error| error.to_string())?;
                verify_root(&store, &target)?;
                let mark = store
                    .source_mark(target.space, &target.path)
                    .map_err(|error| error.to_string())?;
                Ok::<_, String>(mark.unwrap_or(SourceMark {
                    path: target.path,
                    ..SourceMark::default()
                }))
            })
            .await;
            let Some(pane) = weak.upgrade().filter(|pane| pane.epoch.get() == epoch) else {
                return;
            };
            pane.busy.set(false);
            match result {
                Ok(Ok(mark)) => pane.render(Some(mark)),
                Ok(Err(message)) => pane.error(&message),
                Err(_) => pane.error("无法读取资料标记。"),
            }
        });
    }

    fn render(&self, value: Option<SourceMark>) {
        self.rebuilding.set(true);
        self.star
            .set_active(value.as_ref().is_some_and(|mark| mark.starred));
        self.star.set_label(if self.star.is_active() {
            "★ 已收藏"
        } else {
            "☆ 收藏"
        });
        self.label
            .set_active_id(Some(value.as_ref().map_or("", |mark| mark.label.id())));
        self.note.set_label(
            if value.as_ref().is_some_and(|mark| !mark.note.is_empty()) {
                "编辑备注"
            } else {
                "备注"
            },
        );
        self.note.set_tooltip_text(
            value
                .as_ref()
                .filter(|mark| !mark.note.is_empty())
                .map(|mark| mark.note.as_str()),
        );
        self.value.replace(value);
        self.page
            .set_sensitive(self.value.borrow().is_some() && !self.busy.get());
        self.status.set_visible(false);
        self.rebuilding.set(false);
    }

    fn error(&self, message: &str) {
        self.status.set_text(message);
        self.status.set_visible(true);
        self.page.set_sensitive(!self.busy.get());
    }

    fn save(self: &Rc<Self>, patch: SourceMarkPatch) {
        let Some(target) = self.target.borrow().clone().filter(|_| !self.busy.get()) else {
            return;
        };
        self.busy.set(true);
        self.page.set_sensitive(false);
        let epoch = self.epoch.get();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || {
                let mut store = Store::from_environment().map_err(|error| error.to_string())?;
                verify_root(&store, &target)?;
                let mark = store
                    .set_source_mark(target.space, &target.root, &target.path, patch)
                    .map_err(|error| error.to_string())?;
                Ok::<_, String>((target, mark))
            })
            .await;
            let Some(pane) = weak.upgrade() else {
                return;
            };
            let current = pane.epoch.get() == epoch;
            if current {
                pane.busy.set(false);
            }
            match result {
                Ok(Ok((target, mark))) => {
                    // Selection changes retire the old controls, not a
                    // successful write to the originating space and root.
                    if pane.target.borrow().as_ref() == Some(&target) {
                        pane.apply_saved(target.space, &mark);
                    }
                    for changed in pane.changed.borrow().iter() {
                        changed(target.space, &target.root, &mark);
                    }
                }
                _ if !current => {}
                Ok(Err(message)) => {
                    let value = pane.value.borrow().clone();
                    pane.render(value);
                    pane.error(&message);
                }
                Err(_) => {
                    let value = pane.value.borrow().clone();
                    pane.render(value);
                    pane.error("无法保存资料标记。");
                }
            }
        });
    }

    fn edit_note(self: &Rc<Self>) {
        let (Some(target), Some(value), Some(parent)) = (
            self.target.borrow().clone(),
            self.value.borrow().clone(),
            self.page.root().and_downcast::<gtk::Window>(),
        ) else {
            return;
        };
        let dialog = gtk::Dialog::builder()
            .title("资料备注")
            .transient_for(&parent)
            .modal(true)
            .destroy_with_parent(true)
            .default_width(520)
            .default_height(360)
            .build();
        dialog.set_widget_name("jwm-knowledge-asset-note-dialog");
        crate::browser_chrome::style(&dialog);
        dialog.add_button("取消", gtk::ResponseType::Cancel);
        dialog.add_button("保存备注", gtk::ResponseType::Accept);
        let title = gtk::Label::builder()
            .label(crate::trash_ui::display_path(target.path.as_os_str()))
            .xalign(0.0)
            .wrap(true)
            .build();
        let text = gtk::TextView::builder()
            .wrap_mode(gtk::WrapMode::WordChar)
            .left_margin(10)
            .right_margin(10)
            .top_margin(10)
            .bottom_margin(10)
            .build();
        text.set_widget_name("jwm-knowledge-asset-note-text");
        text.buffer().set_text(&value.note);
        let scroll = gtk::ScrolledWindow::builder()
            .vexpand(true)
            .hexpand(true)
            .child(&text)
            .build();
        let message = gtk::Label::builder()
            .label("最多 4000 字")
            .xalign(0.0)
            .build();
        let area = dialog.content_area();
        area.set_spacing(8);
        area.set_margin_top(12);
        area.set_margin_bottom(12);
        area.set_margin_start(12);
        area.set_margin_end(12);
        area.append(&title);
        area.append(&scroll);
        area.append(&message);
        let weak = Rc::downgrade(self);
        dialog.connect_response(move |dialog, response| {
            if response == gtk::ResponseType::Accept {
                let buffer = text.buffer();
                let note = buffer
                    .text(&buffer.start_iter(), &buffer.end_iter(), false)
                    .to_string();
                if note.chars().count() > 4000 {
                    message.set_text("备注超过 4000 字，请缩短后保存。");
                    return;
                }
                if let Some(pane) = weak
                    .upgrade()
                    .filter(|pane| pane.target.borrow().as_ref() == Some(&target))
                {
                    pane.save(SourceMarkPatch {
                        note: Some(note),
                        ..SourceMarkPatch::default()
                    });
                }
            }
            dialog.close();
        });
        dialog.present();
    }
}

fn verify_root(store: &Store, target: &Target) -> Result<(), String> {
    if !store
        .roots(target.space)
        .map_err(|error| error.to_string())?
        .contains(&target.root)
        || local_source::root_identity(&target.root.path)
            .map_err(|error| error.to_string())?
            .key_bytes()
            .as_slice()
            != target.root.identity
    {
        return Err("来源目录授权已改变，请刷新资料。".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        time::{Duration, Instant},
    };

    fn until(check: impl Fn() -> bool) {
        let context = glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            while context.pending() {
                context.iteration(false);
            }
            if check() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("asset marks UI did not reach the expected state");
    }

    #[test]
    #[ignore = "requires an isolated native display and XDG profile"]
    fn native_source_marks_save_without_collection_and_survive_selection() {
        let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("isolated profile"));
        assert!(data.starts_with(std::env::temp_dir()));
        let folder = data.join("source-mark-native");
        fs::create_dir_all(&folder).unwrap();
        let file = folder.join("report.html");
        fs::write(&file, "<h1>Evaluation report</h1>").unwrap();
        gtk::init().unwrap();
        let mut store = Store::from_environment().unwrap();
        let space = store.create_space("Asset marks UI").unwrap();
        let root = Root {
            path: folder.clone(),
            identity: local_source::root_identity(&folder)
                .unwrap()
                .key_bytes()
                .to_vec(),
        };
        store.allow_root(space, &root.path, &root.identity).unwrap();
        let pane = Pane::new();
        let window = gtk::Window::builder().child(pane.widget()).build();
        window.present();
        pane.select(space, root.clone(), file.clone());
        until(|| pane.star.is_sensitive() && pane.value.borrow().is_some());
        pane.star.set_active(true);
        until(|| {
            !pane.busy.get()
                && pane
                    .value
                    .borrow()
                    .as_ref()
                    .is_some_and(|mark| mark.starred)
        });
        pane.label.set_active_id(Some("todo"));
        until(|| {
            !pane.busy.get()
                && pane
                    .value
                    .borrow()
                    .as_ref()
                    .is_some_and(|mark| mark.label == AssetLabel::Todo)
        });
        pane.save(SourceMarkPatch {
            note: Some("Review the contact plots".into()),
            ..SourceMarkPatch::default()
        });
        until(|| {
            !pane.busy.get()
                && pane
                    .value
                    .borrow()
                    .as_ref()
                    .is_some_and(|mark| mark.note == "Review the contact plots")
        });
        pane.select(space, root.clone(), folder);
        until(|| pane.star.is_sensitive() && pane.value.borrow().is_some());
        assert!(!pane.star.is_active());
        pane.select(space, root.clone(), file.clone());
        until(|| pane.star.is_sensitive() && pane.star.is_active());
        assert_eq!(pane.label.active_id().as_deref(), Some("todo"));
        assert_eq!(
            pane.value.borrow().as_ref().unwrap().note,
            "Review the contact plots"
        );
        assert!(store.documents(space, None).unwrap().is_empty());
        assert_eq!(
            store.source_mark(space, &file).unwrap().unwrap().note,
            "Review the contact plots"
        );
        // The same path may have different marks in two spaces. Deliver
        // the first write to its owner without repainting the new target.
        let other = store.create_space("Another review").unwrap();
        store.allow_root(other, &root.path, &root.identity).unwrap();
        let changes = Rc::new(RefCell::new(Vec::new()));
        pane.connect_changed({
            let changes = changes.clone();
            move |space, root, mark| {
                changes
                    .borrow_mut()
                    .push((space, root.clone(), mark.clone()));
            }
        });
        pane.star.set_active(false);
        pane.select(other, root.clone(), file.clone());
        until(|| !pane.busy.get() && !changes.borrow().is_empty());
        let saved = store.source_mark(space, &file).unwrap().unwrap();
        assert!(!saved.starred && saved.label == AssetLabel::Todo);
        assert_eq!(*changes.borrow(), [(space, root, saved)]);
        assert!(store.source_mark(other, &file).unwrap().is_none());
        assert_eq!(pane.label.active_id().as_deref(), Some(""));
        assert!(pane.note.tooltip_text().is_none());
        window.close();
    }
}
