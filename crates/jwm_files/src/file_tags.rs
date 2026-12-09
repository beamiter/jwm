//! Persistent color tags for local files and folders with live visual sync.
use crate::{Shared, copy_ui, row_model::FileRowModel};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::Location;
use serde::{Deserialize, Serialize};
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap},
    fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum TagColor {
    Red,
    Orange,
    Yellow,
    Green,
    Blue,
    Purple,
    Gray,
}

impl TagColor {
    pub(crate) const ALL: [Self; 7] = [
        Self::Red,
        Self::Orange,
        Self::Yellow,
        Self::Green,
        Self::Blue,
        Self::Purple,
        Self::Gray,
    ];

    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Red => "red",
            Self::Orange => "orange",
            Self::Yellow => "yellow",
            Self::Green => "green",
            Self::Blue => "blue",
            Self::Purple => "purple",
            Self::Gray => "gray",
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Red => "重要",
            Self::Orange => "待办",
            Self::Yellow => "工作",
            Self::Green => "完成",
            Self::Blue => "参考",
            Self::Purple => "个人",
            Self::Gray => "归档",
        }
    }

    pub(crate) fn css_class(self) -> &'static str {
        match self {
            Self::Red => "jwm-tag-red",
            Self::Orange => "jwm-tag-orange",
            Self::Yellow => "jwm-tag-yellow",
            Self::Green => "jwm-tag-green",
            Self::Blue => "jwm-tag-blue",
            Self::Purple => "jwm-tag-purple",
            Self::Gray => "jwm-tag-gray",
        }
    }

    pub(crate) fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|color| color.key() == key)
    }
}

#[derive(Default, Serialize, Deserialize)]
struct PersistedTags {
    version: u32,
    entries: BTreeMap<String, Vec<TagColor>>,
}

#[derive(Default)]
struct TagStore {
    loaded: bool,
    storage_path: Option<PathBuf>,
    entries: BTreeMap<String, Vec<TagColor>>,
    bound: HashMap<usize, (glib::WeakRef<gtk::Box>, String)>,
}

impl TagStore {
    fn ensure_loaded(&mut self) {
        if self.loaded {
            return;
        }
        self.loaded = true;
        let path = glib::user_config_dir().join("jwm-files").join("tags.json");
        self.storage_path = Some(path.clone());
        if let Ok(raw) = fs::read_to_string(&path)
            && let Ok(parsed) = serde_json::from_str::<PersistedTags>(&raw)
        {
            self.entries = parsed.entries;
        }
    }

    fn save(&self) {
        let Some(path) = &self.storage_path else {
            return;
        };
        if let Some(parent) = path.parent()
            && fs::create_dir_all(parent).is_err()
        {
            return;
        }
        let payload = PersistedTags {
            version: 1,
            entries: self.entries.clone(),
        };
        let Ok(json) = serde_json::to_string_pretty(&payload) else {
            return;
        };
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, json).is_ok() {
            let _ = fs::rename(&tmp, path);
        }
    }

    fn sync_widget(container: &gtk::Box, tags: &[TagColor]) {
        while let Some(child) = container.first_child() {
            container.remove(&child);
        }
        if tags.is_empty() {
            container.set_visible(false);
            return;
        }
        for color in tags {
            let dot = gtk::Label::new(Some("●"));
            dot.add_css_class("jwm-tag-dot");
            dot.add_css_class(color.css_class());
            dot.set_tooltip_text(Some(color.label()));
            container.append(&dot);
        }
        container.set_visible(true);
    }

    fn sync_path(&mut self, key: &str) {
        let tags = self.entries.get(key).cloned().unwrap_or_default();
        self.bound.retain(|_, (widget, bound_key)| {
            let Some(widget) = widget.upgrade() else {
                return false;
            };
            if bound_key == key {
                Self::sync_widget(&widget, &tags);
            }
            true
        });
    }
}

thread_local! {
    static STORE: RefCell<TagStore> = RefCell::new(TagStore::default());
}

fn path_key(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

pub(crate) fn tags_for(path: &Path) -> Vec<TagColor> {
    let key = path_key(path);
    STORE.with_borrow_mut(|store| {
        store.ensure_loaded();
        store.entries.get(&key).cloned().unwrap_or_default()
    })
}

pub(crate) fn has_any_tag(path: &Path) -> bool {
    let key = path_key(path);
    STORE.with_borrow_mut(|store| {
        store.ensure_loaded();
        store.entries.get(&key).is_some_and(|tags| !tags.is_empty())
    })
}

pub(crate) fn toggle_tag(path: &Path, color: TagColor) -> bool {
    let key = path_key(path);
    STORE.with_borrow_mut(|store| {
        store.ensure_loaded();
        let added = {
            let entry = store.entries.entry(key.clone()).or_default();
            if let Some(pos) = entry.iter().position(|c| *c == color) {
                entry.remove(pos);
                false
            } else {
                entry.push(color);
                entry.sort();
                entry.dedup();
                true
            }
        };
        if store.entries.get(&key).is_some_and(Vec::is_empty) {
            store.entries.remove(&key);
        }
        store.save();
        store.sync_path(&key);
        added
    })
}

pub(crate) fn clear_tags(path: &Path) {
    let key = path_key(path);
    STORE.with_borrow_mut(|store| {
        store.ensure_loaded();
        if store.entries.remove(&key).is_some() {
            store.save();
            store.sync_path(&key);
        }
    });
}

pub(crate) fn bind_dots(container: &gtk::Box, path: &Path) {
    let key = path_key(path);
    let ptr = container.as_ptr() as usize;
    STORE.with_borrow_mut(|store| {
        store.ensure_loaded();
        let tags = store.entries.get(&key).cloned().unwrap_or_default();
        TagStore::sync_widget(container, &tags);
        store.bound.insert(ptr, (container.downgrade(), key));
    });
}

pub(crate) fn unbind_dots(container: &gtk::Box) {
    let ptr = container.as_ptr() as usize;
    STORE.with_borrow_mut(|store| {
        store.bound.remove(&ptr);
    });
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
    container.set_visible(false);
}

pub(crate) fn append_tag_submenu(menu: &gio::Menu) {
    let sub = gio::Menu::new();
    for color in TagColor::ALL {
        let item = gio::MenuItem::new(Some(&format!("● {}", color.label())), None);
        item.set_action_and_target_value(Some("win.toggle-tag"), Some(&color.key().to_variant()));
        sub.append_item(&item);
    }
    let clear = gio::MenuItem::new(Some("清除全部标签"), None);
    clear.set_action_and_target_value(Some("win.toggle-tag"), Some(&"clear".to_variant()));
    sub.append_item(&clear);
    menu.append_submenu(Some("颜色标签"), &sub);
}

pub(super) fn install_actions(
    window: &gtk::ApplicationWindow,
    state: &Shared,
    selection: &gtk::MultiSelection,
    status: &gtk::Label,
    on_changed: impl Fn() + 'static,
) {
    let action = gio::SimpleAction::new("toggle-tag", Some(glib::VariantTy::STRING));
    let (state, selection, status) = (state.clone(), selection.downgrade(), status.downgrade());
    action.connect_activate(move |_, param| {
        let Some(key) = param.and_then(glib::Variant::str) else {
            return;
        };
        let Some(selection) = selection.upgrade() else {
            return;
        };
        let paths: Vec<PathBuf> = {
            let browser = state.borrow();
            let model_ok = selection
                .model()
                .and_downcast::<FileRowModel>()
                .is_some_and(|model| model.represents(&browser.entries));
            if !model_ok {
                return;
            }
            let bits = selection.selection();
            let mut found = Vec::new();
            if let Some((mut iter, mut pos)) = gtk::BitsetIter::init_first(&bits) {
                loop {
                    if let Some(entry) = browser.entries.get(pos as usize) {
                        let Location::Local(path) = &entry.location;
                        found.push(path.clone());
                    }
                    match iter.next() {
                        Some(next) => pos = next,
                        None => break,
                    }
                }
            }
            found
        };
        if paths.is_empty() {
            if let Some(status) = status.upgrade() {
                copy_ui::notice(&status, "请先选择要设置颜色标签的项目。");
            }
            return;
        }
        if key == "clear" {
            for path in &paths {
                clear_tags(path);
            }
            if let Some(status) = status.upgrade() {
                copy_ui::notice(&status, &format!("已清除 {} 项的颜色标签。", paths.len()));
            }
        } else if let Some(color) = TagColor::from_key(key) {
            let mut added_count = 0usize;
            for path in &paths {
                if toggle_tag(path, color) {
                    added_count += 1;
                }
            }
            if let Some(status) = status.upgrade() {
                let verb = if added_count > 0 {
                    "已标记"
                } else {
                    "已取消"
                };
                copy_ui::notice(
                    &status,
                    &format!("{verb}「{}」标签（{} 项）。", color.label(), paths.len()),
                );
            }
        }
        on_changed();
    });
    window.add_action(&action);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggle_and_clear_tags_update_sorted_tag_list() {
        let path = PathBuf::from("/tmp/jwm-tag-unit-test-item.txt");
        clear_tags(&path);
        assert!(!has_any_tag(&path));
        assert!(toggle_tag(&path, TagColor::Blue));
        assert!(toggle_tag(&path, TagColor::Red));
        assert_eq!(tags_for(&path), vec![TagColor::Red, TagColor::Blue]);
        assert!(has_any_tag(&path));
        assert!(!toggle_tag(&path, TagColor::Red));
        assert_eq!(tags_for(&path), vec![TagColor::Blue]);
        clear_tags(&path);
        assert!(!has_any_tag(&path));
    }
}
