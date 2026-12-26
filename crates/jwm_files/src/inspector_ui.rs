//! Docked right-side live preview and metadata inspector sidebar (Alt+P).
#[cfg(test)]
mod acceptance;
mod multi;
mod reader;
mod scheduler;

use crate::{
    Shared, browser_chrome,
    language::Language,
    properties_ui,
    row_model::{FileIcon, FileRowModel},
};
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use jwm_file_core::{ChildCounts, FileKind, Location, PreviewFormat, display_native_name};
use reader::load_detail_in_background;
use std::{
    cell::{Cell, RefCell},
    path::Path,
    rc::{Rc, Weak},
    time::{SystemTime, UNIX_EPOCH},
};

enum PreviewResult {
    Image {
        width: u32,
        height: u32,
        source_width: u32,
        source_height: u32,
        rgba: Vec<u8>,
        format: PreviewFormat,
    },
    Text {
        snippet: String,
        lines: usize,
        truncated: bool,
    },
    Archive {
        format: &'static str,
        entries: usize,
        uncompressed: u64,
        truncated: bool,
        sample: Vec<String>,
        encrypted: bool,
    },
    Directory(ChildCounts),
    UnreadableArchive,
    UnreadableFolder,
    None,
}

struct DetailPayload {
    mode: u32,
    allocated: Option<u64>,
    links: Option<u64>,
    symlink_target: Option<String>,
    preview: PreviewResult,
}

pub(super) struct Inspector {
    pub(super) container: gtk::Box,
    browser: Weak<RefCell<crate::Browser>>,
    selection: gtk::MultiSelection,
    visible: Cell<bool>,
    generation: Cell<u64>,
    details: scheduler::Scheduled,
    lang: Language,
    preview_frame: gtk::Box,
    preview_stack: gtk::Stack,
    preview_icon: gtk::Image,
    preview_picture: gtk::Picture,
    preview_text: gtk::Label,
    preview_caption: gtk::Label,
    title: gtk::Label,
    subtitle: gtk::Label,
    meta_rows: gtk::Box,
    actions_box: gtk::Box,
}

fn format_modified(modified: Option<SystemTime>) -> String {
    let Some(time) = modified else {
        return "—".into();
    };
    let Ok(duration) = time.duration_since(UNIX_EPOCH) else {
        return "—".into();
    };
    glib::DateTime::from_unix_local(duration.as_secs() as i64)
        .ok()
        .and_then(|dt| dt.format("%Y-%m-%d %H:%M:%S").ok())
        .map(|s| s.to_string())
        .unwrap_or_else(|| "—".into())
}

fn kind_label(kind: FileKind, path: &Path, lang: Language) -> String {
    match kind {
        FileKind::Directory => lang.text("文件夹", "Folder").into(),
        FileKind::Symlink => lang.text("符号链接", "Symbolic link").into(),
        FileKind::Other => lang.text("特殊文件", "Special file").into(),
        FileKind::Regular => path
            .extension()
            .and_then(|e| e.to_str())
            .filter(|e| !e.is_empty() && e.len() <= 12)
            .map(|e| format!("{} {}", e.to_ascii_uppercase(), lang.text("文件", "file")))
            .unwrap_or_else(|| lang.text("普通文件", "Regular file").into()),
    }
}

fn add_meta_row(container: &gtk::Box, key: &str, value: &str, selectable: bool) {
    let row = gtk::Box::new(gtk::Orientation::Vertical, 1);
    let k = gtk::Label::new(Some(key));
    k.add_css_class("jwm-inspector-key");
    k.set_xalign(0.0);
    let v = gtk::Label::new(Some(value));
    v.add_css_class("jwm-inspector-val");
    v.add_css_class("jwm-numeric");
    v.set_xalign(0.0);
    v.set_wrap(true);
    v.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    v.set_selectable(selectable);
    row.append(&k);
    row.append(&v);
    container.append(&row);
}

fn clear_box(container: &gtk::Box) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
}

fn action_button(label: &str, icon: &str, action: &str) -> gtk::Button {
    let inner = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    inner.set_halign(gtk::Align::Center);
    let img = gtk::Image::from_icon_name(icon);
    img.set_pixel_size(14);
    inner.append(&img);
    inner.append(&gtk::Label::new(Some(label)));
    let btn = gtk::Button::builder().child(&inner).build();
    btn.add_css_class("jwm-inspector-action");
    btn.set_action_name(Some(action));
    browser_chrome::accessible_text(&btn, label, None);
    btn.set_hexpand(true);
    btn
}

fn primary_action_button(label: &str, icon: &str, action: &str) -> gtk::Button {
    let btn = action_button(label, icon, action);
    btn.add_css_class("jwm-inspector-primary-action");
    btn
}

fn describe_children(counts: ChildCounts, lang: Language) -> String {
    let mut parts = [
        (counts.folders, FileKind::Directory),
        (counts.files, FileKind::Regular),
        (counts.links, FileKind::Symlink),
        (counts.other, FileKind::Other),
    ]
    .into_iter()
    .filter(|(count, _)| *count != 0)
    .map(|(count, kind)| lang.kind_count(kind, count as u64))
    .collect::<Vec<_>>();
    if counts.truncated {
        parts.insert(
            0,
            match lang {
                Language::Chinese => {
                    format!("仅统计前 {} 项", jwm_file_core::DIRECTORY_PREVIEW_LIMIT)
                }
                Language::English => format!(
                    "First {} entries only",
                    jwm_file_core::DIRECTORY_PREVIEW_LIMIT
                ),
            },
        );
    }
    if counts.skipped != 0 {
        parts.push(match lang {
            Language::Chinese => format!("跳过 {} 项", counts.skipped),
            Language::English => format!("{} skipped", counts.skipped),
        });
    }
    if parts.is_empty() {
        lang.text("空文件夹", "Empty folder").into()
    } else {
        parts.join(" · ")
    }
}

impl Inspector {
    pub(super) fn install(
        app: &gtk::Application,
        window: &gtk::ApplicationWindow,
        state: &Shared,
        selection: &gtk::MultiSelection,
        views: &gtk::Stack,
        lang: Language,
    ) -> Rc<Self> {
        let container = gtk::Box::new(gtk::Orientation::Vertical, 0);
        container.set_widget_name("jwm-files-inspector");
        container.add_css_class("jwm-inspector");
        container.set_hexpand(false);
        container.set_width_request(312);
        container.set_visible(false);

        let header = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        header.add_css_class("jwm-inspector-header");
        let heading = gtk::Label::new(Some(lang.text("预览与详情", "Preview and details")));
        heading.add_css_class("heading");
        heading.set_xalign(0.0);
        heading.set_hexpand(true);
        let close = gtk::Button::from_icon_name("window-close-symbolic");
        close.add_css_class("flat");
        close.set_action_name(Some("win.toggle-inspector"));
        close.set_tooltip_text(Some(
            lang.text("关闭预览侧栏（Alt+P）", "Close preview sidebar (Alt+P)"),
        ));
        browser_chrome::accessible_text(
            &close,
            lang.text("关闭预览侧栏", "Close preview sidebar"),
            Some("Alt+P"),
        );
        header.append(&heading);
        header.append(&close);
        container.append(&header);

        let body = gtk::Box::new(gtk::Orientation::Vertical, 10);
        body.set_margin_start(12);
        body.set_margin_end(12);
        body.set_margin_top(10);
        body.set_margin_bottom(12);

        let preview_frame = gtk::Box::new(gtk::Orientation::Vertical, 6);
        preview_frame.add_css_class("jwm-inspector-preview-box");
        preview_frame.set_valign(gtk::Align::Start);

        let preview_stack = gtk::Stack::builder()
            .hhomogeneous(false)
            .vhomogeneous(false)
            .build();
        let preview_icon = gtk::Image::from_icon_name("folder-symbolic");
        preview_icon.set_pixel_size(56);
        preview_icon.set_halign(gtk::Align::Center);
        preview_icon.set_valign(gtk::Align::Center);
        preview_icon.set_margin_top(20);
        preview_icon.set_margin_bottom(20);
        preview_stack.add_named(&preview_icon, Some("icon"));

        let preview_picture = gtk::Picture::builder()
            .can_shrink(true)
            .keep_aspect_ratio(true)
            .height_request(160)
            .build();
        preview_stack.add_named(&preview_picture, Some("image"));

        let preview_text = gtk::Label::new(None);
        preview_text.set_widget_name("jwm-files-inspector-snippet");
        preview_text.add_css_class("jwm-inspector-snippet");
        preview_text.set_xalign(0.0);
        preview_text.set_yalign(0.0);
        preview_text.set_wrap(true);
        preview_text.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        preview_text.set_selectable(true);
        preview_stack.add_named(&preview_text, Some("text"));

        preview_frame.append(&preview_stack);

        let preview_caption = gtk::Label::new(None);
        preview_caption.set_widget_name("jwm-files-inspector-caption");
        preview_caption.add_css_class("dim-label");
        preview_caption.set_halign(gtk::Align::Center);
        preview_caption.set_ellipsize(gtk::pango::EllipsizeMode::End);
        preview_caption.set_visible(false);
        preview_frame.append(&preview_caption);

        body.append(&preview_frame);

        let title = gtk::Label::new(None);
        title.set_widget_name("jwm-files-inspector-title");
        title.add_css_class("jwm-inspector-title");
        title.set_xalign(0.0);
        title.set_wrap(true);
        title.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        title.set_selectable(true);
        body.append(&title);

        let subtitle = gtk::Label::new(None);
        subtitle.set_widget_name("jwm-files-inspector-subtitle");
        subtitle.add_css_class("dim-label");
        subtitle.set_xalign(0.0);
        subtitle.set_wrap(true);
        body.append(&subtitle);

        let actions_box = gtk::Box::new(gtk::Orientation::Vertical, 6);
        body.append(&actions_box);

        let meta_rows = gtk::Box::new(gtk::Orientation::Vertical, 8);
        meta_rows.add_css_class("jwm-inspector-card");
        body.append(&meta_rows);

        let scroll = gtk::ScrolledWindow::builder()
            .vexpand(true)
            .hexpand(false)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&body)
            .build();
        container.append(&scroll);

        let inspector = Rc::new(Self {
            container,
            browser: Rc::downgrade(state),
            selection: selection.clone(),
            visible: Cell::new(false),
            generation: Cell::new(0),
            details: scheduler::Scheduled::default(),
            lang,
            preview_frame,
            preview_stack,
            preview_icon,
            preview_picture,
            preview_text,
            preview_caption,
            title,
            subtitle,
            meta_rows,
            actions_box,
        });

        let toggle = gio::SimpleAction::new_stateful("toggle-inspector", None, &false.to_variant());
        inspector.install_preview_click();
        toggle.connect_activate({
            let inspector = Rc::downgrade(&inspector);
            let state = Rc::downgrade(state);
            move |action, _| {
                if state
                    .upgrade()
                    .is_some_and(|state| state.borrow().in_knowledge())
                {
                    return;
                }
                let Some(inspector) = inspector.upgrade() else {
                    return;
                };
                let next = !action
                    .state()
                    .and_then(|v| v.get::<bool>())
                    .unwrap_or(false);
                action.set_state(&next.to_variant());
                inspector.set_visible(next);
            }
        });
        window.add_action(&toggle);
        app.set_accels_for_action("win.toggle-inspector", &["<Alt>p"]);

        // The folder-tab action deliberately requires focus in the primary
        // pane. A keyboard or pointer activation here focuses the button
        // first, so restore the originating pane before routing the action.
        let actions = gio::SimpleActionGroup::new();
        let tab = gio::SimpleAction::new("folder-tab", None);
        tab.connect_activate({
            let inspector = Rc::downgrade(&inspector);
            let views = views.downgrade();
            move |_, _| {
                let Some(inspector) = inspector.upgrade().filter(|i| i.container.is_mapped())
                else {
                    return;
                };
                let generation = inspector.generation.get();
                crate::focus_current_view(&views);
                if inspector.generation.get() == generation {
                    let _ = inspector
                        .container
                        .activate_action("win.open-folder-in-tab", None);
                }
            }
        });
        actions.add_action(&tab);
        inspector
            .container
            .insert_action_group("inspector", Some(&actions));

        selection.connect_items_changed({
            let inspector = Rc::downgrade(&inspector);
            move |selection, _, _, _| {
                if selection.selection().is_empty()
                    && let Some(inspector) = inspector.upgrade()
                {
                    inspector.refresh();
                }
            }
        });
        selection.connect_selection_changed({
            let inspector = Rc::downgrade(&inspector);
            move |_, _, _| {
                if let Some(inspector) = inspector.upgrade() {
                    inspector.refresh();
                }
            }
        });

        window.connect_destroy({
            let inspector = Rc::downgrade(&inspector);
            move |_| {
                if let Some(inspector) = inspector.upgrade() {
                    inspector.cancel_pending();
                }
            }
        });
        inspector
    }

    fn install_preview_click(self: &Rc<Self>) {
        // A selectable label consumes pointer events before they bubble to
        // its frame. Observe the click in capture without claiming a drag.
        let click = gtk::GestureClick::new();
        click.set_button(gdk::BUTTON_PRIMARY);
        click.set_propagation_phase(gtk::PropagationPhase::Capture);
        let pressed = Rc::new(Cell::new(None));
        click.connect_pressed({
            let pressed = pressed.clone();
            let weak = Rc::downgrade(self);
            move |gesture, count, _, _| {
                let modifiers = gdk::ModifierType::SHIFT_MASK
                    | gdk::ModifierType::CONTROL_MASK
                    | gdk::ModifierType::ALT_MASK
                    | gdk::ModifierType::SUPER_MASK;
                let candidate = weak.upgrade().filter(|owner| {
                    count == 1
                        && !gesture.current_event_state().intersects(modifiers)
                        && owner.preview_frame.has_css_class("jwm-preview-interactive")
                });
                pressed.set(candidate.map(|owner| owner.generation.get()));
            }
        });
        click.connect_stopped({
            let pressed = pressed.clone();
            move |_| pressed.set(None)
        });
        click.connect_released({
            let weak = Rc::downgrade(self);
            move |_, _, x, y| {
                let Some(owner) = weak.upgrade() else { return };
                if pressed.take() != Some(owner.generation.get()) {
                    return;
                }
                if owner.preview_text.selection_bounds().is_some()
                    && owner
                        .preview_frame
                        .pick(x, y, gtk::PickFlags::DEFAULT)
                        .as_ref()
                        == Some(owner.preview_text.upcast_ref::<gtk::Widget>())
                {
                    return;
                }
                let _ = owner.container.activate_action("win.quick-preview", None);
            }
        });
        self.preview_frame.add_controller(click);
    }

    pub(super) fn set_visible(self: &Rc<Self>, visible: bool) {
        self.visible.set(visible);
        self.container.set_visible(visible);
        if visible {
            self.refresh();
        } else {
            self.cancel_pending();
        }
    }

    fn cancel_pending(&self) -> u64 {
        self.details.cancel();
        self.preview_stack.set_visible_child_name("icon");
        self.preview_text.set_text("");
        self.preview_picture.set_paintable(None::<&gdk::Paintable>);
        self.preview_picture.set_alternative_text(None);
        self.preview_caption.set_text("");
        self.preview_caption.set_tooltip_text(None);
        self.preview_caption.set_visible(false);
        self.preview_frame
            .remove_css_class("jwm-preview-interactive");
        self.preview_frame.set_tooltip_text(None);
        self.preview_frame.set_cursor_from_name(None);
        let next = self.generation.get().wrapping_add(1);
        self.generation.set(next);
        next
    }

    pub(super) fn refresh(self: &Rc<Self>) {
        if !self.visible.get() {
            return;
        }
        let generation = self.cancel_pending();
        let Some(browser_rc) = self.browser.upgrade() else {
            return;
        };
        let (entries, parent, current_path) = {
            let Ok(browser) = browser_rc.try_borrow() else {
                // Invalidation can clear the selection while holding the browser.
                let weak = Rc::downgrade(self);
                glib::idle_add_local_once(move || {
                    if let Some(inspector) = weak.upgrade()
                        && inspector.generation.get() == generation
                    {
                        inspector.refresh();
                    }
                });
                return;
            };
            let model_matches = self
                .selection
                .model()
                .and_downcast::<FileRowModel>()
                .is_some_and(|model| model.represents(&browser.entries));
            if !model_matches {
                return;
            }
            (
                browser.entries.clone(),
                browser.parent.clone(),
                browser.path().clone(),
            )
        };

        let lang = self.lang;
        let selected = self.selection.selection();
        let count = selected.size();
        clear_box(&self.meta_rows);
        clear_box(&self.actions_box);

        if count == 0 {
            self.preview_icon.set_icon_name(Some("folder-symbolic"));
            self.preview_icon
                .set_css_classes(&["jwm-file-icon", "jwm-kind-folder"]);
            self.preview_stack.set_visible_child_name("icon");
            let folder_name = current_path
                .file_name()
                .map(display_native_name)
                .unwrap_or_else(|| display_native_name(current_path.as_os_str()));
            self.title.set_text(&folder_name);
            self.subtitle.set_text(&format!(
                "{} · {}",
                lang.text("当前目录", "Current folder"),
                lang.items(entries.len() as u64)
            ));
            add_meta_row(
                &self.meta_rows,
                lang.text("路径", "Path"),
                &display_native_name(current_path.as_os_str()),
                true,
            );
            let row1 = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            row1.append(&action_button(
                lang.text("新建文件夹", "New folder"),
                "folder-new-symbolic",
                "win.new-folder",
            ));
            row1.append(&action_button(
                lang.text("新建文件", "New file"),
                "document-new-symbolic",
                "win.new-file",
            ));
            self.actions_box.append(&row1);
            let row2 = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            row2.append(&action_button(
                lang.text("空间分析", "Disk usage"),
                "drive-harddisk-symbolic",
                "win.space-analyzer",
            ));
            row2.append(&action_button(
                lang.text("查找重复", "Find duplicates"),
                "edit-find-replace-symbolic",
                "win.find-duplicates",
            ));
            self.actions_box.append(&row2);
            self.actions_box.append(&action_button(
                lang.text("在此处打开终端", "Open terminal here"),
                "utilities-terminal-symbolic",
                "win.folder-terminal",
            ));
            return;
        }

        if count > 1 {
            self.preview_icon
                .set_icon_name(Some("document-multiple-symbolic"));
            self.preview_icon.set_css_classes(&["dim-label"]);
            self.preview_stack.set_visible_child_name("icon");
            self.title.set_text(&match lang {
                Language::Chinese => format!("已选中 {count} 个项目"),
                Language::English => format!("{count} items selected"),
            });

            add_meta_row(
                &self.meta_rows,
                lang.text("选中数量", "Selected"),
                &lang.items(count),
                false,
            );
            self.summarize_selection(&entries, &selected, generation);
            let row1 = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            row1.append(&action_button(
                lang.text("批量重命名", "Batch rename"),
                "edit-find-replace-symbolic",
                "win.batch-rename",
            ));
            row1.append(&action_button(
                lang.text("移到回收站", "Move to trash"),
                "user-trash-symbolic",
                "win.move-to-home-trash",
            ));
            self.actions_box.append(&row1);
            return;
        }

        // Single selected item.
        let pos = selected.minimum() as usize;
        let Some(entry) = entries.get(pos) else {
            return;
        };
        let Location::Local(path) = &entry.location;
        let path = path.clone();
        let display_name = display_native_name(&entry.name);
        let icon = FileIcon::for_entry(entry.kind, &entry.name);
        icon.apply(&self.preview_icon);
        self.preview_stack.set_visible_child_name("icon");

        self.title.set_text(&display_name);
        let kind_text = kind_label(entry.kind, &path, lang);
        let size_summary = match (entry.kind, entry.bytes) {
            (FileKind::Regular, Some(b)) => format!("{kind_text} · {}", lang.size_text(b)),
            _ => kind_text.clone(),
        };
        self.subtitle.set_text(&size_summary);

        let row1 = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        row1.set_homogeneous(true);
        row1.append(&primary_action_button(
            lang.text("打开", "Open"),
            "document-open-symbolic",
            "win.open-selection",
        ));
        if entry.kind == FileKind::Regular {
            row1.append(&action_button(
                lang.text("快速预览", "Quick preview"),
                "view-reveal-symbolic",
                "win.quick-preview",
            ));
        } else if entry.kind == FileKind::Directory {
            row1.append(&action_button(
                lang.text("新标签页", "New tab"),
                "tab-new-symbolic",
                "inspector.folder-tab",
            ));
        }
        self.actions_box.append(&row1);

        let row2 = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        row2.set_homogeneous(true);
        row2.append(&action_button(
            lang.text("属性", "Properties"),
            "document-properties-symbolic",
            "win.item-properties",
        ));
        row2.append(&action_button(
            lang.text("复制路径", "Copy path"),
            "edit-copy-symbolic",
            "win.copy-item-path",
        ));
        self.actions_box.append(&row2);

        // Interactive color tag toggle pills
        let tag_box = gtk::FlowBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .homogeneous(false)
            .row_spacing(4)
            .column_spacing(4)
            .max_children_per_line(4)
            .build();
        let current_tags = crate::file_tags::tags_for(&path);
        for color in crate::file_tags::TagColor::ALL {
            let pill_inner = gtk::Box::new(gtk::Orientation::Horizontal, 4);
            let dot = gtk::Label::new(Some("●"));
            dot.add_css_class("jwm-tag-dot");
            dot.add_css_class(color.css_class());
            pill_inner.append(&dot);
            pill_inner.append(&gtk::Label::new(Some(color.label_in(lang))));
            let toggle = gtk::ToggleButton::builder()
                .child(&pill_inner)
                .active(current_tags.contains(&color))
                .build();
            toggle.set_widget_name(&format!("jwm-files-inspector-tag-{}", color.key()));
            toggle.add_css_class("flat");
            toggle.add_css_class("jwm-tag-pill");
            toggle.add_css_class(&format!("jwm-tag-pill-{}", color.key()));
            let tag_path = path.clone();
            let caption = self.subtitle.downgrade();
            toggle.connect_toggled(move |btn| {
                let want = btn.is_active();
                let has = crate::file_tags::tags_for(&tag_path).contains(&color);
                if want != has
                    && let Err(error) = crate::file_tags::toggle_tag(&tag_path, color)
                {
                    btn.set_active(has);
                    if let Some(caption) = caption.upgrade() {
                        caption.set_text(&error);
                    }
                }
            });
            tag_box.insert(&toggle, -1);
        }
        self.actions_box.append(&tag_box);

        add_meta_row(
            &self.meta_rows,
            lang.text("类型", "Type"),
            &kind_text,
            false,
        );
        if let Some(bytes) = entry.bytes
            && entry.kind == FileKind::Regular
        {
            add_meta_row(
                &self.meta_rows,
                lang.text("大小", "Size"),
                &lang.exact_size(bytes),
                false,
            );
        }
        add_meta_row(
            &self.meta_rows,
            lang.text("修改时间", "Modified"),
            &format_modified(entry.modified),
            false,
        );
        add_meta_row(
            &self.meta_rows,
            lang.text("完整路径", "Full path"),
            &display_native_name(path.as_os_str()),
            true,
        );

        if let Some(parent) = parent {
            self.schedule(&parent, current_path, &entries, pos as u32, generation);
        }
    }

    fn set_caption(&self, caption: &str) {
        self.preview_caption.set_text(caption);
        self.preview_caption.set_tooltip_text(Some(caption));
        self.preview_caption.set_visible(true);
    }

    fn show_preview(&self, name: &str, caption: &str) {
        self.preview_stack.set_visible_child_name(name);
        self.preview_frame.add_css_class("jwm-preview-interactive");
        self.preview_frame.set_tooltip_text(Some(self.lang.text(
            "点击打开完整快速预览（Space）",
            "Open quick preview (Space)",
        )));
        self.preview_frame.set_cursor_from_name(Some("pointer"));
        self.set_caption(caption);
    }

    fn apply_payload(&self, payload: DetailPayload) {
        let lang = self.lang;
        let mode = payload.mode;
        add_meta_row(
            &self.meta_rows,
            lang.text("权限", "Permissions"),
            &match lang {
                Language::Chinese => format!(
                    "{mode:04o}（{}）",
                    properties_ui::format_symbolic_mode(mode)
                ),
                Language::English => {
                    format!("{mode:04o} ({})", properties_ui::format_symbolic_mode(mode))
                }
            },
            false,
        );
        if let Some(allocated) = payload.allocated {
            add_meta_row(
                &self.meta_rows,
                lang.text("磁盘占用", "On disk"),
                &lang.size_text(allocated),
                false,
            );
        }
        if let Some(links) = payload.links {
            add_meta_row(
                &self.meta_rows,
                lang.text("硬链接数", "Hard links"),
                &links.to_string(),
                false,
            );
        }
        if let Some(target) = payload.symlink_target {
            add_meta_row(
                &self.meta_rows,
                lang.text("链接目标", "Link target"),
                &target,
                true,
            );
        }
        match payload.preview {
            PreviewResult::Image {
                width,
                height,
                source_width,
                source_height,
                rgba,
                format,
            } => {
                let bytes = glib::Bytes::from_owned(rgba);
                let texture = gdk::MemoryTexture::new(
                    width as i32,
                    height as i32,
                    gdk::MemoryFormat::R8g8b8a8,
                    &bytes,
                    width as usize * 4,
                );
                self.preview_picture.set_paintable(Some(&texture));

                let fmt = match format {
                    PreviewFormat::Png => "PNG",
                    PreviewFormat::Jpeg => "JPEG",
                };
                let dimensions = format!("{fmt} · {source_width} × {source_height}");
                self.preview_picture
                    .set_alternative_text(Some(&format!("{} · {dimensions}", self.title.text())));
                self.show_preview("image", &dimensions);
                add_meta_row(
                    &self.meta_rows,
                    lang.text("图像尺寸", "Image dimensions"),
                    &format!(
                        "{source_width} × {source_height} {}",
                        lang.text("像素", "px")
                    ),
                    false,
                );
            }
            PreviewResult::Text {
                snippet,
                lines,
                truncated,
            } => {
                self.preview_text.set_text(&snippet);

                let suffix = if truncated {
                    lang.text("（已截断，按空格查看更多）", " · Excerpt (Space for more)")
                } else {
                    ""
                };
                self.show_preview(
                    "text",
                    &match lang {
                        Language::Chinese => format!("文本预览 · {lines} 行{suffix}"),
                        Language::English if lines == 1 => format!("Text · 1 line{suffix}"),
                        Language::English => format!("Text · {lines} lines{suffix}"),
                    },
                );
            }
            PreviewResult::Archive {
                format,
                entries,
                uncompressed,
                truncated,
                sample,
                encrypted,
            } => {
                let sampled = sample.len();
                add_meta_row(
                    &self.meta_rows,
                    if truncated {
                        lang.text(
                            "已统计条目的解压后大小",
                            "Uncompressed size of scanned entries",
                        )
                    } else {
                        lang.text("解压后大小", "Uncompressed size")
                    },
                    &lang.size_text(uncompressed),
                    false,
                );
                let heading = if encrypted {
                    lang.text("加密归档", "Encrypted archive")
                } else {
                    format
                };
                // The archive reader may stop before the last entry.
                // In that case counts and sizes refer only to what it read.
                let counted = if truncated { "已统计" } else { "共" };
                let mut text = match lang {
                    Language::Chinese => format!("{heading} · {counted} {entries} 个条目\n"),
                    Language::English if truncated => {
                        format!("{heading} · {entries} entries scanned\n")
                    }
                    Language::English if entries == 1 => format!("{heading} · 1 entry\n"),
                    Language::English => format!("{heading} · {entries} entries\n"),
                };
                for item in sample {
                    text.push_str("• ");
                    text.push_str(&item);
                    text.push('\n');
                }
                if entries > sampled {
                    text.push('…');
                }
                self.preview_text.set_text(text.trim_end());

                let label = if truncated {
                    lang.text("归档节选", "Archive excerpt")
                } else {
                    lang.text("归档摘要", "Archive")
                };
                self.show_preview("text", &format!("{label} · {}", lang.items(entries as u64)));
            }
            PreviewResult::Directory(counts) => {
                let summary = describe_children(counts, lang);
                self.set_caption(&summary);
                add_meta_row(
                    &self.meta_rows,
                    lang.text("目录内容", "Folder contents"),
                    &summary,
                    false,
                );
            }
            PreviewResult::UnreadableArchive => {
                self.set_caption(lang.text("无法读取归档摘要", "Archive preview unavailable"));
            }
            PreviewResult::UnreadableFolder => {
                self.set_caption(lang.text("无法读取目录内容", "Folder contents unavailable"));
            }
            PreviewResult::None => {}
        }
    }
}
