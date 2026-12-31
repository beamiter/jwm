//! Explicit batch selections across the authorized locations on the results page.

use super::{FileKey, Pane, button, key_of, model};
use crate::{
    device_release, knowledge_ui::remote_sources::marks, remote_location::RemoteEntryKind,
};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::{Cancellation, validate_indexed_regular};
use jwm_knowledge::store::{AssetLabel, AssetMarkTarget, SourceMarkPatch, SpaceId, Store};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

const MAX_SELECTION: usize = 200;

pub(super) struct Batch {
    page: gtk::Box,
    toggle: gtk::ToggleButton,
    bar: gtk::Box,
    count: gtk::Label,
    status: gtk::Label,
    select_page: gtk::Button,
    clear: gtk::Button,
    star: gtk::Button,
    unstar: gtk::Button,
    copy: gtk::Button,
    compare: gtk::Button,
    export: gtk::Button,
    label: gtk::ComboBoxText,
    apply_label: gtk::Button,
    selected: RefCell<Vec<model::Target>>,
    visible: RefCell<Vec<model::Target>>,
    checks: RefCell<Vec<(FileKey, glib::WeakRef<gtk::CheckButton>)>>,
    updating: Cell<bool>,
    pending: RefCell<Option<gio::Cancellable>>,
}

impl Batch {
    pub(super) fn new() -> Rc<Self> {
        let page = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let toggle = gtk::ToggleButton::with_label("批量管理");
        toggle.set_widget_name("jwm-knowledge-unified-batch");
        toggle.set_halign(gtk::Align::Start);
        page.append(&toggle);
        let bar = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let controls = gtk::FlowBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .min_children_per_line(3)
            .column_spacing(4)
            .row_spacing(3)
            .build();
        let count = super::caption("jwm-knowledge-unified-batch-count");
        let select_page = button("全选本页", "batch-select-page");
        let clear = button("清空", "batch-clear");
        let star = button("收藏", "batch-star");
        let unstar = button("取消收藏", "batch-unstar");
        let copy = button("复制位置", "batch-copy");
        let compare = button("对比所选", "batch-compare");
        let export = button("导出所选摘要…", "batch-export");
        let label = crate::knowledge_ui::combo("jwm-knowledge-unified-batch-label", "批量跟进状态");
        for choice in AssetLabel::ALL {
            label.append(Some(choice.id()), choice.label());
        }
        label.set_active_id(Some(AssetLabel::Important.id()));
        let apply_label = button("应用状态", "batch-apply-label");
        controls.insert(&count, -1);
        for control in [
            &select_page,
            &clear,
            &star,
            &unstar,
            &copy,
            &compare,
            &export,
        ] {
            controls.insert(control, -1);
        }
        controls.insert(&label, -1);
        controls.insert(&apply_label, -1);
        bar.append(&controls);
        let status = super::caption("jwm-knowledge-unified-batch-status");
        bar.append(&status);
        page.append(&bar);

        let batch = Rc::new(Self {
            page,
            toggle,
            bar,
            count,
            status,
            select_page,
            clear,
            star,
            unstar,
            copy,
            compare,
            export,
            label,
            apply_label,
            selected: RefCell::default(),
            visible: RefCell::default(),
            checks: RefCell::default(),
            updating: Cell::default(),
            pending: RefCell::default(),
        });
        batch.render();
        batch
    }

    pub(super) fn widget(&self) -> &gtk::Box {
        &self.page
    }

    pub(super) fn connect(self: &Rc<Self>, pane: &Rc<Pane>) {
        let weak = Rc::downgrade(self);
        self.toggle.connect_toggled(move |_| {
            if let Some(batch) = weak.upgrade() {
                batch.render();
            }
        });
        let weak = Rc::downgrade(self);
        self.select_page.connect_clicked(move |_| {
            if let Some(batch) = weak.upgrade() {
                let mut selected = batch.selected.borrow_mut();
                for target in batch.visible.borrow().iter() {
                    insert(&mut selected, target);
                }
                drop(selected);
                batch.render();
            }
        });
        let weak = Rc::downgrade(self);
        self.clear.connect_clicked(move |_| {
            if let Some(batch) = weak.upgrade() {
                batch.selected.borrow_mut().clear();
                batch.status.set_text("");
                batch.render();
            }
        });
        let weak = Rc::downgrade(self);
        self.copy.connect_clicked(move |button| {
            if let Some(batch) = weak.upgrade() {
                let locations = batch
                    .selected
                    .borrow()
                    .iter()
                    .map(model::Target::key)
                    .collect::<Vec<_>>();
                button.clipboard().set_text(&locations.join("\n"));
                batch.status.set_text("已复制选中资料的位置。");
            }
        });
        let weak = Rc::downgrade(self);
        let export_pane = Rc::downgrade(pane);
        let export_batch = Rc::downgrade(self);
        self.export.connect_clicked(move |_| {
            if let (Some(pane), Some(batch)) = (export_pane.upgrade(), export_batch.upgrade()) {
                super::export::picked(&pane, batch.selected.borrow().clone());
            }
        });
        let comparison_pane = Rc::downgrade(pane);
        self.compare.connect_clicked(move |_| {
            if let (Some(batch), Some(pane)) = (weak.upgrade(), comparison_pane.upgrade())
                && let Some(space) = pane.space()
                && let Some(view) = pane.view.borrow().upgrade()
            {
                super::compare::present(&view, space, batch.selected.borrow().clone());
            }
        });
        for (button, value) in [(&self.star, true), (&self.unstar, false)] {
            let weak = Rc::downgrade(self);
            let pane = Rc::downgrade(pane);
            button.connect_clicked(move |_| {
                if let (Some(batch), Some(pane)) = (weak.upgrade(), pane.upgrade()) {
                    batch.save(
                        &pane,
                        SourceMarkPatch {
                            starred: Some(value),
                            ..Default::default()
                        },
                    );
                }
            });
        }
        let weak = Rc::downgrade(self);
        let pane = Rc::downgrade(pane);
        self.apply_label.connect_clicked(move |_| {
            if let (Some(batch), Some(pane)) = (weak.upgrade(), pane.upgrade())
                && let Some(label) = AssetLabel::ALL
                    .into_iter()
                    .find(|label| batch.label.active_id().as_deref() == Some(label.id()))
            {
                batch.save(
                    &pane,
                    SourceMarkPatch {
                        label: Some(label),
                        ..Default::default()
                    },
                );
            }
        });
    }

    pub(super) fn reset(&self) {
        if let Some(cancel) = self.pending.take() {
            cancel.cancel();
        }
        self.selected.borrow_mut().clear();
        self.visible.borrow_mut().clear();
        self.checks.borrow_mut().clear();
        self.toggle.set_active(false);
        self.status.set_text("");
        self.render();
    }

    pub(super) fn set_page(&self, page: Vec<model::Target>) {
        self.visible.replace(page);
        self.checks.borrow_mut().clear();
        self.render();
    }

    pub(super) fn check(self: &Rc<Self>, target: model::Target, name: &str) -> gtk::CheckButton {
        let key = key_of(&target);
        let check = gtk::CheckButton::new();
        check.set_widget_name("jwm-knowledge-unified-batch-check");
        let caption = format!("选择 {name}");
        crate::browser_chrome::accessible_text(&check, &caption, None);
        check.set_tooltip_text(Some(&caption));
        check.set_visible(self.toggle.is_active());
        check.set_sensitive(self.pending.borrow().is_none());
        check.set_active(
            self.selected
                .borrow()
                .iter()
                .any(|target| key_of(target) == key),
        );
        self.checks
            .borrow_mut()
            .push((key.clone(), check.downgrade()));
        let weak = Rc::downgrade(self);
        check.connect_toggled(move |control| {
            let Some(batch) = weak.upgrade().filter(|batch| !batch.updating.get()) else {
                return;
            };
            let mut selected = batch.selected.borrow_mut();
            if control.is_active() {
                insert(&mut selected, &target);
            } else {
                selected.retain(|target| key_of(target) != key);
            }
            drop(selected);
            batch.render();
        });
        check
    }

    fn render(&self) {
        let active = self.toggle.is_active();
        let idle = self.pending.borrow().is_none();
        let selected = self.selected.borrow();
        self.updating.set(true);
        self.bar.set_visible(active);
        self.count
            .set_text(&format!("已选 {} / {MAX_SELECTION} 项", selected.len()));
        self.select_page
            .set_sensitive(idle && !self.visible.borrow().is_empty());
        self.compare.set_sensitive(idle && selected.len() == 2);
        for button in [
            &self.clear,
            &self.star,
            &self.unstar,
            &self.copy,
            &self.export,
            &self.apply_label,
        ] {
            button.set_sensitive(idle && !selected.is_empty());
        }
        for (key, check) in self.checks.borrow().iter() {
            if let Some(check) = check.upgrade() {
                check.set_visible(active);
                check.set_sensitive(idle);
                check.set_active(selected.iter().any(|target| key_of(target) == *key));
            }
        }
        self.updating.set(false);
    }

    fn save(self: &Rc<Self>, pane: &Rc<Pane>, patch: SourceMarkPatch) {
        let Some(space) = pane.space().filter(|_| self.pending.borrow().is_none()) else {
            return;
        };
        let selected = self.selected.borrow().clone();
        if selected.is_empty() {
            return;
        }
        let paths: Vec<_> = selected
            .iter()
            .filter_map(|target| match target {
                model::Target::Local { file, .. } => Some(file.full.as_path()),
                model::Target::Sftp { .. } => None,
            })
            .collect();
        let held = match device_release::hold_transfer(&paths) {
            Ok(held) => held,
            Err(message) => {
                self.status.set_text(message);
                return;
            }
        };
        let cancel = gio::Cancellable::new();
        self.pending.replace(Some(cancel.clone()));
        self.status.set_text("正在核对选中的资料…");
        self.render();
        let batch = Rc::downgrade(self);
        let pane = Rc::downgrade(pane);
        glib::spawn_future_local(async move {
            let _held = held;
            let result = write_marks(space, selected, patch, &cancel).await;
            let Some(batch) = batch
                .upgrade()
                .filter(|batch| batch.pending.borrow().as_ref() == Some(&cancel))
            else {
                return;
            };
            batch.pending.take();
            match result {
                Ok(count) => {
                    batch.status.set_text(&format!("已更新 {count} 项资料。"));
                    if let Some(pane) = pane.upgrade().filter(|pane| pane.space() == Some(space)) {
                        pane.refresh();
                    }
                }
                Err(message) => batch.status.set_text(&message),
            }
            batch.render();
        });
    }
}

fn insert(selection: &mut Vec<model::Target>, target: &model::Target) {
    let key = key_of(target);
    if selection.len() < MAX_SELECTION && !selection.iter().any(|target| key_of(target) == key) {
        selection.push(target.clone());
    }
}

async fn write_marks(
    space: SpaceId,
    selected: Vec<model::Target>,
    patch: SourceMarkPatch,
    cancel: &gio::Cancellable,
) -> Result<usize, String> {
    let remote = selected
        .iter()
        .filter_map(|target| match target {
            model::Target::Sftp { root, target } => Some(marks::Target {
                root: root.clone(),
                location: target.clone(),
                kind: RemoteEntryKind::File,
            }),
            model::Target::Local { .. } => None,
        })
        .collect::<Vec<_>>();
    glib::future_with_timeout(Duration::from_secs(30), async {
        for target in &remote {
            marks::verify(target, cancel).await?;
        }
        Ok::<(), String>(())
    })
    .await
    .map_err(|_| {
        cancel.cancel();
        "远程资料核对超时。".to_owned()
    })??;
    let cancel = cancel.clone();
    gio::spawn_blocking(move || {
        let mut store = Store::from_environment().map_err(|error| error.to_string())?;
        let mut targets = Vec::with_capacity(selected.len());
        let local_cancel = Cancellation::default();
        for target in selected {
            if cancel.is_cancelled() {
                return Err("已取消批量操作。".to_owned());
            }
            targets.push(match target {
                model::Target::Local { root, file } => {
                    validate_indexed_regular(
                        &file.root,
                        file.root_identity,
                        &file.relative,
                        file.parent_identity,
                        file.identity,
                        &local_cancel,
                    )
                    .map_err(|error| error.to_string())?;
                    AssetMarkTarget::Local {
                        root,
                        path: file.full,
                    }
                }
                model::Target::Sftp { root, target } => AssetMarkTarget::Sftp(
                    marks::Target {
                        root,
                        location: target,
                        kind: RemoteEntryKind::File,
                    }
                    .key(),
                ),
            });
        }
        if cancel.is_cancelled() {
            return Err("已取消批量操作。".to_owned());
        }
        store
            .set_asset_marks(space, &targets, patch)
            .map(|marks| marks.len())
            .map_err(|error| error.to_string())
    })
    .await
    .map_err(|_| "无法写入资料标记。".to_owned())?
}
