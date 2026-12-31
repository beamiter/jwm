//! Markdown/text/code studio: 4-way Raw/Rendered/Split/Edit reader, live preview,
//! dirty-state protection, `[[` wikilink autocomplete, code syntax highlighting,
//! and synced line-number gutter.

use super::scroll;
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use jwm_content_ui::results::current_row_index;
use jwm_file_core::Cancellation;
use jwm_knowledge::{
    code_workspace, local_source,
    store::{SpaceId, Store},
    text_workspace::{self, OpenText},
};
use jwm_markdown::{highlight, source_outline};
use std::{
    cell::{Cell, RefCell},
    ffi::OsStr,
    ops::Range,
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::Duration,
};

const CODE_TAG: &str = "jwm-knowledge-markdown-code";
const SYNTAX_COMMENT_TAG: &str = "jwm-code-comment";
const SYNTAX_STRING_TAG: &str = "jwm-code-string";
const SYNTAX_NUMBER_TAG: &str = "jwm-code-number";
const SYNTAX_KEYWORD_TAG: &str = "jwm-code-keyword";
const MAX_INLINE_EDIT_BYTES: usize = 2 * 1024 * 1024;
const MAX_PREVIEW_BYTES: usize = 2 * 1024 * 1024;

struct Outline {
    headings: Vec<(source_outline::Heading, i32)>,
    headings_truncated: bool,
    code_blocks: Vec<Range<i32>>,
}

pub(super) struct Pane {
    reader: gtk::TextView,
    gutter: gtk::TextView,
    gutter_scroll: gtk::ScrolledWindow,
    content_stack: gtk::Stack,
    preview_label: gtk::Label,
    split_paned: gtk::Paned,
    split_preview_scroll: gtk::ScrolledWindow,
    split_preview_label: gtk::Label,
    editor_view: gtk::TextView,
    editor_save: gtk::Button,
    dirty_badge: gtk::Label,
    editor_status: gtk::Label,
    mode_group: gtk::Box,
    mode_raw: gtk::ToggleButton,
    mode_preview: gtk::ToggleButton,
    mode_split: gtk::ToggleButton,
    mode_edit: gtk::ToggleButton,
    toolbar: gtk::Box,
    prose_smaller: gtk::Button,
    prose_larger: gtk::Button,
    prose_scale: Cell<i8>,
    query: gtk::Entry,
    previous: gtk::Button,
    next: gtk::Button,
    result: gtk::Label,
    menu: gtk::MenuButton,
    headings: gtk::ListBox,
    heading_offsets: RefCell<Vec<i32>>,
    autocomplete_popover: gtk::Popover,
    autocomplete_list: gtk::ListBox,
    autocomplete_items: RefCell<Vec<String>>,
    wikilink_candidates: RefCell<Vec<String>>,
    current_source: RefCell<Option<(Option<SpaceId>, PathBuf, String)>>,
    editor_initialized: Cell<bool>,
    dirty: Cell<bool>,
    preview_timer: RefCell<Option<glib::SourceId>>,
    saving: Cell<bool>,
    generation: Cell<u64>,
    code: Cell<bool>,
}

impl Pane {
    pub(super) fn new(stack: &gtk::Stack, reader: &gtk::TextView) -> Rc<Self> {
        let page = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        toolbar.add_css_class("jwm-knowledge-pdf-toolbar");
        toolbar.set_visible(false);
        let menu = gtk::MenuButton::builder().label("目录").build();
        menu.set_widget_name("jwm-knowledge-text-outline");
        menu.set_visible(false);
        let headings = gtk::ListBox::new();
        headings.set_selection_mode(gtk::SelectionMode::None);
        headings.set_widget_name("jwm-knowledge-text-headings");
        let popup = gtk::Popover::new();
        popup.set_child(Some(
            &gtk::ScrolledWindow::builder()
                .hscrollbar_policy(gtk::PolicyType::Never)
                .propagate_natural_height(true)
                .min_content_width(240)
                .max_content_height(320)
                .child(&headings)
                .build(),
        ));
        menu.set_popover(Some(&popup));
        toolbar.append(&menu);

        let query = gtk::Entry::builder()
            .placeholder_text("查找原文")
            .max_length(256)
            .width_chars(12)
            .hexpand(true)
            .build();
        query.set_widget_name("jwm-knowledge-text-find");
        toolbar.append(&query);
        let previous = gtk::Button::from_icon_name("go-up-symbolic");
        previous.set_widget_name("jwm-knowledge-text-previous");
        previous.set_tooltip_text(Some("上一处匹配"));
        crate::browser_chrome::accessible_text(&previous, "上一处匹配", None);
        toolbar.append(&previous);
        let next = gtk::Button::from_icon_name("go-down-symbolic");
        next.set_widget_name("jwm-knowledge-text-next");
        next.set_tooltip_text(Some("下一处匹配"));
        crate::browser_chrome::accessible_text(&next, "下一处匹配", None);
        toolbar.append(&next);
        let result = gtk::Label::new(None);
        result.set_widget_name("jwm-knowledge-text-find-status");
        toolbar.append(&result);

        let mode_group = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        mode_group.add_css_class("jwm-segmented-control");
        mode_group.set_widget_name("jwm-knowledge-markdown-modes");
        mode_group.set_visible(false);
        let mode_raw = gtk::ToggleButton::with_label("原文");
        mode_raw.set_widget_name("jwm-knowledge-md-mode-raw");
        mode_raw.set_tooltip_text(Some("原文视图（支持选区摘录与高亮）"));
        mode_raw.set_active(true);
        let mode_preview = gtk::ToggleButton::with_label("渲染");
        mode_preview.set_widget_name("jwm-knowledge-md-mode-preview");
        mode_preview.set_tooltip_text(Some(
            "Markdown 富文本排版预览（支持 YAML、Callout、公式与双链）",
        ));
        mode_preview.set_group(Some(&mode_raw));
        let mode_split = gtk::ToggleButton::with_label("分屏");
        mode_split.set_widget_name("jwm-knowledge-md-mode-split");
        mode_split.set_tooltip_text(Some(
            "左侧编辑 Markdown、右侧实时渲染预览（Ctrl+S 原子保存）",
        ));
        mode_split.set_group(Some(&mode_raw));
        let mode_edit = gtk::ToggleButton::with_label("编辑");
        mode_edit.set_widget_name("jwm-knowledge-md-mode-edit");
        mode_edit.set_tooltip_text(Some(
            "专注编辑 Markdown（输入 [[ 自动补全双链，Ctrl+S 保存）",
        ));
        mode_edit.set_group(Some(&mode_raw));
        mode_group.append(&mode_raw);
        mode_group.append(&mode_preview);
        mode_group.append(&mode_split);
        mode_group.append(&mode_edit);
        toolbar.append(&mode_group);

        let dirty_badge = gtk::Label::new(Some("未保存"));
        dirty_badge.set_widget_name("jwm-knowledge-md-dirty");
        dirty_badge.add_css_class("jwm-knowledge-dirty-badge");
        dirty_badge.set_visible(false);
        toolbar.append(&dirty_badge);

        let prose_group = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        prose_group.add_css_class("jwm-segmented-control");
        let prose_smaller = gtk::Button::with_label("A-");
        prose_smaller.set_widget_name("jwm-knowledge-prose-smaller");
        prose_smaller.set_tooltip_text(Some("缩小阅读字号（Ctrl+-）"));
        crate::browser_chrome::accessible_text(&prose_smaller, "缩小阅读字号", None);
        let prose_larger = gtk::Button::with_label("A+");
        prose_larger.set_widget_name("jwm-knowledge-prose-larger");
        prose_larger.set_tooltip_text(Some("放大阅读字号（Ctrl++）"));
        crate::browser_chrome::accessible_text(&prose_larger, "放大阅读字号", None);
        prose_group.append(&prose_smaller);
        prose_group.append(&prose_larger);
        toolbar.append(&prose_group);

        // Raw view with optional synced line-number gutter (shown for code files)
        let gutter = gtk::TextView::builder()
            .editable(false)
            .cursor_visible(false)
            .monospace(true)
            .justification(gtk::Justification::Right)
            .left_margin(6)
            .right_margin(6)
            .top_margin(6)
            .bottom_margin(6)
            .can_focus(false)
            .build();
        gutter.add_css_class("jwm-knowledge-code-gutter");
        let gutter_scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vscrollbar_policy(gtk::PolicyType::External)
            .vexpand(true)
            .child(&gutter)
            .visible(false)
            .build();
        let reader_scroll = scroll(reader);
        reader_scroll
            .vadjustment()
            .bind_property("value", &gutter_scroll.vadjustment(), "value")
            .sync_create()
            .build();
        let raw_row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        raw_row.set_hexpand(true);
        raw_row.set_vexpand(true);
        raw_row.append(&gutter_scroll);
        raw_row.append(&reader_scroll);

        // Full-page rendered preview
        let preview_label = gtk::Label::builder()
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .selectable(true)
            .xalign(0.0)
            .yalign(0.0)
            .margin_top(14)
            .margin_bottom(14)
            .margin_start(18)
            .margin_end(18)
            .build();
        preview_label.set_widget_name("jwm-knowledge-md-preview-label");
        let preview_scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&preview_label)
            .build();
        preview_scroll.add_css_class("jwm-knowledge-reader-surface");

        // Editor + live split preview container
        let editor_box = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let editor_bar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let editor_save = gtk::Button::with_label("保存（Ctrl+S）");
        editor_save.set_widget_name("jwm-knowledge-text-save");
        editor_save.add_css_class("suggested-action");
        let editor_status = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        editor_status.set_widget_name("jwm-knowledge-text-save-status");
        editor_status.add_css_class("dim-label");
        editor_bar.append(&editor_save);
        editor_bar.append(&editor_status);

        let editor_view = gtk::TextView::builder()
            .editable(true)
            .monospace(true)
            .wrap_mode(gtk::WrapMode::WordChar)
            .left_margin(12)
            .right_margin(12)
            .top_margin(10)
            .bottom_margin(10)
            .build();
        editor_view.set_widget_name("jwm-knowledge-text-editor");
        editor_view.add_css_class("jwm-knowledge-reader-surface");

        // `[[` wikilink autocomplete popover attached to editor_view
        let autocomplete_list = gtk::ListBox::new();
        autocomplete_list.set_selection_mode(gtk::SelectionMode::Single);
        let autocomplete_popover = gtk::Popover::builder()
            .autohide(false)
            .has_arrow(true)
            .child(
                &gtk::ScrolledWindow::builder()
                    .hscrollbar_policy(gtk::PolicyType::Never)
                    .propagate_natural_height(true)
                    .min_content_width(220)
                    .max_content_height(200)
                    .child(&autocomplete_list)
                    .build(),
            )
            .build();
        autocomplete_popover.set_parent(&editor_view);

        let split_preview_label = gtk::Label::builder()
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .selectable(true)
            .xalign(0.0)
            .yalign(0.0)
            .margin_top(12)
            .margin_bottom(12)
            .margin_start(14)
            .margin_end(14)
            .build();
        let split_preview_scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&split_preview_label)
            .visible(false)
            .build();
        split_preview_scroll.add_css_class("jwm-knowledge-reader-surface");

        let split_paned = gtk::Paned::builder()
            .orientation(gtk::Orientation::Horizontal)
            .start_child(&scroll(&editor_view))
            .end_child(&split_preview_scroll)
            .resize_start_child(true)
            .resize_end_child(true)
            .shrink_start_child(false)
            .shrink_end_child(false)
            .vexpand(true)
            .build();

        editor_box.append(&editor_bar);
        editor_box.append(&split_paned);

        let content_stack = gtk::Stack::builder()
            .hhomogeneous(false)
            .vhomogeneous(false)
            .vexpand(true)
            .build();
        content_stack.add_named(&raw_row, Some("raw"));
        content_stack.add_named(&preview_scroll, Some("preview"));
        content_stack.add_named(&editor_box, Some("edit"));
        content_stack.set_visible_child_name("raw");

        page.append(&toolbar);
        page.append(&content_stack);
        stack.add_named(&page, Some("text"));

        // Register Markdown code & syntax highlight tags on reader buffer
        let tags = reader.buffer().tag_table();
        let add_tag = |tag: gtk::TextTag| {
            tags.add(&tag);
        };
        add_tag(
            gtk::TextTag::builder()
                .name(CODE_TAG)
                .family("monospace")
                .build(),
        );
        add_tag(
            gtk::TextTag::builder()
                .name(SYNTAX_COMMENT_TAG)
                .foreground("#8899ad")
                .style(gtk::pango::Style::Italic)
                .build(),
        );
        add_tag(
            gtk::TextTag::builder()
                .name(SYNTAX_STRING_TAG)
                .foreground("#2a9d6a")
                .build(),
        );
        add_tag(
            gtk::TextTag::builder()
                .name(SYNTAX_NUMBER_TAG)
                .foreground("#c97a16")
                .build(),
        );
        add_tag(
            gtk::TextTag::builder()
                .name(SYNTAX_KEYWORD_TAG)
                .foreground("#7c5ce6")
                .weight(700)
                .build(),
        );

        let pane = Rc::new(Self {
            reader: reader.clone(),
            gutter,
            gutter_scroll,
            content_stack,
            preview_label,
            split_paned,
            split_preview_scroll,
            split_preview_label,
            editor_view,
            editor_save,
            dirty_badge,
            editor_status,
            mode_group,
            mode_raw,
            mode_preview,
            mode_split,
            mode_edit,
            toolbar,
            prose_smaller,
            prose_larger,
            prose_scale: Cell::new(0),
            query,
            previous,
            next,
            result,
            menu,
            headings,
            heading_offsets: RefCell::default(),
            autocomplete_popover,
            autocomplete_list,
            autocomplete_items: RefCell::default(),
            wikilink_candidates: RefCell::default(),
            current_source: RefCell::default(),
            editor_initialized: Cell::new(false),
            dirty: Cell::new(false),
            preview_timer: RefCell::default(),
            saving: Cell::new(false),
            generation: Cell::new(0),
            code: Cell::new(false),
        });
        pane.connect(&page, popup);
        pane
    }

    pub(super) fn prose_scale(&self) -> i8 {
        self.prose_scale.get()
    }

    pub(super) fn restore_prose_scale(&self, scale: i8) {
        self.set_prose_scale(scale);
    }

    pub(super) fn set_wikilink_candidates(&self, titles: Vec<String>) {
        self.wikilink_candidates.replace(titles);
    }

    pub(super) fn has_unsaved_edits(&self) -> bool {
        self.dirty.get()
    }

    fn connect(self: &Rc<Self>, page: &gtk::Box, popup: gtk::Popover) {
        let weak = Rc::downgrade(self);
        self.query.connect_changed(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.result.set_text("");
                pane.update_controls();
            }
        });
        let weak = Rc::downgrade(self);
        self.query.connect_activate(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.find(false);
            }
        });
        for (button, backwards) in [(&self.previous, true), (&self.next, false)] {
            let weak = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                if let Some(pane) = weak.upgrade() {
                    pane.find(backwards);
                }
            });
        }
        let weak = Rc::downgrade(self);
        self.headings.connect_row_activated(move |list, row| {
            if let Some(pane) = weak.upgrade()
                && let Some(index) = current_row_index(list, row)
                && let Some(offset) = pane.heading_offsets.borrow().get(index as usize).copied()
            {
                popup.popdown();
                let mode = pane.content_stack.visible_child_name();
                if mode.as_deref() == Some("edit") {
                    let buffer = pane.editor_view.buffer();
                    let clamped = offset.min(buffer.char_count());
                    let mut position = buffer.iter_at_offset(clamped);
                    buffer.place_cursor(&position);
                    pane.editor_view
                        .scroll_to_iter(&mut position, 0.06, true, 0.0, 0.0);
                } else {
                    if mode.as_deref() == Some("preview") {
                        pane.mode_raw.set_active(true);
                        pane.content_stack.set_visible_child_name("raw");
                    }
                    let buffer = pane.reader.buffer();
                    let clamped = offset.min(buffer.char_count());
                    let mut position = buffer.iter_at_offset(clamped);
                    buffer.place_cursor(&position);
                    pane.reader
                        .scroll_to_iter(&mut position, 0.06, true, 0.0, 0.0);
                }
            }
        });
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            let Some(pane) = weak.upgrade().filter(|pane| pane.toolbar.is_visible()) else {
                return glib::Propagation::Proceed;
            };
            if pane.autocomplete_popover.is_visible() {
                if key == gdk::Key::Escape {
                    pane.autocomplete_popover.popdown();
                    return glib::Propagation::Stop;
                }
                if matches!(key, gdk::Key::Return | gdk::Key::KP_Enter | gdk::Key::Tab)
                    && pane.accept_autocomplete()
                {
                    return glib::Propagation::Stop;
                }
                if key == gdk::Key::Down {
                    pane.move_autocomplete(1);
                    return glib::Propagation::Stop;
                }
                if key == gdk::Key::Up {
                    pane.move_autocomplete(-1);
                    return glib::Propagation::Stop;
                }
            }
            if modifiers.contains(gdk::ModifierType::CONTROL_MASK) {
                if matches!(key, gdk::Key::f | gdk::Key::F) {
                    pane.query.grab_focus();
                    return glib::Propagation::Stop;
                }
                if matches!(key, gdk::Key::s | gdk::Key::S)
                    && pane.content_stack.visible_child_name().as_deref() == Some("edit")
                {
                    pane.save_inline_edit();
                    return glib::Propagation::Stop;
                }
                if matches!(key, gdk::Key::plus | gdk::Key::equal | gdk::Key::KP_Add) {
                    pane.step_prose_scale(1);
                    return glib::Propagation::Stop;
                }
                if matches!(key, gdk::Key::minus | gdk::Key::KP_Subtract) {
                    pane.step_prose_scale(-1);
                    return glib::Propagation::Stop;
                }
                if matches!(key, gdk::Key::_0 | gdk::Key::KP_0) {
                    pane.set_prose_scale(0);
                    return glib::Propagation::Stop;
                }
            }
            glib::Propagation::Proceed
        });
        page.add_controller(keys);

        // Track editor changes -> dirty badge, debounced live split preview, and `[[` autocomplete
        {
            let weak = Rc::downgrade(self);
            self.editor_view.buffer().connect_changed(move |_| {
                if let Some(pane) = weak.upgrade() {
                    pane.on_editor_changed();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.autocomplete_list
                .connect_row_activated(move |list, row| {
                    if let Some(pane) = weak.upgrade()
                        && let Some(index) = current_row_index(list, row)
                    {
                        pane.insert_autocomplete_index(index as usize);
                    }
                });
        }

        {
            let weak = Rc::downgrade(self);
            self.prose_smaller.connect_clicked(move |_| {
                if let Some(pane) = weak.upgrade() {
                    pane.step_prose_scale(-1);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.prose_larger.connect_clicked(move |_| {
                if let Some(pane) = weak.upgrade() {
                    pane.step_prose_scale(1);
                }
            });
        }

        {
            let weak = Rc::downgrade(self);
            self.mode_raw.connect_toggled(move |btn| {
                if btn.is_active()
                    && let Some(pane) = weak.upgrade()
                {
                    pane.autocomplete_popover.popdown();
                    pane.content_stack.set_visible_child_name("raw");
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.mode_preview.connect_toggled(move |btn| {
                if btn.is_active()
                    && let Some(pane) = weak.upgrade()
                {
                    pane.autocomplete_popover.popdown();
                    pane.render_markdown_preview();
                    pane.content_stack.set_visible_child_name("preview");
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.mode_split.connect_toggled(move |btn| {
                if btn.is_active()
                    && let Some(pane) = weak.upgrade()
                {
                    pane.prepare_inline_editor();
                    pane.split_preview_scroll.set_visible(true);
                    pane.render_split_preview();
                    pane.content_stack.set_visible_child_name("edit");
                    let paned = pane.split_paned.downgrade();
                    glib::idle_add_local_once(move || {
                        if let Some(paned) = paned.upgrade() {
                            let w = paned.width();
                            if w > 120 {
                                paned.set_position(w / 2);
                            }
                        }
                    });
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.mode_edit.connect_toggled(move |btn| {
                if btn.is_active()
                    && let Some(pane) = weak.upgrade()
                {
                    pane.prepare_inline_editor();
                    pane.split_preview_scroll.set_visible(false);
                    pane.content_stack.set_visible_child_name("edit");
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.editor_save.connect_clicked(move |_| {
                if let Some(pane) = weak.upgrade() {
                    pane.save_inline_edit();
                }
            });
        }
        self.update_controls();
        self.apply_prose_scale();
    }

    fn active_markdown_text(&self) -> Option<String> {
        if self.editor_initialized.get() {
            let buf = self.editor_view.buffer();
            return Some(
                buf.text(&buf.start_iter(), &buf.end_iter(), true)
                    .to_string(),
            );
        }
        self.current_source
            .borrow()
            .as_ref()
            .map(|(_, _, text)| text.clone())
    }

    fn on_editor_changed(self: &Rc<Self>) {
        if !self.editor_initialized.get() {
            return;
        }
        let buf = self.editor_view.buffer();
        let edited = buf
            .text(&buf.start_iter(), &buf.end_iter(), true)
            .to_string();
        let is_dirty = self
            .current_source
            .borrow()
            .as_ref()
            .is_some_and(|(_, _, orig)| *orig != edited);
        self.dirty.set(is_dirty);
        self.dirty_badge.set_visible(is_dirty);
        if is_dirty {
            self.editor_status
                .set_text("存在未保存修改 · 按 Ctrl+S 以乐观版本校验原子保存。");
        }
        if self.split_preview_scroll.is_visible() {
            self.schedule_split_preview();
        }
        self.update_wikilink_autocomplete();
    }

    fn schedule_split_preview(self: &Rc<Self>) {
        if let Some(source_id) = self.preview_timer.take() {
            source_id.remove();
        }
        let weak = Rc::downgrade(self);
        let id = glib::timeout_add_local_once(Duration::from_millis(150), move || {
            if let Some(pane) = weak.upgrade() {
                pane.preview_timer.take();
                pane.render_split_preview();
            }
        });
        self.preview_timer.replace(Some(id));
    }

    fn update_wikilink_autocomplete(&self) {
        if self.content_stack.visible_child_name().as_deref() != Some("edit") {
            self.autocomplete_popover.popdown();
            return;
        }
        let buf = self.editor_view.buffer();
        let cursor = buf.iter_at_mark(&buf.get_insert());
        let mut line_start = cursor;
        line_start.set_line_offset(0);
        let prefix = buf.text(&line_start, &cursor, false).to_string();
        let Some(open) = prefix.rfind("[[") else {
            self.autocomplete_popover.popdown();
            return;
        };
        let typed = &prefix[open + 2..];
        if typed.contains("]]") || typed.starts_with("id:") {
            self.autocomplete_popover.popdown();
            return;
        }
        let needle = typed.trim().to_lowercase();
        let candidates: Vec<String> = self
            .wikilink_candidates
            .borrow()
            .iter()
            .filter(|title| needle.is_empty() || title.to_lowercase().contains(&needle))
            .take(8)
            .cloned()
            .collect();
        if candidates.is_empty() {
            self.autocomplete_popover.popdown();
            return;
        }
        super::clear_rows(&self.autocomplete_list);
        for title in &candidates {
            let lbl = gtk::Label::builder()
                .label(title)
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .margin_start(6)
                .margin_end(6)
                .margin_top(4)
                .margin_bottom(4)
                .build();
            self.autocomplete_list.append(&lbl);
        }
        if let Some(first) = self.autocomplete_list.row_at_index(0) {
            self.autocomplete_list.select_row(Some(&first));
        }
        self.autocomplete_items.replace(candidates);
        let rect = self.editor_view.iter_location(&cursor);
        let (wx, wy) = self.editor_view.buffer_to_window_coords(
            gtk::TextWindowType::Widget,
            rect.x(),
            rect.y() + rect.height(),
        );
        self.autocomplete_popover
            .set_pointing_to(Some(&gdk::Rectangle::new(wx, wy, 1, 1)));
        self.autocomplete_popover.popup();
    }

    fn move_autocomplete(&self, delta: i32) {
        let count = self.autocomplete_items.borrow().len() as i32;
        if count == 0 {
            return;
        }
        let current = self
            .autocomplete_list
            .selected_row()
            .map_or(0, |r| r.index());
        let next = (current + delta).clamp(0, count - 1);
        if let Some(row) = self.autocomplete_list.row_at_index(next) {
            self.autocomplete_list.select_row(Some(&row));
        }
    }

    fn accept_autocomplete(&self) -> bool {
        let Some(row) = self.autocomplete_list.selected_row() else {
            return false;
        };
        self.insert_autocomplete_index(row.index() as usize)
    }

    fn insert_autocomplete_index(&self, index: usize) -> bool {
        let Some(title) = self.autocomplete_items.borrow().get(index).cloned() else {
            return false;
        };
        let buf = self.editor_view.buffer();
        let mut cursor = buf.iter_at_mark(&buf.get_insert());
        let mut line_start = cursor;
        line_start.set_line_offset(0);
        let prefix = buf.text(&line_start, &cursor, false).to_string();
        if let Some(open) = prefix.rfind("[[") {
            let chars_back = prefix[open + 2..].chars().count() as i32;
            let mut replace_start = cursor;
            replace_start.backward_chars(chars_back);
            buf.delete(&mut replace_start, &mut cursor);
            buf.insert(&mut replace_start, &format!("{title}]]"));
        }
        self.autocomplete_popover.popdown();
        true
    }

    fn step_prose_scale(&self, delta: i8) {
        let next = self.prose_scale.get().saturating_add(delta).clamp(-1, 2);
        self.set_prose_scale(next);
    }

    fn set_prose_scale(&self, scale: i8) {
        self.prose_scale.set(scale.clamp(-1, 2));
        self.apply_prose_scale();
    }

    fn apply_prose_scale(&self) {
        let scale = self.prose_scale.get();
        let active_class = match scale {
            -1 => Some("jwm-knowledge-prose-sm"),
            1 => Some("jwm-knowledge-prose-lg"),
            2 => Some("jwm-knowledge-prose-xl"),
            _ => None,
        };
        let all_classes = [
            "jwm-knowledge-prose-sm",
            "jwm-knowledge-prose-lg",
            "jwm-knowledge-prose-xl",
        ];
        let targets: [gtk::Widget; 5] = [
            self.reader.clone().upcast(),
            self.gutter.clone().upcast(),
            self.preview_label.clone().upcast(),
            self.split_preview_label.clone().upcast(),
            self.editor_view.clone().upcast(),
        ];
        for target in &targets {
            for class in all_classes {
                target.remove_css_class(class);
            }
            if let Some(class) = active_class {
                target.add_css_class(class);
            }
        }
        self.prose_smaller.set_sensitive(scale > -1);
        self.prose_larger.set_sensitive(scale < 2);
        let pct = match scale {
            -1 => "92%",
            1 => "114%",
            2 => "128%",
            _ => "100%",
        };
        self.prose_smaller.set_tooltip_text(Some(&format!(
            "缩小阅读字号（当前 {pct}，Ctrl+- / Ctrl+0 重置）"
        )));
        self.prose_larger.set_tooltip_text(Some(&format!(
            "放大阅读字号（当前 {pct}，Ctrl++ / Ctrl+0 重置）"
        )));
    }

    pub(super) fn clear(&self) {
        if let Some(source_id) = self.preview_timer.take() {
            source_id.remove();
        }
        self.autocomplete_popover.popdown();
        self.code.set(false);
        self.saving.set(false);
        self.editor_initialized.set(false);
        self.dirty.set(false);
        self.dirty_badge.set_visible(false);
        self.current_source.take();
        self.generation.set(self.generation.get().wrapping_add(1));
        self.toolbar.set_visible(false);
        self.mode_group.set_visible(false);
        self.mode_raw.set_active(true);
        self.split_preview_scroll.set_visible(false);
        self.content_stack.set_visible_child_name("raw");
        self.gutter_scroll.set_visible(false);
        self.gutter.buffer().set_text("");
        self.preview_label.set_text("");
        self.split_preview_label.set_text("");
        self.editor_view.buffer().set_text("");
        self.editor_status.set_text("");
        self.query.set_text("");
        self.result.set_text("");
        self.menu.set_visible(false);
        self.menu.set_tooltip_text(None);
        self.heading_offsets.borrow_mut().clear();
        super::clear_rows(&self.headings);
        let buffer = self.reader.buffer();
        let (start, end) = (buffer.start_iter(), buffer.end_iter());
        for tag in [
            CODE_TAG,
            SYNTAX_COMMENT_TAG,
            SYNTAX_STRING_TAG,
            SYNTAX_NUMBER_TAG,
            SYNTAX_KEYWORD_TAG,
        ] {
            buffer.remove_tag_by_name(tag, &start, &end);
        }
        self.update_controls();
    }

    pub(super) fn show(self: &Rc<Self>, space: Option<SpaceId>, source: Arc<OpenText>) {
        self.clear();
        let is_code = code_workspace::supports_code(source.path());
        self.code.set(is_code);
        self.toolbar.set_visible(true);
        let markdown = source.path().extension().is_some_and(|extension| {
            [OsStr::new("md"), OsStr::new("markdown")]
                .iter()
                .any(|expected| extension.eq_ignore_ascii_case(expected))
        });
        self.reader.set_monospace(!markdown);
        if is_code {
            self.populate_line_gutter(source.text());
            if let Some(ext) = source.path().extension().and_then(|e| e.to_str())
                && highlight::supported(ext)
            {
                self.apply_code_syntax_highlighting(source.text(), ext);
            }
            return;
        }
        if !markdown {
            return;
        }
        self.current_source.replace(Some((
            space,
            source.path().to_path_buf(),
            source.text().to_owned(),
        )));
        let can_edit = space.is_some();
        self.mode_edit.set_visible(can_edit);
        self.mode_split.set_visible(can_edit);
        self.mode_group.set_visible(true);
        let generation = self.generation.get();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let outline = gio::spawn_blocking(move || outline(source.text())).await;
            if let Some(pane) = weak
                .upgrade()
                .filter(|pane| pane.generation.get() == generation)
                && let Ok(outline) = outline
            {
                pane.install_outline(outline);
            }
        });
    }

    fn populate_line_gutter(&self, text: &str) {
        let lines = text.bytes().filter(|&b| b == b'\n').count() + 1;
        if lines > 50_000 {
            self.gutter_scroll.set_visible(false);
            return;
        }
        let mut gutter_text = String::with_capacity(lines * 6);
        for n in 1..=lines {
            if n > 1 {
                gutter_text.push('\n');
            }
            gutter_text.push_str(&n.to_string());
        }
        self.gutter.buffer().set_text(&gutter_text);
        self.gutter_scroll.set_visible(true);
    }

    fn apply_code_syntax_highlighting(&self, text: &str, ext: &str) {
        let spans = highlight::spans(text, ext);
        if spans.is_empty() {
            return;
        }
        let buffer = self.reader.buffer();
        let mut chars = CharacterOffsets::new(text);
        for (range, kind) in spans {
            let start_off = chars.at(range.start);
            let end_off = chars.at(range.end);
            let tag = match kind {
                highlight::TokenKind::Comment => SYNTAX_COMMENT_TAG,
                highlight::TokenKind::String => SYNTAX_STRING_TAG,
                highlight::TokenKind::Number => SYNTAX_NUMBER_TAG,
                highlight::TokenKind::Keyword => SYNTAX_KEYWORD_TAG,
            };
            buffer.apply_tag_by_name(
                tag,
                &buffer.iter_at_offset(start_off),
                &buffer.iter_at_offset(end_off),
            );
        }
    }

    fn render_markdown_preview(&self) {
        let Some(text) = self.active_markdown_text() else {
            return;
        };
        if let Some(markup) =
            jwm_markdown::advanced_pango_markup(&text, MAX_PREVIEW_BYTES, |_| false)
        {
            self.preview_label.set_markup(&markup);
        } else {
            self.preview_label.set_text(&text);
        }
    }

    fn render_split_preview(&self) {
        let Some(text) = self.active_markdown_text() else {
            return;
        };
        if let Some(markup) =
            jwm_markdown::advanced_pango_markup(&text, MAX_PREVIEW_BYTES, |_| false)
        {
            self.split_preview_label.set_markup(&markup);
        } else {
            self.split_preview_label.set_text(&text);
        }
    }

    fn prepare_inline_editor(&self) {
        if self.editor_initialized.get() {
            return;
        }
        let current = self.current_source.borrow();
        let Some((_, _, text)) = current.as_ref() else {
            return;
        };
        self.editor_view.buffer().set_text(text);
        self.editor_initialized.set(true);
        self.dirty.set(false);
        self.dirty_badge.set_visible(false);
        self.editor_status
            .set_text("修改后按 Ctrl+S 原子保存 · 输入 [[ 可自动补全空间内笔记双链。");
    }

    fn save_inline_edit(self: &Rc<Self>) {
        if self.saving.get() {
            return;
        }
        let Some((Some(space), path, original)) = self.current_source.borrow().clone() else {
            return;
        };
        let buf = self.editor_view.buffer();
        let edited = buf
            .text(&buf.start_iter(), &buf.end_iter(), true)
            .to_string();
        if edited == original {
            self.dirty.set(false);
            self.dirty_badge.set_visible(false);
            self.editor_status.set_text("内容未发生变化。");
            return;
        }
        if edited.len() > MAX_INLINE_EDIT_BYTES {
            self.editor_status.set_text("文件超过内联编辑 2 MiB 上限。");
            return;
        }
        self.saving.set(true);
        self.editor_save.set_sensitive(false);
        self.editor_status.set_text("正在核对源文件版本并原子保存…");
        let generation = self.generation.get();
        let weak = Rc::downgrade(self);
        let edited_copy = edited.clone();
        let path_for_save = path.clone();
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || {
                let cancel = Cancellation::default();
                let mut store = Store::from_environment().map_err(|e| e.to_string())?;
                let roots = store.roots(space).map_err(|e| e.to_string())?;
                let root = roots
                    .into_iter()
                    .filter(|r| path_for_save.starts_with(&r.path))
                    .max_by_key(|r| r.path.as_os_str().len())
                    .ok_or_else(|| "源文件不再属于当前空间的已授权来源目录。".to_owned())?;
                let relative = path_for_save
                    .strip_prefix(&root.path)
                    .map_err(|_| "无法解析来源相对路径。".to_owned())?;
                let root_id = local_source::root_identity(&root.path).map_err(|e| e.to_string())?;
                let live = local_source::read_text(
                    &root.path,
                    root_id,
                    relative,
                    MAX_INLINE_EDIT_BYTES,
                    &cancel,
                )
                .map_err(|e| e.to_string())?;
                if live.text != original {
                    return Err("外部程序已修改该文件，已中止保存以避免覆盖。请刷新后重试。".into());
                }
                text_workspace::save_edited_text(
                    &mut store,
                    space,
                    &root,
                    relative,
                    live.version,
                    &original,
                    &edited_copy,
                    MAX_INLINE_EDIT_BYTES,
                    &cancel,
                )
                .map_err(|e| e.to_string())?;
                Ok::<(), String>(())
            })
            .await;
            let Some(pane) = weak
                .upgrade()
                .filter(|pane| pane.generation.get() == generation)
            else {
                return;
            };
            pane.saving.set(false);
            pane.editor_save.set_sensitive(true);
            match result {
                Ok(Ok(())) => {
                    pane.current_source
                        .replace(Some((Some(space), path, edited.clone())));
                    pane.dirty.set(false);
                    pane.dirty_badge.set_visible(false);
                    pane.reader.buffer().set_text(&edited);
                    pane.render_markdown_preview();
                    pane.render_split_preview();
                    let next_outline = outline(&edited);
                    pane.heading_offsets.borrow_mut().clear();
                    super::clear_rows(&pane.headings);
                    pane.install_outline(next_outline);
                    pane.editor_status
                        .set_text("已原子保存并同步更新预览与目录。");
                }
                Ok(Err(message)) => pane.editor_status.set_text(&message),
                Err(_) => pane.editor_status.set_text("保存任务异常中断。"),
            }
        });
    }

    pub(super) fn show_code_snapshot(&self) {
        self.clear();
        self.code.set(true);
        self.toolbar.set_visible(true);
        self.reader.set_monospace(true);
        let buf = self.reader.buffer();
        let text = buf.text(&buf.start_iter(), &buf.end_iter(), true);
        self.populate_line_gutter(&text);
    }

    pub(super) fn is_code(&self) -> bool {
        self.code.get()
    }

    fn install_outline(&self, outline: Outline) {
        self.menu.set_visible(!outline.headings.is_empty());
        if outline.headings_truncated {
            self.menu.set_tooltip_text(Some(&format!(
                "显示前 {} 个标题",
                source_outline::MAX_HEADINGS
            )));
        }
        let mut offsets = self.heading_offsets.borrow_mut();
        for (heading, offset) in outline.headings {
            let label = gtk::Label::builder()
                .label(&heading.title)
                .tooltip_text(&heading.title)
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .max_width_chars(40)
                .margin_start(6 * i32::from(heading.level))
                .margin_end(6)
                .margin_top(4)
                .margin_bottom(4)
                .build();
            self.headings.append(&label);
            offsets.push(offset);
        }
        let buffer = self.reader.buffer();
        for range in outline.code_blocks {
            buffer.apply_tag_by_name(
                CODE_TAG,
                &buffer.iter_at_offset(range.start),
                &buffer.iter_at_offset(range.end),
            );
        }
    }

    fn update_controls(&self) {
        let enabled = self.toolbar.is_visible() && !self.query.text().is_empty();
        self.previous.set_sensitive(enabled);
        self.next.set_sensitive(enabled);
    }

    fn find(&self, backwards: bool) {
        if !self.toolbar.is_visible() {
            return;
        }
        let query = self.query.text();
        if query.is_empty() {
            return;
        }
        let mode = self.content_stack.visible_child_name();
        let target_view = if mode.as_deref() == Some("edit") {
            &self.editor_view
        } else {
            if mode.as_deref() == Some("preview") {
                self.mode_raw.set_active(true);
                self.content_stack.set_visible_child_name("raw");
            }
            &self.reader
        };
        let buffer = target_view.buffer();
        let flags = gtk::TextSearchFlags::TEXT_ONLY | gtk::TextSearchFlags::CASE_INSENSITIVE;
        let position = buffer.iter_at_mark(&buffer.get_insert());
        let selection = buffer.selection_bounds();
        let found = if backwards {
            selection
                .map_or(position, |(start, _)| start)
                .backward_search(&query, flags, None)
                .or_else(|| buffer.end_iter().backward_search(&query, flags, None))
        } else {
            selection
                .map_or(position, |(_, end)| end)
                .forward_search(&query, flags, None)
                .or_else(|| buffer.start_iter().forward_search(&query, flags, None))
        };
        if let Some((mut start, end)) = found {
            buffer.select_range(&start, &end);
            target_view.scroll_to_iter(&mut start, 0.1, false, 0.0, 0.0);
            self.result.set_text("");
        } else {
            self.result.set_text("未找到匹配");
        }
    }
}

fn outline(source: &str) -> Outline {
    let outline = source_outline::from_markdown(source);
    let mut characters = CharacterOffsets::new(source);
    let headings = outline
        .headings
        .into_iter()
        .map(|heading| {
            let offset = characters.at(heading.offset);
            (heading, offset)
        })
        .collect();
    let mut characters = CharacterOffsets::new(source);
    let code_blocks = outline
        .code_blocks
        .into_iter()
        .map(|range| {
            let start = characters.at(range.start);
            start..characters.at(range.end)
        })
        .collect();
    Outline {
        headings,
        headings_truncated: outline.headings_truncated,
        code_blocks,
    }
}

struct CharacterOffsets<'a> {
    rest: &'a str,
    byte: usize,
    character: i32,
}

impl<'a> CharacterOffsets<'a> {
    fn new(source: &'a str) -> Self {
        Self {
            rest: source,
            byte: 0,
            character: 0,
        }
    }

    // Both parser streams are in source order. Count each character once.
    fn at(&mut self, offset: usize) -> i32 {
        let (prefix, rest) = self.rest.split_at(offset - self.byte);
        self.character += prefix.chars().count() as i32;
        self.rest = rest;
        self.byte = offset;
        self.character
    }
}
