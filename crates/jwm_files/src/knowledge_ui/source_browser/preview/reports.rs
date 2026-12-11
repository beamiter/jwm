//! Native read-only document presentation over already verified source text.

use crate::knowledge_ui::content_passage;
use gtk4::{self as gtk, gdk, prelude::*};
use std::{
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

struct Document {
    source: String,
    display: String,
    markup: Option<String>,
    monospace: bool,
    passage: Option<content_passage::Excerpt>,
}

pub(in crate::knowledge_ui) struct Pane {
    page: gtk::Box,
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
        tools.append(&query);
        let next = gtk::Button::from_icon_name("go-down-symbolic");
        next.set_widget_name("jwm-knowledge-source-preview-find-next");
        next.set_tooltip_text(Some("下一处匹配"));
        crate::browser_chrome::accessible_text(&next, "下一处预览匹配", None);
        tools.append(&next);
        let matches = gtk::Label::new(None);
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
                let passage = data.as_ref().and_then(|document| document.passage.as_ref());
                let raw = toggle.is_active();
                render(&text, data.as_ref(), raw);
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
            active_match.set(None);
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
            {
                query.grab_focus();
                return gtk::glib::Propagation::Stop;
            }
            gtk::glib::Propagation::Proceed
        });
        page.add_controller(keys);
        Self {
            page,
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
        let markdown = match format {
            Format::Markdown => Some(content.to_owned()),
            Format::Html => Some(html_text(content)),
            _ => None,
        };
        let markup = markdown.and_then(|markdown| {
            jwm_markdown::pango_markup(&markdown, 2 * jwm_file_core::TEXT_PREVIEW_LIMIT)
                .filter(|markup| gtk::pango::parse_markup(markup, '\0').is_ok())
        });
        self.document.replace(Some(Document {
            source: original.to_owned(),
            display: content.to_owned(),
            markup,
            monospace: matches!(format, Format::Code),
            passage: None,
        }));
        self.source.set_active(false);
        self.source.set_label("查看源码");
        self.source.set_visible(
            self.document
                .borrow()
                .as_ref()
                .is_some_and(|doc| doc.markup.is_some() || doc.display != doc.source),
        );
        self.query.set_text("");
        self.current.set(None);
        self.matches.set_text("");
        render(&self.text, self.document.borrow().as_ref(), false);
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

    pub(super) fn clear(&self) {
        self.document.take();
        self.source.set_visible(false);
        self.query.set_text("");
        self.matches.set_text("");
        self.current.set(None);
    }
}

fn render(text: &gtk::TextView, document: Option<&Document>, raw: bool) {
    let Some(document) = document else { return };
    let buffer = text.buffer();
    buffer.set_text("");
    if raw && let Some(passage) = &document.passage {
        text.set_monospace(true);
        text.set_wrap_mode(gtk::WrapMode::Char);
        buffer.set_text(&passage.context);
        return;
    }
    let markup = document.markup.as_ref().filter(|_| !raw);
    text.set_monospace(markup.is_none() && document.monospace || raw);
    text.set_wrap_mode(if markup.is_none() && (document.monospace || raw) {
        gtk::WrapMode::None
    } else {
        gtk::WrapMode::WordChar
    });
    if let Some(markup) = markup {
        buffer.insert_markup(&mut buffer.start_iter(), markup);
    } else {
        buffer.set_text(if raw {
            &document.source
        } else {
            &document.display
        });
    }
    let mut start = buffer.start_iter();
    buffer.place_cursor(&start);
    text.scroll_to_iter(&mut start, 0.0, false, 0.0, 0.0);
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
    if needle.is_empty() {
        status.set_text("");
        return;
    }
    let buffer = text.buffer();
    let after = if advance {
        current.get().map_or(0, |(_, end)| end)
    } else {
        0
    };
    let flags = gtk::TextSearchFlags::CASE_INSENSITIVE | gtk::TextSearchFlags::TEXT_ONLY;
    let result = buffer
        .iter_at_offset(after)
        .forward_search(needle, flags, None)
        .or_else(|| buffer.start_iter().forward_search(needle, flags, None));
    if let Some((mut start, end)) = result {
        current.set(Some((start.offset(), end.offset())));
        buffer.select_range(&start, &end);
        text.scroll_to_iter(&mut start, 0.12, false, 0.0, 0.0);
        status.set_text("已定位匹配内容");
    } else {
        current.set(None);
        status.set_text("没有匹配内容");
    }
}

/// Convert report structure to inert Markdown. Active elements and external
/// resources are discarded before the native Markdown renderer sees the text.
fn html_text(source: &str) -> String {
    let mut output = String::new();
    let lower = source.to_ascii_lowercase();
    let mut position = 0;
    let mut ignored = None::<String>;
    while position < source.len() {
        let tail = &source[position..];
        if tail.starts_with("<!--") {
            position += tail.find("-->").map_or(tail.len(), |end| end + 3);
            continue;
        }
        if let Some(tag) = &ignored {
            let closing = format!("</{tag}");
            if let Some(end) = lower[position..].find(&closing) {
                position += end;
                ignored = None;
            } else {
                break;
            }
            continue;
        }
        if tail.starts_with('<')
            && let Some(end) = tag_end(tail)
        {
            let raw = tail[1..end].trim();
            let close = raw.starts_with('/');
            let raw = raw.trim_start_matches('/').trim_start();
            let name: String = raw
                .chars()
                .take_while(|ch| ch.is_ascii_alphanumeric())
                .collect::<String>()
                .to_ascii_lowercase();
            if !close
                && matches!(
                    name.as_str(),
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
                match name.as_str() {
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
        let end = match tail.find('<') {
            Some(0) => tail.chars().next().unwrap().len_utf8(),
            Some(index) => index,
            None => tail.len(),
        };
        output.push_str(&decode_entities(&tail[..end]));
        position += end;
    }
    output.trim().to_owned()
}

fn tag_end(source: &str) -> Option<usize> {
    let mut quote = None;
    for (index, ch) in source.char_indices().skip(1) {
        match (quote, ch) {
            (Some(expected), value) if expected == value => quote = None,
            (None, '\'' | '"') => quote = Some(ch),
            (None, '>') => return Some(index),
            _ => (),
        }
    }
    None
}

fn decode_entities(source: &str) -> String {
    let mut output = String::new();
    let mut remaining = source;
    while let Some(index) = remaining.find('&') {
        output.push_str(&remaining[..index]);
        remaining = &remaining[index..];
        let decoded = remaining
            .find(';')
            .filter(|&end| end <= 12)
            .and_then(|end| {
                let entity = &remaining[1..end];
                let value = match entity {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" | "#39" => Some('\''),
                    "nbsp" => Some(' '),
                    _ => entity
                        .strip_prefix("#x")
                        .or_else(|| entity.strip_prefix("#X"))
                        .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                        .or_else(|| {
                            entity
                                .strip_prefix('#')
                                .and_then(|digits| digits.parse().ok())
                        })
                        .and_then(char::from_u32),
                }?;
                Some((end + 1, value))
            });
        if let Some((count, value)) = decoded {
            output.push(value);
            remaining = &remaining[count..];
        } else {
            output.push('&');
            remaining = &remaining[1..];
        }
    }
    output.push_str(remaining);
    output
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
            decode_entities("&#x4e2d;&#25991; &unknown; &amp;"),
            "中文 &unknown; &"
        );
        assert_eq!(html_text("A < B"), "A < B");
    }

    #[test]
    #[ignore = "requires an isolated GTK display"]
    fn native_document_preview_renders_and_finds_verified_source() {
        gtk::init().unwrap();
        let text = gtk::TextView::new();
        let pane = Pane::new(&text);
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
            pane.document.borrow().as_ref().unwrap().source,
            "{\"success\":true}"
        );
    }
}

impl Pane {
    pub(in crate::knowledge_ui) fn comparison_text(&self) -> Option<String> {
        self.document
            .borrow()
            .as_ref()
            .map(|doc| doc.source.clone())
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
