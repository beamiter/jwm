//! Docked right-side live preview and metadata inspector sidebar (Alt+P).
#[cfg(test)]
mod acceptance;
mod multi;
mod reader;
mod scheduler;

use crate::{
    Shared, browser_chrome, properties_ui,
    row_model::{FileIcon, FileRowModel},
    transfer_progress::format_bytes,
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
    Unavailable(&'static str),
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

fn kind_label(kind: FileKind, path: &Path) -> String {
    match kind {
        FileKind::Directory => "文件夹".into(),
        FileKind::Symlink => "符号链接".into(),
        FileKind::Other => "特殊文件".into(),
        FileKind::Regular => path
            .extension()
            .and_then(|e| e.to_str())
            .filter(|e| !e.is_empty() && e.len() <= 12)
            .map(|e| format!("{} 文件", e.to_ascii_uppercase()))
            .unwrap_or_else(|| "普通文件".into()),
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

fn describe_children(counts: ChildCounts) -> String {
    let mut parts = [
        (counts.folders, "文件夹"),
        (counts.files, "文件"),
        (counts.links, "链接"),
        (counts.other, "特殊文件"),
    ]
    .into_iter()
    .filter(|(count, _)| *count != 0)
    .map(|(count, label)| format!("{count} 个{label}"))
    .collect::<Vec<_>>();
    if counts.truncated {
        parts.insert(
            0,
            format!("仅统计前 {} 项", jwm_file_core::DIRECTORY_PREVIEW_LIMIT),
        );
    }
    if counts.skipped != 0 {
        parts.push(format!("跳过 {} 项", counts.skipped));
    }
    if parts.is_empty() {
        "空文件夹".into()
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
    ) -> Rc<Self> {
        let container = gtk::Box::new(gtk::Orientation::Vertical, 0);
        container.set_widget_name("jwm-files-inspector");
        container.add_css_class("jwm-inspector");
        container.set_hexpand(false);
        container.set_width_request(312);
        container.set_visible(false);

        let header = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        header.add_css_class("jwm-inspector-header");
        let heading = gtk::Label::new(Some("预览与详情"));
        heading.add_css_class("heading");
        heading.set_xalign(0.0);
        heading.set_hexpand(true);
        let close = gtk::Button::from_icon_name("window-close-symbolic");
        close.add_css_class("flat");
        close.set_action_name(Some("win.toggle-inspector"));
        close.set_tooltip_text(Some("关闭预览侧栏（Alt+P）"));
        browser_chrome::accessible_text(&close, "关闭预览侧栏", Some("Alt+P"));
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
            self.subtitle
                .set_text(&format!("当前目录 · 共 {} 项", entries.len()));
            add_meta_row(
                &self.meta_rows,
                "路径",
                &display_native_name(current_path.as_os_str()),
                true,
            );
            let row1 = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            row1.append(&action_button(
                "新建文件夹",
                "folder-new-symbolic",
                "win.new-folder",
            ));
            row1.append(&action_button(
                "新建文件",
                "document-new-symbolic",
                "win.new-file",
            ));
            self.actions_box.append(&row1);
            let row2 = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            row2.append(&action_button(
                "空间分析",
                "drive-harddisk-symbolic",
                "win.space-analyzer",
            ));
            row2.append(&action_button(
                "查找重复",
                "edit-find-replace-symbolic",
                "win.find-duplicates",
            ));
            self.actions_box.append(&row2);
            self.actions_box.append(&action_button(
                "在此处打开终端",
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
            self.title.set_text(&format!("已选中 {count} 个项目"));

            add_meta_row(&self.meta_rows, "选中数量", &format!("{count} 项"), false);
            self.summarize_selection(&entries, &selected, generation);
            let row1 = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            row1.append(&action_button(
                "批量重命名",
                "edit-find-replace-symbolic",
                "win.batch-rename",
            ));
            row1.append(&action_button(
                "移到回收站",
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
        let kind_text = kind_label(entry.kind, &path);
        let size_summary = match (entry.kind, entry.bytes) {
            (FileKind::Regular, Some(b)) => format!("{kind_text} · {}", format_bytes(b)),
            _ => kind_text.clone(),
        };
        self.subtitle.set_text(&size_summary);

        let row1 = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        row1.set_homogeneous(true);
        row1.append(&primary_action_button(
            "打开",
            "document-open-symbolic",
            "win.open-selection",
        ));
        if entry.kind == FileKind::Regular {
            row1.append(&action_button(
                "快速预览",
                "view-reveal-symbolic",
                "win.quick-preview",
            ));
        } else if entry.kind == FileKind::Directory {
            row1.append(&action_button(
                "新标签页",
                "tab-new-symbolic",
                "inspector.folder-tab",
            ));
        }
        self.actions_box.append(&row1);

        let row2 = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        row2.set_homogeneous(true);
        row2.append(&action_button(
            "属性",
            "document-properties-symbolic",
            "win.item-properties",
        ));
        row2.append(&action_button(
            "复制路径",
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
            pill_inner.append(&gtk::Label::new(Some(color.label())));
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

        add_meta_row(&self.meta_rows, "类型", &kind_text, false);
        if let Some(bytes) = entry.bytes
            && entry.kind == FileKind::Regular
        {
            add_meta_row(
                &self.meta_rows,
                "大小",
                &format!("{}（{bytes} 字节）", format_bytes(bytes)),
                false,
            );
        }
        add_meta_row(
            &self.meta_rows,
            "修改时间",
            &format_modified(entry.modified),
            false,
        );
        add_meta_row(
            &self.meta_rows,
            "完整路径",
            &display_native_name(path.as_os_str()),
            true,
        );

        if let Some(parent) = parent {
            self.schedule(&parent, current_path, &entries, pos as u32, generation);
        }
    }

    fn apply_payload(&self, payload: DetailPayload) {
        let mode = payload.mode;
        add_meta_row(
            &self.meta_rows,
            "权限",
            &format!(
                "{mode:04o}（{}）",
                properties_ui::format_symbolic_mode(mode)
            ),
            false,
        );
        if let Some(allocated) = payload.allocated {
            add_meta_row(&self.meta_rows, "磁盘占用", &format_bytes(allocated), false);
        }
        if let Some(links) = payload.links {
            add_meta_row(&self.meta_rows, "硬链接数", &links.to_string(), false);
        }
        if let Some(target) = payload.symlink_target {
            add_meta_row(&self.meta_rows, "链接目标", &target, true);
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
                self.preview_stack.set_visible_child_name("image");
                self.preview_frame.add_css_class("jwm-preview-interactive");
                self.preview_frame
                    .set_tooltip_text(Some("点击打开完整快速预览（Space）"));
                self.preview_frame.set_cursor_from_name(Some("pointer"));
                let fmt = match format {
                    PreviewFormat::Png => "PNG",
                    PreviewFormat::Jpeg => "JPEG",
                };
                self.preview_caption
                    .set_text(&format!("{fmt} · {source_width} × {source_height}"));
                self.preview_caption.set_visible(true);
                add_meta_row(
                    &self.meta_rows,
                    "图像尺寸",
                    &format!("{source_width} × {source_height} 像素"),
                    false,
                );
            }
            PreviewResult::Text {
                snippet,
                lines,
                truncated,
            } => {
                self.preview_text.set_text(&snippet);
                self.preview_stack.set_visible_child_name("text");
                self.preview_frame.add_css_class("jwm-preview-interactive");
                self.preview_frame
                    .set_tooltip_text(Some("点击打开完整快速预览（Space）"));
                self.preview_frame.set_cursor_from_name(Some("pointer"));
                let suffix = if truncated {
                    "（已截断，按空格查看更多）"
                } else {
                    ""
                };
                self.preview_caption
                    .set_text(&format!("文本预览 · {lines} 行{suffix}"));
                self.preview_caption
                    .set_tooltip_text(Some(&self.preview_caption.text()));
                self.preview_caption.set_visible(true);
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
                        "已统计条目的解压后大小"
                    } else {
                        "解压后大小"
                    },
                    &format_bytes(uncompressed),
                    false,
                );
                let heading = if encrypted { "加密归档" } else { format };
                // The archive reader may stop before the last entry.
                // In that case counts and sizes refer only to what it read.
                let counted = if truncated { "已统计" } else { "共" };
                let mut text = format!("{heading} · {counted} {entries} 个条目\n");
                for item in sample {
                    text.push_str("• ");
                    text.push_str(&item);
                    text.push('\n');
                }
                if entries > sampled {
                    text.push('…');
                }
                self.preview_text.set_text(text.trim_end());
                self.preview_stack.set_visible_child_name("text");
                self.preview_frame.add_css_class("jwm-preview-interactive");
                self.preview_frame
                    .set_tooltip_text(Some("点击打开完整快速预览（Space）"));
                self.preview_frame.set_cursor_from_name(Some("pointer"));
                let label = if truncated {
                    "归档节选"
                } else {
                    "归档摘要"
                };
                self.preview_caption
                    .set_text(&format!("{label} · {entries} 项"));
                self.preview_caption.set_visible(true);
            }
            PreviewResult::Directory(counts) => {
                let summary = describe_children(counts);
                self.preview_caption.set_text(&summary);
                self.preview_caption.set_tooltip_text(Some(&summary));
                self.preview_caption.set_visible(true);
                add_meta_row(&self.meta_rows, "目录内容", &summary, false);
            }
            PreviewResult::Unavailable(message) => {
                self.preview_caption.set_text(message);
                self.preview_caption.set_visible(true);
            }
            PreviewResult::None => {}
        }
    }
}
