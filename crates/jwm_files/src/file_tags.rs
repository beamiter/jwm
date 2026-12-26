//! Persistent color tags for local files and folders with live visual sync.
use crate::{Shared, context_scope::Scope, copy_ui, row_model::FileRowModel, selection::positions};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::Location;
use serde::{Deserialize, Serialize};
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap},
    ffi::OsString,
    fs,
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    sync::Arc,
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

    pub(crate) fn label_in(self, lang: crate::language::Language) -> &'static str {
        let english = match self {
            Self::Red => "Important",
            Self::Orange => "To do",
            Self::Yellow => "Work",
            Self::Green => "Done",
            Self::Blue => "Reference",
            Self::Purple => "Personal",
            Self::Gray => "Archive",
        };
        lang.text(self.label(), english)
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

// Compare exact native bytes on the hot filter path, without allocating
// a display string or normalizing path components for each comparison.
type TagMap = BTreeMap<OsString, Vec<TagColor>>;

/// UTF-8 paths keep the original spelling, including literal replacement characters.
/// Native byte paths are separate so no string prefix has to be reserved.
#[derive(Serialize, Deserialize)]
struct PersistedTags<T = Vec<TagColor>> {
    version: u32,
    entries: BTreeMap<String, T>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    native_entries: Vec<(Vec<u8>, T)>,
}

impl PersistedTags {
    fn decode(raw: &[u8]) -> Result<TagMap, String> {
        let parsed: Self = serde_json::from_slice(raw).map_err(|error| error.to_string())?;
        if !matches!(parsed.version, 1 | 2) {
            return Err("不支持此标签配置版本。".into());
        }
        let mut entries = TagMap::new();
        let text = parsed
            .entries
            .into_iter()
            .map(|(key, tags)| (OsString::from(key), tags));
        let native = parsed
            .native_entries
            .into_iter()
            .map(|(key, tags)| (OsString::from_vec(key), tags));
        for (path, mut tags) in text.chain(native) {
            if !Path::new(&path).is_absolute() || path.as_bytes().contains(&0) {
                return Err("标签路径无效。".into());
            }
            tags.sort_unstable();
            tags.dedup();
            if !tags.is_empty() && entries.insert(path, tags).is_some() {
                return Err("标签配置中有重复路径。".into());
            }
        }
        Ok(entries)
    }

    fn encode(entries: &TagMap) -> Result<Vec<u8>, String> {
        let mut file = PersistedTags {
            version: 1,
            entries: BTreeMap::new(),
            native_entries: Vec::new(),
        };
        for (path, tags) in entries {
            if let Some(name) = path.to_str() {
                file.entries.insert(name.to_owned(), tags);
            } else {
                file.version = 2;
                file.native_entries.push((path.as_bytes().to_vec(), tags));
            }
        }
        serde_json::to_vec_pretty(&file).map_err(|error| error.to_string())
    }
}

/// A worker sees a single committed revision, even if a different window edits tags.
#[derive(Clone, Default)]
pub(crate) struct TagSnapshot(Arc<TagMap>);

impl TagSnapshot {
    pub(crate) fn matches(&self, path: &Path, color: Option<TagColor>) -> bool {
        self.0
            .get(path.as_os_str())
            .is_some_and(|tags| color.is_none_or(|color| tags.contains(&color)))
    }
}

#[derive(Default)]
struct TagStore {
    storage_path: PathBuf,
    load_error: Option<String>,
    etag: Option<glib::GString>,
    entries: TagSnapshot,
    bound: HashMap<usize, (glib::WeakRef<gtk::Box>, PathBuf)>,
    count_labels: Vec<(TagColor, glib::WeakRef<gtk::Label>)>,
}

impl TagStore {
    fn open(storage_path: PathBuf) -> Self {
        let mut store = Self {
            storage_path,
            ..Self::default()
        };
        match gio::File::for_path(&store.storage_path).load_contents(gio::Cancellable::NONE) {
            Ok((raw, etag)) => {
                store.etag = etag;
                match PersistedTags::decode(&raw) {
                    Ok(entries) => store.entries = TagSnapshot(Arc::new(entries)),
                    Err(error) => store.load_error = Some(error),
                }
            }
            Err(error) if error.matches(gio::IOErrorEnum::NotFound) => {}
            Err(error) => store.load_error = Some(error.to_string()),
        }
        store
    }

    fn commit(&mut self, next: TagMap) -> Result<(), String> {
        let json = PersistedTags::encode(&next)?;
        if let Some(parent) = self.storage_path.parent() {
            fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        self.etag = gio::File::for_path(&self.storage_path)
            .replace_contents(
                &json,
                self.etag.as_deref(),
                false,
                gio::FileCreateFlags::REPLACE_DESTINATION | gio::FileCreateFlags::PRIVATE,
                gio::Cancellable::NONE,
            )
            .map_err(|error| error.to_string())?;
        self.bound.retain(|_, (widget, path)| {
            let Some(widget) = widget.upgrade() else {
                return false;
            };
            let tags = next.get(path.as_os_str());
            if tags != self.entries.0.get(path.as_os_str()) {
                Self::sync_widget(&widget, tags.map(Vec::as_slice).unwrap_or_default());
            }
            true
        });
        self.entries = TagSnapshot(Arc::new(next));
        self.sync_counts();
        Ok(())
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

    fn counts(&self) -> [usize; TagColor::ALL.len()] {
        let mut counts = [0; TagColor::ALL.len()];
        for &color in self.entries.0.values().flatten() {
            counts[color as usize] += 1;
        }
        counts
    }

    fn sync_counts(&mut self) {
        let counts = self.counts();
        self.count_labels.retain(|(color, weak)| {
            let Some(label) = weak.upgrade() else {
                return false;
            };
            let n = counts[*color as usize];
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

type TagWatcher = Box<dyn Fn() -> bool>;

thread_local! {
    static STORE: RefCell<TagStore> = RefCell::new(TagStore::open(
        glib::user_config_dir().join("jwm-files").join("tags.json")
    ));
    static WATCHERS: RefCell<Vec<TagWatcher>> = const { RefCell::new(Vec::new()) };
}

pub(crate) fn tag_snapshot() -> TagSnapshot {
    STORE.with_borrow(|store| store.entries.clone())
}

pub(crate) fn watch_tags(callback: impl Fn() -> bool + 'static) {
    WATCHERS.with_borrow_mut(|watchers| watchers.push(Box::new(callback)));
}

pub(crate) fn tags_for(path: &Path) -> Vec<TagColor> {
    STORE.with_borrow(|store| {
        store
            .entries
            .0
            .get(path.as_os_str())
            .cloned()
            .unwrap_or_default()
    })
}

#[cfg(test)]
pub(crate) fn has_any_tag(path: &Path) -> bool {
    tag_snapshot().matches(path, None)
}

#[derive(Clone, Copy)]
enum Change {
    Toggle(TagColor),
    Remove(TagColor),
    Clear,
}

// Commit the entire selection once. Toggling a mixed selection fills in the
// missing tags; only a fully tagged selection removes the color.
fn change_tags(paths: &[PathBuf], change: Change) -> Result<bool, String> {
    let (added, changed) = STORE.with_borrow_mut(|store| {
        if let Some(error) = &store.load_error {
            return Err(format!("无法读取原有标签配置，已保留原文件。{error}"));
        }
        let added = matches!(change, Change::Toggle(color)
            if paths.iter().any(|path| !store.entries.matches(path, Some(color))));
        let mut next = (*store.entries.0).clone();
        for path in paths {
            match change {
                Change::Toggle(color) if added => {
                    let tags = next.entry(path.as_os_str().to_owned()).or_default();
                    if let Err(pos) = tags.binary_search(&color) {
                        tags.insert(pos, color);
                    }
                }
                Change::Toggle(color) | Change::Remove(color) => {
                    if let Some(tags) = next.get_mut(path.as_os_str()) {
                        tags.retain(|tag| *tag != color);
                        if tags.is_empty() {
                            next.remove(path.as_os_str());
                        }
                    }
                }
                Change::Clear => {
                    next.remove(path.as_os_str());
                }
            }
        }
        let changed = next != *store.entries.0;
        if changed {
            store
                .commit(next)
                .map_err(|error| format!("保存颜色标签失败：{error}"))?;
        }
        Ok((added, changed))
    })?;
    if changed {
        // Observers may synchronously obtain the new snapshot and bind rows.
        let mut listeners = WATCHERS.take();
        listeners.retain(|notify| notify());
        WATCHERS.with_borrow_mut(|watchers| watchers.append(&mut listeners));
    }
    Ok(added)
}

pub(crate) fn toggle_tag(path: &Path, color: TagColor) -> Result<bool, String> {
    change_tags(&[path.to_owned()], Change::Toggle(color))
}

#[cfg(test)]
pub(crate) fn clear_tags(path: &Path) {
    change_tags(&[path.to_owned()], Change::Clear).unwrap();
}

pub(crate) fn bind_dots(container: &gtk::Box, path: &Path) {
    let ptr = container.as_ptr() as usize;
    STORE.with_borrow_mut(|store| {
        let tags = store
            .entries
            .0
            .get(path.as_os_str())
            .map(Vec::as_slice)
            .unwrap_or_default();
        TagStore::sync_widget(container, tags);
        store
            .bound
            .insert(ptr, (container.downgrade(), path.to_owned()));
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
    STORE.with_borrow(|store| {
        store
            .entries
            .0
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
            let header_msg = heading.clone();
            remove_btn.connect_clicked(move |_| {
                // A different window may already have removed this tag.
                if let Err(error) =
                    change_tags(std::slice::from_ref(&p_clone), Change::Remove(color))
                {
                    header_msg.set_text(&error);
                    return;
                }
                header_msg.set_text(&format!("颜色标签：{}", color.label()));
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
    let counts = STORE.with_borrow(TagStore::counts);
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
            let n = counts[color as usize];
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
            let Some(model) = selection.model().and_downcast::<FileRowModel>() else {
                return;
            };
            if browser.tabs.active().remote.is_some() || Scope::observe(&browser, &model).is_none()
            {
                return;
            }
            let bits = selection.selection();
            let mut found = Vec::with_capacity(bits.size() as usize);
            for pos in positions(&bits) {
                let Some(entry) = browser.entries.get(pos as usize) else {
                    return;
                };
                let Location::Local(path) = &entry.location;
                found.push(path.clone());
            }
            found
        };
        if paths.is_empty() {
            if let Some(status) = status.upgrade() {
                copy_ui::notice(&status, "请先选择要设置颜色标签的项目。");
            }
            return;
        }
        let change = if key == "clear" {
            Change::Clear
        } else if let Some(color) = TagColor::from_key(key) {
            Change::Toggle(color)
        } else {
            return;
        };
        let message = match change_tags(&paths, change) {
            Ok(added) => match change {
                Change::Clear => format!("已清除 {} 项的颜色标签。", paths.len()),
                Change::Toggle(color) | Change::Remove(color) => {
                    let verb = if added { "已标记" } else { "已取消" };
                    format!("{verb}「{}」标签（{} 项）。", color.label(), paths.len())
                }
            },
            Err(error) => {
                if let Some(status) = status.upgrade() {
                    copy_ui::notice(&status, &error);
                }
                return;
            }
        };
        if let Some(status) = status.upgrade() {
            copy_ui::notice(&status, &message);
        }
        on_changed();
    });
    window.add_action(&action);
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::{cell::Cell, os::unix::fs::DirBuilderExt, rc::Rc};

    // Never edit the user's actual tags from the test harness.
    pub(crate) fn with_tags(initial: Option<&str>, test: impl FnOnce(&Path)) {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("jwm-tags-{}-{nonce}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let file = dir.join("tags.json");
        if let Some(content) = initial {
            fs::write(&file, content).unwrap();
        }
        let store = STORE.replace(TagStore::open(file.clone()));
        let observers = WATCHERS.take();
        test(&file);
        STORE.set(store);
        WATCHERS.set(observers);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn toggle_and_clear_tags_update_sorted_tag_list() {
        with_tags(None, |_| {
            let path = Path::new("/tmp/jwm-tag-unit-test-item.txt");
            assert!(!has_any_tag(path));
            assert!(toggle_tag(path, TagColor::Blue).unwrap());
            assert!(toggle_tag(path, TagColor::Red).unwrap());
            assert_eq!(tags_for(path), vec![TagColor::Red, TagColor::Blue]);
            assert!(has_any_tag(path));
            assert!(!toggle_tag(path, TagColor::Red).unwrap());
            assert_eq!(tags_for(path), vec![TagColor::Blue]);
            clear_tags(path);
            assert!(!has_any_tag(path));
        });
    }

    #[test]
    fn native_paths_and_literal_replacement_character_stay_distinct_after_reload() {
        let original = r#"{"version":1,"entries":{"/tmp/�":["green"]}}"#;
        with_tags(Some(original), |file| {
            let literal = Path::new("/tmp/�");
            let raw = PathBuf::from(OsString::from_vec(b"/tmp/\xff".to_vec()));
            let other = PathBuf::from(OsString::from_vec(b"/tmp/\x80".to_vec()));
            let previous = tag_snapshot();
            assert!(Arc::ptr_eq(&previous.0, &tag_snapshot().0));
            assert!(previous.matches(literal, Some(TagColor::Green)));
            assert!(!previous.matches(&raw, None));
            toggle_tag(&raw, TagColor::Red).unwrap();
            toggle_tag(&other, TagColor::Purple).unwrap();
            STORE.set(TagStore::open(file.to_owned()));
            assert_eq!(paths_with_tag(TagColor::Green), [literal.to_owned()]);
            assert_eq!(paths_with_tag(TagColor::Red), std::slice::from_ref(&raw));
            assert_eq!(paths_with_tag(TagColor::Purple), [other]);
            let current = tag_snapshot();
            std::thread::spawn(move || {
                assert!(!previous.matches(&raw, None));
                assert!(current.matches(&raw, None));
                assert!(current.matches(&raw, Some(TagColor::Red)));
                assert!(!current.matches(&raw, Some(TagColor::Green)));
            })
            .join()
            .unwrap();
        });
    }

    #[test]
    fn mixed_selection_adds_then_removes_all_with_one_notification_per_edit() {
        with_tags(None, |file| {
            let paths = [PathBuf::from("/a"), PathBuf::from("/b")];
            let change = Change::Toggle(TagColor::Red);
            toggle_tag(&paths[0], TagColor::Red).unwrap();
            toggle_tag(&paths[0], TagColor::Blue).unwrap();
            let calls = Rc::new(Cell::new(0));
            watch_tags({
                let calls = calls.clone();
                move || {
                    calls.set(calls.get() + 1);
                    let snapshot = tag_snapshot();
                    let expected = calls.get() == 1;
                    assert_eq!(
                        snapshot.matches(Path::new("/a"), Some(TagColor::Red)),
                        expected
                    );
                    assert_eq!(
                        snapshot.matches(Path::new("/b"), Some(TagColor::Red)),
                        expected
                    );
                    expected
                }
            });
            assert!(change_tags(&paths, change).unwrap());
            assert_eq!(calls.get(), 1);
            let reloaded = TagStore::open(file.to_owned());
            assert_eq!(reloaded.counts()[TagColor::Red as usize], 2);
            assert!(!change_tags(&paths, change).unwrap());
            assert_eq!(calls.get(), 2);
            assert_eq!(tags_for(&paths[0]), vec![TagColor::Blue]);
            assert!(!has_any_tag(&paths[1]));
            change_tags(&paths, Change::Remove(TagColor::Red)).unwrap();
            assert!(!has_any_tag(&paths[1]));
            change_tags(&paths, Change::Clear).unwrap();
            assert_eq!(calls.get(), 2);
            assert!(TagStore::open(file.to_owned()).entries.0.is_empty());
        });
    }

    #[test]
    fn read_and_write_failures_do_not_publish_changes() {
        with_tags(Some("broken"), |file| {
            assert!(toggle_tag(Path::new("/a"), TagColor::Gray).is_err());
            assert_eq!(fs::read_to_string(file).unwrap(), "broken");
        });
        with_tags(None, |file| {
            let path = Path::new("/a");
            toggle_tag(path, TagColor::Gray).unwrap();
            fs::remove_file(file).unwrap();
            fs::create_dir(file).unwrap();
            watch_tags(|| panic!("unsaved edits must not be published"));
            assert!(toggle_tag(path, TagColor::Blue).is_err());
            assert_eq!(tags_for(path), vec![TagColor::Gray]);
        });
    }
}
