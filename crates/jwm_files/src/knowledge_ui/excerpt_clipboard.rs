//! Explicit clipboard actions for captured excerpts.

use super::{Job, SavedExcerpt, View, error_text};
use gtk4::{self as gtk, gdk, prelude::*};
use jwm_knowledge::{markdown, store::VersionId};
use std::{fmt::Write as _, path::Path, rc::Rc};

pub(super) struct Actions {
    row: gtk::Box,
    text: gtk::Button,
    source: gtk::Button,
}

impl Actions {
    pub(super) fn new(column: &gtk::Box) -> Self {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let text = gtk::Button::with_label("复制文本");
        text.set_widget_name("jwm-knowledge-copy-excerpt-text");
        let source = gtk::Button::with_label("复制带来源的摘录");
        source.set_widget_name("jwm-knowledge-copy-excerpt-source");
        row.append(&text);
        row.append(&source);
        row.set_visible(false);
        row.set_sensitive(false);
        column.append(&row);
        Self { row, text, source }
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
        let weak = Rc::downgrade(view);
        view.excerpts.connect_row_selected(move |list, _| {
            if let Some(view) = weak.upgrade() {
                view.excerpt_clipboard
                    .sync_controls(list, view.pending.borrow().is_none());
            }
        });
    }

    pub(super) fn sync_controls(&self, list: &gtk::ListBox, idle: bool) {
        self.row.set_visible(list.row_at_index(0).is_some());
        self.row
            .set_sensitive(idle && list.selected_row().is_some());
    }
}

impl View {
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
            clipboard.set_text(excerpt.quote());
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

impl SavedExcerpt {
    fn quote(&self) -> &str {
        match self {
            Self::Text(excerpt) => excerpt.anchor.quote(),
            Self::Pdf(excerpt) => excerpt.anchor.quote(),
        }
    }

    fn version(&self) -> VersionId {
        match self {
            Self::Text(excerpt) => excerpt.version,
            Self::Pdf(excerpt) => excerpt.version,
        }
    }
}

fn citation(excerpt: &SavedExcerpt, path: &Path) -> Option<String> {
    let (id, comment, range, page) = match excerpt {
        SavedExcerpt::Text(excerpt) => {
            (&excerpt.id, &excerpt.comment, excerpt.anchor.range(), None)
        }
        SavedExcerpt::Pdf(excerpt) => (
            &excerpt.id,
            &excerpt.comment,
            excerpt.anchor.range(),
            Some(u64::from(excerpt.anchor.page_index()) + 1),
        ),
    };
    let reference = markdown::excerpt_reference(id)?;
    let mut result = String::new();
    literal_block(&mut result, excerpt.quote());
    if !comment.is_empty() {
        result.push_str("\n\n评论：\n\n");
        literal_block(&mut result, comment);
    }
    result.push_str("\n\n原始来源：");
    let name = path.file_name()?.to_string_lossy();
    markdown_name(&mut result, &name);
    if let Some(page) = page {
        write!(&mut result, " · PDF 第 {page} 页（物理页码）").ok()?;
    } else {
        let range = range.as_range()?;
        write!(
            &mut result,
            " · UTF-8 字节 {}–{}（从 0 开始，左闭右开）",
            range.start, range.end
        )
        .ok()?;
    }
    writeln!(&mut result, " · {reference}").ok()?;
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
