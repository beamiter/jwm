//! Shared lifetime, worker and verified result actions for the two local
//! storage tools. A panel observes one committed directory at a time.
use crate::{
    IndexedReveal, RevealRequest, Shared, browser_chrome, device_release, native_path,
    space_analyzer_ui as space,
};
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use jwm_content_ui::{accessibility, forms};
use jwm_file_core::{Cancellation, FileIdentity, FileKind, fold_display_query};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
};

mod scan;
pub(super) use scan::{Progress, ProgressSlot};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Language {
    Chinese,
    English,
}

impl Language {
    pub(super) fn from_preferences<'a>(names: impl IntoIterator<Item = &'a str>) -> Self {
        for name in names {
            let code = name.split(['_', '-', '.', '@']).next().unwrap_or_default();
            if code.eq_ignore_ascii_case("zh") {
                return Self::Chinese;
            }
            if code.eq_ignore_ascii_case("en") {
                return Self::English;
            }
        }
        // Keep the rest of Files' default when GTK has no language preference.
        Self::Chinese
    }

    pub(super) fn text(self, zh: &'static str, en: &'static str) -> &'static str {
        match self {
            Self::Chinese => zh,
            Self::English => en,
        }
    }

    pub(super) fn size_text(self, bytes: u64) -> String {
        // Gtk's preferred language may differ from GLib's LC_MESSAGES,
        // especially under C.UTF-8. Match the rest of the panel for bytes.
        match (self, bytes) {
            (_, 1024..) => crate::transfer_progress::format_bytes(bytes).to_string(),
            (Self::Chinese, _) => format!("{bytes} 字节"),
            (Self::English, 1) => "1 byte".into(),
            (Self::English, _) => format!("{bytes} bytes"),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Root {
    pub path: PathBuf,
    pub identity: FileIdentity,
}

#[derive(Clone, Copy)]
enum Tool {
    Space,
    Duplicates,
}

pub(super) struct Summary {
    pub observed: u64,
    pub skipped: u64,
    pub excluded_mounts: u64,
    pub incomplete: bool,
    pub limited: bool,
}

impl Summary {
    fn label(&self, language: Language) -> String {
        let n = self.observed;
        let mut parts = vec![match (self.incomplete, language) {
            (true, Language::Chinese) => format!("部分结果 · 已扫描 {n} 项"),
            (true, Language::English) => format!("Partial results · {n} scanned"),
            (false, Language::Chinese) => format!("已扫描 {n} 项"),
            (false, Language::English) => format!("{n} scanned"),
        }];
        if self.limited {
            parts.push(language.text("已达上限", "Limit reached").into());
        }
        if self.skipped != 0 {
            parts.push(match language {
                Language::Chinese => format!("跳过 {} 项", self.skipped),
                Language::English => format!("{} skipped", self.skipped),
            });
        }
        if self.excluded_mounts != 0 {
            parts.push(match language {
                Language::Chinese => format!("排除 {} 个挂载点", self.excluded_mounts),
                Language::English if self.excluded_mounts == 1 => "1 mount excluded".into(),
                Language::English => format!("{} mounts excluded", self.excluded_mounts),
            });
        }
        parts.join(" · ")
    }
}

type Reveal = Rc<dyn Fn(PathBuf, RevealRequest)>;
type Filter = Rc<dyn Fn(&Rc<Panel>, String)>;

struct Parent {
    root: Root,
    query: String,
    mode: space::Mode,
}

pub(super) struct Panel {
    tool: Tool,
    pub lang: Language,
    window: glib::WeakRef<gtk::Window>,
    root: RefCell<Root>,
    ancestors: RefCell<Vec<Parent>>,
    pub mode: Cell<space::Mode>,
    pub returning_from: RefCell<Option<Root>>,
    path: gtk::Label,
    status: gtk::Label,
    activity: gtk::Spinner,
    up: gtk::Button,
    refresh: gtk::Button,
    search: gtk::SearchEntry,
    pub metrics: [gtk::Label; 3],
    pub body: gtk::Box,
    pub count: gtk::Label,
    partial: gtk::Label,
    copy: gtk::Button,
    reveal: gtk::Button,
    selected: RefCell<Option<IndexedReveal>>,
    submit: Reveal,
    scan: RefCell<Option<Cancellation>>,
    projection: RefCell<Option<Cancellation>>,
    activate_on_ready: Cell<bool>,
    filter: RefCell<Option<Filter>>,
}

pub(super) fn icon_button(name: &str, description: &str) -> gtk::Button {
    let button = gtk::Button::from_icon_name(name);
    button.set_tooltip_text(Some(description));
    accessibility::set_text(&button, description, None);
    button
}

pub(super) fn single_line() -> gtk::Label {
    gtk::Label::builder()
        .xalign(0.0)
        .hexpand(true)
        .ellipsize(gtk::pango::EllipsizeMode::Middle)
        .build()
}

impl Panel {
    fn show(
        owner: &gtk::ApplicationWindow,
        tool: Tool,
        lang: Language,
        root: Root,
        submit: Reveal,
    ) -> gtk::Window {
        let (name, title, prompt, cards, hint) = match tool {
            Tool::Space => (
                "jwm-files-space-analyzer",
                lang.text("空间分析", "Storage usage"),
                lang.text("筛选当前层的名称", "Filter items in this folder"),
                [
                    ("jwm-files-space-total", lang.text("文件大小", "File size")),
                    ("jwm-files-space-allocated", lang.text("磁盘占用", "On disk")),
                    ("jwm-files-space-files", lang.text("文件数", "Files")),
                ],
                lang.text(
                    "包含隐藏文件，不跟随链接或跨挂载点。硬链接只计一次大小。磁盘占用为文件系统报告的文件块数，未扣除共享区块。",
                    "Includes hidden files. Links and other mounts are skipped. Hard links count once toward sizes. Disk usage is reported file blocks, including shared blocks.",
                ),
            ),
            Tool::Duplicates => (
                "jwm-files-duplicate-finder",
                lang.text("重复文件查找", "Duplicate files"),
                lang.text("筛选路径或 SHA-256（至少 8 位）", "Path or SHA-256 (8+ hex digits)"),
                [
                    ("jwm-files-dup-groups", lang.text("重复组", "Groups")),
                    ("jwm-files-dup-copies", lang.text("额外副本", "Extra copies")),
                    ("jwm-files-dup-wasted", lang.text("重复数据", "Duplicate data")),
                ],
                lang.text(
                    "只读。按文件大小筛选并完整核对 SHA-256。包含隐藏文件，跳过空文件、符号链接及其他挂载点。硬链接只计一次。重复数据按文件大小估算，不保证可释放等量磁盘空间。",
                    "Read only. Matches require equal sizes and full SHA-256 checks. Includes hidden files. Empty files, symbolic links and other mounts are skipped. Hard links count once. Duplicate data is a logical estimate. Actual space savings may differ.",
                ),
            ),
        };
        let window = gtk::Window::builder()
            .title(format!("JWM Files · {title}"))
            .transient_for(owner)
            .destroy_with_parent(true)
            .default_width(790)
            .default_height(590)
            .build();
        window.set_application(owner.application().as_ref());
        browser_chrome::style(&window);
        window.add_css_class("jwm-space-analyzer");
        window.set_widget_name(name);

        let column = gtk::Box::new(gtk::Orientation::Vertical, 10);
        column.add_css_class("jwm-storage");
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let up = icon_button(
            "go-up-symbolic",
            lang.text("返回上一层 (Alt+←)", "Back to parent (Alt+Left)"),
        );
        up.set_widget_name("jwm-storage-up");
        up.set_visible(matches!(tool, Tool::Space));
        let path = single_line();
        path.add_css_class("heading");
        path.set_widget_name("jwm-storage-folder");
        let activity = gtk::Spinner::new();
        let refresh = gtk::Button::new();
        refresh.set_widget_name("jwm-storage-refresh");
        header.append(&up);
        header.append(&path);
        header.append(&activity);
        header.append(&refresh);
        column.append(&header);
        let metrics_box = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        metrics_box.set_homogeneous(true);
        let metrics = cards.map(|(name, caption)| {
            let cell = gtk::Box::new(gtk::Orientation::Vertical, 2);
            cell.add_css_class("jwm-inspector-card");
            let title = single_line();
            title.set_label(caption);
            title.add_css_class("jwm-inspector-key");
            let value = single_line();
            value.set_widget_name(name);
            value.add_css_class("title-3");
            value.add_css_class("jwm-numeric");
            cell.append(&title);
            cell.append(&value);
            metrics_box.append(&cell);
            value
        });
        column.append(&metrics_box);
        let controls = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let search = gtk::SearchEntry::builder()
            .placeholder_text(prompt)
            .hexpand(true)
            .build();
        search.set_widget_name("jwm-storage-search");
        accessibility::set_text(&search, prompt, Some("Ctrl+F"));
        let count = gtk::Label::new(None);
        count.add_css_class("dim-label");
        count.add_css_class("jwm-numeric");
        count.set_widget_name("jwm-storage-count");
        let partial = gtk::Label::new(Some(lang.text("部分结果", "Partial results")));
        partial.set_widget_name("jwm-storage-partial");
        partial.add_css_class("warning");
        partial.set_visible(false);
        controls.append(&search);
        controls.append(&partial);
        controls.append(&count);
        column.append(&controls);
        let body = gtk::Box::new(gtk::Orientation::Vertical, 8);
        body.set_vexpand(true);
        column.append(&body);
        let status = single_line();
        status.set_ellipsize(gtk::pango::EllipsizeMode::End);
        status.set_widget_name(match tool {
            Tool::Space => "jwm-files-space-status",
            Tool::Duplicates => "jwm-files-dup-status",
        });
        let info = gtk::MenuButton::builder()
            .icon_name("dialog-information-symbolic")
            .build();
        let help = lang.text("统计范围", "What is included");
        info.set_tooltip_text(Some(help));
        accessibility::set_text(&info, help, None);
        let note = gtk::Label::builder()
            .label(hint)
            .max_width_chars(40)
            .wrap(true)
            .build();
        let popover = gtk::Popover::new();
        popover.set_child(Some(&note));
        info.set_popover(Some(&popover));
        let copy = icon_button(
            "edit-copy-symbolic",
            lang.text("复制完整路径", "Copy full path"),
        );
        copy.set_widget_name("jwm-storage-copy");
        let reveal = gtk::Button::with_label(lang.text("在文件夹中定位", "Show in folder"));
        reveal.add_css_class("suggested-action");
        reveal.set_widget_name("jwm-storage-reveal");
        let close = gtk::Button::with_label(lang.text("关闭", "Close"));
        let footer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        footer.append(&info);
        footer.append(&status);
        footer.append(&forms::actions(&[&copy, &reveal, &close]));
        column.append(&footer);
        window.set_child(Some(&column));

        let panel = Rc::new(Self {
            tool,
            lang,
            window: window.downgrade(),
            root: RefCell::new(root),
            ancestors: RefCell::new(Vec::new()),
            mode: Cell::default(),
            returning_from: RefCell::default(),
            path,
            status,
            activity,
            up,
            refresh,
            search,
            metrics,
            body,
            count,
            partial,
            copy,
            reveal,
            selected: RefCell::default(),
            submit,
            scan: RefCell::default(),
            projection: RefCell::default(),
            activate_on_ready: Cell::default(),
            filter: RefCell::default(),
        });
        panel.bind(&window, &close);
        panel.start(None);
        window.present();
        window
    }

    fn bind(self: &Rc<Self>, window: &gtk::Window, close: &gtk::Button) {
        close.connect_clicked({
            let window = window.downgrade();
            move |_| {
                if let Some(window) = window.upgrade() {
                    window.close();
                }
            }
        });
        self.up.connect_clicked({
            let weak = Rc::downgrade(self);
            move |_| {
                if let Some(panel) = weak.upgrade() {
                    panel.back();
                }
            }
        });
        self.refresh.connect_clicked({
            let weak = Rc::downgrade(self);
            move |_| {
                if let Some(panel) = weak.upgrade() {
                    if let Some(cancel) = panel.scan.borrow().as_ref() {
                        cancel.cancel();
                        panel.refresh.set_sensitive(false);
                        panel.message(panel.lang.text("正在取消…", "Cancelling…"));
                    } else {
                        panel.start(None);
                    }
                }
            }
        });
        self.copy.connect_clicked({
            let weak = Rc::downgrade(self);
            move |_| {
                if let Some(panel) = weak.upgrade() {
                    panel.copy_path();
                }
            }
        });
        self.reveal.connect_clicked({
            let weak = Rc::downgrade(self);
            move |_| {
                if let Some(panel) = weak.upgrade() {
                    panel.reveal_selected();
                }
            }
        });
        // Invalidate the current action immediately. Waiting for the
        // delayed search-changed signal could reveal the previous hit on
        // a quick paste followed by Enter.
        self.search.connect_changed({
            let weak = Rc::downgrade(self);
            move |_| {
                if let Some(panel) = weak.upgrade() {
                    panel.refilter();
                }
            }
        });
        self.search.connect_activate({
            let weak = Rc::downgrade(self);
            move |_| {
                if let Some(panel) = weak.upgrade() {
                    if panel.projection.borrow().is_some() {
                        panel.activate_on_ready.set(true);
                    } else {
                        panel.activate_selected();
                    }
                }
            }
        });
        self.search.connect_stop_search({
            let weak = Rc::downgrade(self);
            move |_| {
                if let Some(panel) = weak.upgrade() {
                    panel.escape();
                }
            }
        });
        let keys = gtk::EventControllerKey::new();
        keys.connect_key_pressed({
            let weak = Rc::downgrade(self);
            move |_, key, _, mods| {
                let Some(panel) = weak.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                let mods = mods & gtk::accelerator_get_default_mod_mask();
                match (key, mods) {
                    (gdk::Key::Escape, mask) if mask.is_empty() => panel.escape(),
                    (gdk::Key::f, gdk::ModifierType::CONTROL_MASK) => {
                        panel.search.grab_focus();
                    }
                    (gdk::Key::c, gdk::ModifierType::CONTROL_MASK) => panel.copy_path(),
                    (gdk::Key::r, gdk::ModifierType::CONTROL_MASK) => panel.start(None),
                    (gdk::Key::Left, gdk::ModifierType::ALT_MASK) => panel.back(),
                    _ => return glib::Propagation::Proceed,
                }
                glib::Propagation::Stop
            }
        });
        window.add_controller(keys);
        // Keep the panel alive with its window. Never hold the window itself
        // in a callback installed on one of its descendants.
        window.connect_hide({
            let panel = self.clone();
            move |_| {
                if let Some(cancel) = panel.scan.take() {
                    cancel.cancel();
                }
                panel.clear_filter();
            }
        });
    }

    fn escape(&self) {
        if !self.search.text().is_empty() {
            self.search.set_text("");
            self.search.grab_focus();
        } else if let Some(window) = self.window.upgrade() {
            window.close();
        }
    }

    fn copy_path(&self) {
        if self.copy.is_sensitive()
            && let Some(item) = self.selected.borrow().as_ref()
        {
            let (path, uri) = native_path::path_text(&item.root.join(&item.relative));
            self.copy.clipboard().set_text(&path);
            self.message(if uri {
                self.lang.text("已复制文件 URI", "File URI copied")
            } else {
                self.lang.text("已复制路径", "Path copied")
            });
        }
    }

    fn activate_selected(self: &Rc<Self>) {
        let selected = self.selected.borrow().clone();
        if let Some(folder) = selected.filter(|item| item.kind == FileKind::Directory) {
            self.descend(Root {
                path: folder.root.join(folder.relative),
                identity: folder.item,
            });
        } else {
            self.reveal_selected();
        }
    }

    pub(super) fn message(&self, message: &str) {
        self.status.set_text(message);
        self.status.set_tooltip_text(Some(message));
    }

    pub(super) fn select(&self, item: Option<IndexedReveal>) {
        let enabled = item.is_some() && self.projection.borrow().is_none();
        self.selected.replace(item);
        self.copy.set_sensitive(enabled);
        self.reveal.set_sensitive(enabled);
    }

    pub(super) fn reveal_selected(&self) {
        let Some(item) = self
            .selected
            .borrow()
            .clone()
            .filter(|_| self.reveal.is_sensitive())
        else {
            return;
        };
        let Some(name) = item.relative.file_name() else {
            return;
        };
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let parent = item.root.join(&item.relative);
        let Some(parent) = parent.parent() else {
            return;
        };
        self.message(self.lang.text("正在核对位置…", "Checking location…"));
        let resume = crate::index_search_ui::suspend_for_reveal(&window);
        let weak = self.window.clone();
        let label = self.status.downgrade();
        let lang = self.lang;
        (self.submit)(
            parent.to_owned(),
            RevealRequest {
                names: vec![name.to_owned()],
                indexed: Some(item),
                expires: None,
                expected_selection: None,
                complete: Some(Box::new(move |result| {
                    glib::idle_add_local_once(move || {
                        let Some(window) = weak.upgrade().filter(|w| w.is_visible()) else {
                            return;
                        };
                        resume(&window);
                        if result.is_ok() {
                            let owner = window.transient_for();
                            window.close();
                            if let Some(owner) = owner {
                                owner.present();
                            }
                        } else if let Some(label) = label.upgrade() {
                            let reason = match result {
                                Err(crate::index_search_ui::CHANGED_ITEM) => lang.text(
                                    "项目已变化，请重新扫描。",
                                    "Item changed. Refresh to try again.",
                                ),
                                Err(reason) if lang == Language::Chinese => reason,
                                _ => {
                                    "Cannot show this item. Check the folder and available tabs, then refresh."
                                }
                            };
                            label.set_text(reason);
                            label.set_tooltip_text(Some(reason));
                        }
                    });
                })),
            },
        );
    }

    fn clear_filter(&self) {
        self.activate_on_ready.set(false);
        self.filter.take();
        if let Some(cancel) = self.projection.take() {
            cancel.cancel();
        }
        self.select(None);
    }

    pub(super) fn on_filter(self: &Rc<Self>, filter: impl Fn(&Rc<Self>, String) + 'static) {
        self.filter.replace(Some(Rc::new(filter)));
        self.refilter();
    }

    pub(super) fn refilter(self: &Rc<Self>) {
        if let Some(filter) = self.filter.borrow().clone() {
            filter(self, fold_display_query(&self.search.text()));
        }
    }

    /// Keep sorting and scanning large result sets off the GTK loop. A prior
    /// filter can never publish over a newer query or a new directory scan.
    pub(super) fn project<T: Send + 'static>(
        self: &Rc<Self>,
        job: impl FnOnce(&Cancellation) -> T + Send + 'static,
        apply: impl FnOnce(&Rc<Self>, T) + 'static,
    ) {
        let cancel = Cancellation::default();
        if let Some(old) = self.projection.replace(Some(cancel.clone())) {
            old.cancel();
        }
        self.activate_on_ready.set(false);
        self.select(None);
        let weak = Rc::downgrade(self);
        let worker_cancel = cancel.clone();
        let request = gio::spawn_blocking(move || job(&worker_cancel));
        glib::spawn_future_local(async move {
            let result = request.await;
            let Some(panel) = weak.upgrade().filter(|_| cancel.check().is_ok()) else {
                return;
            };
            panel.projection.take();
            match result {
                Ok(data) => {
                    apply(&panel, data);
                    if panel.activate_on_ready.replace(false) {
                        panel.activate_selected();
                    }
                }
                Err(_) => panel.message(
                    panel
                        .lang
                        .text("无法筛选，请重试。", "Could not filter. Please try again."),
                ),
            }
        });
    }

    pub(super) fn descend(self: &Rc<Self>, root: Root) {
        if self.scan.borrow().is_some() || self.projection.borrow().is_some() {
            return;
        }
        if self.preparing(&root) {
            return;
        }
        self.ancestors.borrow_mut().push(Parent {
            root: self.root.replace(root),
            query: self.search.text().to_string(),
            mode: self.mode.get(),
        });
        self.returning_from.take();
        self.start(Some(""));
    }

    fn back(self: &Rc<Self>) {
        if self.scan.borrow().is_some() {
            return;
        }
        let parent = self.ancestors.borrow_mut().pop();
        if let Some(parent) = parent {
            if self.preparing(&parent.root) {
                self.ancestors.borrow_mut().push(parent);
                return;
            }
            self.returning_from
                .replace(Some(self.root.replace(parent.root)));
            self.mode.set(parent.mode);
            self.start(Some(&parent.query));
        }
    }

    fn preparing(&self, root: &Root) -> bool {
        if device_release::is_preparing(&root.path) {
            self.message(self.lang.text(
                device_release::PREPARING,
                "This device is being unmounted or ejected.",
            ));
            true
        } else {
            false
        }
    }
}

pub(super) fn install(
    app: &gtk::Application,
    window: &gtk::ApplicationWindow,
    state: &Shared,
    status: &gtk::Label,
    lang: Language,
    reveal: impl Fn(PathBuf, RevealRequest) + 'static,
) {
    let reveal: Reveal = Rc::new(reveal);
    for (tool, name, key) in [
        (Tool::Space, "space-analyzer", "<Alt>u"),
        (Tool::Duplicates, "find-duplicates", "<Alt>d"),
    ] {
        let action = gio::SimpleAction::new(name, None);
        let owner = window.downgrade();
        let state = Rc::downgrade(state);
        let status = status.downgrade();
        let submit = reveal.clone();
        let active = glib::WeakRef::<gtk::Window>::new();
        action.connect_activate(move |_, _| {
            let (Some(owner), Some(state), Some(status)) =
                (owner.upgrade(), state.upgrade(), status.upgrade())
            else {
                return;
            };
            let root = {
                let browser = state.borrow();
                if browser.in_knowledge() || browser.tabs.active().remote.is_some() {
                    return;
                }
                let Some(held) = browser
                    .parent
                    .as_ref()
                    .filter(|_| browser.pending.is_none())
                else {
                    status.set_text(lang.text(
                        "请先打开一个已载入的本地目录。",
                        "Wait for the local folder to finish loading.",
                    ));
                    return;
                };
                Root {
                    path: browser.path().clone(),
                    identity: held.identity(),
                }
            };
            if let Some(previous) = active.upgrade() {
                previous.close();
            }
            active.set(Some(&Panel::show(&owner, tool, lang, root, submit.clone())));
        });
        window.add_action(&action);
        app.set_accels_for_action(&format!("win.{name}"), &[key]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_gtk_preferences_in_order_and_keeps_default_without_a_match() {
        let label = |names| Language::from_preferences(names).text("空间", "Storage");
        assert_eq!(label(["de", "EN-us", "zh_TW"]), "Storage");
        assert_eq!(label(["zh_CN.UTF-8", "en", "C"]), "空间");
        assert_eq!(label(["en_GB@var", "zh", "C"]), "Storage");
        assert_eq!(label(["C.UTF-8", "C", ""]), "空间");
        assert_eq!(Language::English.size_text(1), "1 byte");
        assert_eq!(Language::English.size_text(0), "0 bytes");
        assert_eq!(Language::Chinese.size_text(0), "0 字节");
        assert_eq!(Language::Chinese.size_text(1023), "1023 字节");
    }

    #[test]
    fn incomplete_counts_explicitly_name_limits_skips_and_excluded_mounts() {
        let summary = Summary {
            observed: 110,
            skipped: 3,
            excluded_mounts: 1,
            incomplete: true,
            limited: true,
        };
        assert_eq!(
            summary.label(Language::Chinese),
            "部分结果 · 已扫描 110 项 · 已达上限 · 跳过 3 项 · 排除 1 个挂载点"
        );
        assert_eq!(
            summary.label(Language::English),
            "Partial results · 110 scanned · Limit reached · 3 skipped · 1 mount excluded"
        );
    }
}
