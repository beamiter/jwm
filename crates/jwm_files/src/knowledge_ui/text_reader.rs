//! Navigation in the read-only, revision-bound text shown by Knowledge.

use super::scroll;
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use jwm_knowledge::{code_workspace, text_workspace::OpenText};
use jwm_markdown::source_outline;
use std::{
    cell::{Cell, RefCell},
    ffi::OsStr,
    ops::Range,
    rc::Rc,
    sync::Arc,
};

const CODE_TAG: &str = "jwm-knowledge-markdown-code";

struct Outline {
    headings: Vec<(source_outline::Heading, i32)>,
    headings_truncated: bool,
    code_blocks: Vec<Range<i32>>,
}

pub(super) struct Pane {
    reader: gtk::TextView,
    toolbar: gtk::Box,
    query: gtk::Entry,
    previous: gtk::Button,
    next: gtk::Button,
    result: gtk::Label,
    menu: gtk::MenuButton,
    headings: gtk::ListBox,
    heading_offsets: RefCell<Vec<i32>>,
    generation: Cell<u64>,
    code: Cell<bool>,
}

impl Pane {
    pub(super) fn new(stack: &gtk::Stack, reader: &gtk::TextView) -> Rc<Self> {
        let page = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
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
        toolbar.append(&previous);
        let next = gtk::Button::from_icon_name("go-down-symbolic");
        next.set_widget_name("jwm-knowledge-text-next");
        next.set_tooltip_text(Some("下一处匹配"));
        toolbar.append(&next);
        let result = gtk::Label::new(None);
        result.set_widget_name("jwm-knowledge-text-find-status");
        toolbar.append(&result);

        page.append(&toolbar);
        page.append(&scroll(reader));
        stack.add_named(&page, Some("text"));
        let code = gtk::TextTag::builder()
            .name(CODE_TAG)
            .family("monospace")
            .build();
        reader.buffer().tag_table().add(&code);
        let pane = Rc::new(Self {
            reader: reader.clone(),
            toolbar,
            query,
            previous,
            next,
            result,
            menu,
            headings,
            heading_offsets: RefCell::default(),
            generation: Cell::new(0),
            code: Cell::new(false),
        });
        pane.connect(&page, popup);
        pane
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
        self.headings.connect_row_activated(move |_, row| {
            if let Some(pane) = weak.upgrade()
                && let Some(offset) = pane
                    .heading_offsets
                    .borrow()
                    .get(row.index() as usize)
                    .copied()
            {
                popup.popdown();
                let buffer = pane.reader.buffer();
                let mut position = buffer.iter_at_offset(offset);
                buffer.place_cursor(&position);
                pane.reader
                    .scroll_to_iter(&mut position, 0.06, true, 0.0, 0.0);
            }
        });
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            if key == gdk::Key::f
                && modifiers.contains(gdk::ModifierType::CONTROL_MASK)
                && let Some(pane) = weak.upgrade().filter(|pane| pane.toolbar.is_visible())
            {
                pane.query.grab_focus();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        page.add_controller(keys);
        self.update_controls();
    }

    pub(super) fn clear(&self) {
        self.code.set(false);
        self.generation.set(self.generation.get().wrapping_add(1));
        self.toolbar.set_visible(false);
        self.query.set_text("");
        self.result.set_text("");
        self.menu.set_visible(false);
        self.menu.set_tooltip_text(None);
        self.heading_offsets.borrow_mut().clear();
        super::clear_rows(&self.headings);
        let buffer = self.reader.buffer();
        buffer.remove_tag_by_name(CODE_TAG, &buffer.start_iter(), &buffer.end_iter());
        self.update_controls();
    }

    pub(super) fn show(self: &Rc<Self>, source: Arc<OpenText>) {
        self.clear();
        self.code.set(code_workspace::supports_code(source.path()));
        self.toolbar.set_visible(true);
        let markdown = source.path().extension().is_some_and(|extension| {
            [OsStr::new("md"), OsStr::new("markdown")]
                .iter()
                .any(|expected| extension.eq_ignore_ascii_case(expected))
        });
        self.reader.set_monospace(!markdown);
        if !markdown {
            return;
        }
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

    pub(super) fn show_code_snapshot(&self) {
        self.clear();
        self.code.set(true);
        self.toolbar.set_visible(true);
        self.reader.set_monospace(true);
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
        let buffer = self.reader.buffer();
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
            self.reader.scroll_to_iter(&mut start, 0.1, false, 0.0, 0.0);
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
