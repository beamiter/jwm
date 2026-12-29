//! Find and replace share the source selection and document-scoped search cache.
use super::{
    Action, App, Document, Focus, Hit, Icon, Key, ModifiersState, NamedKey, Notes, Rect, ui,
};
use jwm_content_core::FileVersion;

/// A click on an old frame may never replace a new selection or a changed draft.
#[derive(Clone, PartialEq)]
pub(super) struct Target {
    version: Option<FileVersion>,
    revisions: (u64, u64, u64),
    selection: std::ops::Range<usize>,
}

impl Target {
    fn current(notes: &Notes) -> Option<Self> {
        let find = &notes.find;
        (find.enabled
            && find.replace_enabled
            && find.total != 0
            && find.query.preedit.is_empty()
            && find.replacement.preedit.is_empty()
            && notes.editor.preedit.is_empty())
        .then(|| Self {
            version: notes.open_version(),
            revisions: (
                notes.editor.revision,
                find.query.revision,
                find.replacement.revision,
            ),
            selection: notes.editor.selection(),
        })
    }
}

impl Focus {
    pub(super) fn in_find(self) -> bool {
        matches!(self, Self::Find | Self::Replace)
    }
}

const ROW: f64 = 46.;

impl App {
    pub(super) fn find_height(&self) -> f64 {
        match &self.document {
            Document::Notes(n) if n.find.enabled && n.find.replace_enabled => 2. * ROW,
            Document::Notes(n) if n.find.enabled => ROW,
            _ => 0.,
        }
    }

    pub(super) fn draw_find_bar(&mut self, cr: &cairo::Context, width: f64) {
        let Document::Notes(notes) = &mut self.document else {
            return;
        };
        if !notes.find.enabled {
            return;
        }
        let y = ui::header() + ui::tools();
        let w = (width - 374.).max(130.);
        let active = self.dialog.is_none() && self.focused;
        let expanded = notes.find.replace_enabled;
        let target = Target::current(notes);
        for (index, (editor, focus, action, name, placeholder)) in [
            (
                &mut notes.find.query,
                Focus::Find,
                Action::FindField,
                "文内查找",
                "查找文本",
            ),
            (
                &mut notes.find.replacement,
                Focus::Replace,
                Action::ReplacementField,
                "替换为",
                "替换为 · 留空将删除匹配内容",
            ),
        ]
        .into_iter()
        .take(if expanded { 2 } else { 1 })
        .enumerate()
        {
            let row = Rect::new(12., y + index as f64 * ROW + 5., w, ROW - 10.);
            let focused = active && self.focus == focus;
            let content = ui::field(cr, row, focused);
            if editor.text.is_empty() && editor.preedit.is_empty() {
                ui::text(cr, placeholder, content, 13., ui::muted());
            }
            editor.draw(cr, content, focused, self.caret, false);
            self.hits.push(Hit {
                rect: row,
                action,
                label: name.into(),
            });
        }
        ui::text(
            cr,
            &notes.find.label(&notes.editor),
            Rect::new(w + 24., y, 118., ROW),
            12.,
            ui::muted(),
        );
        self.text_button(
            cr,
            Rect::new(width - 224., y + 7., 80., 32.),
            if expanded { "收起替换" } else { "替换" },
            Action::ToggleReplace,
            expanded,
        );
        for (offset, icon, action, label) in [
            (
                132.,
                Icon::Previous,
                Action::FindNext(true),
                "上一处 (Shift+Enter)",
            ),
            (92., Icon::Next, Action::FindNext(false), "下一处 (Enter)"),
            (52., Icon::Close, Action::FindClose, "关闭查找 (Esc)"),
        ] {
            self.button(
                cr,
                Rect::new(width - offset, y + 7., 32., 32.),
                icon,
                action,
                label,
                true,
            );
        }
        if expanded {
            for (x, width, label, all) in [
                (w + 24., 144., "替换当前 · Enter", false),
                (w + 176., 178., "全部替换 · Ctrl+Enter", true),
            ] {
                self.text_button_state(
                    cr,
                    Rect::new(x, y + ROW + 7., width, 32.),
                    label,
                    target
                        .clone()
                        .map(|t| Action::ReplaceMatch(all, Box::new(t))),
                    !all,
                );
            }
        }
    }

    pub(super) fn replace_match(&mut self, all: bool, target: &Target) {
        if self.dialog.is_some() {
            return;
        }
        let Document::Notes(notes) = &mut self.document else {
            return;
        };
        if Target::current(notes).as_ref() != Some(target) {
            return;
        }
        let limit = notes.replacement_limit();
        let result = if all {
            notes.find.replace_all(&mut notes.editor, limit)
        } else {
            notes
                .find
                .replace_current(&mut notes.editor, limit)
                .map(usize::from)
        };
        match result {
            Ok(0) => (),
            Ok(count) => {
                notes.edited();
                notes.status = format!(
                    "已替换 {count} 处 · {} · Esc 返回正文后 Ctrl+Z 撤销",
                    notes.status
                );
            }
            Err(error) => return self.error(error),
        }
        self.focus = Focus::Replace;
        self.dragging = false;
    }

    pub(super) fn find_bar_key(&mut self, key: &Key, mods: ModifiersState, repeat: bool) -> bool {
        if self.dialog.is_some() {
            return false;
        }
        let Document::Notes(n) = &self.document else {
            return false;
        };
        if !n.find.enabled {
            return false;
        }
        let composing = !n.find.query.preedit.is_empty() || !n.find.replacement.preedit.is_empty();
        let action = match key {
            Key::Named(NamedKey::Escape) => Action::FindClose,
            Key::Named(NamedKey::F3) => Action::FindNext(mods.shift_key()),
            Key::Named(NamedKey::Tab) if self.focus.in_find() && n.find.replace_enabled => {
                if self.focus == Focus::Find {
                    Action::ReplacementField
                } else {
                    Action::FindField
                }
            }
            Key::Named(NamedKey::Enter)
                if self.focus == Focus::Replace && !mods.alt_key() && !mods.super_key() =>
            {
                if !repeat
                    && !composing
                    && let Some(target) = Target::current(n)
                {
                    self.replace_match(mods.control_key(), &target);
                    self.result_enter = true;
                }
                return true;
            }
            Key::Named(NamedKey::Enter) if self.focus == Focus::Find => {
                Action::FindNext(mods.shift_key())
            }
            _ => return false,
        };
        if !composing && (!repeat || matches!(action, Action::FindNext(_))) {
            self.action(action);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_buttons_do_not_replay_against_new_values_selection_or_composition() {
        let path =
            std::env::temp_dir().join(format!("{}.md", jwm_knowledge::markdown::new_id().unwrap()));
        std::fs::write(&path, "one one").unwrap();
        let mut app = App::new(true, vec![path.clone()]).unwrap();
        app.action(Action::FindReplace);
        app.ime("one".into(), true);
        app.action(Action::ReplacementField);
        app.ime("X".into(), true);
        let cr = cairo::Context::new(
            cairo::ImageSurface::create(cairo::Format::ARgb32, 540, 360).unwrap(),
        )
        .unwrap();
        app.draw(&cr, 540., 360., false);
        let action = app
            .hits
            .iter()
            .find(|h| matches!(h.action, Action::ReplaceMatch(true, _)))
            .unwrap()
            .action
            .clone();
        app.ime("Y".into(), true);
        app.action(action);
        let Document::Notes(n) = &app.document else {
            panic!()
        };
        assert_eq!(n.editor.text, "one one");
        assert!(!n.dirty);
        let old_selection = Target::current(n).unwrap();
        app.action(Action::FindNext(false));
        app.replace_match(true, &old_selection);
        app.ime("预编辑".into(), false);
        assert!(app.find_bar_key(&Key::Named(NamedKey::Enter), ModifiersState::CONTROL, false));
        let Document::Notes(n) = &app.document else {
            panic!()
        };
        assert!(!n.dirty);
        app.clear_preedit();
        assert!(app.find_bar_key(&Key::Named(NamedKey::Enter), ModifiersState::CONTROL, false));
        let Document::Notes(n) = &app.document else {
            panic!()
        };
        assert_eq!(n.editor.text, "XY XY");
        assert!(n.dirty);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one one");
        std::fs::remove_file(path).unwrap();
    }
}
