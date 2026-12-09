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
    count_labels: Vec<(TagColor, glib::WeakRef<gtk::Label>)>,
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
        self.sync_counts();
    }

    fn count_for(&self, color: TagColor) -> usize {
        self.entries
            .values()
            .filter(|tags| tags.contains(&color))
            .count()
    }

    fn sync_counts(&mut self) {
        let counts: HashMap<TagColor, usize> = TagColor::ALL
            .into_iter()
            .map(|c| (c, self.count_for(c)))
            .collect();
        self.count_labels.retain(|(color, weak)| {
            let Some(label) = weak.upgrade() else {
                return false;
            };
            let n = counts.get(color).copied().unwrap_or(0);
            if n == 0 {
                label.set_text("");
                label.set_visible(false);
            } else {
                label.set_text(&n.to_string());
                label.set_visible(true);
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

pub(crate) fn paths_with_tag(color: TagColor) -> Vec<PathBuf> {
    STORE.with_borrow_mut(|store| {
        store.ensure_loaded();
        store
            .entries
            .iter()
            .filter(|(_, tags)| tags.contains(&color))
            .map(|(path, _)| PathBuf::from(path))
            .collect()
    })
}

fn open_tag_browser(
    parent: &gtk::ApplicationWindow,
    color: TagColor,
    navigate: std::rc::Rc<dyn Fn(PathBuf)>,
) {
    let dialog = gtk::Window::builder()
        .title(format!("JWM Files · 标签「{}」", color.label()))
        .transient_for(parent)
        .destroy_with_parent(true)
        .default_width(560)
        .default_height(400)
        .build();
    dialog.set_application(parent.application().as_ref());
    crate::browser_chrome::style(&dialog);
    dialog.set_widget_name("jwm-files-tagged-browser");

    let root = gtk::Box::new(gtk::Orientation::Vertical, 10);
    root.set_margin_start(14);
    root.set_margin_end(14);
    root.set_margin_top(12);
    root.set_margin_bottom(12);

    let header = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let dot = gtk::Label::new(Some("●"));
    dot.add_css_class("jwm-tag-dot");
    dot.add_css_class(color.css_class());
    let heading = gtk::Label::new(Some(&format!("颜色标签：{}", color.label())));
    heading.add_css_class("heading");
    heading.set_xalign(0.0);
    heading.set_hexpand(true);
    header.append(&dot);
    header.append(&heading);
    root.append(&header);

    let list_box = gtk::Box::new(gtk::Orientation::Vertical, 6);
    list_box.set_widget_name("jwm-files-tagged-browser-list");
    let scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .hexpand(true)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&list_box)
        .build();
    root.append(&scroll);

    let paths = paths_with_tag(color);
    if paths.is_empty() {
        let empty = gtk::Label::new(Some("暂无标记此颜色标签的文件或文件夹。"));
        empty.add_css_class("dim-label");
        empty.set_margin_top(20);
        list_box.append(&empty);
    } else {
        for path in paths {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            row.add_css_class("jwm-inspector-card");
            let is_dir = path.is_dir();
            let icon = gtk::Image::from_icon_name(if is_dir {
                "folder-symbolic"
            } else {
                "text-x-generic-symbolic"
            });
            icon.set_pixel_size(16);
            row.append(&icon);

            let info = gtk::Box::new(gtk::Orientation::Vertical, 1);
            info.set_hexpand(true);
            let name = path
                .file_name()
                .map(jwm_file_core::display_native_name)
                .unwrap_or_else(|| jwm_file_core::display_native_name(path.as_os_str()));
            let title = gtk::Label::new(Some(&name));
            title.set_xalign(0.0);
            title.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            let full = gtk::Label::new(Some(&jwm_file_core::display_native_name(path.as_os_str())));
            full.add_css_class("dim-label");
            full.set_xalign(0.0);
            full.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            info.append(&title);
            info.append(&full);
            row.append(&info);

            let open_target = if is_dir {
                Some(path.clone())
            } else {
                path.parent().map(Path::to_path_buf)
            };
            if let Some(dest) = open_target {
                let go = gtk::Button::with_label(if is_dir { "打开" } else { "所在目录" });
                go.add_css_class("flat");
                go.set_valign(gtk::Align::Center);
                let nav = navigate.clone();
                let dlg = dialog.downgrade();
                go.connect_clicked(move |_| {
                    nav(dest.clone());
                    if let Some(d) = dlg.upgrade() {
                        d.close();
                    }
                });
                row.append(&go);
            }

            let remove_btn = gtk::Button::from_icon_name("window-close-symbolic");
            remove_btn.add_css_class("flat");
            remove_btn.set_valign(gtk::Align::Center);
            remove_btn.set_tooltip_text(Some("取消此标签"));
            let row_weak = row.downgrade();
            let list_weak = list_box.downgrade();
            let p_clone = path.clone();
            remove_btn.connect_clicked(move |_| {
                toggle_tag(&p_clone, color);
                if let (Some(list), Some(row)) = (list_weak.upgrade(), row_weak.upgrade()) {
                    list.remove(&row);
                }
            });
            row.append(&remove_btn);
            list_box.append(&row);
        }
    }

    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_key_pressed({
        let dlg = dialog.downgrade();
        move |_, key, _, _| {
            if key == gtk::gdk::Key::Escape
                && let Some(d) = dlg.upgrade()
            {
                d.close();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        }
    });
    dialog.add_controller(keys);
    dialog.set_child(Some(&root));
    dialog.present();
}

pub(super) fn sidebar_section(
    window: &gtk::ApplicationWindow,
    navigate: impl Fn(PathBuf) + 'static,
) -> gtk::Expander {
    let list = gtk::Box::new(gtk::Orientation::Vertical, 2);
    let nav: std::rc::Rc<dyn Fn(PathBuf)> = std::rc::Rc::new(navigate);
    for color in TagColor::ALL {
        let row_box = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let dot = gtk::Label::new(Some("●"));
        dot.add_css_class("jwm-tag-dot");
        dot.add_css_class(color.css_class());
        let label = gtk::Label::new(Some(color.label()));
        label.set_xalign(0.0);
        label.set_hexpand(true);
        let count = gtk::Label::new(None);
        count.add_css_class("dim-label");
        count.add_css_class("jwm-numeric");
        count.set_visible(false);
        STORE.with_borrow_mut(|store| {
            store.ensure_loaded();
            let n = store.count_for(color);
            if n > 0 {
                count.set_text(&n.to_string());
                count.set_visible(true);
            }
            store.count_labels.push((color, count.downgrade()));
        });
        row_box.append(&dot);
        row_box.append(&label);
        row_box.append(&count);

        let btn = gtk::Button::builder()
            .child(&row_box)
            .has_frame(false)
            .build();
        btn.set_widget_name(&format!("jwm-files-sidebar-tag-{}", color.key()));
        btn.add_css_class("jwm-sidebar-action");
        btn.set_tooltip_text(Some(&format!("查看所有「{}」标签项目", color.label())));
        let win = window.downgrade();
        let nav = nav.clone();
        btn.connect_clicked(move |_| {
            if let Some(win) = win.upgrade() {
                open_tag_browser(&win, color, nav.clone());
            }
        });
        list.append(&btn);
    }
    let expander = gtk::Expander::builder()
        .label("颜色标签")
        .expanded(false)
        .child(&list)
        .build();
    expander.set_widget_name("jwm-files-sidebar-tags");
    expander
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
