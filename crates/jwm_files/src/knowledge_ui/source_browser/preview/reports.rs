//! Native read-only document presentation over already verified source text.

use crate::knowledge_ui::content_passage;
use crate::preview_ui::RenderedMarkdown;
use gtk4::{self as gtk, gdk, prelude::*};
use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    rc::Rc,
};

#[derive(Clone, Copy)]
pub(in crate::knowledge_ui) enum Format {
    Plain,
    Code,
    Markdown,
    Html,
}

impl Format {
    pub(in crate::knowledge_ui) fn for_extension(extension: &str) -> Self {
        if extension.eq_ignore_ascii_case("md") || extension.eq_ignore_ascii_case("markdown") {
            Self::Markdown
        } else if extension.eq_ignore_ascii_case("htm") || extension.eq_ignore_ascii_case("html") {
            Self::Html
        } else if extension.eq_ignore_ascii_case("txt") {
            Self::Plain
        } else {
            Self::Code
        }
    }
}

pub(in crate::knowledge_ui) struct Document {
    pub(in crate::knowledge_ui) source: Box<str>,
    formatted: Option<Box<str>>,
    rendered: Option<RenderedMarkdown>,
    monospace: bool,
    passage: Option<content_passage::Excerpt>,
}

impl Document {
    // Only owned data crosses the preview worker boundary. Keep plain text
    // and the unmodified source of a rendered report in a single allocation.
    pub(in crate::knowledge_ui) fn prepare(
        source: String,
        formatted: Option<String>,
        format: Format,
    ) -> Self {
        let formatted = formatted.filter(|text| *text != source);
        let content = formatted.as_deref().unwrap_or(&source);
        let markdown = match format {
            Format::Markdown => Some(Cow::Borrowed(content)),
            Format::Html => Some(Cow::Owned(html_text(content))),
            _ => None,
        };
        let rendered = markdown.and_then(|markdown| {
            RenderedMarkdown::prepare(&markdown, 2 * jwm_file_core::TEXT_PREVIEW_LIMIT)
        });
        // A search can read a much larger prefix than the regular preview.
        // Do not pin its spare capacity for the lifetime of the pane.
        Self {
            source: source.into_boxed_str(),
            formatted: formatted.map(String::into_boxed_str),
            rendered,
            monospace: matches!(format, Format::Code),
            passage: None,
        }
    }

    fn display(&self) -> &str {
        self.formatted.as_deref().unwrap_or(&self.source)
    }
}

pub(in crate::knowledge_ui) struct Pane {
    page: gtk::Box,
    tools: gtk::Box,
    text: gtk::TextView,
    source: gtk::ToggleButton,
    query: gtk::Entry,
    matches: gtk::Label,
    document: Rc<RefCell<Option<Document>>>,
    current: Rc<Cell<Option<(i32, i32)>>>,
}

impl Pane {
    pub(in crate::knowledge_ui) fn new(text: &gtk::TextView) -> Self {
        let page = gtk::Box::new(gtk::Orientation::Vertical, 6);
        page.set_widget_name("jwm-knowledge-source-preview-document");
        page.set_vexpand(true);
        let tools = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        tools.set_sensitive(false);
        let source = gtk::ToggleButton::with_label("查看源码");
        source.set_widget_name("jwm-knowledge-source-preview-source");
        source.set_visible(false);
        tools.append(&source);
        let copy = gtk::Button::from_icon_name("edit-copy-symbolic");
        copy.set_widget_name("jwm-knowledge-source-preview-copy");
        copy.set_tooltip_text(Some("复制原文"));
        crate::browser_chrome::accessible_text(&copy, "复制预览原文", None);
        tools.append(&copy);
        let query = gtk::Entry::builder()
            .placeholder_text("查找预览内容")
            .width_chars(9)
            .hexpand(true)
            .build();
        query.set_widget_name("jwm-knowledge-source-preview-find");
        crate::browser_chrome::accessible_text(&query, "查找预览内容", Some("Ctrl+F"));
        tools.append(&query);
        let next = gtk::Button::from_icon_name("go-down-symbolic");
        next.set_widget_name("jwm-knowledge-source-preview-find-next");
        next.set_tooltip_text(Some("下一处匹配"));
        crate::browser_chrome::accessible_text(&next, "下一处预览匹配", None);
        tools.append(&next);
        let matches = gtk::Label::builder()
            .accessible_role(gtk::AccessibleRole::Status)
            .build();
        matches.set_widget_name("jwm-knowledge-source-preview-find-status");
        page.append(&tools);
        page.append(&matches);
        page.append(&super::super::super::scroll(text));
        let document: Rc<RefCell<Option<Document>>> = Rc::new(RefCell::new(None));
        let current = Rc::new(Cell::new(None));
        let weak = text.downgrade();
        let data = document.clone();
        let active_match = current.clone();
        let weak_query = query.downgrade();
        let weak_status = matches.downgrade();
        source.connect_toggled(move |toggle| {
            if let Some(text) = weak.upgrade() {
                let data = data.borrow();
                let Some(document) = data.as_ref() else {
                    return;
                };
                let passage = document.passage.as_ref();
                let raw = toggle.is_active();
                render(&text, document, raw);
                toggle.set_label(if raw {
                    "阅读预览"
                } else if passage.is_some() {
                    "查看搜索命中"
                } else {
                    "查看源码"
                });
                active_match.set(None);
                if let (Some(query), Some(status)) = (weak_query.upgrade(), weak_status.upgrade()) {
                    if raw && let Some(passage) = passage.filter(|_| query.text().is_empty()) {
                        select_passage(&text, passage, &active_match);
                        status.set_text(&format!("已定位原文 · 第 {} 行", passage.line));
                    } else {
                        find(&text, &query.text(), &status, &active_match, false);
                    }
                }
            }
        });
        let data = document.clone();
        copy.connect_clicked(move |button| {
            if let Some(document) = data.borrow().as_ref() {
                button.clipboard().set_text(&document.source);
            }
        });
        let weak_text = text.downgrade();
        let weak_status = matches.downgrade();
        let active_match = current.clone();
        query.connect_changed(move |query| {
            if let (Some(text), Some(status)) = (weak_text.upgrade(), weak_status.upgrade()) {
                find(&text, &query.text(), &status, &active_match, false);
            }
        });
        let weak_text = text.downgrade();
        let weak_status = matches.downgrade();
        let weak_query = query.downgrade();
        let active_match = current.clone();
        let search: Rc<dyn Fn()> = Rc::new(move || {
            if let (Some(text), Some(query), Some(status)) = (
                weak_text.upgrade(),
                weak_query.upgrade(),
                weak_status.upgrade(),
            ) {
                find(&text, &query.text(), &status, &active_match, true);
            }
        });
        let next_search = search.clone();
        next.connect_clicked(move |_| next_search());
        query.connect_activate(move |_| search());
        let keys = gtk::EventControllerKey::new();
        let weak_query = query.downgrade();
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            if key == gdk::Key::f
                && modifiers.contains(gdk::ModifierType::CONTROL_MASK)
                && let Some(query) = weak_query.upgrade()
                && query.is_sensitive()
            {
                query.grab_focus();
                return gtk::glib::Propagation::Stop;
            }
            gtk::glib::Propagation::Proceed
        });
        page.add_controller(keys);
        Self {
            page,
            tools,
            text: text.clone(),
            source,
            query,
            matches,
            document,
            current,
        }
    }

    pub(in crate::knowledge_ui) fn widget(&self) -> &gtk::Box {
        &self.page
    }

    pub(in crate::knowledge_ui) fn show(&self, content: &str, original: &str, format: Format) {
        self.show_document(Document::prepare(
            original.to_owned(),
            (content != original).then(|| content.to_owned()),
            format,
        ));
    }

    pub(in crate::knowledge_ui) fn show_document(&self, document: Document) {
        self.reset();
        self.source
            .set_visible(document.rendered.is_some() || document.formatted.is_some());
        render(&self.text, &document, false);
        self.document.replace(Some(document));
        self.tools.set_sensitive(true);
    }

    /// Status messages must never become the source of a copy or comparison.
    pub(in crate::knowledge_ui) fn show_message(&self, message: &str) {
        self.reset();
        self.tools.set_sensitive(false);
        self.source.set_visible(false);
        self.text.set_monospace(false);
        self.text.set_wrap_mode(gtk::WrapMode::WordChar);
        self.text.buffer().set_text(message);
        rewind(&self.text);
    }

    pub(in crate::knowledge_ui) fn reveal_passage(&self, passage: content_passage::Preview) {
        let content_passage::Preview::Verified(excerpt) = passage else {
            self.matches.set_text("原文已更新。请重新搜索以定位匹配。");
            return;
        };
        if let Some(document) = self.document.borrow_mut().as_mut() {
            document.passage = Some(excerpt);
        }
        self.source.set_visible(true);
        self.source.set_active(true);
    }

    fn reset(&self) {
        // Reset the toggle with no document attached. Otherwise its signal
        // renders the new document once with the previous search query.
        self.document.take();
        self.source.set_active(false);
        self.source.set_label("查看源码");
        self.query.set_text("");
        self.matches.set_text("");
        self.current.set(None);
    }
}

fn render(text: &gtk::TextView, document: &Document, raw: bool) {
    let buffer = text.buffer();
    buffer.set_text("");
    if raw && let Some(passage) = &document.passage {
        text.set_monospace(true);
        text.set_wrap_mode(gtk::WrapMode::Char);
        buffer.set_text(&passage.context);
        return;
    }
    if let Some(rendered) = document.rendered.as_ref().filter(|_| !raw) {
        text.set_monospace(false);
        text.set_wrap_mode(rendered.wrap);
        buffer.insert_markup(&mut buffer.start_iter(), &rendered.markup);
    } else {
        text.set_monospace(document.monospace || raw);
        text.set_wrap_mode(if document.monospace || raw {
            gtk::WrapMode::None
        } else {
            crate::preview_ui::automatic_wrap(document.display())
        });
        buffer.set_text(if raw {
            &document.source
        } else {
            document.display()
        });
    }
    rewind(text);
}

// Replacing a report also replaces the scroll position. Finish that
// change before a stack switch can unmap the scroller mid-animation.
fn rewind(text: &gtk::TextView) {
    let buffer = text.buffer();
    buffer.place_cursor(&buffer.start_iter());
    for axis in [text.hadjustment(), text.vadjustment()]
        .into_iter()
        .flatten()
    {
        axis.set_value(axis.lower());
    }
}

fn select_passage(
    text: &gtk::TextView,
    excerpt: &content_passage::Excerpt,
    current: &Cell<Option<(i32, i32)>>,
) {
    let buffer = text.buffer();
    let mut start = buffer.iter_at_offset(excerpt.selection.start);
    let end = buffer.iter_at_offset(excerpt.selection.end);
    buffer.select_range(&start, &end);
    current.set(Some((start.offset(), end.offset())));
    text.scroll_to_iter(&mut start, 0.12, false, 0.0, 0.0);
}

fn find(
    text: &gtk::TextView,
    needle: &str,
    status: &gtk::Label,
    current: &Cell<Option<(i32, i32)>>,
    advance: bool,
) {
    let buffer = text.buffer();
    let old = current.take();
    if needle.is_empty() {
        status.set_text("");
        crate::preview_ui::clear_match_selection(&buffer, old);
        return;
    }
    let after = if advance {
        old.map_or(0, |(_, end)| end)
    } else {
        0
    };
    let flags = gtk::TextSearchFlags::CASE_INSENSITIVE | gtk::TextSearchFlags::TEXT_ONLY;
    let mut result = buffer
        .iter_at_offset(after)
        .forward_search(needle, flags, None);
    if result.is_none() && after > 0 {
        result = buffer.start_iter().forward_search(needle, flags, None);
    }
    if let Some((start, end)) = result {
        let offsets = (start.offset(), end.offset());
        current.set(Some(offsets));
        buffer.select_range(&start, &end);
        if current.get() == Some(offsets) {
            text.scroll_to_iter(&mut buffer.iter_at_offset(offsets.0), 0.12, false, 0.0, 0.0);
            status.set_text("已定位匹配内容");
        }
    } else {
        status.set_text("没有匹配内容");
        crate::preview_ui::clear_match_selection(&buffer, old);
    }
}

/// Convert report structure to inert Markdown. Active elements and external
/// resources are discarded before the native Markdown renderer sees the text.
fn html_text(source: &str) -> String {
    let mut output = String::with_capacity(source.len());
    let lower = source.to_ascii_lowercase();
    let mut position = 0;
    let mut ignored = None::<&str>;
    while position < source.len() {
        let tail = &source[position..];
        if tail.starts_with("<!--") {
            position += tail.find("-->").map_or(tail.len(), |end| end + 3);
            continue;
        }
        if let Some(tag) = ignored {
            let closing = format!("</{tag}");
            // A prefix such as </scripted> does not close a script.
            let rest = &lower[position..];
            let Some((end, _)) = rest.match_indices(&closing).find(|(offset, _)| {
                rest.as_bytes()
                    .get(offset + closing.len())
                    .is_some_and(|byte| byte.is_ascii_whitespace() || matches!(byte, b'>' | b'/'))
            }) else {
                break;
            };
            position += end;
            ignored = None;
            continue;
        }
        if tail.starts_with('<')
            && let Some(end) = tag_end(tail)
        {
            // ASCII folding preserves byte offsets. Reuse this copy for tag
            // names as well as for skipping the body of an ignored element.
            let raw = lower[position + 1..position + end].trim();
            let close = raw.starts_with('/');
            let raw = raw.trim_start_matches('/').trim_start();
            let name_len = raw.bytes().take_while(u8::is_ascii_alphanumeric).count();
            let name = &raw[..name_len];
            let empty_svg = name == "svg" && raw.ends_with('/');
            if !close
                && !empty_svg
                && matches!(
                    name,
                    "head"
                        | "script"
                        | "style"
                        | "template"
                        | "noscript"
                        | "iframe"
                        | "object"
                        | "svg"
                )
            {
                ignored = Some(name);
            } else {
                match name {
                    "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                        output.push_str("\n\n");
                        if !close {
                            let level = name.as_bytes()[1] - b'0';
                            for _ in 0..level {
                                output.push('#');
                            }
                            output.push(' ');
                        }
                    }
                    "p" | "div" | "section" | "article" | "main" | "header" | "footer" | "tr"
                    | "table" | "ul" | "ol" => output.push_str("\n\n"),
                    "br" | "hr" => output.push('\n'),
                    "li" => {
                        output.push('\n');
                        if !close {
                            output.push_str("- ");
                        }
                    }
                    "td" | "th" if close => output.push_str("  |  "),
                    "strong" | "b" => output.push_str("**"),
                    "em" | "i" => output.push('*'),
                    "pre" => output.push_str("\n```\n"),
                    "code" if !output.ends_with("```\n") => output.push('`'),
                    _ => (),
                }
            }
            position += end + 1;
            continue;
        }
        let end = tail.find('<').unwrap_or(tail.len());
        if end == 0 {
            output.push('<');
            position += 1;
            continue;
        }
        append_text(&mut output, &tail[..end]);
        position += end;
    }
    output.trim().to_owned()
}

fn tag_end(source: &str) -> Option<usize> {
    let first = *source.as_bytes().get(1)?;
    if !first.is_ascii_alphabetic() && !matches!(first, b'/' | b'!' | b'?') {
        return None;
    }
    let mut quote = None;
    for (index, ch) in source.char_indices().skip(1) {
        match (quote, ch) {
            (Some(expected), value) if expected == value => quote = None,
            (None, '\'' | '"') => quote = Some(ch),
            (None, '>') => return Some(index),
            // Keep incomplete markup literal and start over at the next
            // opener instead of repeatedly scanning the remaining document.
            (None, '<') => return None,
            _ => (),
        }
    }
    None
}

fn append_text(output: &mut String, source: &str) {
    // Entity names cannot contain another ampersand. Split first so that
    // incomplete entities never scan the same suffix twice.
    let mut spans = source.split('&');
    output.push_str(spans.next().unwrap_or_default());
    for span in spans {
        if let Some((name, rest)) = span.split_once(';')
            && name.len() <= 11
            && let Some(value) = decode_entity(name)
        {
            output.push(value);
            output.push_str(rest);
        } else {
            output.push('&');
            output.push_str(span);
        }
    }
}

fn decode_entity(name: &str) -> Option<char> {
    match name {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" | "#39" => Some('\''),
        "nbsp" => Some(' '),
        _ => name
            .strip_prefix("#x")
            .or_else(|| name.strip_prefix("#X"))
            .and_then(|hex| u32::from_str_radix(hex, 16).ok())
            .or_else(|| {
                name.strip_prefix('#')
                    .and_then(|digits| digits.parse().ok())
            })
            .and_then(char::from_u32),
    }
}

impl Pane {
    pub(in crate::knowledge_ui) fn comparison_text(&self) -> Option<String> {
        self.document
            .borrow()
            .as_ref()
            .map(|doc| doc.source.to_string())
    }
    pub(in crate::knowledge_ui) fn comparison_scroll(&self) -> Option<gtk::Adjustment> {
        Some(
            self.text
                .ancestor(gtk::ScrolledWindow::static_type())?
                .downcast::<gtk::ScrolledWindow>()
                .ok()?
                .vadjustment(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_text_preserves_structure_and_discards_active_resources() {
        let report = r#"<!doctype html><html><head><title>Hidden title</title><script>head()</script></head><body><h1>模型 &amp; 结果</h1><p>完成 &#50; 次 <strong>评测</strong>。</p><script>danger('<h1>script</h1>')</script><style>.secret {}</style><iframe src="https://example.org">remote</iframe><ul><li>稳定</li><li>准确</li></ul></body></html>"#;
        let text = html_text(report);
        assert!(text.contains("# 模型 & 结果"));
        assert!(text.contains("完成 2 次 **评测**。"));
        assert!(text.contains("- 稳定"));
        assert!(!text.contains("head()"));
        assert!(!text.contains("danger"));
        assert!(!text.contains("secret"));
        assert!(!text.contains("remote"));
        let markup = jwm_markdown::pango_markup(&text, 128 * 1024).unwrap();
        assert!(gtk::pango::parse_markup(&markup, '\0').is_ok());
    }

    #[test]
    fn incomplete_and_quoted_tags_cannot_inject_pango() {
        let text = html_text(
            "<p title='a > b'>中文 &lt;span foreground='red'&gt;字&lt;/span&gt;</p><script>unfinished",
        );
        assert!(text.contains("中文 <span foreground='red'>字</span>"));
        assert!(!text.contains("unfinished"));
        assert_eq!(
            html_text("&#x4e2d;&#25991; &unknown; &amp;"),
            "中文 &unknown; &"
        );
        assert_eq!(
            html_text("A<script>skip()</scripted>still hidden</ScRiPt  >B"),
            "AB"
        );
        assert_eq!(html_text("A<svg viewBox='0 0 10 10' />B"), "AB");
        assert_eq!(html_text("A < B"), "A < B");
        assert_eq!(html_text("标题<ScRiPt>隐藏</sCrIpT><BR>正文"), "标题\n正文");
        assert_eq!(html_text("&amp;&;é&&#x1F980; &tail"), "&&;é&🦀 &tail");
        assert_eq!(html_text("&#0000000065;&#00000000065;"), "A&#00000000065;");
    }

    #[test]
    fn incomplete_tags_and_entities_preserve_literal_text() {
        let limit = jwm_file_core::TEXT_PREVIEW_LIMIT;
        for input in ["<a".repeat(limit / 2), "&".repeat(limit)] {
            assert_eq!(html_text(&input), input);
        }
        assert_eq!(html_text("A < B && C > D"), "A < B && C > D");
        let text = html_text("<unfinished <p title='a < b > c'>分数 &amp; 标记</p>");
        assert!(text.starts_with("<unfinished "));
        assert!(text.contains("分数 & 标记"));
        assert!(!text.contains("title"));
    }

    #[test]
    #[ignore = "requires an isolated GTK display"]
    fn native_document_preview_renders_and_finds_verified_source() {
        gtk::init().unwrap();
        let text = gtk::TextView::new();
        let pane = Pane::new(&text);
        assert_eq!(
            pane.matches
                .property::<gtk::AccessibleRole>("accessible-role"),
            gtk::AccessibleRole::Status
        );
        if std::env::var("GTK_A11Y").as_deref() == Ok("test") {
            crate::browser_chrome::assert_accessible_text(
                &pane.query,
                "查找预览内容",
                Some("Ctrl+F"),
            );
        }
        let source = "# 实验结果\n\n**稳定** 与准确。\n";
        pane.show(source, source, Format::Markdown);
        let contents = || {
            let buffer = text.buffer();
            buffer
                .text(&buffer.start_iter(), &buffer.end_iter(), false)
                .to_string()
        };
        assert!(contents().contains("实验结果"));
        assert!(!contents().contains("**稳定**"));
        assert!(pane.source.is_visible());
        pane.source.set_active(true);
        assert_eq!(contents(), source);
        pane.source.set_active(false);
        pane.query.set_text("稳定");
        let (start, end) = text.buffer().selection_bounds().unwrap();
        assert_eq!(text.buffer().text(&start, &end, false), "稳定");
        let html = "<h1>评测报告</h1><p>模型成功率 99%</p><script>unsafe()</script>";
        pane.show(html, html, Format::Html);
        assert!(contents().contains("模型成功率 99%"));
        assert!(!contents().contains("unsafe"));
        pane.source.set_active(true);
        assert_eq!(contents(), html);
        pane.show(
            "{\n  \"success\": true\n}",
            "{\"success\":true}",
            Format::Code,
        );
        assert!(pane.source.is_visible());
        pane.source.set_active(true);
        assert_eq!(contents(), "{\"success\":true}");
        assert_eq!(
            pane.document.borrow().as_ref().unwrap().source.as_ref(),
            "{\"success\":true}"
        );
        assert_eq!(text.wrap_mode(), gtk::WrapMode::None);
        let long = "a".repeat(32_768);
        pane.show(&long, &long, Format::Plain);
        assert_eq!(text.wrap_mode(), gtk::WrapMode::Char);
        assert_eq!(contents(), long);

        let tagged = format!("<p>{}</p>", "x<span title='hidden'></span>".repeat(4_200));
        pane.show(&tagged, &tagged, Format::Html);
        assert_eq!(contents().trim(), "x".repeat(4_200));
        assert_eq!(text.wrap_mode(), gtk::WrapMode::Char);

        let prose = "观察 杭州\nİ 杭州";
        pane.show(prose, prose, Format::Plain);
        assert_eq!(text.wrap_mode(), gtk::WrapMode::WordChar);
        let buffer = text.buffer();
        let selection = || {
            buffer
                .selection_bounds()
                .map(|(start, end)| buffer.text(&start, &end, false).to_string())
        };
        pane.query.set_text("杭州");
        assert_eq!(selection().as_deref(), Some("杭州"));
        assert_eq!(buffer.selection_bounds().unwrap().0.offset(), 3);
        pane.query.emit_activate();
        assert_eq!(buffer.selection_bounds().unwrap().0.offset(), 8);
        pane.query.emit_activate();
        assert_eq!(buffer.selection_bounds().unwrap().0.offset(), 3);
        pane.query.set_text("没有这段话");
        assert_eq!(pane.matches.text().as_str(), "没有匹配内容");
        assert!(selection().is_none(), "a miss must retire the old hit");
        pane.query.set_text("杭州");
        pane.query.set_text("");
        assert!(selection().is_none());
        pane.query.set_text("杭州");
        buffer.select_range(&buffer.start_iter(), &buffer.iter_at_offset(2));
        pane.query.set_text("");
        assert_eq!(selection().as_deref(), Some("观察"));

        // Replacing or dismissing a long report happens without a frame
        // between clearing the document and hiding its scrolled window.
        let window = gtk::Window::builder()
            .default_width(540)
            .default_height(360)
            .child(&pane.page)
            .build();
        let wide = format!("{}\n", "column ".repeat(50)).repeat(70) + "查找终点";
        pane.show(&wide, &wide, Format::Code);
        window.present();
        let x = text.hadjustment().unwrap();
        let y = text.vadjustment().unwrap();
        crate::knowledge_ui::source_browser::tests::wait(|| {
            [&x, &y]
                .iter()
                .all(|axis| axis.page_size() > 0.0 && axis.upper() - axis.page_size() > 100.0)
        });
        for message in [false, true] {
            for axis in [&x, &y] {
                axis.set_value(75.0);
                assert!(axis.value() > axis.lower());
            }
            if message {
                pane.query.set_text("查找终点");
                assert_eq!(selection().as_deref(), Some("查找终点"));
                pane.show_message("正在读取预览…");
                assert!(selection().is_none());
                assert!(pane.query.text().is_empty());
            } else {
                pane.show(&wide, &wide, Format::Code);
            }
            for axis in [&x, &y] {
                assert_eq!(axis.value(), axis.lower());
            }
        }
        window.close();
    }
}
