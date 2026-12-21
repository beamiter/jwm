//! Mirror the folder controls. The scope, sort order and name stay independent
//! of the extra filters, including when those filters are cleared together.
use super::{Direction, IndexedItem, SearchPanel, page_button};
use crate::find_in_folder::{
    KindFilter,
    filters::{Controls, Filter},
};
use gtk4::{self as gtk, prelude::*};
use std::cell::Cell;
use std::rc::Rc;
use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

const KINDS: &[(KindFilter, &str)] = &[
    (KindFilter::All, "全部类型"),
    (KindFilter::Regular, "普通文件"),
    (KindFilter::Folders, "文件夹"),
    (KindFilter::Images, "图片"),
    (KindFilter::Documents, "文档"),
    (KindFilter::Code, "代码"),
    (KindFilter::Archives, "压缩包"),
    (KindFilter::Media, "音视频"),
    (KindFilter::Tagged, "已加标签"),
];

pub(super) struct Conditions {
    kind: gtk::DropDown,
    extra: Controls,
    clear: gtk::Button,
    changing: Cell<bool>,
}

impl Conditions {
    pub fn new(column: &gtk::Box, row: &gtk::Box, seed: Filter) -> Self {
        let kind = gtk::DropDown::from_strings(&KINDS.iter().map(|p| p.1).collect::<Vec<_>>());
        kind.set_widget_name("jwm-files-index-kind");
        kind.set_width_request(100);
        crate::browser_chrome::accessible_text(&kind, "类型", None);
        let extra = Controls::with_prefix(column, "jwm-files-index-filter");
        let clear = page_button("清除条件", "jwm-files-index-filter-clear");
        clear.add_css_class("flat");
        clear.set_tooltip_text(Some("保留文件名、排序和隐藏项设置，重置类型及更多条件"));
        kind.set_selected(
            KINDS
                .iter()
                .position(|p| p.0 == seed.kind)
                .unwrap_or_default() as u32,
        );
        extra.set(seed);
        extra.toggle.set_active(seed.has_extra());
        row.append(&kind);
        row.append(&extra.toggle);
        row.append(&clear);
        Self {
            kind,
            extra,
            clear,
            changing: Cell::new(false),
        }
    }

    pub fn read(&self) -> Filter {
        let kind = KINDS
            .get(self.kind.selected() as usize)
            .map(|p| p.0)
            .unwrap_or_default();
        self.extra.read(kind)
    }

    pub fn sync(&self, editable: bool) {
        self.kind.set_sensitive(editable);
        self.clear
            .set_sensitive(editable && self.read() != Filter::default());
        for field in &self.extra.fields {
            field.set_sensitive(editable);
        }
    }

    pub fn connect(&self, ui: &Rc<SearchPanel>) {
        for field in std::iter::once(&self.kind).chain(&self.extra.fields) {
            let weak = Rc::downgrade(ui);
            field.connect_selected_notify(move |_| {
                if let Some(ui) = weak
                    .upgrade()
                    .filter(|ui| !ui.closed.get() && !ui.conditions.changing.get())
                {
                    ui.conditions.extra.sync();
                    ui.conditions_changed();
                }
            });
        }
        super::on_click(&self.clear, ui, |ui| {
            let fields = &ui.conditions;
            fields.changing.set(true);
            fields.kind.set_selected(0);
            fields.extra.clear();
            fields.changing.set(false);
            ui.conditions_changed();
            ui.entry.grab_focus();
        });
        let weak = Rc::downgrade(ui);
        crate::file_tags::watch_tags(move || {
            let Some(ui) = weak.upgrade().filter(|ui| !ui.closed.get()) else {
                return false;
            };
            // A new first page may still be computing its tag snapshot.
            // Ignore abandoned queries while an edited field awaits Enter.
            if ui.conditions.read().uses_tags()
                && (ui.queued.get()
                    || ui.query_epoch.get() == Some(ui.epoch.get())
                    || ui.page_plan.borrow().is_some())
            {
                ui.conditions_changed();
            } else if ui.list.selected_row().is_some() {
                ui.controls();
            }
            true
        });
    }
}

impl SearchPanel {
    pub(super) fn update_details(&self, selected: Option<(&IndexedItem, &[u8])>) {
        let Some((item, raw)) = selected else {
            self.details.set_text("");
            self.details.set_tooltip_text(None);
            return;
        };
        let mut parts = Vec::new();
        if let Some(size) = item.bytes {
            parts.push(
                gtk::glib::format_size_full(size, gtk::glib::FormatSizeFlags::IEC_UNITS)
                    .to_string(),
            );
        } else if item.directory {
            parts.push("文件夹".into());
        }
        if let Some(stamp) = item
            .modified
            .and_then(|time| crate::primary_list::format_modified(time, "%Y-%m-%d %H:%M"))
        {
            parts.push(format!("修改于 {stamp}"));
        }
        let path = self.browser.path.join(OsStr::from_bytes(raw));
        parts.extend(
            crate::file_tags::tags_for(&path)
                .iter()
                .map(|tag| tag.label().to_owned()),
        );
        self.details.set_text(&parts.join("  ·  "));
        if let Some(size) = item.bytes {
            parts[0] = format!("{size} 字节");
        }
        self.details.set_tooltip_text(Some(&parts.join("  ·  ")));
    }

    pub(super) fn has_query(&self) -> bool {
        let literal = self.entry.text();
        literal.len() <= jwm_file_core::NameQuery::MAX_BYTES
            && (!literal.is_empty() || self.conditions.read() != Filter::default())
    }

    fn conditions_changed(self: &Rc<Self>) {
        self.invalidate();
        self.submit(Direction::First);
    }
}
