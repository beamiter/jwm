//! Notes source actions and a full-width, read-only view of the live preview.
use super::{Action, App, Document, Focus, Hit, Key, ModifiersState, NamedKey, Notes, Rect, ui};
use crate::editor::markdown::FormatAction;
use jwm_content_core::commands::Command;

struct Tool {
    action: FormatAction,
    label: &'static str,
    title: &'static str,
    keywords: &'static [&'static str],
    shortcut: Option<&'static str>,
}

use FormatAction::{Bold, Bullet, Heading, InlineCode, Italic, Quote, Task, ToggleTask};

const TOOLS: [Tool; 8] = [
    Tool {
        action: Bold,
        label: "粗体",
        title: "切换粗体",
        keywords: &["markdown", "bold", "加粗"],
        shortcut: Some("Ctrl+B"),
    },
    Tool {
        action: Italic,
        label: "斜体",
        title: "切换斜体",
        keywords: &["markdown", "italic", "强调"],
        shortcut: Some("Ctrl+I"),
    },
    Tool {
        action: InlineCode,
        label: "代码",
        title: "切换行内代码",
        keywords: &["markdown", "inline code", "反引号"],
        shortcut: Some("Ctrl+`"),
    },
    Tool {
        action: Heading,
        label: "标题",
        title: "切换二级标题",
        keywords: &["markdown", "heading", "h2"],
        shortcut: None,
    },
    Tool {
        action: Bullet,
        label: "列表",
        title: "切换无序列表",
        keywords: &["markdown", "bullet", "list"],
        shortcut: None,
    },
    Tool {
        action: Quote,
        label: "引用",
        title: "切换段落引用",
        keywords: &["markdown", "quote", "blockquote"],
        shortcut: None,
    },
    Tool {
        action: Task,
        label: "待办",
        title: "切换待办列表",
        keywords: &["markdown", "task", "todo", "checklist"],
        shortcut: None,
    },
    Tool {
        action: ToggleTask,
        label: "完成",
        title: "切换待办完成状态",
        keywords: &["markdown", "task", "check", "done"],
        shortcut: Some("Ctrl+Shift+X"),
    },
];

pub(super) fn commands() -> impl Iterator<Item = Command<Action>> {
    TOOLS.iter().map(|tool| Command {
        id: Action::Format(tool.action),
        title: tool.title,
        keywords: tool.keywords,
        shortcut: tool.shortcut,
    })
}

pub(super) fn preview_hits(hits: &mut Vec<Hit>, notes: &Notes) {
    for (rect, offset, label) in notes.preview.media_hits() {
        hits.push(Hit {
            rect: *rect,
            action: Action::InlineMedia(notes.editor.revision, *offset),
            label: format!("打开媒体 {label}"),
        });
    }
}

impl App {
    pub(super) fn markdown_source(&self) -> bool {
        matches!(&self.document, Document::Notes(notes) if notes.is_markdown_document())
    }

    pub(super) fn writing_height(&self) -> f64 {
        if self.format_bar && self.markdown_source() && self.reading.is_none() {
            ui::tools()
        } else {
            0.
        }
    }

    pub(super) fn draw_writing_bar(&mut self, cr: &cairo::Context, width: f64) {
        let height = self.writing_height();
        if height == 0. {
            return;
        }
        let y = ui::header() + ui::tools() + self.find_height();
        let step = ((width - 18.) / TOOLS.len() as f64).min(83.);
        let enabled = self.focus == Focus::Editor;
        for (i, tool) in TOOLS.iter().enumerate() {
            self.text_button_state(
                cr,
                Rect::new(12. + i as f64 * step, y + 5., step - 6., height - 10.),
                tool.label,
                enabled.then_some(Action::Format(tool.action)),
                false,
            );
            if enabled && let Some(hit) = self.hits.last_mut() {
                hit.label = tool.shortcut.map_or_else(
                    || tool.title.to_owned(),
                    |key| format!("{} ({key})", tool.title),
                );
            }
        }
        ui::fill(cr, Rect::new(0., y + height - 1., width, 1.), ui::line());
    }

    pub(super) fn apply_format(&mut self, action: FormatAction) {
        if self.dialog.is_some() || self.focus != Focus::Editor || !self.markdown_source() {
            return;
        }
        let Document::Notes(n) = &mut self.document else {
            return;
        };
        if !n.editor.preedit.is_empty() {
            return;
        }
        let limit = n.replacement_limit();
        if n.editor.format_markdown(action, limit) {
            n.edited();
            self.dragging = false;
            self.caret = true;
        } else {
            n.status = "未应用格式 · 行内格式限单行，批量操作最多 10 万行，文档上限 8 MiB".into();
        }
    }

    pub(super) fn writing_key(&mut self, key: &Key, mods: ModifiersState, repeat: bool) -> bool {
        if self.dialog.is_some() || !matches!(self.document, Document::Notes(_)) {
            return false;
        }
        if *key == Key::Named(NamedKey::F8) && mods.is_empty() {
            if !repeat {
                self.action(Action::ToggleReading);
            }
            return true;
        }
        if self.reading.is_some() {
            match key {
                Key::Named(NamedKey::Escape | NamedKey::F6) if !repeat => {
                    self.action(Action::ToggleReading)
                }
                Key::Character(k)
                    if mods == ModifiersState::CONTROL
                        && k.eq_ignore_ascii_case("w")
                        && !repeat =>
                {
                    self.action(Action::Close)
                }
                Key::Character(k)
                    if mods == ModifiersState::CONTROL
                        && k.eq_ignore_ascii_case("s")
                        && !repeat =>
                {
                    self.action(Action::Save)
                }
                Key::Character(k)
                    if mods == ModifiersState::CONTROL
                        && k.eq_ignore_ascii_case("k")
                        && !repeat =>
                {
                    self.toggle_reading();
                    self.action(Action::Palette);
                }
                _ => self.preview_scroll_key(key, mods),
            }
            return true;
        }
        if *key == Key::Named(NamedKey::Enter)
            && mods.is_empty()
            && self.focus == Focus::Editor
            && self.markdown_source()
            && let Document::Notes(notes) = &mut self.document
            && notes.editor.continue_list()
        {
            notes.edited();
            return true;
        }
        let Key::Character(k) = key else { return false };
        if !mods.control_key() || mods.alt_key() || mods.super_key() || !self.markdown_source() {
            return false;
        }
        let action = match (mods.shift_key(), k.to_ascii_lowercase().as_str()) {
            (true, "m") => Action::ToggleFormatBar,
            (false, "b") => Action::Format(Bold),
            (false, "i") => Action::Format(Italic),
            (false, "`") => Action::Format(InlineCode),
            (true, "x") => Action::Format(ToggleTask),
            _ => return false,
        };
        if !repeat {
            self.action(action);
        }
        true
    }

    pub(super) fn toggle_reading(&mut self) {
        if self.dialog.is_some() {
            return;
        }
        let Document::Notes(n) = &mut self.document else {
            return;
        };
        if let Some((focus, split)) = self.reading.take() {
            self.focus = focus;
            n.preview.enabled = split;
        } else {
            if !n.editor.preedit.is_empty()
                || !n.search.preedit.is_empty()
                || !n.find.query.preedit.is_empty()
                || !n.find.replacement.preedit.is_empty()
            {
                return;
            }
            self.reading = Some((self.focus, n.preview.enabled));
            self.focus = Focus::Preview;
            n.preview.enabled = true;
        }
        self.split.release();
        self.dragging = false;
        self.hits.clear();
    }

    pub(super) fn draw_reading(&mut self, cr: &cairo::Context) {
        let body = self.body();
        let Document::Notes(n) = &mut self.document else {
            return;
        };
        ui::fill(cr, body, ui::panel());
        let w = (body.w - 72.).clamp(1., 960. * ui::chrome_scale().max(1.));
        let area = Rect::new((body.w - w) / 2., body.y + 24., w, (body.h - 44.).max(1.));
        n.preview.draw(cr, area, &n.editor.text, n.editor.revision);
        preview_hits(&mut self.hits, n);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn document(ext: &str) -> App {
        let path = std::env::temp_dir().join(format!(
            "{}.{}",
            jwm_knowledge::markdown::new_id().unwrap(),
            ext
        ));
        std::fs::write(&path, "# 原稿\n\nfirst line").unwrap();
        let app = App::new(true, vec![path.clone()]).unwrap();
        std::fs::remove_file(path).unwrap();
        app
    }

    #[test]
    fn reading_is_modal_to_edits_and_returns_to_the_previous_view() {
        for split in [false, true] {
            let mut app = document("md");
            let Document::Notes(n) = &mut app.document else {
                panic!()
            };
            n.editor.insert("新增");
            n.edited();
            n.editor.select(0.."新增".len());
            let text = n.editor.text.clone();
            let selection = n.editor.selection();
            n.preview.enabled = split;
            app.action(Action::ToggleReading);
            assert_eq!(app.ime_target(), 0);
            app.ime("输入".into(), true);
            assert!(app.writing_key(&Key::Character("b".into()), ModifiersState::CONTROL, false));
            let cr = cairo::Context::new(
                cairo::ImageSurface::create(cairo::Format::ARgb32, 540, 360).unwrap(),
            )
            .unwrap();
            app.draw(&cr, 540., 360., false);
            assert!(app.hits.iter().all(|hit| !matches!(
                hit.action,
                Action::Edit | Action::SaveAs(_) | Action::Format(_)
            )));
            assert!(app.writing_key(&Key::Named(NamedKey::F8), ModifiersState::empty(), true));
            assert!(app.reading.is_some());
            assert!(app.writing_key(
                &Key::Named(NamedKey::Escape),
                ModifiersState::empty(),
                false
            ));
            assert_eq!(app.ime_target(), 1);
            let Document::Notes(n) = &app.document else {
                panic!()
            };
            assert!(n.dirty);
            assert_eq!(n.preview.enabled, split);
            assert_eq!(n.editor.text, text);
            assert_eq!(n.editor.selection(), selection);
        }
    }

    #[test]
    fn formatting_requires_a_live_markdown_source_and_completed_ime() {
        let mut app = document("html");
        app.action(Action::Format(Bold));
        assert!(!app.markdown_source());
        let Document::Notes(n) = &app.document else {
            panic!()
        };
        assert_eq!(n.editor.revision, 0);
        let mut app = document("md");
        app.ime("組".into(), false);
        app.action(Action::Format(Italic));
        app.action(Action::ToggleReading);
        assert!(app.reading.is_none());
        let Document::Notes(n) = &app.document else {
            panic!()
        };
        assert_eq!(n.editor.revision, 0);
        assert_eq!(n.editor.preedit, "組");
        app.clear_preedit();
        app.action(Action::ToggleFormatBar);
        let cr = cairo::Context::new(
            cairo::ImageSurface::create(cairo::Format::ARgb32, 540, 360).unwrap(),
        )
        .unwrap();
        app.draw(&cr, 540., 360., false);
        let buttons: Vec<_> = app
            .hits
            .iter()
            .filter(|hit| matches!(hit.action, Action::Format(_)))
            .collect();
        assert_eq!(buttons.len(), TOOLS.len());
        assert!(
            buttons
                .iter()
                .all(|hit| hit.rect.x >= 0. && hit.rect.x + hit.rect.w <= 540.)
        );
        app.action(Action::FindReplace);
        app.action(Action::Format(Heading));
        let Document::Notes(n) = &app.document else {
            panic!()
        };
        assert!(!n.dirty);
    }
}
