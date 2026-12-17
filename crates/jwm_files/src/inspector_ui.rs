//! Docked right-side live preview and metadata inspector sidebar (Alt+P).
#[cfg(test)]
mod acceptance;
mod multi;

use crate::{
    Shared, browser_chrome, properties_ui,
    row_model::{FileIcon, FileRowModel},
    transfer_progress::format_bytes,
};
use futures_channel::oneshot;
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use jwm_file_core::{
    Cancellation, DirectoryHandle, FileIdentity, FileKind, Location, PreviewFormat, PreviewSize,
    decode_preview_image, display_native_name, read_archive_preview,
};
use std::{
    cell::{Cell, RefCell},
    ffi::OsString,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    sync::Arc,
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_SNIPPET_LINES: usize = 12;
const MAX_SNIPPET_CHARS: usize = 900;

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
        entries: usize,
        sample: Vec<String>,
        encrypted: bool,
    },
    Directory {
        folders: usize,
        files: usize,
        truncated: bool,
    },
    None,
}

struct DetailPayload {
    mode: Option<u32>,
    symlink_target: Option<String>,
    preview: PreviewResult,
}

pub(super) struct Inspector {
    pub(super) container: gtk::Box,
    browser: Weak<RefCell<crate::Browser>>,
    selection: gtk::MultiSelection,
    visible: Cell<bool>,
    generation: Cell<u64>,
    cancel: RefCell<Option<Cancellation>>,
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
    btn.set_hexpand(true);
    btn
}

fn primary_action_button(label: &str, icon: &str, action: &str) -> gtk::Button {
    let btn = action_button(label, icon, action);
    btn.add_css_class("jwm-inspector-primary-action");
    btn
}

fn is_archive_name(path: &Path) -> bool {
    let lower = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    [
        ".zip", ".tar", ".tar.gz", ".tgz", ".tar.bz2", ".tbz2", ".tar.xz", ".txz",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

fn truncate_snippet(text: &str) -> (String, usize) {
    let total_lines = text.lines().count();
    let mut out = String::new();
    for (idx, line) in text.lines().enumerate() {
        if idx >= MAX_SNIPPET_LINES || out.len() >= MAX_SNIPPET_CHARS {
            break;
        }
        if idx > 0 {
            out.push('\n');
        }
        for ch in line.chars().take(120) {
            if out.len() >= MAX_SNIPPET_CHARS {
                break;
            }
            out.push(ch);
        }
    }
    (out, total_lines)
}

fn load_detail_in_background(
    parent: Option<Arc<DirectoryHandle>>,
    parent_path: PathBuf,
    path: PathBuf,
    name: OsString,
    kind: FileKind,
    identity: Option<FileIdentity>,
    cancel: Cancellation,
) -> DetailPayload {
    let meta = std::fs::symlink_metadata(&path).ok();
    let mode = meta.as_ref().map(|m| m.mode() & 0o7777);
    let symlink_target = if kind == FileKind::Symlink {
        std::fs::read_link(&path)
            .ok()
            .map(|target| display_native_name(target.as_os_str()))
    } else {
        None
    };

    if cancel.check().is_err() {
        return DetailPayload {
            mode,
            symlink_target,
            preview: PreviewResult::None,
        };
    }

    let preview = match kind {
        FileKind::Directory => {
            if let Ok(entries) = std::fs::read_dir(&path) {
                let mut folders = 0usize;
                let mut files = 0usize;
                let mut truncated = false;
                for (seen, entry) in entries.enumerate() {
                    if seen >= 1000 {
                        truncated = true;
                        break;
                    }
                    let Ok(entry) = entry else { continue };
                    match entry.file_type() {
                        Ok(ft) if ft.is_dir() => folders += 1,
                        _ => files += 1,
                    }
                }
                PreviewResult::Directory {
                    folders,
                    files,
                    truncated,
                }
            } else {
                PreviewResult::None
            }
        }
        FileKind::Regular => {
            if let (Some(parent), Some(identity)) = (parent, identity) {
                if let Some(format) = crate::preview_ui::image_format(&path) {
                    match parent
                        .open_preview_source(&parent_path, &name, identity, &cancel)
                        .and_then(|source| source.read_image_bytes(&cancel))
                        .and_then(|bytes| {
                            decode_preview_image(
                                &bytes,
                                format,
                                PreviewSize::Fit {
                                    width: 260,
                                    height: 180,
                                },
                                &cancel,
                            )
                        }) {
                        Ok(decoded) => PreviewResult::Image {
                            width: decoded.image.width,
                            height: decoded.image.height,
                            source_width: decoded.source_width,
                            source_height: decoded.source_height,
                            rgba: decoded.image.rgba,
                            format,
                        },
                        Err(_) => PreviewResult::None,
                    }
                } else if is_archive_name(&path) {
                    match read_archive_preview(&parent, &parent_path, &name, identity, &cancel) {
                        Ok(archive) => {
                            let sample = archive
                                .entries
                                .iter()
                                .take(8)
                                .map(|entry| entry.name.clone())
                                .collect();
                            PreviewResult::Archive {
                                entries: archive.total_entries,
                                sample,
                                encrypted: archive.encrypted,
                            }
                        }
                        Err(_) => PreviewResult::None,
                    }
                } else {
                    match parent.read_text_preview(&parent_path, &name, identity, &cancel) {
                        Ok(text) => {
                            let (snippet, lines) = truncate_snippet(&text.text);
                            if snippet.trim().is_empty() {
                                PreviewResult::None
                            } else {
                                PreviewResult::Text {
                                    snippet,
                                    lines,
                                    truncated: text.truncated || lines > MAX_SNIPPET_LINES,
                                }
                            }
                        }
                        Err(_) => PreviewResult::None,
                    }
                }
            } else {
                PreviewResult::None
            }
        }
        _ => PreviewResult::None,
    };

    DetailPayload {
        mode,
        symlink_target,
        preview,
    }
}

impl Inspector {
    pub(super) fn install(
        app: &gtk::Application,
        window: &gtk::ApplicationWindow,
        state: &Shared,
        selection: &gtk::MultiSelection,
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
        {
            let click = gtk::GestureClick::new();
            let win_weak = window.downgrade();
            click.connect_released(move |gesture, _, _, _| {
                if let Some(widget) = gesture.widget()
                    && widget.has_css_class("jwm-preview-interactive")
                    && let Some(win) = win_weak.upgrade()
                {
                    let _ = WidgetExt::activate_action(&win, "win.quick-preview", None);
                }
            });
            preview_frame.add_controller(click);
        }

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
        preview_text.add_css_class("jwm-inspector-snippet");
        preview_text.set_xalign(0.0);
        preview_text.set_yalign(0.0);
        preview_text.set_wrap(true);
        preview_text.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        preview_text.set_selectable(true);
        preview_stack.add_named(&preview_text, Some("text"));

        preview_frame.append(&preview_stack);

        let preview_caption = gtk::Label::new(None);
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
            cancel: RefCell::new(None),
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

        inspector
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
        if let Some(cancel) = self.cancel.borrow_mut().take() {
            cancel.cancel();
        }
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
        self.preview_caption.set_visible(false);
        self.preview_frame
            .remove_css_class("jwm-preview-interactive");
        self.preview_frame.set_tooltip_text(None);
        self.preview_frame.set_cursor_from_name(None);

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
        } else {
            row1.append(&action_button(
                "新标签页",
                "tab-new-symbolic",
                "win.open-folder-in-tab",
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

        let cancel = Cancellation::default();
        self.cancel.replace(Some(cancel.clone()));
        let (send, receive) = oneshot::channel();
        let entry_name = entry.name.clone();
        let entry_kind = entry.kind;
        let entry_identity = entry.identity;
        let spawned = thread::Builder::new()
            .name("jwm-files-inspector".into())
            .spawn(move || {
                let payload = load_detail_in_background(
                    parent,
                    current_path,
                    path,
                    entry_name,
                    entry_kind,
                    entry_identity,
                    cancel,
                );
                let _ = send.send(payload);
            });
        if spawned.is_err() {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let Ok(payload) = receive.await else {
                return;
            };
            let Some(inspector) = weak.upgrade() else {
                return;
            };
            if inspector.generation.get() != generation || !inspector.visible.get() {
                return;
            }
            inspector.apply_payload(payload);
        });
    }

    fn apply_payload(&self, payload: DetailPayload) {
        if let Some(mode) = payload.mode {
            add_meta_row(
                &self.meta_rows,
                "权限",
                &format!(
                    "{mode:04o}（{}）",
                    properties_ui::format_symbolic_mode(mode)
                ),
                false,
            );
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
                    "（已截断，按空格完整预览）"
                } else {
                    ""
                };
                self.preview_caption
                    .set_text(&format!("文本预览 · {lines} 行{suffix}"));
                self.preview_caption.set_visible(true);
            }
            PreviewResult::Archive {
                entries,
                sample,
                encrypted,
            } => {
                let mut text = if encrypted {
                    format!("加密归档 · 共 {entries} 个条目\n")
                } else {
                    format!("归档包含 {entries} 个条目：\n")
                };
                for item in sample {
                    text.push_str("• ");
                    text.push_str(&item);
                    text.push('\n');
                }
                if entries > 8 {
                    text.push('…');
                }
                self.preview_text.set_text(text.trim_end());
                self.preview_stack.set_visible_child_name("text");
                self.preview_frame.add_css_class("jwm-preview-interactive");
                self.preview_frame
                    .set_tooltip_text(Some("点击打开完整快速预览（Space）"));
                self.preview_frame.set_cursor_from_name(Some("pointer"));
                self.preview_caption
                    .set_text(&format!("归档摘要 · {entries} 项"));
                self.preview_caption.set_visible(true);
            }
            PreviewResult::Directory {
                folders,
                files,
                truncated,
            } => {
                let summary = if folders == 0 && files == 0 {
                    "空文件夹".to_string()
                } else if truncated {
                    format!("超过 1000 项（已扫描 {folders} 个文件夹 · {files} 个文件）")
                } else {
                    match (folders, files) {
                        (f, 0) => format!("{f} 个文件夹"),
                        (0, n) => format!("{n} 个文件"),
                        (f, n) => format!("{f} 个文件夹 · {n} 个文件"),
                    }
                };
                self.preview_caption.set_text(&summary);
                self.preview_caption.set_visible(true);
                add_meta_row(&self.meta_rows, "目录内容", &summary, false);
            }
            PreviewResult::None => {}
        }
    }
}
