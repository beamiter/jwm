//! Review records and explicit batch selections for saved SFTP sources.

use super::{verify_route, within};
use crate::remote_location::{RemoteEntryKind, RemoteLocation};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_knowledge::store::{
    AssetLabel, RemoteMark, RemoteMarkTarget, SourceMarkPatch, SpaceId, Store,
};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

type Changed = Box<dyn Fn(&[RemoteMark])>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::knowledge_ui) struct Target {
    pub(in crate::knowledge_ui) root: RemoteLocation,
    pub(in crate::knowledge_ui) location: RemoteLocation,
    pub(in crate::knowledge_ui) kind: RemoteEntryKind,
}

impl Target {
    pub(in crate::knowledge_ui) fn key(&self) -> RemoteMarkTarget {
        RemoteMarkTarget {
            root: self.root.uri(),
            uri: self.location.uri(),
        }
    }
}

pub(in crate::knowledge_ui) async fn verify(
    target: &Target,
    cancel: &gio::Cancellable,
) -> Result<(), String> {
    if !within(&target.root, &target.location)
        || !matches!(
            target.kind,
            RemoteEntryKind::Directory | RemoteEntryKind::File
        )
    {
        return Err("资料不在当前已保存的远程来源内。".into());
    }
    let directory = if target.kind == RemoteEntryKind::Directory {
        target.location.clone()
    } else {
        target.location.parent().ok_or("文件所在目录无效。")?
    };
    verify_route(&directory, cancel).await?;
    let (send, receive) = futures_channel::oneshot::channel();
    gio::File::for_uri(&target.location.uri()).query_info_async(
        "standard::type,standard::is-symlink",
        gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
        glib::Priority::DEFAULT,
        Some(cancel),
        move |result| {
            let _ = send.send(result);
        },
    );
    let info = receive
        .await
        .map_err(|_| "无法核对远程文件。".to_owned())?
        .map_err(|error| error.to_string())?;
    if cancel.is_cancelled() {
        return Err("已取消远程资料核对。".into());
    }
    let expected = if target.kind == RemoteEntryKind::Directory {
        gio::FileType::Directory
    } else {
        gio::FileType::Regular
    };
    if info.is_symlink() || info.file_type() != expected {
        return Err("原文件或目录已改变，请刷新后重试。".into());
    }
    verify_route(&directory, cancel).await
}

async fn verify_all(targets: &[Target], cancel: &gio::Cancellable) -> Result<(), String> {
    let result = glib::future_with_timeout(Duration::from_secs(30), async {
        for target in targets {
            verify(target, cancel).await?;
        }
        Ok(())
    })
    .await;
    match result {
        Ok(result) => result,
        Err(_) => {
            cancel.cancel();
            Err("核对远程资料超时，请检查连接。".into())
        }
    }
}

pub(in crate::knowledge_ui) struct Pane {
    page: gtk::Box,
    star: gtk::ToggleButton,
    label: gtk::ComboBoxText,
    note: gtk::Button,
    status: gtk::Label,
    target: RefCell<Option<(SpaceId, Target)>>,
    value: RefCell<Option<RemoteMark>>,
    updating: Cell<bool>,
    busy: Cell<bool>,
    epoch: Cell<u64>,
    cancel: RefCell<Option<gio::Cancellable>>,
    changed: RefCell<Vec<Changed>>,
}

impl Pane {
    pub(in crate::knowledge_ui) fn new() -> Rc<Self> {
        let page = gtk::Box::new(gtk::Orientation::Vertical, 4);
        page.set_widget_name("jwm-knowledge-remote-marks");
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let star = gtk::ToggleButton::with_label("☆ 收藏");
        star.set_widget_name("jwm-knowledge-remote-mark-star");
        let label = labels("jwm-knowledge-remote-mark-label");
        let note = gtk::Button::with_label("备注");
        note.set_widget_name("jwm-knowledge-remote-mark-note");
        row.append(&star);
        row.append(&label);
        row.append(&note);
        page.append(&row);
        let status = gtk::Label::builder().xalign(0.0).wrap(true).build();
        status.set_widget_name("jwm-knowledge-remote-mark-status");
        page.append(&status);
        let pane = Rc::new(Self {
            page,
            star,
            label,
            note,
            status,
            target: RefCell::default(),
            value: RefCell::default(),
            updating: Cell::default(),
            busy: Cell::default(),
            epoch: Cell::default(),
            cancel: RefCell::default(),
            changed: RefCell::default(),
        });
        let weak = Rc::downgrade(&pane);
        pane.star.connect_toggled(move |button| {
            if let Some(pane) = weak.upgrade().filter(|pane| !pane.updating.get()) {
                pane.save(SourceMarkPatch {
                    starred: Some(button.is_active()),
                    ..SourceMarkPatch::default()
                });
            }
        });
        let weak = Rc::downgrade(&pane);
        pane.label.connect_changed(move |choice| {
            if let Some(pane) = weak.upgrade().filter(|pane| !pane.updating.get())
                && let Some(label) = selected_label(choice)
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
    pub(in crate::knowledge_ui) fn widget(&self) -> &gtk::Box {
        &self.page
    }
    pub(in crate::knowledge_ui) fn connect_changed(
        &self,
        changed: impl Fn(&[RemoteMark]) + 'static,
    ) {
        self.changed.borrow_mut().push(Box::new(changed));
    }
    pub(in crate::knowledge_ui) fn clear(&self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
        self.epoch.set(self.epoch.get().wrapping_add(1));
        self.target.take();
        self.value.take();
        self.busy.set(false);
        self.page.set_visible(false);
    }
    pub(in crate::knowledge_ui) fn select(
        self: &Rc<Self>,
        space: SpaceId,
        root: RemoteLocation,
        location: RemoteLocation,
        kind: RemoteEntryKind,
    ) {
        let target = Target {
            root,
            location,
            kind,
        };
        if self.target.borrow().as_ref() == Some(&(space, target.clone())) {
            return;
        }
        self.clear();
        self.target.replace(Some((space, target.clone())));
        self.page.set_visible(true);
        self.page.set_sensitive(false);
        self.status.set_text("正在读取资料标记…");
        self.busy.set(true);
        let epoch = self.epoch.get();
        let weak = Rc::downgrade(self);
        let cancel = gio::Cancellable::new();
        self.cancel.replace(Some(cancel.clone()));
        glib::spawn_future_local(async move {
            let result = async {
                verify_all(std::slice::from_ref(&target), &cancel).await?;
                let key = target.key();
                gio::spawn_blocking(move || {
                    let store = Store::from_environment().map_err(|error| error.to_string())?;
                    store
                        .remote_mark(space, &key)
                        .map_err(|error| error.to_string())
                        .map(|mark| mark.unwrap_or_else(|| RemoteMark::empty(&key)))
                })
                .await
                .map_err(|_| "无法读取资料标记。".to_owned())?
            }
            .await;
            let Some(pane) = weak.upgrade().filter(|pane| pane.epoch.get() == epoch) else {
                return;
            };
            pane.cancel.take();
            pane.busy.set(false);
            match result {
                Ok(value) => pane.render(value),
                Err(error) => {
                    pane.status.set_text(&error);
                    pane.page.set_sensitive(false);
                }
            }
        });
    }
    fn render(&self, value: RemoteMark) {
        self.updating.set(true);
        self.star.set_active(value.starred);
        self.star.set_label(if value.starred {
            "★ 已收藏"
        } else {
            "☆ 收藏"
        });
        self.label.set_active_id(Some(value.label.id()));
        self.note.set_label(if value.note.is_empty() {
            "备注"
        } else {
            "编辑备注"
        });
        self.note
            .set_tooltip_text((!value.note.is_empty()).then_some(value.note.as_str()));
        self.value.replace(Some(value));
        self.status.set_text("");
        self.page.set_sensitive(!self.busy.get());
        self.updating.set(false);
    }
    fn save(self: &Rc<Self>, patch: SourceMarkPatch) {
        if self.busy.get() {
            return;
        }
        let Some((space, target)) = self.target.borrow().clone() else {
            return;
        };
        self.busy.set(true);
        self.page.set_sensitive(false);
        self.status.set_text("正在保存资料标记…");
        let epoch = self.epoch.get();
        let cancel = gio::Cancellable::new();
        self.cancel.replace(Some(cancel.clone()));
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = async {
                verify_all(std::slice::from_ref(&target), &cancel).await?;
                let key = target.key();
                gio::spawn_blocking(move || {
                    Store::from_environment()
                        .map_err(|error| error.to_string())?
                        .set_remote_mark(space, &key, patch)
                        .map_err(|error| error.to_string())
                })
                .await
                .map_err(|_| "无法保存资料标记。".to_owned())?
            }
            .await;
            let Some(pane) = weak.upgrade().filter(|pane| pane.epoch.get() == epoch) else {
                return;
            };
            pane.cancel.take();
            pane.busy.set(false);
            match result {
                Ok(value) => {
                    pane.render(value.clone());
                    for changed in pane.changed.borrow().iter() {
                        changed(std::slice::from_ref(&value));
                    }
                }
                Err(error) => {
                    let previous = pane.value.borrow().clone();
                    if let Some(value) = previous {
                        pane.render(value);
                    }
                    pane.status.set_text(&error);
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
            .title("远程资料备注")
            .transient_for(&parent)
            .destroy_with_parent(true)
            .modal(true)
            .default_width(520)
            .default_height(320)
            .build();
        dialog.set_widget_name("jwm-knowledge-remote-note-dialog");
        dialog.add_button("取消", gtk::ResponseType::Cancel);
        dialog.add_button("保存备注", gtk::ResponseType::Accept);
        let text = gtk::TextView::builder()
            .wrap_mode(gtk::WrapMode::WordChar)
            .left_margin(10)
            .right_margin(10)
            .top_margin(10)
            .bottom_margin(10)
            .build();
        text.set_widget_name("jwm-knowledge-remote-note-text");
        text.buffer().set_text(&value.note);
        let message = gtk::Label::new(Some("最多 4000 字"));
        dialog.content_area().append(
            &gtk::ScrolledWindow::builder()
                .vexpand(true)
                .child(&text)
                .build(),
        );
        dialog.content_area().append(&message);
        let weak = Rc::downgrade(self);
        dialog.connect_response(move |dialog, response| {
            if response == gtk::ResponseType::Accept {
                let buffer = text.buffer();
                let note = buffer
                    .text(&buffer.start_iter(), &buffer.end_iter(), false)
                    .to_string();
                if note.chars().count() > 4000 {
                    message.set_text("备注超过 4000 字。");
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
            dialog.destroy();
        });
        dialog.present();
    }
}

pub(in crate::knowledge_ui) struct Batch {
    page: gtk::Box,
    toggle: gtk::ToggleButton,
    bar: gtk::Box,
    count: gtk::Label,
    page_select: gtk::Button,
    clear: gtk::Button,
    star: gtk::Button,
    unstar: gtk::Button,
    label: gtk::ComboBoxText,
    apply: gtk::Button,
    copy: gtk::Button,
    export: gtk::Button,
    status: gtk::Label,
    space: Cell<Option<SpaceId>>,
    selected: RefCell<Vec<Target>>,
    visible: RefCell<Vec<Target>>,
    checks: RefCell<Vec<(RemoteMarkTarget, glib::WeakRef<gtk::CheckButton>)>>,
    busy: Cell<bool>,
    updating: Cell<bool>,
    changed: RefCell<Vec<Changed>>,
}
impl Batch {
    pub(in crate::knowledge_ui) fn new() -> Rc<Self> {
        let page = gtk::Box::new(gtk::Orientation::Vertical, 4);
        page.set_widget_name("jwm-knowledge-remote-batch");
        let toggle = gtk::ToggleButton::with_label("批量管理");
        toggle.set_widget_name("jwm-knowledge-remote-batch-toggle");
        page.append(&toggle);
        let bar = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let top = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        let count = gtk::Label::builder().xalign(0.0).hexpand(true).build();
        count.set_widget_name("jwm-knowledge-remote-batch-count");
        let page_select = gtk::Button::with_label("全选本页");
        page_select.set_widget_name("jwm-knowledge-remote-batch-page");
        let clear = gtk::Button::with_label("清空");
        clear.set_widget_name("jwm-knowledge-remote-batch-clear");
        top.append(&count);
        top.append(&page_select);
        top.append(&clear);
        bar.append(&top);
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        let star = gtk::Button::with_label("★ 收藏");
        star.set_widget_name("jwm-knowledge-remote-batch-star");
        let unstar = gtk::Button::with_label("☆ 取消");
        unstar.set_widget_name("jwm-knowledge-remote-batch-unstar");
        let label = labels("jwm-knowledge-remote-batch-label");
        label.set_active_id(Some("important"));
        let apply = gtk::Button::with_label("应用状态");
        apply.set_widget_name("jwm-knowledge-remote-batch-apply");
        row.append(&star);
        row.append(&unstar);
        row.append(&label);
        row.append(&apply);
        bar.append(&row);
        let output = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        let copy = gtk::Button::with_label("复制所选路径");
        let export = gtk::Button::with_label("导出所选摘要…");
        copy.set_widget_name("jwm-knowledge-remote-batch-copy");
        export.set_widget_name("jwm-knowledge-remote-batch-export");
        output.append(&copy);
        output.append(&export);
        bar.append(&output);
        let status = gtk::Label::builder().xalign(0.0).wrap(true).build();
        bar.append(&status);
        page.append(&bar);
        let batch = Rc::new(Self {
            page,
            toggle,
            bar,
            count,
            page_select,
            clear,
            star,
            unstar,
            label,
            apply,
            copy,
            export,
            status,
            space: Cell::new(None),
            selected: RefCell::default(),
            visible: RefCell::default(),
            checks: RefCell::default(),
            busy: Cell::default(),
            updating: Cell::default(),
            changed: RefCell::default(),
        });
        batch.bind();
        batch.refresh();
        batch
    }
    pub(in crate::knowledge_ui) fn widget(&self) -> &gtk::Box {
        &self.page
    }
    pub(in crate::knowledge_ui) fn connect_changed(
        &self,
        changed: impl Fn(&[RemoteMark]) + 'static,
    ) {
        self.changed.borrow_mut().push(Box::new(changed));
    }
    pub(in crate::knowledge_ui) fn set_space(&self, space: Option<SpaceId>) {
        if self.space.replace(space) != space {
            self.selected.borrow_mut().clear();
            self.toggle.set_active(false);
            self.refresh();
        }
    }
    pub(in crate::knowledge_ui) fn set_page(&self, targets: Vec<Target>) {
        self.visible.replace(targets);
        self.refresh();
    }
    pub(in crate::knowledge_ui) fn selected(&self) -> Vec<Target> {
        self.selected.borrow().clone()
    }
    pub(in crate::knowledge_ui) fn check(self: &Rc<Self>, target: Target) -> gtk::CheckButton {
        let check = gtk::CheckButton::new();
        check.set_widget_name("jwm-knowledge-remote-batch-check");
        check.set_visible(self.toggle.is_active());
        check.set_sensitive(!self.busy.get());
        let key = target.key();
        check.set_active(self.selected.borrow().iter().any(|item| item.key() == key));
        self.checks.borrow_mut().push((key, check.downgrade()));
        let weak = Rc::downgrade(self);
        check.connect_toggled(move |check| {
            let Some(batch) = weak
                .upgrade()
                .filter(|batch| !batch.updating.get() && !batch.busy.get())
            else {
                return;
            };
            let mut selected = batch.selected.borrow_mut();
            if check.is_active() {
                if selected.len() >= 2000 {
                    drop(selected);
                    batch.status.set_text("最多选择 2000 项。");
                    batch.refresh();
                    return;
                }
                if !selected.contains(&target) {
                    selected.push(target.clone());
                }
            } else {
                selected.retain(|item| item != &target);
            }
            drop(selected);
            batch.refresh();
        });
        check
    }
    fn bind(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.toggle.connect_toggled(move |toggle| {
            if let Some(batch) = weak.upgrade() {
                if !toggle.is_active() {
                    batch.selected.borrow_mut().clear();
                }
                batch.refresh();
            }
        });
        let weak = Rc::downgrade(self);
        self.clear.connect_clicked(move |_| {
            if let Some(batch) = weak.upgrade() {
                batch.selected.borrow_mut().clear();
                batch.refresh();
            }
        });
        let weak = Rc::downgrade(self);
        self.page_select.connect_clicked(move |_| {
            if let Some(batch) = weak.upgrade() {
                for target in batch.visible.borrow().iter() {
                    if batch.selected.borrow().len() >= 2000 {
                        break;
                    }
                    if !batch.selected.borrow().contains(target) {
                        batch.selected.borrow_mut().push(target.clone());
                    }
                }
                batch.refresh();
            }
        });
        for (button, starred) in [(&self.star, true), (&self.unstar, false)] {
            let weak = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                if let Some(batch) = weak.upgrade() {
                    batch.save(SourceMarkPatch {
                        starred: Some(starred),
                        ..SourceMarkPatch::default()
                    });
                }
            });
        }
        let weak = Rc::downgrade(self);
        self.apply.connect_clicked(move |_| {
            if let Some(batch) = weak.upgrade()
                && let Some(label) = selected_label(&batch.label)
            {
                batch.save(SourceMarkPatch {
                    label: Some(label),
                    ..SourceMarkPatch::default()
                });
            }
        });
        let weak = Rc::downgrade(self);
        self.copy.connect_clicked(move |button| {
            if let Some(batch) = weak.upgrade() {
                button.clipboard().set_text(
                    &batch
                        .selected
                        .borrow()
                        .iter()
                        .map(|item| item.location.uri())
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
            }
        });
        let weak = Rc::downgrade(self);
        self.export.connect_clicked(move |_| {
            if let Some(batch) = weak.upgrade() {
                batch.export();
            }
        });
    }
    fn refresh(&self) {
        self.updating.set(true);
        let selected = self.selected.borrow();
        self.bar.set_visible(self.toggle.is_active());
        self.count
            .set_text(&format!("已选择 {} 项", selected.len()));
        self.page_select
            .set_sensitive(!self.busy.get() && !self.visible.borrow().is_empty());
        for button in [
            &self.clear,
            &self.star,
            &self.unstar,
            &self.apply,
            &self.copy,
            &self.export,
        ] {
            button.set_sensitive(!self.busy.get() && !selected.is_empty());
        }
        self.label.set_sensitive(!self.busy.get());
        self.toggle.set_sensitive(!self.busy.get());
        self.checks.borrow_mut().retain(|(target, weak)| {
            if let Some(check) = weak.upgrade() {
                check.set_visible(self.toggle.is_active());
                check.set_sensitive(!self.busy.get());
                check.set_active(selected.iter().any(|item| item.key() == *target));
                true
            } else {
                false
            }
        });
        self.updating.set(false);
    }
    fn save(self: &Rc<Self>, patch: SourceMarkPatch) {
        let Some(space) = self.space.get().filter(|_| !self.busy.get()) else {
            return;
        };
        let selected = self.selected();
        if selected.is_empty() {
            return;
        }
        self.busy.set(true);
        self.refresh();
        self.status.set_text("正在核对并保存所选资料标记…");
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = async {
                verify_all(&selected, &gio::Cancellable::new()).await?;
                let keys = selected.iter().map(Target::key).collect::<Vec<_>>();
                gio::spawn_blocking(move || {
                    Store::from_environment()
                        .map_err(|error| error.to_string())?
                        .set_remote_marks(space, &keys, patch)
                        .map_err(|error| error.to_string())
                })
                .await
                .map_err(|_| "无法保存所选标记。".to_owned())?
            }
            .await;
            let Some(batch) = weak.upgrade() else { return };
            batch.busy.set(false);
            batch.refresh();
            match result {
                Ok(values) => {
                    batch
                        .status
                        .set_text(&format!("已更新 {} 项资料。", values.len()));
                    for changed in batch.changed.borrow().iter() {
                        changed(&values);
                    }
                }
                Err(error) => batch.status.set_text(&error),
            }
        });
    }
    fn export(self: &Rc<Self>) {
        let Some(space) = self.space.get() else {
            return;
        };
        let Some(parent) = self.page.root().and_downcast::<gtk::Window>() else {
            return;
        };
        let selected = self.selected();
        if selected.is_empty() {
            return;
        }
        let dialog = gtk::FileChooserNative::builder()
            .title("导出远程资料摘要")
            .action(gtk::FileChooserAction::Save)
            .transient_for(&parent)
            .modal(true)
            .accept_label("导出")
            .cancel_label("取消")
            .build();
        dialog.set_current_name("remote-assets.md");
        let weak = Rc::downgrade(self);
        dialog.connect_response(move |dialog, response| {
            let file = dialog.file();
            dialog.destroy();
            if response != gtk::ResponseType::Accept {
                return;
            }
            let Some(file) = file else { return };
            let selected = selected.clone();
            let weak = weak.clone();
            glib::spawn_future_local(async move {
                let report = gio::spawn_blocking(move || summary(space, &selected)).await;
                let result = match report {
                    Ok(Ok(report)) => file
                        .replace_contents_future(
                            report.into_bytes(),
                            None,
                            false,
                            gio::FileCreateFlags::REPLACE_DESTINATION,
                        )
                        .await
                        .map(|_| ())
                        .map_err(|(_, error)| error.to_string()),
                    Ok(Err(error)) => Err(error),
                    Err(_) => Err("无法生成所选摘要。".into()),
                };
                if let Some(batch) = weak.upgrade() {
                    batch.status.set_text(&match result {
                        Ok(()) => "已导出所选资料摘要。".into(),
                        Err(error) => error,
                    });
                }
            });
        });
        dialog.show();
    }
}
fn labels(name: &str) -> gtk::ComboBoxText {
    let labels = gtk::ComboBoxText::new();
    labels.set_widget_name(name);
    labels.set_hexpand(true);
    for label in AssetLabel::ALL {
        labels.append(Some(label.id()), label.label());
    }
    labels.set_active_id(Some(""));
    labels
}
fn selected_label(choice: &gtk::ComboBoxText) -> Option<AssetLabel> {
    AssetLabel::ALL
        .into_iter()
        .find(|label| choice.active_id().as_deref() == Some(label.id()))
}
fn summary(space: SpaceId, targets: &[Target]) -> Result<String, String> {
    let store = Store::from_environment().map_err(|error| error.to_string())?;
    let mut text = format!("# 远程资料复盘摘要\n\n{} 项资料\n\n", targets.len());
    for target in targets {
        let key = target.key();
        let value = store
            .remote_mark(space, &key)
            .map_err(|error| error.to_string())?
            .unwrap_or_else(|| RemoteMark::empty(&key));
        let uri = target.location.uri();
        let label = uri
            .rsplit('/')
            .next()
            .unwrap_or(&uri)
            .replace('[', "\\[")
            .replace(']', "\\]");
        text.push_str(&format!(
            "- [{label}](<{uri}>){} · {}\n",
            if value.starred { " · 星标" } else { "" },
            value.label.label()
        ));
        for line in value.note.lines() {
            text.push_str("  > ");
            text.push_str(line);
            text.push('\n');
        }
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn until(check: impl Fn() -> bool) {
        let context = glib::MainContext::default();
        let end = Instant::now() + Duration::from_secs(12);
        while Instant::now() < end {
            while context.pending() {
                context.iteration(false);
            }
            if check() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("remote mark UI did not reach expected state");
    }

    #[test]
    #[ignore = "requires a private loopback SFTP fixture and isolated native display"]
    fn native_remote_marks_and_batch_keep_exact_files_and_folders() {
        gtk::init().unwrap();
        let uri = std::env::var("JWM_KNOWLEDGE_SFTP_FIXTURE").expect("private SFTP fixture");
        let root = crate::remote_location::RemoteLocation::parse(&uri)
            .unwrap()
            .unwrap();
        assert!(matches!(&root,RemoteLocation::Sftp{server,..}if server.contains("127.0.0.1:")));
        let mut store = Store::from_environment().unwrap();
        let space = store.create_space("Remote review test").unwrap();
        store.add_remote_source(space, &root.uri()).unwrap();
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.RemoteMarksAcceptance")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        let window = gtk::ApplicationWindow::builder()
            .application(&app)
            .default_width(700)
            .default_height(500)
            .build();
        window.present();
        glib::MainContext::default().block_on(async {
            crate::remote_ssh::list(&root.uri(), &window, &gio::Cancellable::new())
                .await
                .unwrap();
        });
        let file = root.child(std::ffi::OsStr::new("report.md")).unwrap();
        let folder = root.child(std::ffi::OsStr::new("nested")).unwrap();
        let pane = Pane::new();
        let batch = Batch::new();
        batch.set_space(Some(space));
        let body = gtk::Box::new(gtk::Orientation::Vertical, 8);
        body.append(pane.widget());
        body.append(batch.widget());
        window.set_child(Some(&body));
        pane.select(space, root.clone(), file.clone(), RemoteEntryKind::File);
        until(|| pane.value.borrow().is_some() && !pane.busy.get());
        pane.star.set_active(true);
        until(|| {
            !pane.busy.get()
                && store
                    .remote_mark(
                        space,
                        &RemoteMarkTarget {
                            root: root.uri(),
                            uri: file.uri(),
                        },
                    )
                    .unwrap()
                    .is_some_and(|mark| mark.starred)
        });
        pane.save(SourceMarkPatch {
            note: Some("reviewed remote report".into()),
            ..SourceMarkPatch::default()
        });
        until(|| {
            !pane.busy.get()
                && store
                    .remote_mark(
                        space,
                        &RemoteMarkTarget {
                            root: root.uri(),
                            uri: file.uri(),
                        },
                    )
                    .unwrap()
                    .is_some_and(|mark| mark.note == "reviewed remote report")
        });
        pane.select(
            space,
            root.clone(),
            folder.clone(),
            RemoteEntryKind::Directory,
        );
        until(|| {
            !pane.busy.get()
                && pane
                    .value
                    .borrow()
                    .as_ref()
                    .is_some_and(|value| value.uri == folder.uri())
        });
        pane.label.set_active_id(Some("important"));
        until(|| {
            store
                .remote_mark(
                    space,
                    &RemoteMarkTarget {
                        root: root.uri(),
                        uri: folder.uri(),
                    },
                )
                .unwrap()
                .is_some_and(|mark| mark.label == AssetLabel::Important)
        });
        let file_target = Target {
            root: root.clone(),
            location: file.clone(),
            kind: RemoteEntryKind::File,
        };
        let folder_target = Target {
            root: root.clone(),
            location: folder.clone(),
            kind: RemoteEntryKind::Directory,
        };
        let first = batch.check(file_target.clone());
        let second = batch.check(folder_target.clone());
        body.append(&first);
        body.append(&second);
        batch.set_page(vec![file_target.clone(), folder_target.clone()]);
        batch.toggle.set_active(true);
        first.set_active(true);
        second.set_active(true);
        batch.set_page(vec![]);
        assert_eq!(batch.selected().len(), 2);
        batch.unstar.emit_clicked();
        until(|| !batch.busy.get());
        assert!(batch.status.text().contains("已更新 2 项"));
        assert!(
            !store
                .remote_mark(space, &file_target.key())
                .unwrap()
                .unwrap()
                .starred
        );
        assert_eq!(
            store
                .remote_mark(space, &file_target.key())
                .unwrap()
                .unwrap()
                .note,
            "reviewed remote report"
        );
        let outside = Target {
            root: root.clone(),
            location: root.child(std::ffi::OsStr::new("linked.md")).unwrap(),
            kind: RemoteEntryKind::File,
        };
        assert!(
            glib::MainContext::default()
                .block_on(verify(&outside, &gio::Cancellable::new()))
                .is_err()
        );
        assert!(store.documents(space, None).unwrap().is_empty());
        batch.toggle.set_active(false);
        assert!(batch.selected().is_empty());
        pane.clear();
        window.close();
    }
}
