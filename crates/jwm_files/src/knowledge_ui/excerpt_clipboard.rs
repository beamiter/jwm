//! Actions for the selected saved excerpt.

use super::{Job, SavedExcerpt, View, code, display_path, error_text, image, media};
use gtk4::{self as gtk, gdk, prelude::*};
use jwm_knowledge::markdown;
use std::{fmt::Write as _, path::Path, rc::Rc};

pub(super) struct Actions {
    row: gtk::Box,
    text: gtk::Button,
    source: gtk::Button,
    export_md: gtk::Button,
    export_bib: gtk::Button,
    delete: gtk::Button,
}

impl Actions {
    pub(super) fn new(column: &gtk::Box) -> Self {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let text = gtk::Button::with_label("复制文本");
        text.set_widget_name("jwm-knowledge-copy-excerpt-text");
        let source = gtk::Button::with_label("复制带来源的摘录");
        source.set_widget_name("jwm-knowledge-copy-excerpt-source");
        let export_md = gtk::Button::with_label("导出全部 MD");
        export_md.set_widget_name("jwm-knowledge-export-excerpts-md");
        export_md.set_tooltip_text(Some(
            "将当前资料的全部已保存摘录导出为 Markdown 笔记并复制到剪贴板",
        ));
        let export_bib = gtk::Button::with_label("复制 BibTeX");
        export_bib.set_widget_name("jwm-knowledge-export-excerpts-bibtex");
        export_bib.set_tooltip_text(Some("生成当前资料及摘录的 BibTeX 引文条目并复制到剪贴板"));
        let delete = gtk::Button::with_label("删除摘录…");
        delete.set_widget_name("jwm-knowledge-delete-excerpt");
        row.append(&text);
        row.append(&source);
        row.append(&export_md);
        row.append(&export_bib);
        row.append(&delete);
        row.set_visible(false);
        row.set_sensitive(false);
        column.append(&row);
        Self {
            row,
            text,
            source,
            export_md,
            export_bib,
            delete,
        }
    }

    pub(super) fn connect(&self, view: &Rc<View>) {
        for (button, with_source) in [(&self.text, false), (&self.source, true)] {
            let view = Rc::downgrade(view);
            button.connect_clicked(move |button| {
                if let Some(view) = view.upgrade() {
                    view.copy_excerpt(button.clipboard(), with_source);
                }
            });
        }
        {
            let view = Rc::downgrade(view);
            self.export_md.connect_clicked(move |button| {
                if let Some(view) = view.upgrade() {
                    view.copy_all_excerpts_markdown(button.clipboard());
                }
            });
        }
        {
            let view = Rc::downgrade(view);
            self.export_bib.connect_clicked(move |button| {
                if let Some(view) = view.upgrade() {
                    view.copy_document_bibtex(button.clipboard());
                }
            });
        }
        let weak = Rc::downgrade(view);
        self.delete.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                super::organize::delete_selected_excerpt(&view);
            }
        });
        let weak = Rc::downgrade(view);
        view.excerpts.connect_row_selected(move |_, _| {
            if let Some(view) = weak.upgrade() {
                view.excerpt_clipboard
                    .sync_controls(&view, view.pending.borrow().is_none());
            }
        });
    }

    pub(super) fn sync_controls(&self, view: &View, idle: bool) {
        let list = &view.excerpts;
        let has_any = list.row_at_index(0).is_some();
        self.row.set_visible(has_any);
        let excerpts = view.saved_excerpts.borrow();
        let selected = list
            .selected_row()
            .and_then(|row| excerpts.get(row.index() as usize));
        self.row.set_sensitive(idle && has_any);
        self.text
            .set_sensitive(selected.is_some_and(|excerpt| !excerpt.quote().is_empty()));
        self.source.set_sensitive(selected.is_some());
        self.delete.set_sensitive(selected.is_some());
        self.export_md.set_sensitive(has_any);
        self.export_bib.set_sensitive(has_any);
    }
}

impl View {
    fn copy_all_excerpts_markdown(&self, clipboard: gdk::Clipboard) {
        let excerpts = self.saved_excerpts.borrow();
        if excerpts.is_empty() {
            return;
        }
        let path = self
            .current()
            .and_then(|s| s.document)
            .and_then(|id| self.document_path(&id))
            .unwrap_or_default();
        let md = format_all_excerpts_markdown(&path, &excerpts);
        clipboard.set_text(&md);
        self.status.set_text(&format!(
            "已导出 {} 条摘录为 Markdown 并复制到剪贴板。",
            excerpts.len()
        ));
    }

    fn copy_document_bibtex(&self, clipboard: gdk::Clipboard) {
        let excerpts = self.saved_excerpts.borrow();
        let path = self
            .current()
            .and_then(|s| s.document)
            .and_then(|id| self.document_path(&id))
            .unwrap_or_default();
        let bib = format_document_bibtex(&path, &excerpts);
        clipboard.set_text(&bib);
        self.status
            .set_text("已生成 BibTeX 引文条目并复制到剪贴板。");
    }

    fn copy_excerpt(self: &Rc<Self>, clipboard: gdk::Clipboard, with_source: bool) {
        if self.pending.borrow().is_some() {
            return;
        }
        let Some((space, document)) = self
            .current()
            .and_then(|state| state.space.zip(state.document))
        else {
            return;
        };
        let excerpts = self.saved_excerpts.borrow();
        let Some(excerpt) = self
            .excerpts
            .selected_row()
            .and_then(|row| excerpts.get(row.index() as usize))
        else {
            return;
        };
        if !with_source {
            if !excerpt.quote().is_empty() {
                clipboard.set_text(excerpt.quote());
            }
            return;
        }
        let excerpt = excerpt.clone();
        drop(excerpts);
        self.run(
            Job::Read,
            None,
            move |store, _| {
                let source = store
                    .version(excerpt.version())
                    .map_err(error_text)?
                    .filter(|source| source.document_id == document)
                    .ok_or("无法读取摘录的原始来源。")?;
                if store
                    .document_binding(space, &document)
                    .map_err(error_text)?
                    .is_none()
                {
                    return Err("该摘录已不在当前知识空间。".into());
                }
                citation(&excerpt, &source.captured_path).ok_or("无法生成摘录来源。".into())
            },
            move |_, text| clipboard.set_text(&text),
        );
    }
}

fn citation(excerpt: &SavedExcerpt, path: &Path) -> Option<String> {
    let (comment, location) = match excerpt {
        SavedExcerpt::Text(excerpt) if excerpt.anchor.code().is_some() => {
            let anchor = excerpt.anchor.code()?;
            let mut location = code::location(anchor);
            if let Some(revision) = anchor.git() {
                write!(&mut location, " · Git {} · ", revision.commit()).ok()?;
                let path = revision.repository_path().join(revision.path());
                markdown_name(&mut location, &display_path(&path));
            } else {
                location.push_str(" · 工作区版本");
            }
            (&excerpt.comment, location)
        }
        SavedExcerpt::Text(excerpt) => {
            let range = excerpt.anchor.range().as_range()?;
            (
                &excerpt.comment,
                format!(
                    "UTF-8 字节 {}–{}（从 0 开始，左闭右开）",
                    range.start, range.end
                ),
            )
        }
        SavedExcerpt::Pdf(excerpt) => {
            let mut location = format!(
                "PDF 第 {} 页（物理页码）",
                u64::from(excerpt.anchor.page_index()) + 1
            );
            if let Some(label) = excerpt.anchor.display_label() {
                location.push_str(" · 页标 ");
                markdown_name(&mut location, label);
            }
            (&excerpt.comment, location)
        }
        SavedExcerpt::Image(excerpt) => (&excerpt.comment, image::describe(excerpt.anchor)),
        SavedExcerpt::Media(excerpt) => (&excerpt.comment, media::describe(excerpt.anchor)),
    };
    let reference = markdown::excerpt_reference(excerpt.id())?;
    let mut result = String::new();
    if !excerpt.quote().is_empty() {
        literal_block(&mut result, excerpt.quote());
    }
    if !comment.is_empty() {
        if !result.is_empty() {
            result.push_str("\n\n");
        }
        result.push_str("评论：\n\n");
        literal_block(&mut result, comment);
    }
    if !result.is_empty() {
        result.push_str("\n\n");
    }
    result.push_str("原始来源：");
    let name = path.file_name()?.to_string_lossy();
    markdown_name(&mut result, &name);
    writeln!(&mut result, " · {location} · {reference}").ok()?;
    Some(result)
}

// Keep captured syntax inert, including literal fences in the original quote.
fn literal_block(result: &mut String, text: &str) {
    let run = text
        .split(|character| character != '~')
        .map(str::len)
        .max()
        .unwrap_or(0);
    let fence = "~".repeat((run + 1).max(3));
    result.push_str(&fence);
    result.push('\n');
    result.push_str(text);
    if !text.ends_with('\n') {
        result.push('\n');
    }
    result.push_str(&fence);
}

fn markdown_name(result: &mut String, name: &str) {
    for character in name.chars() {
        if character.is_control() {
            result.push(' ');
            continue;
        }
        if "\\*_~#`[]<>&!()|$".contains(character) {
            result.push('\\');
        }
        result.push(character);
    }
}

fn format_all_excerpts_markdown(path: &Path, excerpts: &[SavedExcerpt]) -> String {
    let title = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "摘录合集".to_owned());
    let mut out = format!("# {title} · 摘录汇总\n\n");
    for (idx, excerpt) in excerpts.iter().enumerate() {
        let _ = writeln!(&mut out, "## 摘录 {}", idx + 1);
        if let Some(block) = citation(excerpt, path) {
            out.push_str(&block);
        }
        out.push('\n');
    }
    out
}

fn format_document_bibtex(path: &Path, excerpts: &[SavedExcerpt]) -> String {
    let stem = path
        .file_stem()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "jwm_source".to_owned());
    let cite_key: String = stem
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .take(36)
        .collect();
    let cite_key = if cite_key.is_empty() {
        "jwm_source".to_owned()
    } else {
        cite_key
    };
    let clean_title = stem.replace(['{', '}', '\n', '\r'], " ");
    let pages: Vec<u64> = excerpts
        .iter()
        .filter_map(|ex| match ex {
            SavedExcerpt::Pdf(pdf) => Some(u64::from(pdf.anchor.page_index()) + 1),
            _ => None,
        })
        .collect();
    let pages_field = if pages.is_empty() {
        String::new()
    } else {
        let min_p = pages.iter().copied().min().unwrap_or(1);
        let max_p = pages.iter().copied().max().unwrap_or(min_p);
        if min_p == max_p {
            format!("  pages = {{{min_p}}},\n")
        } else {
            format!("  pages = {{{min_p}--{max_p}}},\n")
        }
    };
    let note = format!(
        "Extracted {} excerpt(s) in JWM Files Knowledge",
        excerpts.len()
    );
    format!(
        "@misc{{{cite_key},\n  title = {{{clean_title}}},\n{pages_field}  howpublished = {{Local file: {}}},\n  note = {{{note}}}\n}}\n",
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| display_path(path))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bibtex_formatter_sanitizes_key_and_title() {
        let bib = format_document_bibtex(Path::new("/tmp/Attention Is All You Need.pdf"), &[]);
        assert!(bib.starts_with("@misc{attention_is_all_you_need,"));
        assert!(bib.contains("title = {Attention Is All You Need}"));
        assert!(bib.contains("Local file: Attention Is All You Need.pdf"));
    }
}
