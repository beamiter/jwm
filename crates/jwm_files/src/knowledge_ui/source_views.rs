//! Save and restore the source browser's filters under the active space.

use super::{
    Job, TabState, View, error_text, federated_sources, search,
    source_browser::Preferences,
    unified_sources::{self, preferences as unified_preferences},
};
use crate::remote_location::RemoteLocation;
use gtk4::{self as gtk, prelude::*};
use jwm_knowledge::store::{SourceView, SpaceId};
use std::{
    ffi::OsString,
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    rc::Rc,
};

const SAVE: gtk::ResponseType = gtk::ResponseType::Other(1);
const REMOVE: gtk::ResponseType = gtk::ResponseType::Other(2);
const PRESET_BASE: u16 = 10;

struct Preset {
    id: &'static str,
    name: &'static str,
    kind: &'static str,
    mark: &'static str,
    order: &'static str,
    age_days: u32,
}

const PRESETS: &[Preset] = &[
    Preset {
        id: "24h",
        name: "近 24 小时",
        kind: "all",
        mark: "",
        order: "recently-modified",
        age_days: 1,
    },
    Preset {
        id: "important",
        name: "重点跟进",
        kind: "all",
        mark: "important",
        order: "priority",
        age_days: 0,
    },
    Preset {
        id: "canvas",
        name: "Canvas / TSX",
        kind: "canvas",
        mark: "",
        order: "recently-modified",
        age_days: 0,
    },
];

impl Preset {
    fn for_root(&self, root: Option<&Path>) -> SourceView {
        let mut preferences = Preferences::default().to_json();
        preferences["kind"] = self.kind.into();
        preferences["mark"] = self.mark.into();
        preferences["order"] = self.order.into();
        preferences["age_days"] = self.age_days.into();
        SourceView {
            name: self.name.into(),
            settings: settings(root, preferences).to_string(),
        }
    }
}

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
        crate::browser_chrome::style(&dialog);
        let body = gtk::Box::new(gtk::Orientation::Vertical, 8);
        body.set_margin_top(12);
        body.set_margin_bottom(12);
        body.set_margin_start(12);
        body.set_margin_end(12);
        let presets = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        for (index, preset) in PRESETS.iter().enumerate() {
            let button = gtk::Button::with_label(preset.name);
            button.set_widget_name(&format!("jwm-knowledge-view-preset-{}", preset.id));
            let weak = dialog.downgrade();
            button.connect_clicked(move |_| {
                if let Some(dialog) = weak.upgrade() {
                    dialog.response(gtk::ResponseType::Other(PRESET_BASE + index as u16));
                }
            });
            presets.append(&button);
        }
        body.append(&presets);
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
            if let gtk::ResponseType::Other(value) = response
                && let Some(preset) = value
                    .checked_sub(PRESET_BASE)
                    .and_then(|index| PRESETS.get(index as usize))
            {
                view.apply_source_view(&preset.for_root(state.root.as_deref()));
                return;
            }
            let selected = list.active().and_then(|index| views.get(index as usize));
            if response == SAVE {
                let name = entry.text().trim().to_owned();
                if name.is_empty() {
                    return;
                }
                let settings = match pack(&view, &state) {
                    Ok(settings) => settings.to_string(),
                    Err(error) => {
                        view.status.set_text(&error);
                        return;
                    }
                };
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
        let Some(space) = self.current().and_then(|state| state.space) else {
            return;
        };
        let Some(snapshot) = Saved::parse(&saved.settings) else {
            self.status.set_text("无法读取保存的视图筛选。");
            return;
        };
        let name = saved.name.clone();
        self.run(
            Job::Read,
            None,
            move |store, _| {
                let roots = store.roots(space).map_err(error_text)?;
                let remotes = store.remote_sources(space).map_err(error_text)?;
                snapshot.validate(&roots, &remotes)?;
                Ok(snapshot)
            },
            move |view, saved| {
                if view.current().and_then(|state| state.space) != Some(space) {
                    return;
                }
                let Some(state) = view.update(|state| {
                    state.query = search::Query::default();
                    state.show_collected = false;
                    state.inbox = false;
                    state.document = None;
                    state.pdf_page = None;
                    state.ssh_folder = None;
                    match saved {
                        Saved::Local { root, preferences } => {
                            state.root = root;
                            state.source_preferences = preferences;
                            state.location = unified_sources::Location::Local;
                        }
                        Saved::Unified {
                            local_root,
                            local_preferences,
                            saved,
                            ssh_folder,
                        } => {
                            state.root = local_root;
                            state.source_preferences = local_preferences;
                            state.location = saved.location;
                            state.ssh_folder = ssh_folder;
                            state.unified_preferences = saved.preferences;
                        }
                    }
                }) else {
                    return;
                };
                // Reload the saved directory even when its SSH root was already open.
                view.unified_sources.stop();
                view.rebuilding.set(true);
                view.source_browser.restore(&state.source_preferences);
                view.search.restore(&state.query);
                view.rebuilding.set(false);
                view.clear_reader();
                view.status.set_text(&format!("已应用资料视图 {name}。"));
                view.refresh(state);
            },
        );
    }
}

fn pack(view: &View, state: &TabState) -> Result<serde_json::Value, String> {
    let local = settings(state.root.as_deref(), state.source_preferences.to_json());
    if state.location == unified_sources::Location::Local {
        return Ok(local);
    }
    let catalog = view.catalog.borrow();
    let unified = unified_preferences::snapshot(
        &state.location,
        &view.unified_sources.saved_preferences(&state.unified_preferences),
        &catalog.roots,
        &catalog.remote_roots,
    )?;
    let ssh_directory = view.unified_sources.saved_ssh_directory(&state.location);
    Ok(serde_json::json!({
        "version":2,"local":local,"unified":unified,
        "ssh_directory":ssh_directory.map(|directory| directory.to_json()),
    }))
}

fn settings(root: Option<&Path>, preferences: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "version": 1,
        "root": root.map(|root| root.as_os_str().as_bytes()),
        "preferences": preferences,
    })
}

fn unpack(value: &serde_json::Value) -> Option<(Option<PathBuf>, Preferences)> {
    if value["version"].as_u64() != Some(1) {
        return None;
    }
    let raw: Option<Vec<u8>> = serde_json::from_value(value["root"].clone()).ok()?;
    let root = raw.map(|raw| PathBuf::from(OsString::from_vec(raw)));
    if root.as_ref().is_some_and(|path| {
        !path.is_absolute()
            || path
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
    }) {
        return None;
    }
    let preferences = Preferences::from_json(value.get("preferences")?)?;
    Some((root, preferences))
}

enum Saved {
    Local {
        root: Option<PathBuf>,
        preferences: Preferences,
    },
    Unified {
        local_root: Option<PathBuf>,
        local_preferences: Preferences,
        saved: Box<unified_preferences::Saved>,
        ssh_folder: Option<PathBuf>,
    },
}

impl Saved {
    fn parse(settings: &str) -> Option<Self> {
        let value: serde_json::Value = serde_json::from_str(settings).ok()?;
        match value["version"].as_u64()? {
            1 => {
                let (root, preferences) = unpack(&value)?;
                Some(Self::Local { root, preferences })
            }
            2 => {
                let (local_root, local_preferences) = unpack(value.get("local")?)?;
                let saved = unified_preferences::Saved::parse(value.get("unified")?)?;
                let ssh_folder = match value.get("ssh_directory").filter(|value| !value.is_null()) {
                    None => None,
                    Some(directory) => {
                        let unified_sources::Location::Sftp(uri) = &saved.location else {
                            return None;
                        };
                        let source =
                            federated_sources::Source::Sftp(RemoteLocation::parse(uri)?.ok()?);
                        Some(
                            federated_sources::Directory::from_json(directory, &[source])?.relative,
                        )
                    }
                };
                Some(Self::Unified {
                    local_root,
                    local_preferences,
                    saved: Box::new(saved),
                    ssh_folder,
                })
            }
            _ => None,
        }
    }

    fn validate(
        &self,
        roots: &[jwm_knowledge::store::Root],
        remote: &[String],
    ) -> Result<(), String> {
        let local_root = match self {
            Self::Local { root, .. } => root,
            Self::Unified {
                local_root, saved, ..
            } => {
                saved.validate(roots, remote)?;
                saved.validate_local_filesystem()?;
                local_root
            }
        };
        // A previously selected local directory remains scoped on return from
        // unified browsing; do not silently replace a removed grant by all roots.
        if let Some(path) = local_root {
            let root = roots
                .iter()
                .find(|root| &root.path == path)
                .ok_or("此视图的本地来源目录已移除。")?;
            if jwm_knowledge::local_source::root_identity(&root.path)
                .map_err(|error| error.to_string())?
                .key_bytes()
                .as_slice()
                != root.identity
            {
                return Err("此视图的本地来源目录已改变。".into());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn saved_view_versions_keep_local_presets_and_scope_unified_filters() {
        let local = settings(None, Preferences::default().to_json());
        assert!(matches!(
            Saved::parse(&local.to_string()),
            Some(Saved::Local { .. })
        ));
        let remote = "sftp://alice@host.example/reports".to_owned();
        let unified = unified_preferences::snapshot(
            &unified_sources::Location::Sftp(remote.clone()),
            &unified_sources::Preferences::default(),
            &[],
            std::slice::from_ref(&remote),
        )
        .unwrap();
        let view = serde_json::json!({"version":2,"local":local,"unified":unified});
        let saved = Saved::parse(&view.to_string()).unwrap();
        assert!(saved.validate(&[], std::slice::from_ref(&remote)).is_ok());
        assert!(saved.validate(&[], &[]).is_err());
        assert!(Saved::parse(r#"{"version":99}"#).is_none());
    }
}

#[cfg(test)]
mod native_tests {
    use super::*;
    use std::{
        fs,
        time::{Duration, Instant},
    };

    fn find<T: IsA<gtk::Widget> + Clone + 'static>(widget: &gtk::Widget, name: &str) -> Option<T> {
        if widget.widget_name() == name
            && let Ok(value) = widget.clone().downcast::<T>()
        {
            return Some(value);
        }
        let mut child = widget.first_child();
        while let Some(item) = child {
            if let Some(found) = find(&item, name) {
                return Some(found);
            }
            child = item.next_sibling();
        }
        None
    }
    fn until(check: impl Fn() -> bool, message: &str) {
        let context = gtk::glib::MainContext::default();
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
        panic!("{message}");
    }

    #[test]
    #[ignore = "requires isolated GTK and XDG profile"]
    fn native_saved_unified_view_restores_draft_filters_and_rejects_revoked_scope() {
        gtk::init().unwrap();
        let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("isolated data"));
        assert!(data.starts_with(std::env::temp_dir()));
        let folder = data.join("unified-saved-view");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("known.txt"), "measured needle").unwrap();
        let mut store = jwm_knowledge::store::Store::from_environment().unwrap();
        let space = store.create_space("Saved filters").unwrap();
        let identity = jwm_knowledge::local_source::root_identity(&folder).unwrap();
        store
            .allow_root(space, &folder, &identity.key_bytes())
            .unwrap();
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.UnifiedSavedViewAcceptance")
            .flags(gtk::gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gtk::gio::Cancellable::NONE).unwrap();
        crate::open_window(
            &app,
            &folder,
            &folder,
            &[],
            &crate::copy_ui::CopyBuffer::default(),
        );
        let window = app.active_window().unwrap();
        window.set_default_size(1280, 850);
        gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
        let widget = window.upcast_ref::<gtk::Widget>();
        let locations = find::<gtk::ComboBoxText>(widget, "jwm-knowledge-locations")
            .or_else(|| find::<gtk::ComboBoxText>(widget, "jwm-knowledge-source-locations"))
            .expect("location selector");
        let views = find::<gtk::Button>(widget, "jwm-knowledge-source-views").unwrap();
        until(
            || views.is_sensitive() && locations.is_sensitive(),
            "source catalog not ready",
        );
        locations.set_active_id(Some("all"));
        let query = find::<gtk::Entry>(widget, "jwm-knowledge-unified-query").unwrap();
        let kind = find::<gtk::ComboBoxText>(widget, "jwm-knowledge-unified-kind").unwrap();
        let scope = find::<gtk::ComboBoxText>(widget, "jwm-knowledge-unified-scope").unwrap();
        let sort = find::<gtk::ComboBoxText>(widget, "jwm-knowledge-unified-sort").unwrap();
        let tracked = find::<gtk::CheckButton>(widget, "jwm-knowledge-unified-tracked").unwrap();
        let source_key = gtk::gio::File::for_path(&folder).uri().to_string();
        until(
            || query.is_mapped() && scope.set_active_id(Some(&source_key)),
            "unified scope not available",
        );
        query.set_text("needle");
        kind.set_active_id(Some("text"));
        sort.set_active_id(Some("oldest"));
        tracked.set_active(true);
        let dialog = || {
            gtk::Window::list_toplevels()
                .into_iter()
                .filter_map(|window| window.downcast::<gtk::Dialog>().ok())
                .find(|window| {
                    window.widget_name() == "jwm-knowledge-source-saved-views" && window.is_mapped()
                })
        };
        views.emit_clicked();
        until(|| dialog().is_some(), "saved view dialog missing");
        let current = dialog().unwrap();
        find::<gtk::Entry>(current.upcast_ref(), "jwm-knowledge-source-saved-view-name")
            .unwrap()
            .set_text("Unified needle");
        current.response(SAVE);
        until(
            || store.source_views(space).unwrap().len() == 1 && views.is_sensitive(),
            "unified filters were not saved",
        );
        let saved = store.source_views(space).unwrap().remove(0);
        let json: serde_json::Value = serde_json::from_str(&saved.settings).unwrap();
        assert_eq!(json["version"], 2);
        query.set_text("changed");
        kind.set_active_id(Some("image"));
        sort.set_active_id(Some("recent"));
        scope.set_active_id(Some("all"));
        tracked.set_active(false);
        views.emit_clicked();
        until(|| dialog().is_some(), "saved view dialog reopen failed");
        dialog().unwrap().response(gtk::ResponseType::Apply);
        until(
            || {
                query.text() == "needle"
                    && kind.active_id().as_deref() == Some("text")
                    && sort.active_id().as_deref() == Some("oldest")
                    && scope.active_id().as_deref() == Some(source_key.as_str())
                    && tracked.is_active()
                    && views.is_sensitive()
            },
            "unified draft filters did not roundtrip",
        );
        store.revoke_root(space, &folder).unwrap();
        query.set_text("keep current");
        views.emit_clicked();
        until(
            || dialog().is_some(),
            "saved view dialog missing after revoke",
        );
        dialog().unwrap().response(gtk::ResponseType::Apply);
        let status = find::<gtk::Label>(widget, "jwm-knowledge-status").unwrap();
        until(
            || status.text().contains("查询来源已移除"),
            "revoked exact scope was not rejected",
        );
        assert_eq!(query.text(), "keep current");
        window.close();
    }
}
