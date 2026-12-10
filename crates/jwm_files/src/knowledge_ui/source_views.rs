//! Save and restore the source browser's filters under the active space.

use super::{Job, TabState, View, error_text, search, source_browser::Preferences};
use gtk4::{self as gtk, prelude::*};
use jwm_knowledge::store::{SourceView, SpaceId};
use std::{
    ffi::OsString,
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::PathBuf,
    rc::Rc,
};

const SAVE: gtk::ResponseType = gtk::ResponseType::Other(1);
const REMOVE: gtk::ResponseType = gtk::ResponseType::Other(2);

impl View {
    pub(super) fn open_source_views(self: &Rc<Self>) {
        if self.pending.borrow().is_some() {
            return;
        }
        let Some(space) = self.current().and_then(|tab| tab.space) else {
            return;
        };
        self.run(
            Job::Read,
            None,
            move |store, _| store.source_views(space).map_err(error_text),
            move |view, views| view.present_source_views(space, views),
        );
    }

    fn present_source_views(self: &Rc<Self>, space: SpaceId, views: Vec<SourceView>) {
        let Some(parent) = self.reader.root().and_downcast::<gtk::Window>() else {
            return;
        };
        let dialog = gtk::Dialog::builder()
            .title("智能视图")
            .transient_for(&parent)
            .destroy_with_parent(true)
            .modal(true)
            .default_width(440)
            .build();
        dialog.set_widget_name("jwm-knowledge-source-saved-views");
        let body = gtk::Box::new(gtk::Orientation::Vertical, 8);
        body.set_margin_top(12);
        body.set_margin_bottom(12);
        body.set_margin_start(12);
        body.set_margin_end(12);
        let list = gtk::ComboBoxText::new();
        list.set_widget_name("jwm-knowledge-source-saved-views-picker");
        crate::browser_chrome::accessible_text(&list, "已保存的资料视图", None);
        for view in &views {
            list.append_text(&view.name);
        }
        if !views.is_empty() {
            list.set_active(Some(0));
        }
        body.append(&list);
        let entry = gtk::Entry::builder()
            .placeholder_text("保存当前筛选为新视图")
            .max_length(128)
            .activates_default(true)
            .build();
        entry.set_widget_name("jwm-knowledge-source-saved-view-name");
        crate::browser_chrome::accessible_text(&entry, "智能视图名称", None);
        body.append(&entry);
        dialog.content_area().append(&body);
        dialog.add_button("关闭", gtk::ResponseType::Cancel);
        dialog
            .add_button("删除", REMOVE)
            .set_sensitive(!views.is_empty());
        dialog
            .add_button("应用", gtk::ResponseType::Apply)
            .set_sensitive(!views.is_empty());
        let save = dialog.add_button("保存当前视图", SAVE);
        save.set_sensitive(false);
        dialog.set_default_response(SAVE);
        entry.connect_changed(move |entry| save.set_sensitive(!entry.text().trim().is_empty()));
        let weak = Rc::downgrade(self);
        dialog.connect_response(move |dialog, response| {
            dialog.destroy();
            let Some(view) = weak.upgrade() else { return };
            let Some(state) = view.current().filter(|tab| tab.space == Some(space)) else {
                return;
            };
            let selected = list.active().and_then(|index| views.get(index as usize));
            if response == SAVE {
                let name = entry.text().trim().to_owned();
                if name.is_empty() {
                    return;
                }
                let settings = pack(&state).to_string();
                view.run(
                    Job::Write,
                    None,
                    move |mut store, _| {
                        store
                            .create_source_view(space, &name, &settings)
                            .map_err(error_text)
                    },
                    |view, ()| view.status.set_text("已保存当前资料视图。"),
                );
            } else if response == gtk::ResponseType::Apply
                && let Some(selected) = selected
            {
                view.apply_source_view(selected);
            } else if response == REMOVE
                && let Some(selected) = selected
            {
                let name = selected.name.clone();
                view.run(
                    Job::Write,
                    None,
                    move |store, _| store.remove_source_view(space, &name).map_err(error_text),
                    |view, ()| view.status.set_text("已移除资料视图。"),
                );
            }
        });
        dialog.present();
    }

    fn apply_source_view(self: &Rc<Self>, saved: &SourceView) {
        let Some((root, preferences)) = unpack(&saved.settings) else {
            self.status.set_text("无法读取保存的视图筛选。");
            return;
        };
        if root.as_ref().is_some_and(|path| {
            !self
                .catalog
                .borrow()
                .roots
                .iter()
                .any(|root| &root.path == path)
        }) {
            self.status.set_text("此视图的来源目录已移除。");
            return;
        }
        let Some(state) = self.update(|state| {
            state.root = root;
            state.query = search::Query::default();
            state.show_collected = false;
            state.inbox = false;
            state.document = None;
            state.pdf_page = None;
            state.source_preferences = preferences;
        }) else {
            return;
        };
        self.rebuilding.set(true);
        self.source_browser.restore(&state.source_preferences);
        self.search.restore(&state.query);
        self.rebuilding.set(false);
        self.clear_reader();
        self.status
            .set_text(&format!("已应用资料视图 {}。", saved.name));
        self.refresh(state);
    }
}

fn pack(state: &TabState) -> serde_json::Value {
    serde_json::json!({
        "version": 1,
        "root": state.root.as_ref().map(|root| root.as_os_str().as_bytes()),
        "preferences": state.source_preferences.to_json(),
    })
}

fn unpack(settings: &str) -> Option<(Option<PathBuf>, Preferences)> {
    let value: serde_json::Value = serde_json::from_str(settings).ok()?;
    if value["version"].as_u64() != Some(1) {
        return None;
    }
    let raw: Option<Vec<u8>> = serde_json::from_value(value["root"].clone()).ok()?;
    let root = raw.map(|raw| PathBuf::from(OsString::from_vec(raw)));
    if root.as_ref().is_some_and(|path| !path.is_absolute()) {
        return None;
    }
    let preferences = Preferences::from_json(value.get("preferences")?)?;
    Some((root, preferences))
}
